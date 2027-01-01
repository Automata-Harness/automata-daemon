//! Example specialized daemon built on the embeddable `replen-daemon` API.
//!
//! The example models a generic work-item flow (an application domain supplied
//! by the host binary) and registers its own actions, automation action, HTTP
//! webhook route, event hook and extension state.

use std::sync::{Arc, Mutex};

use replen_daemon::{
    DaemonBuilder, DaemonConfig, DaemonError, HttpRequest, HttpResponse, TransportEndpoint,
};
use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: specialized_daemon [--help] [--once]\n\n  --once   run the in-memory work-item daemon once and print its result (default)"
        );
        return;
    }
    if let Err(error) = run() {
        eprintln!("specialized_daemon: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), DaemonError> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let event_log = Arc::clone(&events);
    let mut builder = DaemonBuilder::new(
        DaemonConfig::new("/tmp/opencode/specialized-daemon")
            .with_name("work-items")
            .with_state_dir("/tmp/opencode/specialized-daemon/state"),
    );
    builder
        .register_action("items.create", |params| {
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| String::from("title is required"))?;
            Ok(json!({"id": "WI-1", "title": title, "state": "triage"}))
        })
        .register_automation_action("items.transition", |params| {
            let state = params
                .get("state")
                .and_then(Value::as_str)
                .ok_or_else(|| String::from("state is required"))?;
            Ok(json!({"id": params.get("id").cloned().unwrap_or(Value::Null), "state": state}))
        })
        .register_http_route("POST", "/webhooks/work-items", |request| {
            let payload: Value =
                serde_json::from_str(&request.body).map_err(|error| error.to_string())?;
            Ok(HttpResponse::json(&json!({"received": payload})))
        })
        .on_event("item.created", move |event| {
            if let Ok(mut guard) = event_log.lock() {
                guard.push(event.clone());
            }
        });
    let handle = builder.start()?;
    let created = handle.call_action("items.create", json!({"title": "Fix parser"}))?;
    handle.emit_event("item.created", created.clone());
    let webhook = handle.handle_http(&HttpRequest {
        method: String::from("POST"),
        path: String::from("/webhooks/work-items"),
        query: None,
        headers: Vec::new(),
        body: created.to_string(),
    })?;
    let summary = json!({
        "endpoint": format!("{:?}", handle.endpoint()),
        "created": created,
        "webhook": serde_json::from_str::<Value>(&webhook.body).unwrap_or(Value::Null),
        "events": events.lock().map_or(0, |guard| guard.len()),
        "in_memory": handle.endpoint() == &TransportEndpoint::InMemory,
    });
    println!("{summary}");
    handle.shutdown();
    Ok(())
}
