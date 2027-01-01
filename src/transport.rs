#[cfg(feature = "unix")]
use std::fs;
#[cfg(feature = "unix")]
use std::io::{BufRead, BufReader};
#[cfg(any(feature = "http", feature = "tls"))]
use std::io::{Read, Write};
use std::net::SocketAddr;
#[cfg(any(feature = "http", feature = "tls"))]
use std::net::TcpListener;
#[cfg(feature = "unix")]
use std::os::unix::fs::FileTypeExt;
#[cfg(feature = "unix")]
use std::os::unix::net::UnixListener;
#[cfg(any(feature = "unix", feature = "tls"))]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(any(feature = "unix", feature = "http", feature = "tls"))]
use std::sync::atomic::Ordering;
#[cfg(any(feature = "unix", feature = "http", feature = "tls"))]
use std::thread;
use std::thread::JoinHandle;
#[cfg(any(feature = "unix", feature = "http", feature = "tls"))]
use std::time::Duration;

#[cfg(feature = "unix")]
use serde_json::Value;
#[cfg(any(feature = "unix", feature = "http", feature = "tls"))]
use serde_json::json;

use crate::builder::DaemonInner;
use crate::extensions::DaemonError;
#[cfg(any(feature = "http", feature = "tls"))]
use crate::extensions::{HttpRequest, HttpResponse};

/// Transport on which an embedded daemon listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// In-process transport: actions are called directly on the handle without
    /// any socket or thread.
    InMemory,
    /// Newline-delimited JSON protocol on a Unix domain socket.
    #[cfg(feature = "unix")]
    UnixSocket(PathBuf),
    /// Minimal loopback HTTP/1.1 listener on a TCP address.
    #[cfg(feature = "http")]
    Http(SocketAddr),
    /// HTTP/1.1 over TLS using DER-encoded certificate and PKCS#8 private key.
    #[cfg(feature = "tls")]
    Tls {
        /// Address to bind.
        addr: SocketAddr,
        /// DER-encoded server certificate chain (single certificate).
        cert_der: PathBuf,
        /// DER-encoded PKCS#8 private key.
        key_der: PathBuf,
    },
}

/// Resolved endpoint of a started daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportEndpoint {
    /// No network endpoint: pure in-process use.
    InMemory,
    /// Unix domain socket path.
    #[cfg(feature = "unix")]
    UnixSocket(PathBuf),
    /// Loopback HTTP address and bound port.
    #[cfg(feature = "http")]
    Http(SocketAddr),
    /// TLS HTTP address and bound port.
    #[cfg(feature = "tls")]
    Tls(SocketAddr),
}

impl TransportEndpoint {
    /// Return the bound TCP socket address for HTTP or TLS transports.
    #[must_use]
    pub const fn socket_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::InMemory => None,
            #[cfg(feature = "unix")]
            Self::UnixSocket(_) => None,
            #[cfg(feature = "http")]
            Self::Http(addr) => Some(*addr),
            #[cfg(feature = "tls")]
            Self::Tls(addr) => Some(*addr),
        }
    }

    /// Return the Unix socket path when this is a Unix-socket endpoint.
    #[must_use]
    pub fn unix_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::InMemory => None,
            #[cfg(feature = "unix")]
            Self::UnixSocket(path) => Some(path.as_path()),
            #[cfg(feature = "http")]
            Self::Http(_) => None,
            #[cfg(feature = "tls")]
            Self::Tls(_) => None,
        }
    }
}

pub struct StartedTransport {
    pub(crate) endpoint: TransportEndpoint,
    pub(crate) thread: Option<JoinHandle<()>>,
}

pub fn start(
    transport: Transport,
    daemon: Arc<DaemonInner>,
    shutdown: Arc<AtomicBool>,
) -> Result<StartedTransport, DaemonError> {
    let _ = (&daemon, &shutdown);
    match transport {
        Transport::InMemory => Ok(StartedTransport {
            endpoint: TransportEndpoint::InMemory,
            thread: None,
        }),
        #[cfg(feature = "unix")]
        Transport::UnixSocket(path) => start_unix(path, daemon, shutdown),
        #[cfg(feature = "http")]
        Transport::Http(addr) => start_http(addr, daemon, shutdown),
        #[cfg(feature = "tls")]
        Transport::Tls {
            addr,
            cert_der,
            key_der,
        } => start_tls(addr, &cert_der, &key_der, daemon, shutdown),
    }
}

#[cfg(feature = "unix")]
fn start_unix(
    path: PathBuf,
    daemon: Arc<DaemonInner>,
    shutdown: Arc<AtomicBool>,
) -> Result<StartedTransport, DaemonError> {
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.file_type().is_socket() {
            fs::remove_file(&path)?;
        } else {
            return Err(DaemonError::Transport(format!(
                "refusing to replace non-socket path {}",
                path.display()
            )));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&path).map_err(|error| {
        DaemonError::Transport(format!("cannot bind {}: {error}", path.display()))
    })?;
    listener.set_nonblocking(true)?;
    let cleanup = path.clone();
    let thread_path = path.clone();
    let thread = thread::Builder::new()
        .name(String::from("replen-daemon-unix"))
        .spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = handle_unix(stream, &daemon);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let _ = fs::remove_file(&thread_path);
        })
        .map_err(|error| DaemonError::Transport(format!("cannot spawn unix listener: {error}")))?;
    debug_assert_eq!(cleanup, path);
    Ok(StartedTransport {
        endpoint: TransportEndpoint::UnixSocket(path),
        thread: Some(thread),
    })
}

#[cfg(feature = "unix")]
fn handle_unix(
    stream: std::os::unix::net::UnixStream,
    daemon: &DaemonInner,
) -> std::io::Result<()> {
    let reader_stream = stream.try_clone()?;
    let reader = BufReader::new(reader_stream);
    let mut writer = stream;
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(line) {
            Ok(request) => {
                let name = request
                    .get("action")
                    .or_else(|| request.get("method"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                name.map_or_else(
                    || json!({"ok": false, "error": "request has no action or method"}),
                    |name| match daemon.call_action(&name, params) {
                        Ok(result) => json!({"ok": true, "result": result}),
                        Err(error) => json!({"ok": false, "error": error.to_string()}),
                    },
                )
            }
            Err(error) => json!({"ok": false, "error": format!("invalid JSON: {error}")}),
        };
        serde_json::to_writer(&mut writer, &response)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    Ok(())
}

#[cfg(feature = "http")]
fn start_http(
    addr: SocketAddr,
    daemon: Arc<DaemonInner>,
    shutdown: Arc<AtomicBool>,
) -> Result<StartedTransport, DaemonError> {
    let listener = TcpListener::bind(addr)
        .map_err(|error| DaemonError::Transport(format!("cannot bind {addr}: {error}")))?;
    let local = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let thread = thread::Builder::new()
        .name(String::from("replen-daemon-http"))
        .spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = handle_http_stream(&mut stream, &daemon);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| DaemonError::Transport(format!("cannot spawn HTTP listener: {error}")))?;
    Ok(StartedTransport {
        endpoint: TransportEndpoint::Http(local),
        thread: Some(thread),
    })
}

#[cfg(feature = "tls")]
fn start_tls(
    addr: SocketAddr,
    cert_der: &std::path::Path,
    key_der: &std::path::Path,
    daemon: Arc<DaemonInner>,
    shutdown: Arc<AtomicBool>,
) -> Result<StartedTransport, DaemonError> {
    let cert = fs::read(cert_der)?;
    let key = fs::read(key_der)?;
    let certificates = vec![rustls::pki_types::CertificateDer::from(cert)];
    let private_key =
        rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(key));
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| DaemonError::Transport(format!("cannot configure TLS versions: {error}")))?
        .with_no_client_auth()
        .with_single_cert(certificates, private_key)
        .map_err(|error| {
            DaemonError::Transport(format!("invalid TLS certificate or key: {error}"))
        })?;
    let config = Arc::new(config);
    let listener = TcpListener::bind(addr).map_err(|error| {
        DaemonError::Transport(format!("cannot bind TLS listener {addr}: {error}"))
    })?;
    let local = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let thread = thread::Builder::new()
        .name(String::from("replen-daemon-tls"))
        .spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let Ok(connection) = rustls::ServerConnection::new(Arc::clone(&config))
                        else {
                            continue;
                        };
                        let mut tls = rustls::StreamOwned::new(connection, stream);
                        let _ = handle_http_stream(&mut tls, &daemon);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| DaemonError::Transport(format!("cannot spawn TLS listener: {error}")))?;
    Ok(StartedTransport {
        endpoint: TransportEndpoint::Tls(local),
        thread: Some(thread),
    })
}

#[cfg(any(feature = "http", feature = "tls"))]
fn handle_http_stream<S: Read + Write>(
    stream: &mut S,
    daemon: &DaemonInner,
) -> std::io::Result<()> {
    let Some(request) = read_http_request(stream)? else {
        return Ok(());
    };
    let response = match daemon.handle_http(&request) {
        Ok(response) => response,
        Err(DaemonError::NotFound(message)) => HttpResponse::new(
            404,
            "application/json",
            json!({"error": message}).to_string(),
        ),
        Err(error) => HttpResponse::new(
            500,
            "application/json",
            json!({"error": error.to_string()}).to_string(),
        ),
    };
    write_http_response(stream, &response)
}

#[cfg(any(feature = "http", feature = "tls"))]
fn read_http_request<S: Read>(stream: &mut S) -> std::io::Result<Option<HttpRequest>> {
    let mut buffer = Vec::new();
    let mut byte = [0_u8; 1];
    while !buffer.ends_with(b"\r\n\r\n") && !buffer.ends_with(b"\n\n") {
        if buffer.len() > 64 * 1024 {
            return Ok(None);
        }
        let read = stream.read(&mut byte)?;
        if read == 0 {
            return Ok(None);
        }
        buffer.push(byte[0]);
    }
    let head_end = if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
        index + 4
    } else if let Some(index) = buffer.windows(2).position(|window| window == b"\n\n") {
        index + 2
    } else {
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]);
    let mut lines = head.lines();
    let Some(request_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').map_or_else(
        || (target.to_owned(), None),
        |(path, query)| (path.to_owned(), Some(query.to_owned())),
    );
    let mut headers = Vec::new();
    let mut content_length = 0_usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = buffer[head_end..].to_vec();
    while body.len() < content_length {
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }))
}

#[cfg(any(feature = "http", feature = "tls"))]
fn write_http_response<S: Write>(stream: &mut S, response: &HttpResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let body = response.body.as_bytes();
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.content_type,
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}
