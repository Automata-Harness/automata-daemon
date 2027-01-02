// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opt-in authenticated TLS remote protocol listener.
//!
//! The local Unix socket remains the default and is owner-only with a peer-UID
//! check. This module is only started when state/remote.toml explicitly enables
//! it with TLS files. Every accepted connection performs a TLS handshake with a
//! read deadline, consumes the per-IP connection rate limit, and then attaches
//! to the shared hub with bearer-token authentication. TLS failure and rate
//! limit events are audited without token material.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
use crate::cli::remote::AUDIT_FILE;
use crate::cli::remote::{RemoteAuthenticator, RemoteConfig};
use base64::Engine as _;
use replen_base::replen_proto::auth::{AuthAudit, Authenticator as _};
use replen_base::replen_proto::server::Hub;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::TlsAcceptor;

/// The TLS and rate-limit configuration prepared before the daemon binds.
pub struct RemoteBinding {
    listener: std::net::TcpListener,
    acceptor: TlsAcceptor,
    max_connections_per_minute: u32,
    /// The actual bound address (port 0 resolves to the chosen port).
    pub address: SocketAddr,
}

/// Load and validate enabled remote configuration, then bind its TLS listener.
///
/// Returns `Ok(None)` when there is no enabled remote configuration, which is
/// the loopback-only default.
pub fn prepare(state_dir: &Path) -> Result<Option<RemoteBinding>, String> {
    let Some(config) = RemoteConfig::load(state_dir)? else {
        return Ok(None);
    };
    if !config.enabled {
        return Ok(None);
    }
    let addr = config.validate()?;
    let tls = load_server_config(Path::new(&config.cert), Path::new(&config.key))?;
    let listener = std::net::TcpListener::bind(addr)
        .map_err(|error| format!("cannot bind remote TLS listener {addr}: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("cannot configure remote listener: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("cannot read remote listener address: {error}"))?;
    Ok(Some(RemoteBinding {
        listener,
        acceptor: TlsAcceptor::from(tls),
        max_connections_per_minute: config.max_connections_per_minute,
        address,
    }))
}

/// Start serving the prepared listener on a background runtime thread.
pub fn spawn(hub: Arc<Hub>, binding: RemoteBinding, state_dir: PathBuf) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("cannot build remote TLS runtime: {error}"))?;
    std::thread::Builder::new()
        .name(String::from("replen-remote-tls"))
        .spawn(move || {
            runtime.block_on(accept_loop(
                binding.listener,
                binding.acceptor,
                binding.max_connections_per_minute,
                hub,
                state_dir,
            ));
        })
        .map_err(|error| format!("cannot start remote TLS thread: {error}"))?;
    Ok(())
}

fn tls_provider() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn load_server_config(
    cert_path: &Path,
    key_path: &Path,
) -> Result<Arc<rustls::ServerConfig>, String> {
    tls_provider();
    let cert_text = std::fs::read_to_string(cert_path)
        .map_err(|error| format!("cannot read TLS cert {}: {error}", cert_path.display()))?;
    let key_text = std::fs::read_to_string(key_path)
        .map_err(|error| format!("cannot read TLS key {}: {error}", key_path.display()))?;
    let certs: Vec<CertificateDer<'static>> = pem_blocks(&cert_text)
        .into_iter()
        .filter(|(label, _)| label == "CERTIFICATE")
        .map(|(_, der)| CertificateDer::from(der))
        .collect();
    if certs.is_empty() {
        return Err(format!(
            "TLS cert {} contains no CERTIFICATE PEM block",
            cert_path.display()
        ));
    }
    let (label, key_der) = pem_blocks(&key_text)
        .into_iter()
        .find(|(label, _)| {
            label == "PRIVATE KEY" || label == "RSA PRIVATE KEY" || label == "EC PRIVATE KEY"
        })
        .ok_or_else(|| {
            format!(
                "TLS key {} contains no private-key PEM block",
                key_path.display()
            )
        })?;
    let key = match label.as_str() {
        "PRIVATE KEY" => PrivateKeyDer::from(rustls::pki_types::PrivatePkcs8KeyDer::from(key_der)),
        "RSA PRIVATE KEY" => {
            PrivateKeyDer::from(rustls::pki_types::PrivatePkcs1KeyDer::from(key_der))
        }
        _ => PrivateKeyDer::from(rustls::pki_types::PrivateSec1KeyDer::from(key_der)),
    };
    #[allow(deprecated)]
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| format!("invalid TLS cert/key pair: {error}"))?;
    Ok(Arc::new(config))
}

fn pem_blocks(text: &str) -> Vec<(String, Vec<u8>)> {
    let mut blocks = Vec::new();
    let mut label: Option<String> = None;
    let mut body = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            if let Some(name) = rest.strip_suffix("-----") {
                label = Some(name.to_owned());
                body.clear();
            }
        } else if line.starts_with("-----END ") {
            if let Some(name) = label.take()
                && let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body.as_bytes())
            {
                blocks.push((name, der));
            }
            body.clear();
        } else if label.is_some() {
            body.push_str(line);
        }
    }
    blocks
}

struct RateLimiter {
    limit: u32,
    window: Duration,
    seen: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl RateLimiter {
    fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        let mut seen = match self.seen.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entries = seen.entry(ip).or_default();
        while entries
            .front()
            .is_some_and(|stamp| now.duration_since(*stamp) >= self.window)
        {
            entries.pop_front();
        }
        let allowed = if entries.len() >= self.limit as usize {
            false
        } else {
            entries.push_back(now);
            true
        };
        drop(seen);
        allowed
    }
}

async fn accept_loop(
    listener: std::net::TcpListener,
    acceptor: TlsAcceptor,
    max_connections_per_minute: u32,
    hub: Arc<Hub>,
    state_dir: PathBuf,
) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("replend: cannot adopt remote TLS listener: {error}");
            return;
        }
    };
    let limiter = Arc::new(RateLimiter::new(
        max_connections_per_minute,
        Duration::from_secs(60),
    ));
    let auditor = Arc::new(RemoteAuthenticator::new(state_dir));
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                if !limiter.allow(peer.ip(), Instant::now()) {
                    auditor.audit(AuthAudit {
                        action: "connection",
                        principal: None,
                        outcome: "denied",
                        reason: "rate_limited",
                    });
                    drop(stream);
                    continue;
                }
                let acceptor = acceptor.clone();
                let hub = Arc::clone(&hub);
                let auditor = Arc::clone(&auditor);
                tokio::spawn(async move {
                    handle_connection(stream, peer, acceptor, hub, auditor).await;
                });
            }
            Err(error) => {
                eprintln!("replend: remote TLS accept failed: {error}");
                tokio::task::yield_now().await;
            }
        }
    }
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    _peer: SocketAddr,
    acceptor: TlsAcceptor,
    hub: Arc<Hub>,
    auditor: Arc<RemoteAuthenticator>,
) {
    let Ok(Ok(stream)) =
        tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
    else {
        auditor.audit(AuthAudit {
            action: "tls",
            principal: None,
            outcome: "denied",
            reason: "tls_failed",
        });
        return;
    };
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let (in_tx, in_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let reader_cancel = cancel_rx.clone();
    let reader_task = tokio::spawn(async move {
        let mut cancel = reader_cancel;
        let mut buffer = [0u8; 8192];
        loop {
            if *cancel.borrow() {
                break;
            }
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() { break; }
                }
                result = read_half.read(&mut buffer) => match result {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if in_tx.send(buffer[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    let writer_cancel = cancel_rx;
    let writer_task = tokio::spawn(async move {
        let mut cancel = writer_cancel;
        loop {
            if *cancel.borrow() {
                break;
            }
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() { break; }
                }
                message = out_rx.recv() => match message {
                    Some(bytes) => {
                        if write_half.write_all(&bytes).await.is_err() {
                            break;
                        }
                        let _ = write_half.flush().await;
                    }
                    None => break,
                }
            }
        }
        let _ = write_half.shutdown().await;
    });
    let reader = PipeReader {
        rx: in_rx,
        pending: VecDeque::new(),
    };
    let writer = PipeWriter { tx: out_tx };
    let disconnect: Arc<dyn replen_base::replen_proto::server::Disconnect> =
        Arc::new(PipeDisconnect { cancel: cancel_tx });
    hub.attach(reader, writer, disconnect);
    let _ = tokio::join!(reader_task, writer_task);
}

struct PipeReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() {
            match self.rx.recv() {
                Ok(chunk) => self.pending.extend(chunk),
                Err(_) => return Ok(0),
            }
        }
        let count = out.len().min(self.pending.len());
        for slot in &mut out[..count] {
            *slot = self.pending.pop_front().unwrap_or(0);
        }
        Ok(count)
    }
}

struct PipeWriter {
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.tx
            .send(data.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "remote TLS writer closed"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PipeDisconnect {
    cancel: tokio::sync::watch::Sender<bool>,
}

impl replen_base::replen_proto::server::Disconnect for PipeDisconnect {
    fn disconnect(&self) {
        let _ = self.cancel.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::remote::TokenFile;
    use replen_base::replen_proto::ServerIdentity;
    use replen_base::replen_proto::auth::{Authenticator, SCOPE_READ, SCOPE_WRITE};
    use replen_base::replen_proto::client::Client;
    use replen_base::replen_proto::error::Refusal;
    use replen_base::replen_proto::handshake::{ClientInfo, FeatureSet, Hello};
    use replen_base::replen_proto::method::{
        Method, SessionCreate, SessionCreated, SessionList, SessionListResult, SessionSummary,
    };
    use replen_base::replen_proto::server::{Backend, CallContext, Limits};
    use std::process::Command;
    use std::time::Duration;

    #[derive(Default)]
    struct TinyBackend {
        sessions: Mutex<Vec<SessionSummary>>,
    }

    impl Backend for TinyBackend {
        fn session_create(
            &self,
            _ctx: &CallContext<'_>,
            params: SessionCreate,
        ) -> Result<SessionCreated, Refusal> {
            let session = replen_base::replen_core::SessionId::generate();
            self.sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(SessionSummary {
                    session,
                    title: params.title,
                    last_seq: 0,
                });
            Ok(SessionCreated { session })
        }

        fn session_list(
            &self,
            _ctx: &CallContext<'_>,
            _params: SessionList,
        ) -> Result<SessionListResult, Refusal> {
            Ok(SessionListResult {
                sessions: self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            })
        }
    }

    fn generate_cert(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key.to_str().unwrap_or_default(),
                "-out",
                cert.to_str().unwrap_or_default(),
                "-days",
                "2",
                "-subj",
                "/CN=127.0.0.1",
                "-addext",
                "subjectAltName=IP:127.0.0.1,DNS:localhost",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-addext",
                "keyUsage=critical,digitalSignature,keyEncipherment",
                "-addext",
                "extendedKeyUsage=serverAuth",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| format!("cannot run openssl: {error}"))?;
        if !status.success() {
            return Err(String::from(
                "openssl failed to generate a test certificate",
            ));
        }
        Ok((cert, key))
    }

    fn configure(dir: &Path, cert: &Path, key: &Path, max: u32) -> Result<PathBuf, String> {
        let state = dir.join("state");
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let config = RemoteConfig {
            enabled: true,
            bind: String::from("127.0.0.1:0"),
            cert: cert.display().to_string(),
            key: key.display().to_string(),
            allow_remote: false,
            max_connections_per_minute: max,
        };
        config.validate()?;
        config.save(&state)?;
        Ok(state)
    }

    fn start_remote(
        dir: &Path,
        max_connections_per_minute: u32,
    ) -> Result<(SocketAddr, PathBuf, PathBuf, PathBuf), String> {
        let (cert, key) = generate_cert(dir)?;
        let state = configure(dir, &cert, &key, max_connections_per_minute)?;
        let auth: Arc<dyn Authenticator> = Arc::new(RemoteAuthenticator::new(state.clone()));
        let hub = Arc::new(
            Hub::new(
                Arc::new(TinyBackend::default()),
                ServerIdentity::new("replend", "test"),
                Limits::default(),
            )
            .with_authenticator(auth),
        );
        let binding = prepare(&state)?.ok_or("remote binding missing")?;
        let address = binding.address;
        spawn(hub, binding, state.clone())?;
        Ok((address, state, cert, key))
    }

    struct SharedTls(
        Arc<Mutex<rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>>>,
    );

    impl Read for SharedTls {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read(out)
        }
    }

    impl Write for SharedTls {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flush()
        }
    }

    fn client_config(cert: &Path) -> Result<Arc<rustls::ClientConfig>, String> {
        tls_provider();
        let text = std::fs::read_to_string(cert).map_err(|error| error.to_string())?;
        let der = pem_blocks(&text)
            .into_iter()
            .next()
            .ok_or("the test certificate has no PEM block")?
            .1;
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(der))
            .map_err(|error| error.to_string())?;
        #[allow(deprecated)]
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(client_config))
    }

    fn connect_tls(
        address: SocketAddr,
        cert: &Path,
        token: Option<&str>,
    ) -> Result<Client<std::io::BufReader<SharedTls>, SharedTls>, String> {
        use std::io::BufReader;
        let tcp = std::net::TcpStream::connect(address).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let server_name = rustls::pki_types::ServerName::try_from("127.0.0.1")
            .map_err(|e| e.to_string())?
            .to_owned();
        let conn = rustls::ClientConnection::new(client_config(cert)?, server_name)
            .map_err(|e| e.to_string())?;
        let shared = SharedTls(Arc::new(Mutex::new(rustls::StreamOwned::new(conn, tcp))));
        let mut client = Client::new(
            BufReader::new(SharedTls(Arc::clone(&shared.0))),
            SharedTls(Arc::clone(&shared.0)),
        );
        let mut hello = Hello::new(
            replen_base::replen_core::PROTOCOL,
            ClientInfo::new("remote-test", Some("0.1.0".to_owned())),
            FeatureSet::server(),
        );
        if let Some(token) = token {
            hello = hello.with_auth(token);
        }
        client.handshake(hello).map_err(|e| e.to_string())?;
        Ok(client)
    }

    #[test]
    fn rate_limiter_bounds_connections_per_window() -> Result<(), Box<dyn std::error::Error>> {
        let limiter = RateLimiter::new(2, Duration::from_secs(60));
        let ip: IpAddr = "127.0.0.1".parse()?;
        let start = Instant::now();
        assert!(limiter.allow(ip, start));
        assert!(limiter.allow(ip, start));
        assert!(!limiter.allow(ip, start));
        assert!(limiter.allow(ip, start + Duration::from_secs(60)));
        Ok(())
    }

    #[test]
    fn remote_tls_e2e_scopes_pairing_replay_and_audit() -> Result<(), String> {
        let dir = replen_base::replen_testkit::TempDir::new("remote-e2e")
            .map_err(|error| error.to_string())?;
        let (address, state, cert, _key) = start_remote(dir.path(), 60)?;
        let mut store = TokenFile::load(&state)?;
        let now = crate::cli::remote::now_unix();
        let (record, raw) = store.issue(
            &state,
            "laptop",
            vec![String::from(SCOPE_READ), String::from(SCOPE_WRITE)],
            None,
            now,
        )?;
        let _ = record;
        let mut client = connect_tls(address, &cert, Some(&raw))?;
        let _created: SessionCreated = client
            .call(
                Method::SessionCreate,
                &SessionCreate {
                    title: Some(String::from("remote")),
                    agent: None,
                },
            )
            .map_err(|e| e.to_string())?;
        let listed: SessionListResult = client
            .call(Method::SessionList, &SessionList {})
            .map_err(|e| e.to_string())?;
        assert_eq!(listed.sessions.len(), 1);

        let code = store.pair(&state, "browser", vec![String::from(SCOPE_READ)], 600, now)?;
        let paired_tcp = connect_tls(address, &cert, Some(&code))?;
        let _ = paired_tcp;
        let replay = connect_tls(address, &cert, Some(&code));
        assert!(replay.is_err(), "pairing code replay must be refused");
        let bad = connect_tls(address, &cert, Some("atm_invalid"));
        assert!(bad.is_err(), "invalid token must be refused");
        let missing = connect_tls(address, &cert, None);
        assert!(missing.is_err(), "missing token must be refused");

        // A plaintext client cannot speak the protocol to the TLS listener.
        let mut plain = std::net::TcpStream::connect(address).map_err(|e| e.to_string())?;
        let _ = plain.set_read_timeout(Some(Duration::from_secs(2)));
        let hello = br#"{"jsonrpc":"2.0","id":1,"method":"hello"}"#;
        let _ = plain.write_all(hello);
        let mut buffer = [0u8; 64];
        let read = plain.read(&mut buffer).unwrap_or(0);
        assert!(
            !buffer[..read].windows(7).any(|window| window == b"jsonrpc"),
            "plaintext traffic must not receive a protocol response"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let audit = loop {
            let audit = std::fs::read_to_string(state.join(AUDIT_FILE)).unwrap_or_default();
            if audit.contains("tls_failed") || Instant::now() >= deadline {
                break audit;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(audit.contains("handshake"), "{audit}");
        assert!(audit.contains("tls_failed"), "{audit}");
        assert!(!audit.contains(&raw), "audit leaked bearer token");
        assert!(!audit.contains(&code), "audit leaked pairing code");
        Ok(())
    }

    #[test]
    fn remote_tls_is_refused_when_disabled_or_untrusted_cert() -> Result<(), String> {
        let dir = replen_base::replen_testkit::TempDir::new("remote-disabled")
            .map_err(|error| error.to_string())?;
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        assert!(prepare(&state)?.is_none());
        let (cert, key) = generate_cert(dir.path())?;
        let state = configure(dir.path(), &cert, &key, 60)?;
        let binding = prepare(&state)?.ok_or("binding")?;
        assert!(binding.address.ip().is_loopback());
        let _ = binding;

        // A malformed certificate fails before any listener is bound.
        let bad = dir.path().join("bad.pem");
        std::fs::write(&bad, "not a certificate").map_err(|e| e.to_string())?;
        std::fs::write(
            state.join("remote.toml"),
            format!(
                "enabled = true\nbind = \"127.0.0.1:0\"\ncert = \"{}\"\nkey = \"{}\"\nallow_remote = false\n",
                bad.display(),
                key.display()
            ),
        )
        .map_err(|e| e.to_string())?;
        let invalid = prepare(&state);
        assert!(invalid.is_err(), "malformed cert must be refused");
        let _ = cert;
        Ok(())
    }
}
