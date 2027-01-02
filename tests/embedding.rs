use std::sync::{Arc, Mutex};

use replen_daemon::{
    DaemonBuilder, DaemonConfig, DaemonError, HttpRequest, HttpResponse, TransportEndpoint,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn lock<T>(
    mutex: &Mutex<T>,
) -> Result<std::sync::MutexGuard<'_, T>, Box<dyn std::error::Error + Send + Sync>> {
    mutex.lock().map_err(|_| "poisoned lock".into())
}

#[test]
fn in_memory_daemon_embeds_actions_routes_events_and_extensions() -> TestResult {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = Arc::clone(&seen);
    let subscriber_seen = Arc::new(Mutex::new(Vec::new()));
    let subscriber_hook = Arc::clone(&subscriber_seen);
    let mut builder = DaemonBuilder::new(
        DaemonConfig::new("/tmp/opencode/embedded-demo").with_name("ticket-flow"),
    );
    builder
        .register_action("tickets.move", |params| {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| String::from("ticket id is required"))?;
            Ok(json!({"moved": id, "column": params.get("column").cloned().unwrap_or(Value::Null)}))
        })
        .register_protocol_method("protocol.version", |_| Ok(json!({"version": 1})))
        .register_automation_action("tickets.close", |params| {
            Ok(json!({"closed": params.get("id").cloned().unwrap_or(Value::Null)}))
        })
        .register_http_route("POST", "/webhooks/tickets", |request| {
            let payload: Value =
                serde_json::from_str(&request.body).map_err(|error| error.to_string())?;
            Ok(HttpResponse::json(&json!({
                "accepted": payload,
                "signature": request.header("x-signature"),
            })))
        })
        .on_event("ticket.moved", move |event| {
            if let Ok(mut guard) = hook_seen.lock() {
                guard.push(event.clone());
            }
        })
        .subscribe(move |event| {
            if let Ok(mut guard) = subscriber_hook.lock() {
                guard.push(event.clone());
            }
        })
        .with_extension(42_u32);
    let handle = builder.start()?;
    assert_eq!(handle.endpoint(), &TransportEndpoint::InMemory);
    assert_eq!(handle.config().name(), "ticket-flow");
    assert_eq!(
        handle.call_action("tickets.move", json!({"id": "T-1", "column": "review"}))?,
        json!({"moved": "T-1", "column": "review"})
    );
    assert_eq!(
        handle.call_action("protocol.version", json!({}))?,
        json!({"version": 1})
    );
    assert_eq!(
        handle.call_automation_action("tickets.close", json!({"id": "T-2"}))?,
        json!({"closed": "T-2"})
    );
    assert!(matches!(
        handle.call_action("missing", json!({})),
        Err(DaemonError::UnknownAction(_))
    ));
    assert!(matches!(
        handle.call_action("tickets.move", json!({})),
        Err(DaemonError::ActionFailed { .. })
    ));
    let response = handle.handle_http(&HttpRequest {
        method: String::from("POST"),
        path: String::from("/webhooks/tickets"),
        query: None,
        headers: vec![(String::from("X-Signature"), String::from("abc123"))],
        body: String::from(r#"{"id":"T-3"}"#),
    })?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["accepted"], json!({"id": "T-3"}));
    assert_eq!(body["signature"], json!("abc123"));
    let health = handle.handle_http(&HttpRequest {
        method: String::from("GET"),
        path: String::from("/health"),
        query: None,
        headers: Vec::new(),
        body: String::new(),
    })?;
    assert_eq!(health.status, 200);
    assert_eq!(handle.extension::<u32>().as_deref(), Some(&42));
    handle.emit_event("ticket.moved", json!({"id": "T-1"}));
    assert_eq!(lock(&seen)?.len(), 1);
    assert_eq!(lock(&subscriber_seen)?.len(), 1);
    assert_eq!(lock(&seen)?[0].payload, json!({"id": "T-1"}));
    handle.shutdown();
    assert!(handle.is_shutdown());
    Ok(())
}

#[cfg(feature = "unix")]
#[test]
fn unix_socket_transport_answers_custom_actions() -> TestResult {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use replen_daemon::Transport;

    let directory = replen_base::replen_testkit::TempDir::new("embedded-unix")
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let socket = directory.join("daemon.sock");
    let mut builder = DaemonBuilder::new(DaemonConfig::new(directory.path()));
    builder
        .transport(Transport::UnixSocket(socket.clone()))
        .register_action("echo", Ok);
    let handle = builder.start()?;
    assert_eq!(handle.endpoint().unix_path(), Some(socket.as_path()));
    let mut stream = UnixStream::connect(&socket)?;
    writeln!(stream, r#"{{"action":"echo","params":{{"hello":"unix"}}}}"#)?;
    stream.flush()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let response: Value = serde_json::from_str(&line)?;
    assert_eq!(response["ok"], json!(true));
    assert_eq!(response["result"], json!({"hello": "unix"}));
    handle.shutdown();
    assert!(!socket.exists());
    Ok(())
}

#[cfg(feature = "http")]
#[test]
fn http_transport_routes_actions_and_custom_webhooks() -> TestResult {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    use replen_daemon::Transport;

    let mut builder = DaemonBuilder::new(DaemonConfig::new("/tmp/opencode/embedded-http"));
    builder
        .transport(Transport::Http("127.0.0.1:0".parse::<SocketAddr>()?))
        .register_action("echo", Ok)
        .register_http_route("GET", "/status", |_request| Ok(HttpResponse::text("ready")));
    let handle = builder.start()?;
    let addr = handle
        .endpoint()
        .socket_addr()
        .ok_or("http endpoint has no address")?;
    let mut stream = TcpStream::connect(addr)?;
    let body = r#"{"hello":"http"}"#;
    write!(
        stream,
        "POST /actions/echo HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains(r#"{"hello":"http"}"#), "{response}");
    let mut stream = TcpStream::connect(addr)?;
    write!(
        stream,
        "GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(response.ends_with("ready"), "{response}");
    handle.shutdown();
    Ok(())
}
