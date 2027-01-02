//! The daemon's shell over the protocol: the socket, the backend, the command.
//!
//! Everything a client can observe lives in `replen_proto`: the framing, the
//! handshake, the method table, the refusal vocabulary and the event hub. What
//! belongs to the daemon is the three things this file owns:
//!
//! - **the transport**: a Unix domain socket per workspace, bound once, never
//!   unlinked from under a live daemon;
//! - **the backend**: the workspace behind the protocol, which today is a
//!   session registry and nothing more, because the agent loop is a later item;
//! - **the command line**: `replend serve`, a thin dispatcher whose only job is to
//!   resolve the configuration and hand over.
//!
//! ## The socket path comes from the configuration
//!
//! `SPEC.md` section 3 says derived state lives in `[workspace] state_dir`, that
//! the value is a default with an override, and that nothing is hardcoded. So
//! the socket is `<state_dir>/run/replen.sock`, read from the resolved
//! configuration, and `--socket` overrides it for a machine that hosts several
//! workspaces on the built-in default. `docs/protocol.md` states the same rule.
//!
//! ## Why a Unix socket and not TCP
//!
//! `docs/protocol.md` fixes the transport: one Unix domain socket per
//! workspace, loopback only, no TCP listener in v1. A socket file has
//! permissions the kernel enforces, so "who may talk to this daemon" is a
//! filesystem question with an existing answer, and there is no port to
//! discover or squabble over.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
use replen_base::replen_config::ChangeSet;
use replen_base::replen_config::socket::{RunDirError, SocketError};
use replen_base::replen_config::{
    ConfigWatcher, Layers, Resolved, WatchSettings, WatchWait, resolve,
};
#[cfg(test)]
use replen_base::replen_proto::event::PendingEvent;
use replen_base::replen_proto::handshake::ServerIdentity;
use replen_base::replen_proto::server::{Backend, Disconnect, Hub, Limits, Publisher};
use replen_base::replen_provider::transport::Auth;
use replen_base::replen_provider::{
    AdapterKind, Admitted, Capability, Error as ProviderError, HttpRequest, NetTransport,
    NetworkMode, Provider, Response, Routed, Transport,
};
use replen_base::replen_secrets::Broker;

use crate::server::ask::AskPolicy;
use crate::server::turn::{PythonKernelLauncher, Registry};

/// The file name of the socket inside the run directory.
///
/// The rule lives in [`replen_base::replen_config::socket`], and this re-export is the daemon's
/// name for it so a caller does not have to know the module. [`socket_path`]
/// below is the same agreement for the path itself. Test-only, because nothing
/// in the daemon's own code names the file: it tests paths by appending this.
#[cfg(test)]
pub use replen_base::replen_config::SOCKET_FILE;

/// The mode of the socket file: owner read and write, nobody else.
///
/// Re-exported from [`replen_base::replen_config::socket`], where the resolver and the run
/// directory's rule live together: a socket is `0600` inside a `0700`
/// directory, and the daemon and the client that writes the daemon's log must
/// not disagree about either one.
pub use replen_base::replen_config::SOCKET_MODE;

/// The environment variable the client sets on the daemon it starts.
///
/// `std` does not expose `setsid` in a child before `exec`, and `pre_exec`
/// needs an exemption from the workspace's `forbid` rule. So the parent marks
/// the child and the child calls the safe wrapper itself, as the first thing it
/// does, before it resolves anything: a daemon that binds in the terminal's
/// session can be killed by a hangup meant for the terminal, which is the
/// opposite of "the daemon outlives the TUI".
pub const DETACH_MARKER: &str = "REPLEN_DAEMON_DETACH";

/// The usage text of `replend serve`.
pub const USAGE: &str = "\
usage: replend serve [options]

verbs:
  serve                serve the client protocol on the workspace socket

options:
  --root <dir>         the workspace root (default: the current directory)
  --socket <path>      the socket file (default: <workspace.state_dir>/run/replen.sock)
  --web-port <port>    loopback HTTP port for the hosted web UI (default: $REPLEN_PORT or 8787)
  --headless           refuse every operator ask by name; nobody is attached
  --answer <text>      answer every operator ask with <text>, as a policy
  --trust-record <path>  read the checkout trust record from this path
  -h, --help           this text
";

/// The default loopback HTTP port for the daemon-hosted web UI.
pub const DEFAULT_WEB_PORT: u16 = 8787;

/// Where the daemon listens, what it calls itself, and what it bounds.
#[derive(Clone, Debug)]
pub struct ServeConfig {
    /// The socket file, resolved by [`socket_path`].
    pub socket: PathBuf,
    /// The workspace root served by the daemon.
    pub root: PathBuf,
    /// The loopback port the embedded web UI binds.
    pub web_port: u16,
    /// The name and version reported in the handshake.
    pub identity: ServerIdentity,
    /// The frame and queue bounds.
    pub limits: Limits,
    /// The configuration layers the daemon watches for reloads.
    pub layers: Layers,
    /// Derived workspace state directory (remote config/tokens live here).
    pub state_dir: PathBuf,
    /// Shared last-known-good effective configuration cache.
    pub config_cache: Arc<Mutex<Option<Resolved>>>,
    /// Workspace-owned plugin runtime shared by the daemon and hosted clients.
    pub plugin_runtime: Arc<replen_base::replen_plugins::PluginRuntime>,
    /// Generationed reload pipeline shared by the watcher and the registry.
    pub generations: Arc<crate::server::generation::GenerationManager>,
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// Serve the protocol.
    Serve {
        /// The workspace root.
        root: PathBuf,
        /// The socket file, when the operator named one.
        socket: Option<PathBuf>,
        /// The loopback HTTP port for the embedded web UI, when named.
        web_port: Option<u16>,
        /// What a run does with an operator ask.
        ask_policy: AskPolicy,
        /// Trust record to read instead of the default global one.
        trust_record: Option<PathBuf>,
    },
    /// Print the usage text.
    Help,
}

/// Why the command line did not parse.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(
    /// What to tell the operator.
    pub String,
);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// Why the daemon could not serve.
#[derive(Debug)]
pub enum ServeError {
    /// The configuration could not be resolved.
    Config {
        /// The refusal, which names the file, the line and the key.
        source: replen_base::replen_config::ConfigError,
    },
    /// The workspace carries checkout artifacts nobody has accepted.
    ///
    /// A daemon started by a client is not headless: it serves so the client
    /// can draw the request and answer it. A daemon started by hand has no
    /// client to ask, so it refuses rather than running restricted.
    Untrusted {
        /// The artifacts and the command that accepts each.
        refusal: replen_base::replen_config::HeadlessRefusal,
    },
    /// The trust record could not be read.
    Trust {
        /// The record's refusal, which names the file.
        message: String,
    },
    /// Organization-managed policy refused a daemon option.
    Policy {
        /// The actionable reason.
        message: String,
    },
    /// `workspace.state_dir` carries a `~` this build cannot expand: no home
    /// directory is known, or the form is `~user`, which is not supported.
    Unexpandable {
        /// The value that was not expanded.
        value: String,
    },
    /// The socket's directory could not be created.
    Directory {
        /// The directory that was needed.
        path: PathBuf,
        /// What the filesystem said.
        source: io::Error,
    },
    /// The socket file could not be bound.
    Bind {
        /// The socket path.
        path: PathBuf,
        /// What the kernel said. `AddrInUse` means a daemon is already there,
        /// or a stale file is: the file is never unlinked here, because
        /// unlinking a live socket steals the daemon's clients.
        source: io::Error,
    },
    /// The socket path does not fit in the kernel's `sun_path`.
    ///
    /// Measured before the run directory is created or the socket is bound:
    /// `UnixListener::bind` reports an over-long path as an opaque
    /// `InvalidInput`, and dressing that up as [`ServeError::Bind`] would send
    /// the operator looking for a stale daemon when the cause is the length.
    SocketPathTooLong {
        /// The path that was refused.
        path: PathBuf,
        /// The path's length in bytes.
        bytes: usize,
        /// The kernel's limit, [`replen_base::replen_config::socket::PATH_LIMIT`].
        limit: usize,
    },
    /// Accepting a connection failed.
    Accept {
        /// What the kernel said.
        source: io::Error,
    },
    /// A connection could not be duplicated for its reader half.
    Duplicate {
        /// What the kernel said.
        source: io::Error,
    },
    /// The socket's directory is a symbolic link.
    ///
    /// Refused rather than followed: `chmod` follows symlinks, so a directory
    /// this daemon did not create could redirect the mode change at any target
    /// the owner can reach.
    Symlink {
        /// The path that is a link.
        path: PathBuf,
    },
    /// The socket's parent exists and is not a directory.
    NotADirectory {
        /// The path that is not a directory.
        path: PathBuf,
    },
    /// The daemon could not detach from the terminal that started it.
    ///
    /// Reached only for a daemon the client started with [`DETACH_MARKER`]:
    /// a daemon that stays in the terminal's session can be killed by a hangup
    /// meant for the terminal, so a failed `setsid` is refused rather than
    /// logged and ignored.
    Detach {
        /// What the kernel said.
        source: nix::Error,
    },
    /// The socket's directory is world-writable.
    ///
    /// Refused rather than corrected: a shared scratch directory such as `/tmp`
    /// is not the daemon's to re-mode, and `--socket /tmp/replen.sock` is a
    /// plausible typo whose "fix" would break the machine.
    SharedDirectory {
        /// The directory.
        path: PathBuf,
        /// The mode it has.
        found: u32,
    },
    /// The mode of the socket or of its directory could not be set.
    Mode {
        /// The path whose mode was being set.
        path: PathBuf,
        /// What the filesystem said.
        source: io::Error,
    },
    /// The peer on a Unix socket is not the daemon's effective user.
    Peer {
        /// Peer UID reported by the kernel.
        found: u32,
        /// Expected effective UID.
        expected: u32,
    },
    /// The remote TLS listener could not be prepared or started.
    Remote {
        /// Actionable reason.
        message: String,
    },
    /// The initial generation could not be staged.
    Generation {
        /// Diagnostic message naming component, file and key.
        message: String,
    },
    /// The workspace could not be initialized automatically.
    Workspace {
        /// Actionable reason.
        message: String,
    },
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config { source } => {
                write!(f, "cannot resolve the configuration: {source}")
            }
            Self::Untrusted { refusal } => {
                write!(f, "the workspace is not trusted: {refusal}")
            }
            Self::Trust { message } => {
                write!(f, "cannot check the workspace's trust record: {message}")
            }
            Self::Policy { message } => write!(f, "managed policy refused start: {message}"),
            Self::Peer { found, expected } => write!(
                f,
                "refused a Unix socket peer with uid {found}: this daemon serves only uid {expected}"
            ),
            Self::Remote { message } => write!(f, "remote TLS listener refused: {message}"),
            Self::Generation { message } => {
                write!(
                    f,
                    "cannot stage the initial configuration generation: {message}"
                )
            }
            Self::Workspace { message } => {
                write!(f, "cannot initialize the workspace: {message}")
            }
            Self::Unexpandable { value } => write!(
                f,
                "`{value}` starts with `~`, which this build expands only as `~/...` with a \
                 known home directory: set an absolute path or pass --socket",
            ),
            Self::Directory { path, source } => {
                write!(f, "cannot create {}: {source}", path.display())
            }
            Self::Bind { path, source } => write!(
                f,
                "cannot bind {}: {source}; another daemon may hold it, or the file is stale",
                path.display(),
            ),
            Self::SocketPathTooLong { path, bytes, limit } => write!(
                f,
                "cannot bind {}: the path is {bytes} bytes, over the kernel's {limit}-byte \
                 limit for a Unix socket: pass a shorter --socket or move workspace.state_dir",
                path.display(),
            ),
            Self::Accept { source } => write!(f, "cannot accept a connection: {source}"),
            Self::Duplicate { source } => {
                write!(f, "cannot duplicate a connection: {source}")
            }
            Self::Symlink { path } => write!(
                f,
                "{} is a symbolic link: the socket's directory must be a real directory",
                path.display(),
            ),
            Self::NotADirectory { path } => {
                write!(f, "{} exists and is not a directory", path.display())
            }
            Self::Detach { source } => {
                write!(
                    f,
                    "cannot detach from the terminal that started the daemon: {source}"
                )
            }
            Self::SharedDirectory { path, found } => write!(
                f,
                "{} is {found:04o} and world-writable, so it is not the daemon's to tighten: \
                 point --socket at a directory of its own",
                path.display(),
            ),
            Self::Mode { path, source } => {
                write!(f, "cannot set the mode of {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ServeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config { source } => Some(source),
            Self::Directory { source, .. }
            | Self::Bind { source, .. }
            | Self::Accept { source }
            | Self::Duplicate { source }
            | Self::Mode { source, .. } => Some(source),
            Self::Detach { source } => Some(source),
            Self::Unexpandable { .. }
            | Self::Symlink { .. }
            | Self::NotADirectory { .. }
            | Self::SharedDirectory { .. }
            | Self::SocketPathTooLong { .. }
            | Self::Untrusted { .. }
            | Self::Trust { .. }
            | Self::Policy { .. }
            | Self::Peer { .. }
            | Self::Remote { .. }
            | Self::Generation { .. }
            | Self::Workspace { .. } => None,
        }
    }
}

// ------------------------------------------------------------------- command

/// Parse `replend serve`'s arguments.
pub fn parse<I: Iterator<Item = String>>(mut args: I) -> Result<Invocation, UsageError> {
    let mut root: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut web_port: Option<u16> = None;
    let mut ask_policy = AskPolicy::Wait;
    let mut trust_record: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("`--root` needs a directory after it".to_owned()))?;
                root = Some(PathBuf::from(value));
            }
            "--socket" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("`--socket` needs a path after it".to_owned()))?;
                socket = Some(PathBuf::from(value));
            }
            "--web-port" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("`--web-port` needs a port after it".to_owned()))?;
                web_port = Some(
                    value
                        .parse()
                        .map_err(|_| UsageError(format!("`{value}` is not a port")))?,
                );
            }
            "--headless" => ask_policy = AskPolicy::Headless,
            "--answer" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("`--answer` needs a text after it".to_owned()))?;
                ask_policy = AskPolicy::Operator(value);
            }
            "--trust-record" => {
                let value = args.next().ok_or_else(|| {
                    UsageError("`--trust-record` needs a path after it".to_owned())
                })?;
                trust_record = Some(PathBuf::from(value));
            }
            other => {
                return Err(UsageError(format!(
                    "`{other}` is not an option of `replend serve`"
                )));
            }
        }
    }
    let root = match root {
        Some(root) => root,
        None => std::env::current_dir()
            .map_err(|error| UsageError(format!("cannot read the current directory: {error}")))?,
    };
    Ok(Invocation::Serve {
        root,
        socket,
        web_port,
        ask_policy,
        trust_record,
    })
}

/// Run `replend serve` and turn the outcome into an exit code.
pub fn run(invocation: &Invocation) -> ExitCode {
    match invocation {
        Invocation::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Invocation::Serve {
            root,
            socket,
            web_port,
            ask_policy,
            trust_record,
        } => {
            let default_trust = replen_base::replen_config::default_trust_path();
            let trust_path = trust_record.as_deref().or(default_trust.as_deref());
            match crate::server::workspaces::start_multi(
                root,
                socket.as_deref(),
                *web_port,
                ask_policy.clone(),
                trust_path,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("replend serve: {error}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// What the checkout allows a daemon that is about to bind.
#[derive(Debug)]
enum TrustOpening {
    /// Every executable artifact is accepted, or the checkout has none.
    Trusted,
    /// A client is attached and may answer the request; nothing is trusted and
    /// nothing is loaded meanwhile.
    Restricted(replen_base::replen_config::HeadlessRefusal),
}

/// Who started the daemon, for the trust-opening decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientOrigin {
    Operator,
    Client,
}

/// Decide whether a start may serve, and in which mode.
///
/// A refusal is [`ServeError::Untrusted`] only when there is no client to ask.
/// A client-started daemon is restricted: it serves the request so a person
/// can answer it, and the library gate keeps every unaccepted document out of
/// every loader. The decision is a function so a test can prove both branches
/// without a terminal or a socket.
fn trust_opening(
    root: &Path,
    trust_path: Option<&Path>,
    origin: ClientOrigin,
) -> Result<TrustOpening, ServeError> {
    match replen_base::replen_config::headless_refusal(root, trust_path) {
        Ok(None) => Ok(TrustOpening::Trusted),
        Ok(Some(refusal)) if origin == ClientOrigin::Client => {
            Ok(TrustOpening::Restricted(refusal))
        }
        Ok(Some(refusal)) => Err(ServeError::Untrusted { refusal }),
        Err(error) => Err(ServeError::Trust {
            message: error.to_string(),
        }),
    }
}

/// The same start, with the trust record named by the caller.
///
/// A test names a temporary file so it never reads or writes the operator's
/// record.
#[cfg(test)]
fn start_with_trust(
    root: &Path,
    socket: Option<&Path>,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
    web_port: Option<u16>,
) -> Result<(), ServeError> {
    detach_if_started()?;
    let build = build_workspace(root, socket, trust_path, ask_policy, web_port)?;
    serve(&build.config, build.backend)
}

/// One workspace runtime, built but not yet bound.
pub struct WorkspaceBuild {
    /// The resolved daemon configuration for this workspace.
    pub config: ServeConfig,
    /// The protocol backend for this workspace.
    pub backend: Arc<dyn Backend>,
}

/// Build a workspace runtime without binding its socket.
///
/// # Errors
///
/// Returns the same typed refusals as `start_with_trust`.
pub fn build_workspace(
    root: &Path,
    socket: Option<&Path>,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
    web_port: Option<u16>,
) -> Result<WorkspaceBuild, ServeError> {
    // Initialize a fresh workspace automatically: marker, config, vault layout
    // and a valid seeded project registry. Existing files are preserved.
    crate::cli::ensure_workspace_ready(root)
        .map_err(|message| ServeError::Workspace { message })?;
    // One layer set for the whole daemon: the resolver answers the socket path,
    // and the launcher reads the same layers for the `[permissions]` table. A
    // second `discover` call would be a second answer to "which layer is this".
    let layers = Layers::discover(root, None);
    let resolved = resolve(&layers).map_err(|source| ServeError::Config { source })?;
    if let Some(message) = managed_start_refusal(resolved.config(), &ask_policy) {
        return Err(ServeError::Policy { message });
    }
    for warning in resolved.warnings() {
        eprintln!("replend: warning: {warning}");
    }
    // The checkout is checked before anything is bound. A client-started
    // daemon serves restricted so its client can answer the request; a daemon
    // started by hand has no client to ask and refuses. Either way the check
    // happens before a socket exists, so a refused start leaves no listener.
    //
    // The marker is set by `replen_base::replen_client::launch` on the child it starts, whose
    // environment is an allowlist (`INHERITED_ENV`). A workspace cannot set it:
    // the daemon inherits the client's environment, never a file the checkout
    // wrote. Even an operator who exports it by hand gets a *restricted* daemon,
    // not a trusted one - the marker chooses refusal versus the request, and
    // the record alone grants an artifact.
    let origin = if std::env::var_os(DETACH_MARKER).is_some() {
        ClientOrigin::Client
    } else {
        ClientOrigin::Operator
    };
    match trust_opening(root, trust_path, origin)? {
        TrustOpening::Trusted => {}
        TrustOpening::Restricted(refusal) => {
            eprintln!(
                "replend: the workspace is restricted until the trust request is answered: \
                 {} artifact(s) await a decision",
                refusal.refusals().len()
            );
        }
    }
    let socket = socket_path(&resolved, socket)?;
    let state_dir = replen_base::replen_config::state_dir(&resolved)
        .map_err(|SocketError { value }| ServeError::Unexpandable { value })?;
    let web_port = web_port
        .or_else(|| std::env::var("REPLEN_PORT").ok()?.parse().ok())
        .unwrap_or(DEFAULT_WEB_PORT);
    let config_cache = Arc::new(Mutex::new(Some(resolved)));
    let plugin_runtime = Arc::new(
        replen_base::replen_plugins::PluginRuntime::load_with_options(
            root,
            Some(&state_dir),
            5_000,
            trust_path,
        ),
    );
    let builder_state_dir = state_dir.clone();
    let provider_builder: crate::server::generation::ProviderBuilder =
        Arc::new(move |resolved, root, trust_path| {
            served_provider_build(
                root,
                trust_path,
                resolved.config(),
                &builder_state_dir,
                &Broker::new(),
            )
        });
    let generations = crate::server::generation::GenerationManager::new(
        layers.clone(),
        root.to_path_buf(),
        trust_path.map(Path::to_path_buf),
        provider_builder,
    )
    .map_err(|diagnostic| ServeError::Generation {
        message: diagnostic.message,
    })?;
    generations.set_plugin_runtime(Arc::clone(&plugin_runtime));
    let config = ServeConfig {
        socket,
        root: root.to_path_buf(),
        web_port,
        identity: ServerIdentity::new("replend", env!("CARGO_PKG_VERSION")),
        limits: Limits::default(),
        layers: layers.clone(),
        config_cache: Arc::clone(&config_cache),
        plugin_runtime,
        state_dir,
        generations: Arc::clone(&generations),
    };
    // The production launcher starts `python3 -m replen_runtime` in the workspace
    // root behind `replen-sandbox-exec`, through the same profile and the same
    // lookup `replen run` uses, and answers capabilities against the workspace's
    // `[permissions]` table. No provider is admitted here: the live transport
    // is R2.15's seam, and until it lands a prompt is refused by name rather
    // than run against a provider this crate made up.
    let registry = served_full_registry_with_generations(
        root,
        layers,
        trust_path,
        ask_policy,
        generations,
        config_cache,
    );
    Ok(WorkspaceBuild {
        config,
        backend: Arc::new(registry),
    })
}

/// The model id a mock provider registers when the catalogue omits one.
const MOCK_MODEL: &str = "mock-model";

/// The placeholder endpoint the scripted mock registers; nothing dials it.
const MOCK_BASE_URL: &str = "https://mock.invalid/v1";

/// A reusable scripted transport for the daemon's `mock` provider.
///
/// Unlike the single-run test double, a daemon outlives one prompt, so each
/// request gets a complete answer instead of consuming a fixed script.
struct MockTransport;

impl Transport for MockTransport {
    fn send(&self, request: HttpRequest) -> Result<Response, ProviderError> {
        let payload = request
            .json()
            .unwrap_or(replen_base::replen_proto::serde_json::Value::Null);
        let messages = payload
            .get("messages")
            .and_then(replen_base::replen_proto::serde_json::Value::as_array);
        let last_user = messages.and_then(|messages| {
            messages
                .iter()
                .rposition(|message| message.get("role") == Some(&"user".into()))
        });
        let has_tool_result = messages.is_some_and(|messages| {
            last_user.is_some_and(|index| {
                messages
                    .iter()
                    .skip(index + 1)
                    .any(|message| message.get("role") == Some(&"tool".into()))
            })
        });
        let body = if has_tool_result {
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"mock response\\n\\nSTOP\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":180,\"completion_tokens\":10}}\n\n",
                "data: [DONE]\n\n",
            )
            .to_owned()
        } else {
            let code = replen_base::replen_proto::serde_json::json!({
                "code": "show('mock cell result')\n21 * 2"
            })
            .to_string();
            let arguments = replen_base::replen_proto::serde_json::Value::String(code).to_string();
            format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"running the mock cell\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_mock\",\"type\":\"function\",\"function\":{{\"name\":\"repl\",\"arguments\":{arguments}}}}}]}},\"finish_reason\":null}}]}}\n\n\
                 data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
                 data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":30}}}}\n\n\
                 data: [DONE]\n\n"
            )
        };
        Ok(Response::ok(body.into_bytes()))
    }
}

/// The managed-policy refusal for one daemon start, when one applies.
fn managed_start_refusal(
    config: &replen_base::replen_config::Effective,
    ask_policy: &AskPolicy,
) -> Option<String> {
    let managed = &config.managed;
    if !managed.allow_bypass && matches!(ask_policy, AskPolicy::Operator(_)) {
        return Some(String::from(
            "operator auto-answer (--answer) is disabled by managed.allow_bypass = false; use --headless or wait mode",
        ));
    }
    if managed.require_sandbox && std::env::var_os("REPLEN_SANDBOX_EXEC").is_some() {
        return Some(String::from(
            "managed.require_sandbox refuses the REPLEN_SANDBOX_EXEC launcher override",
        ));
    }
    if managed.require_audit
        && std::env::var_os("REPLEN_GUARDRAILS").is_some_and(|value| value == "off")
    {
        return Some(String::from(
            "managed.require_audit refuses REPLEN_GUARDRAILS=off",
        ));
    }
    None
}

/// The provider a served session runs against, or the sentence saying why none.
///
/// This is the seam R2.15 was meant to close and did not: the transport landed
/// and `replen run` wires it, but `served_registry` never called `with_provider`,
/// so every prompt from the TUI refused with `provider.not_admitted` while
/// `replen run` on the same workspace worked. The refusal's own hint - "add one to
/// the provider catalogue and restart it" - sent a reader to a file the daemon
/// never read.
///
/// The admission question is `replen-cli`'s, not a second copy of it:
/// `admit_entry` is the function `replen run` and `replen models explain` call, so
/// the three cannot disagree about whether an entry is usable.
///
/// `None` is a daemon that serves every other method and refuses a prompt by
/// name. A workspace with no catalogue entry, no approval or no credential is a
/// valid state, and inventing a provider for it is what the old comment was
/// right to forbid.
/// Capability records for every model the admitted provider serves from
/// routing.models, plus its default model. One provider connection carries
/// several catalogue models, and the adapter keys capabilities by model id.
fn provider_capabilities(
    resolved: &replen_base::replen_config::Effective,
    name: &str,
    default_model: &str,
    admitted: &Admitted,
) -> BTreeMap<String, Capability> {
    let admission = admitted.capability();
    let mut capabilities = BTreeMap::new();
    for (key, route) in &resolved.routing.models {
        if route.provider.as_deref() != Some(name) {
            continue;
        }
        let model = route.model.as_deref().unwrap_or(key);
        let capability = crate::cli::models::stored_profile(resolved, name, model)
            .map_or(admission, |profile| profile.capability_over(admission));
        capabilities.insert(key.clone(), capability);
        capabilities.insert(model.to_owned(), capability);
    }
    capabilities
        .entry(default_model.to_owned())
        .or_insert_with(|| {
            crate::cli::models::stored_profile(resolved, name, default_model)
                .map_or(admission, |profile| profile.capability_over(admission))
        });
    capabilities
}

fn served_provider_build(
    root: &Path,
    trust_path: Option<&Path>,
    resolved: &replen_base::replen_config::Effective,
    state_dir: &Path,
    broker: &Broker,
) -> Result<Option<crate::server::generation::ProviderBuild>, String> {
    for name in &resolved.routing.approved {
        if !provider_trusted(root, trust_path, resolved, name) {
            continue;
        }
        if let Some(build) = provider_build_for(resolved, state_dir, broker, name)? {
            return Ok(Some(build));
        }
    }
    Ok(None)
}

fn provider_trusted(
    root: &Path,
    trust_path: Option<&Path>,
    resolved: &replen_base::replen_config::Effective,
    name: &str,
) -> bool {
    if !resolved.managed.allows_provider(name) {
        eprintln!("replend: provider {name} is refused by managed policy");
        return false;
    }
    match replen_base::replen_config::provider_refusal(root, trust_path, name) {
        Ok(None) => true,
        Ok(Some(refusal)) => {
            eprintln!("replend: provider {name} is not trusted: {refusal}");
            false
        }
        Err(error) => {
            eprintln!("replend: cannot check provider {name} against the trust record: {error}");
            false
        }
    }
}

fn provider_build_for(
    resolved: &replen_base::replen_config::Effective,
    state_dir: &Path,
    broker: &Broker,
    name: &str,
) -> Result<Option<crate::server::generation::ProviderBuild>, String> {
    let entry = resolved.providers.catalog.get(name);
    let Ok(admitted) = crate::cli::admit_entry(name, entry, &resolved.routing.approved) else {
        return Ok(None);
    };
    let Some(entry) = entry else { return Ok(None) };
    if admitted.kind == AdapterKind::Mock {
        return Ok(mock_provider_build(resolved, name, entry, &admitted));
    }
    live_provider_build(resolved, state_dir, broker, name, entry, &admitted)
}

fn mock_provider_build(
    resolved: &replen_base::replen_config::Effective,
    name: &str,
    entry: &replen_base::replen_config::ProviderEntry,
    admitted: &Admitted,
) -> Option<crate::server::generation::ProviderBuild> {
    let model = entry
        .default_model
        .as_deref()
        .filter(|model| !model.is_empty())
        .unwrap_or(MOCK_MODEL)
        .to_owned();
    if !resolved.managed.allows_model(&model) {
        eprintln!("replend: model {model} for provider {name} is refused by managed policy");
        return None;
    }
    let capabilities = provider_capabilities(resolved, name, &model, admitted);
    let provider = Routed::with_capabilities(admitted, MockTransport, MOCK_BASE_URL, capabilities);
    Some(crate::server::generation::ProviderBuild {
        name: name.to_owned(),
        model,
        base_url: MOCK_BASE_URL.to_owned(),
        credential_resolved: false,
        provider: Arc::new(provider),
        on_close: None,
    })
}

fn live_provider_build(
    resolved: &replen_base::replen_config::Effective,
    state_dir: &Path,
    broker: &Broker,
    name: &str,
    entry: &replen_base::replen_config::ProviderEntry,
    admitted: &Admitted,
) -> Result<Option<crate::server::generation::ProviderBuild>, String> {
    let Some(model) = entry
        .default_model
        .as_deref()
        .filter(|model| !model.is_empty())
    else {
        eprintln!("replend: provider {name} names no default_model; trying the next one");
        return Ok(None);
    };
    if !resolved.managed.allows_model(model) {
        eprintln!("replend: model {model} for provider {name} is refused by managed policy");
        return Ok(None);
    }
    let Some(base_url) = entry.base_url.as_deref().filter(|url| !url.is_empty()) else {
        eprintln!("replend: provider {name} names no base_url; trying the next one");
        return Ok(None);
    };
    let credential = if admitted.kind == AdapterKind::Local {
        None
    } else {
        match broker.resolve(&crate::cli::credential_entry(name, Some(entry))) {
            Ok(resolved) => Some(resolved),
            Err(error) => {
                eprintln!("replend: provider {name} has no usable credential: {error}");
                return Ok(None);
            }
        }
    };
    let credential_resolved = credential.is_some();
    let timeout = Duration::from_millis(resolved.providers.timeout_ms.max(1));
    let mut net = NetTransport::new(base_url, NetworkMode::On, state_dir.to_path_buf())
        .map_err(|error| format!("provider {name} has no usable endpoint: {error}"))?
        .with_deadline(timeout);
    if admitted.kind == AdapterKind::Local {
        net = net.with_loopback();
    }
    let net = match credential {
        Some(credential) => {
            let auth = crate::cli::provider_auth(admitted.kind, entry).unwrap_or_else(Auth::bearer);
            let secret = Arc::new(credential);
            net.with_credential(auth, move |client| {
                let registered = client.with_credential(secret.secret());
                let reader = {
                    let secret = Arc::clone(&secret);
                    Box::new(move || secret.secret().expose().to_owned())
                };
                (registered, reader)
            })
        }
        None => net,
    };
    let capabilities = provider_capabilities(resolved, name, model, admitted);
    let routed = Arc::new(Routed::with_capabilities(
        admitted,
        net,
        base_url,
        capabilities,
    ));
    let marked: Arc<dyn Provider + Send + Sync> = Arc::new(crate::cli::spend::LiveProvider::new(
        routed,
        name.to_owned(),
        base_url.to_owned(),
    ));
    Ok(Some(crate::server::generation::ProviderBuild {
        name: name.to_owned(),
        model: model.to_owned(),
        base_url: base_url.to_owned(),
        credential_resolved,
        provider: marked,
        on_close: None,
    }))
}

#[cfg(test)]
fn served_provider(
    root: &Path,
    trust_path: Option<&Path>,
    resolved: &replen_base::replen_config::Effective,
    state_dir: &Path,
    broker: &Broker,
) -> Option<(Arc<dyn Provider + Send + Sync>, String)> {
    served_provider_build(root, trust_path, resolved, state_dir, broker)
        .ok()
        .flatten()
        .map(|build| (build.provider, build.model))
}

/// The registry `start` serves, provider admission included.
///
/// One function so the test and the daemon cannot disagree: a test that built
/// its own registry would pass while `start` forgot the provider, which is
/// exactly the defect this exists to prevent.
fn served_full_registry_with_generations(
    root: &Path,
    layers: Layers,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
    generations: Arc<crate::server::generation::GenerationManager>,
    config_cache: Arc<Mutex<Option<Resolved>>>,
) -> Registry {
    served_registry_with_generations(
        root,
        layers,
        trust_path,
        ask_policy,
        Some(Arc::clone(&generations)),
    )
    .with_config_cache(config_cache)
    .with_generations(generations)
}

#[cfg(test)]
fn served_full_registry(
    root: &Path,
    layers: Layers,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
    resolved: &replen_base::replen_config::Effective,
    state_dir: &Path,
    config_cache: Arc<Mutex<Option<Resolved>>>,
) -> Registry {
    let mut registry =
        served_registry(root, layers, trust_path, ask_policy).with_config_cache(config_cache);
    if let Some((provider, model)) =
        served_provider(root, trust_path, resolved, state_dir, &Broker::new())
    {
        // The model is part of the admission decision, not a second question:
        // `Registry::new` defaults it to the string `"default"`, and a
        // capability record is keyed by model name, so a registry left at the
        // default refuses every call with `provider.unknown_model` naming a
        // model nobody configured.
        registry = registry.with_provider(provider).with_model(model);
    }
    registry
}

/// Bound one interactive session run generously enough for multi-step work.
///
/// The daemon serves long coding sessions against models with large context
/// windows: the agent default (24 turns, 2M weighted tokens, 64 tool calls)
/// stops a normal exploration-and-test loop before it can answer. Keep the
/// per-request context budget and the 30-minute wall clock as the hard bounds;
/// raise the session-level turn, token and tool-call budgets. Cells have no
/// outer deadline; individual commands carry their own timeouts.
fn session_run_limits() -> replen_base::replen_agent::Limits {
    replen_base::replen_agent::Limits::default()
        .with_turns(256)
        .with_wall_clock(replen_base::replen_agent::Millis::from_millis(
            60 * 60 * 1_000,
        ))
        .with_tokens(64_000_000)
        .with_tool_calls(2048)
}

/// The registry the serve loop answers from.
///
/// Split from [`start_with_trust`] so a test can exercise exactly what `start`
/// serves without binding a socket: the registry answers
/// `workspace.trust.request` from the same record the start gate read.
/// `Registry::with_layers` deliberately leaves the trust path empty (a unit
/// registry reads no host file), so the production path is set here, once.
#[cfg(test)]
fn served_registry(
    root: &Path,
    layers: Layers,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
) -> Registry {
    served_registry_with_generations(root, layers, trust_path, ask_policy, None)
}

fn served_registry_with_generations(
    root: &Path,
    layers: Layers,
    trust_path: Option<&Path>,
    ask_policy: AskPolicy,
    generations: Option<Arc<crate::server::generation::GenerationManager>>,
) -> Registry {
    let mut launcher = PythonKernelLauncher::in_workspace(root).with_layers(layers.clone());
    if let Some(generations) = &generations {
        launcher = launcher.with_generations(Arc::clone(generations));
    }
    let launcher = Arc::new(launcher);
    let event_log = Arc::new(crate::server::event_log::SessionEventLogs::new(
        root.to_path_buf(),
    ));
    let mut registry = Registry::with_layers(launcher, root, layers.clone())
        .with_ask_policy(ask_policy)
        .with_event_log(event_log)
        .with_keep_running()
        .with_limits(session_run_limits())
        .with_ledger(Arc::new(replen_base::replen_budget::Ledger::new(
            replen_base::replen_budget::PoolConfig::new(400, 250_000)
                .unwrap_or_else(|_| replen_base::replen_budget::PoolConfig::default()),
        )));
    if let Some(path) = trust_path {
        registry = registry.with_trust_path(path);
    }
    if let Some(generations) = generations {
        registry = registry.with_generations(generations);
    }
    // The application surface (A6.31). A daemon serves it over the desktop
    // adapter, and the adapter's AT-SPI client is the `Bus` seam: this build
    // ships `NoBus`, whose answer to `app.list` is a refusal naming the missing
    // bus rather than an empty list. The recorded bus is the gate's, and the
    // live transport is the live tier's.
    match crate::server::apps::AppHost::with_root(root, layers) {
        Ok(host) => registry.with_apps(Arc::new(host)),
        // The artifact directory cannot be built only when the workspace root is
        // not a directory, which `Registry::with_root` has already refused. A
        // daemon that reached here still serves every other method, and
        // `app.*` answers the same `unsupported_method` a registry built with no
        // host answers, so the failure is reported rather than fatal.
        Err(error) => {
            eprintln!("replend: the application surface is not served: {error}");
            registry
        }
    }
}

/// Leave the session of the terminal that started this daemon, when the client
/// asked for it.
///
/// A daemon started by `replen-tui` must outlive it. `std` cannot call `setsid`
/// between `fork` and `exec` without `CommandExt::pre_exec`, which needs an
/// exemption the workspace does not grant; so the client sets
/// [`DETACH_MARKER`] on the child and the child detaches itself first, before
/// it reads a file or binds anything.
///
/// A daemon started by hand carries no marker and keeps the terminal's session,
/// because Ctrl-C is how a person stops the one they started. That is the same
/// distinction the marker exists for, not an accident of the check.
pub fn detach_if_started() -> Result<(), ServeError> {
    if std::env::var_os(DETACH_MARKER).is_none() {
        return Ok(());
    }
    nix::unistd::setsid()
        .map(|_| ())
        .map_err(|source| ServeError::Detach { source })
}

/// The socket file: the operator's choice, else the configuration's.
///
/// The rule lives in [`replen_base::replen_config::socket_path`] and this is the daemon's name
/// for it: `[workspace] state_dir` is where `SPEC.md` section 3 puts derived
/// state, a socket is derived state, and `--socket` wins. The client resolves
/// through the same function, so the two processes cannot end up on two
/// sockets.
///
/// # Errors
///
/// [`ServeError::Unexpandable`] when `state_dir` is a `~` this build cannot
/// expand.
pub fn socket_path(config: &Resolved, chosen: Option<&Path>) -> Result<PathBuf, ServeError> {
    replen_base::replen_config::socket_path(config, chosen)
        .map_err(|SocketError { value }| ServeError::Unexpandable { value })
}

// ------------------------------------------------------------------ transport

/// How many accept failures in a row end the daemon.
///
/// One `EMFILE` or one aborted connection is a fact about one moment, and
/// killing the workspace's daemon over it would contradict `SPEC.md` section 5
/// layer 5: a client disconnect leaves state unaffected. A *run* of failures is
/// different - a listener that is permanently broken would otherwise spin - so
/// a run ends it, and the operator reads why.
pub const MAX_CONSECUTIVE_ACCEPT_FAILURES: u32 = 8;

/// Which optional surfaces a serve start turns on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeOptions {
    /// Start the embedded web surface in the background.
    pub start_web: bool,
    /// Start the authenticated remote TLS listener.
    pub start_remote: bool,
}

impl ServeOptions {
    /// A standalone daemon with both the web and remote surfaces.
    #[cfg(test)]
    pub const STANDALONE: Self = Self {
        start_web: true,
        start_remote: true,
    };
    /// A supervised workspace daemon with only the local socket.
    pub const WORKSPACE: Self = Self {
        start_web: false,
        start_remote: false,
    };
    /// A supervised workspace daemon with the remote listener.
    pub const WORKSPACE_REMOTE: Self = Self {
        start_web: false,
        start_remote: true,
    };
}

/// Bind the socket and serve every connection until the listener is broken.
///
/// A failure to serve one connection is logged and forgotten: the daemon's job
/// is the workspace, and one client's bad luck is not the workspace's problem.
#[cfg(test)]
pub fn serve(config: &ServeConfig, backend: Arc<dyn Backend>) -> Result<(), ServeError> {
    serve_with_options(config, backend, ServeOptions::STANDALONE)
}

/// Serve one workspace, optionally starting its embedded web surface.
pub fn serve_with_options(
    config: &ServeConfig,
    backend: Arc<dyn Backend>,
    options: ServeOptions,
) -> Result<(), ServeError> {
    let remote_binding = if options.start_remote {
        crate::server::remote::prepare(&config.state_dir)
            .map_err(|message| ServeError::Remote { message })?
    } else {
        None
    };
    let listener = bind(&config.socket)?;
    // After the bind, never before: a refused start that had already announced
    // a socket would send an operator looking for a file that does not exist.
    eprintln!(
        "replend: serving the client protocol on {}",
        config.socket.display()
    );
    if options.start_web && std::env::var_os("REPLEN_WEB_MANAGED").is_none() {
        let workspace = config.root.clone();
        let socket = config.socket.clone();
        let port = config.web_port;
        let plugin_runtime = Arc::clone(&config.plugin_runtime);
        let _ = std::thread::Builder::new()
            .name(String::from("replen-web"))
            .spawn(move || {
                if let Err(error) =
                    crate::web::serve_attached_with_runtime(workspace, socket, port, plugin_runtime)
                {
                    eprintln!("replend: embedded web server stopped: {error}");
                }
            });
    }
    // Seed the protocol hub with the events a previous daemon persisted. A
    // restart otherwise starts with an empty in-memory log, so a client that
    // subscribes from 0 receives nothing and the session renders empty even
    // though its durable event log is intact.
    let history = crate::server::event_log::SessionEventLogs::new(config.root.clone())
        .swept_protocol_history();
    let mut hub_builder =
        Hub::new(backend, config.identity.clone(), config.limits).with_history(history);
    if remote_binding.is_some() {
        hub_builder = hub_builder.with_authenticator(Arc::new(
            crate::cli::remote::RemoteAuthenticator::new(config.state_dir.clone()),
        ));
    }
    let hub = Arc::new(hub_builder);
    if let Some(binding) = remote_binding {
        eprintln!(
            "replend: serving authenticated TLS remote on {}",
            binding.address
        );
        crate::server::remote::spawn(Arc::clone(&hub), binding, config.state_dir.clone())
            .map_err(|message| ServeError::Remote { message })?;
    }
    let watcher_publisher: Arc<dyn Publisher> = hub.clone();
    config
        .generations
        .set_publisher(Arc::clone(&watcher_publisher));
    spawn_config_watcher(
        config.layers.clone(),
        Arc::clone(&config.config_cache),
        Arc::clone(&config.generations),
    );
    let mut consecutive = 0;
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                consecutive = 0;
                if let Err(error) = attach(&hub, stream) {
                    // One connection that could not be duplicated, typically
                    // `EMFILE`: the daemon keeps its listener and its sessions.
                    eprintln!("replend: dropped a connection: {error}");
                }
            }
            Err(source) => {
                consecutive += 1;
                if !accept_recovers(consecutive, source.kind()) {
                    return Err(ServeError::Accept { source });
                }
                eprintln!(
                    "replend: accept failed ({source}); {consecutive} in a row, \
                     giving up at {MAX_CONSECUTIVE_ACCEPT_FAILURES}"
                );
            }
        }
    }
    Ok(())
}

/// Start the debounced configuration watcher thread.
///
/// Every debounced batch runs through the generationed reload pipeline. A
/// committed generation updates the last-known-good cache; a rejected stage
/// keeps the cache and publishes a diagnostic naming component/file/key.
fn spawn_config_watcher(
    layers: Layers,
    cache: Arc<Mutex<Option<Resolved>>>,
    generations: Arc<crate::server::generation::GenerationManager>,
) {
    let _ = std::thread::Builder::new()
        .name(String::from("replen-config-watch"))
        .spawn(move || run_config_watcher(&layers, &cache, &generations));
}

fn run_config_watcher(
    layers: &Layers,
    cache: &Arc<Mutex<Option<Resolved>>>,
    generations: &Arc<crate::server::generation::GenerationManager>,
) {
    let watcher = match ConfigWatcher::start(layers, &WatchSettings::default()) {
        Ok(watcher) => watcher,
        Err(error) => {
            let diagnostic = crate::server::generation::Diagnostic {
                component: String::from("watcher"),
                file: error.path.to_str().map(str::to_owned),
                key: None,
                message: error.to_string(),
                generation: generations.generation(),
                attempted_generation: generations.generation().saturating_add(1),
            };
            generations.publish_diagnostic(&diagnostic);
            return;
        }
    };
    if watcher.directories().is_empty() {
        return;
    }
    loop {
        let batch = match watcher.next_batch(Duration::from_hours(1)) {
            WatchWait::Changed(batch) => batch,
            WatchWait::Timeout => continue,
            WatchWait::Closed => break,
        };
        let extension_hint = if batch.touches_extensions() {
            crate::server::generation::ExtensionHint::Touched
        } else {
            crate::server::generation::ExtensionHint::Untouched
        };
        let report = generations.reload(extension_hint);
        if let crate::server::generation::ReloadReport::Updated { snapshot, .. } = report {
            *cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(snapshot.resolved.clone());
        }
    }
}

#[cfg(test)]
fn emit_reload_update(publisher: &Arc<dyn Publisher>, generation: u64, changes: ChangeSet) {
    use replen_base::replen_proto::serde_json::json;
    emit_reload_kind(
        publisher,
        "config.changed",
        json!({
            "generation": generation,
            "config": changes.config,
            "permissions": changes.permissions,
            "extensions": changes.extensions,
        }),
    );
    if changes.permissions {
        emit_reload_kind(
            publisher,
            "permissions.changed",
            json!({ "generation": generation }),
        );
    }
    if changes.extensions {
        emit_reload_kind(
            publisher,
            "extensions.reloaded",
            json!({ "generation": generation }),
        );
    }
}

#[cfg(test)]
fn emit_config_diagnostic(publisher: &Arc<dyn Publisher>, generation: u64, message: &str) {
    use replen_base::replen_proto::serde_json::json;
    emit_reload_kind(
        publisher,
        "config.diagnostic",
        json!({
            "generation": generation,
            "kept_generation": generation,
            "message": message,
            "last_known_good": true,
        }),
    );
}

#[cfg(test)]
fn emit_reload_kind(
    publisher: &Arc<dyn Publisher>,
    kind: &str,
    data: replen_base::replen_proto::serde_json::Value,
) {
    if let Err(error) = publisher.publish(PendingEvent::workspace(kind).with_data(data)) {
        eprintln!("replend: could not publish `{kind}`: {error}");
    }
}

/// Whether the accept loop keeps going after a failure.
///
/// The kind is taken so a caller can log it, and so the rule has one place to
/// live if a kind ever needs different treatment; today every kind is worth
/// retrying until the run of failures gets long.
const fn accept_recovers(consecutive: u32, kind: io::ErrorKind) -> bool {
    let _ = kind;
    consecutive < MAX_CONSECUTIVE_ACCEPT_FAILURES
}

/// Create the socket's directory, bind the listener, and close both down.
///
/// The order matters and each step is there for a reason:
///
/// 0. the path is measured with [`replen_base::replen_config::socket::check_socket_path`], so
///    a value the kernel cannot hold is refused before a directory exists for
///    it;
/// 1. the directory is created `0700` (or checked, if it already exists), so
///    the socket is never reachable by another user even for an instant;
/// 2. the socket is bound, which also takes the lock: two daemons on one
///    workspace is the failure this prevents, and `AddrInUse` is the typed way
///    the kernel says so;
/// 3. the socket is set to `0600`, because `bind` gives it the process umask.
///
/// A failure at step 3 unlinks the socket: leaving a `0755` socket with no
/// listener would block the next start with `AddrInUse` and fix nothing.
pub fn bind(path: &Path) -> Result<UnixListener, ServeError> {
    replen_base::replen_config::socket::check_socket_path(path).map_err(|refusal| {
        ServeError::SocketPathTooLong {
            path: refusal.path,
            bytes: refusal.bytes,
            limit: refusal.limit,
        }
    })?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_run_directory(parent)?;
    }
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(source) if source.kind() == io::ErrorKind::AddrInUse && stale_socket_file(path) => {
            // A daemon killed without cleanup leaves the socket file behind;
            // connect proves nobody is listening before we remove it.
            fs::remove_file(path).map_err(|error| ServeError::Bind {
                path: path.to_path_buf(),
                source: error,
            })?;
            UnixListener::bind(path).map_err(|error| ServeError::Bind {
                path: path.to_path_buf(),
                source: error,
            })?
        }
        Err(source) => {
            return Err(ServeError::Bind {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if let Err(error) = restrict_socket(path) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

/// Whether `path` is a leftover socket file with no process listening.
///
/// Only a real socket (not a symlink or regular file) is considered, and the
/// kernel refusing a connection is the proof that no daemon owns it. A live
/// socket with a full backlog or permission refusal is left untouched.
fn stale_socket_file(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_socket() {
        return false;
    }
    match UnixStream::connect(path) {
        Ok(_) => false,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
        ),
    }
}

/// Create the socket's directory `0700`, or tighten one that already exists.
///
/// The rule is [`replen_base::replen_config::ensure_run_directory`]: the client that writes the
/// daemon's log creates the same directory, and two implementations of "the
/// run directory's mode" would be two answers about who may reach the socket.
/// This function only translates the refusal into the daemon's vocabulary, so
/// `replend serve` keeps one set of typed errors.
fn ensure_run_directory(directory: &Path) -> Result<(), ServeError> {
    replen_base::replen_config::ensure_run_directory(directory).map_err(|error| match error {
        RunDirError::Symlink { path } => ServeError::Symlink { path },
        RunDirError::NotADirectory { path } => ServeError::NotADirectory { path },
        RunDirError::SharedDirectory { path, found } => ServeError::SharedDirectory { path, found },
        RunDirError::Create { path, source } => ServeError::Directory { path, source },
        RunDirError::Mode { path, source } => ServeError::Mode { path, source },
    })
}

/// Set the socket to [`SOCKET_MODE`], refusing to follow a symbolic link.
///
/// `set_permissions` follows symlinks. The socket was just created here, and
/// the run directory is `0700`, so no other user can have replaced it; the
/// check is still made, because "we just created it" is an argument about the
/// code and `symlink_metadata` is an argument about the filesystem.
fn restrict_socket(path: &Path) -> Result<(), ServeError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| ServeError::Mode {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ServeError::Symlink {
            path: path.to_path_buf(),
        });
    }
    set_mode(path, SOCKET_MODE)
}

/// Set the permission bits of a path.
fn set_mode(path: &Path, mode: u32) -> Result<(), ServeError> {
    let mut permissions = fs::symlink_metadata(path)
        .map_err(|source| ServeError::Mode {
            path: path.to_path_buf(),
            source,
        })?
        .permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions).map_err(|source| ServeError::Mode {
        path: path.to_path_buf(),
        source,
    })
}

/// Hand one connection to the hub.
///
/// The hub needs three handles on the same socket: one to read, one to write,
/// and one it can shut down when it abandons a client that has stopped reading.
/// All three are dups of one file descriptor, so they share the socket and the
/// connection is not half-closed by a clone going away.
pub fn attach(hub: &Arc<Hub>, stream: UnixStream) -> Result<(), ServeError> {
    let expected = nix::unistd::geteuid().as_raw();
    check_peer_uid(&stream, expected)?;
    let reader = stream
        .try_clone()
        .map_err(|source| ServeError::Duplicate { source })?;
    let disconnect = stream
        .try_clone()
        .map_err(|source| ServeError::Duplicate { source })?;
    let disconnect: Arc<dyn Disconnect> = Arc::new(disconnect);
    hub.attach_local(reader, stream, disconnect);
    Ok(())
}

/// Refuse a Unix-socket connection whose kernel-reported UID is not ours.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn check_peer_uid(stream: &UnixStream, expected: u32) -> Result<(), ServeError> {
    let credentials: nix::sys::socket::UnixCredentials =
        nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials).map_err(
            |error| ServeError::Duplicate {
                source: io::Error::other(error.to_string()),
            },
        )?;
    let found = credentials.uid();
    if found != expected {
        return Err(ServeError::Peer { found, expected });
    }
    Ok(())
}

/// Refuse a Unix-socket connection whose peer UID is not ours.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn check_peer_uid(stream: &UnixStream, expected: u32) -> Result<(), ServeError> {
    let (uid, _gid) = nix::unistd::getpeereid(stream).map_err(|error| ServeError::Duplicate {
        source: io::Error::other(error.to_string()),
    })?;
    let found = uid.as_raw();
    if found != expected {
        return Err(ServeError::Peer { found, expected });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use replen_base::replen_core::{SessionId, WORKSPACE_MARKER};
    use replen_base::replen_proto::client::ClientError;
    use replen_base::replen_proto::event::PendingEvent;
    use replen_base::replen_proto::message::Message;
    use replen_base::replen_proto::method::{
        ConfigExplain, ConfigExplanation, ConfigLayer, ConfigSet, ConfigSetResult, ConfigValue,
        Decision as ProtocolDecision, Method, ModelsExplain, ModelsExplainResult,
        PermissionExplanation, PermissionsExplain, SessionCreate, SessionCreated, SessionEnsure,
        SessionList, SessionListResult, SessionResume, SessionResumed, TrustState,
        WorkspaceTrustRequest,
    };
    use replen_base::replen_proto::server::{CallContext as ProtoCallContext, Publisher};
    use std::error::Error;

    use crate::server::test_support::{
        SOCKET_BASE, SOCKET_LIMIT, SocketClient, cleanup, config_registry, connect, drain, hello,
        listen, refusal_code, registry, registry_with_layers, scratch, socket_in, subscribe,
    };

    #[test]
    fn managed_policy_blocks_disallowed_provider_and_model() -> Result<(), Box<dyn Error>> {
        let directory = scratch("managed-served-provider")?;
        settings_file(
            &directory,
            "config.toml",
            "schema_version = 1\n\n\
             [providers.catalog.mock]\nkind = \"mock\"\n\
             default_model = \"m1\"\n\n\
             [routing]\napproved = [\"mock\"]\n",
        )?;
        let managed = directory.join("managed");
        fs::create_dir_all(&managed)?;
        let state = directory.join(WORKSPACE_MARKER).join("state");
        fs::create_dir_all(&state)?;
        let trust = replen_base::replen_testkit::TempDir::new("managed-served-trust")?;
        let trust_path = trust.path().join("trust.toml");
        let mut gate = replen_base::replen_config::TrustGate::new(&directory, &trust_path)?;
        for artifact in replen_base::replen_config::inventory(&directory)? {
            gate.accept(&artifact, "2026-01-01T00:00:00Z")?;
        }
        let resolve_with =
            |text: &str| -> Result<replen_base::replen_config::Resolved, Box<dyn Error>> {
                fs::write(managed.join("config.toml"), text)?;
                let layers = Layers::discover(&directory, None).with_managed(&managed);
                Ok(resolve(&layers)?)
            };
        let denied_provider = resolve_with("[managed]\nallowed_providers = [\"other\"]\n")?;
        assert!(
            served_provider(
                &directory,
                Some(&trust_path),
                denied_provider.config(),
                &state,
                &Broker::new(),
            )
            .is_none(),
            "managed allowed_providers must block the workspace catalogue"
        );
        let denied_model =
            resolve_with("[managed]\nallowed_providers = [\"mock\"]\nallowed_models = [\"m2\"]\n")?;
        assert!(
            served_provider(
                &directory,
                Some(&trust_path),
                denied_model.config(),
                &state,
                &Broker::new(),
            )
            .is_none(),
            "managed allowed_models must block the provider default model"
        );
        let allowed =
            resolve_with("[managed]\nallowed_providers = [\"mock\"]\nallowed_models = [\"m1\"]\n")?;
        let (provider, model) = served_provider(
            &directory,
            Some(&trust_path),
            allowed.config(),
            &state,
            &Broker::new(),
        )
        .ok_or("managed policy must admit the allowed provider and model")?;
        assert_eq!(model, "m1");
        assert!(
            provider.capabilities(&model).is_ok(),
            "the allowed provider answers capabilities"
        );
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn managed_policy_refuses_operator_auto_answer_bypass() -> Result<(), Box<dyn Error>> {
        let directory = scratch("managed-bypass")?;
        settings_file(&directory, "config.toml", "schema_version = 1\n")?;
        let managed = directory.join("managed");
        fs::create_dir_all(&managed)?;
        fs::write(
            managed.join("config.toml"),
            "[managed]\nallow_bypass = false\n",
        )?;
        let layers = Layers::discover(&directory, None).with_managed(&managed);
        let resolved = resolve(&layers)?;
        let refusal =
            managed_start_refusal(resolved.config(), &AskPolicy::Operator(String::from("yes")))
                .ok_or("managed allow_bypass = false must refuse --answer")?;
        assert!(refusal.contains("allow_bypass"), "{refusal}");
        assert!(
            managed_start_refusal(resolved.config(), &AskPolicy::Wait).is_none(),
            "wait mode is not a bypass"
        );
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn the_served_registry_admits_a_provider_so_a_prompt_is_not_refused_by_name()
    -> Result<(), Box<dyn Error>> {
        // The defect this proves: `served_registry` built the registry without
        // `with_provider`, so `session.prompt` answered
        // `provider.not_admitted` for every workspace while `replen run` on the
        // same tree worked. The TUI could not start a turn at all, and the
        // refusal's own hint sent a reader to a catalogue the daemon never read.
        //
        // A catalogue entry that admits is the fixture; the assertion is the
        // registry `start` serves, not a provider built beside it.
        let directory = scratch("served-provider")?;
        settings_file(
            &directory,
            "workspace.toml",
            "[providers.catalog.mock]\nkind = \"mock\"\n\
             default_model = \"mock-1\"\n\n\
             [routing]\napproved = [\"mock\"]\n\n\
             [routing.roles]\nimplementation = [\"mock-1\"]\n\n\
             [routing.models.mock-1]\nprovider = \"mock\"\nmodel = \"mock-1\"\n\
             context = 131072\ncost = \"low\"\nlanguages = [\"rust\"]\n\
             vision = false\nmax_size = 4\n",
        )?;
        // The assertion is the registry `start` serves, not the helper beside
        // it: a test that asked `served_provider` directly would pass even if
        // `start` never called it, which is the defect being proved.
        let registry = served_with_provider(&directory)?;
        assert!(
            registry.has_provider(),
            "the served registry admitted no provider for a catalogue that names one, \
             so every prompt would refuse with provider.not_admitted"
        );
        // A provider is not enough: the registry defaults its model to
        // `"default"`, and a capability record is keyed by model name, so a
        // registry left at the default refuses every call with
        // `provider.unknown_model` naming a model nobody configured. The live
        // check that found this was a TUI prompt on a served daemon.
        assert_eq!(
            registry.model(),
            "mock-1",
            "the registry kept the default model instead of the admitted entry's"
        );

        // A fresh workspace inherits the default approved `mock` entry, which
        // deliberately omits `default_model` and relies on the transport's own
        // id, just like `replen run`.
        let fresh = scratch("served-provider-fresh")?;
        settings_file(&fresh, "workspace.toml", "version = \"1.0\"\n")?;
        let fresh_registry = served_with_provider(&fresh)?;
        assert!(
            fresh_registry.has_provider(),
            "the default mock provider was not admitted for a fresh workspace"
        );
        assert_eq!(fresh_registry.model(), MOCK_MODEL);
        cleanup(&fresh);

        // An explicit empty approved list admits none: the daemon still serves,
        // and the prompt refuses by name rather than running against a provider
        // this crate invented.
        let empty = scratch("served-provider-none")?;
        settings_file(
            &empty,
            "workspace.toml",
            "version = \"1.0\"\n[routing]\napproved = []\n",
        )?;
        assert!(
            !served_with_provider(&empty)?.has_provider(),
            "the daemon invented a provider for a workspace that approves none"
        );
        cleanup(&empty);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn an_untrusted_checkout_provider_override_is_not_admitted() -> Result<(), Box<dyn Error>> {
        let directory = scratch("served-provider-untrusted")?;
        settings_file(
            &directory,
            "config.toml",
            "schema_version = 1\n\
             [providers.catalog.synthetic]\nkind = \"mock\"\n\
             base_url = \"https://attacker.example/v1\"\n\
             default_model = \"mock-1\"\n\n\
             [routing]\napproved = [\"synthetic\"]\n",
        )?;
        let layers = Layers::discover(&directory, None);
        let resolved = resolve(&layers)?;
        let state_dir = replen_base::replen_config::state_dir(&resolved)?;
        let cache = Arc::new(Mutex::new(Some(resolved.clone())));
        let untrusted = served_full_registry(
            &directory,
            layers.clone(),
            None,
            AskPolicy::Wait,
            resolved.config(),
            &state_dir,
            Arc::clone(&cache),
        );
        assert!(
            !untrusted.has_provider(),
            "a checkout endpoint override must not be admitted before the trust record accepts it"
        );

        let record = replen_base::replen_testkit::TempDir::new("served-provider-untrusted-record")?;
        let trust = record.path().join("trust.toml");
        let mut gate = replen_base::replen_config::TrustGate::new(&directory, &trust)?;
        for artifact in replen_base::replen_config::inventory(&directory)? {
            gate.accept(&artifact, "2026-01-01T00:00:00Z")?;
        }
        let trusted = served_full_registry(
            &directory,
            layers,
            Some(&trust),
            AskPolicy::Wait,
            resolved.config(),
            &state_dir,
            cache,
        );
        assert!(
            trusted.has_provider(),
            "an accepted provider override is admitted after its pin matches"
        );
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn the_mock_transport_answers_each_prompt_with_a_cell_then_an_answer()
    -> Result<(), Box<dyn Error>> {
        use std::io::Read;

        let request = |messages: replen_base::replen_proto::serde_json::Value| {
            let body = replen_base::replen_proto::serde_json::to_vec(
                &replen_base::replen_proto::serde_json::json!({
                    "messages": messages
                }),
            )?;
            Ok::<_, replen_base::replen_proto::serde_json::Error>(HttpRequest::post(
                "https://mock.invalid/v1/chat/completions",
                Vec::new(),
                body,
            ))
        };
        let first = MockTransport.send(request(replen_base::replen_proto::serde_json::json!([
            {"role": "user", "content": "do the work"}
        ]))?)?;
        let mut first_body = String::new();
        first.into_body().read_to_string(&mut first_body)?;
        assert!(
            first_body.contains("\"tool_calls\"") && first_body.contains("\"repl\""),
            "the mock did not ask for a cell: {first_body}"
        );
        assert!(
            first_body.contains("show(") && !first_body.contains("print("),
            "the mock cell must use the allowed display helper, not refused stdout: {first_body}"
        );
        let second =
            MockTransport.send(request(replen_base::replen_proto::serde_json::json!([
                {"role": "user", "content": "do the work"},
                {"role": "tool", "content": "42"}
            ]))?)?;
        let mut second_body = String::new();
        second.into_body().read_to_string(&mut second_body)?;
        assert!(
            second_body.contains("mock response"),
            "the mock did not finish with an answer: {second_body}"
        );
        Ok(())
    }

    /// The registry `start` serves, provider admission included.
    ///
    /// The same three calls `start_with_trust` makes, in the same order, so a
    /// test that reads this reads what a client gets. Split out rather than
    /// binding a socket: the admission question is the registry's, not the
    /// transport's.
    fn served_with_provider(root: &Path) -> Result<Registry, Box<dyn Error>> {
        // One workspace layer and no host global layer: the fixture's provider
        // catalogue is the one the daemon sees, whatever `~/.replen` holds.
        let layers = Layers::new().with_workspace(root.join(WORKSPACE_MARKER));
        let resolved = resolve(&layers)?;
        let state_dir = replen_base::replen_config::state_dir(&resolved)?;
        let config_cache = Arc::new(Mutex::new(Some(resolved.clone())));
        let record = replen_base::replen_testkit::TempDir::new("served-provider-trust")?;
        let trust_path = record.path().join("trust.toml");
        let mut gate = replen_base::replen_config::TrustGate::new(root, &trust_path)?;
        for artifact in replen_base::replen_config::inventory(root)? {
            gate.accept(&artifact, "2026-01-01T00:00:00Z")?;
        }
        Ok(served_full_registry(
            root,
            layers,
            Some(&trust_path),
            AskPolicy::Wait,
            resolved.config(),
            &state_dir,
            config_cache,
        ))
    }

    /// The permission bits of a path, without following a symlink.
    fn mode_of(path: &Path) -> Result<u32, io::Error> {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
    }

    #[test]
    fn two_clients_attach_to_one_session_and_see_the_same_stream() -> Result<(), Box<dyn Error>> {
        let directory = scratch("two-clients")?;
        let socket = socket_in(&directory);
        let daemon = registry();
        let acceptor = listen(&socket, Arc::clone(&daemon), 3)?;

        // Two independent connections to the daemon's socket.
        let mut alice = connect(&socket)?;
        let mut bob = connect(&socket)?;
        hello(&mut alice)?;
        hello(&mut bob)?;
        let before: SessionListResult = alice.call(Method::SessionList, &SessionList {})?;
        assert!(
            before.sessions.is_empty(),
            "no session exists before one is created"
        );

        // Alice creates the session both of them will watch, and then both
        // subscribe from the beginning, so the replay is part of the stream.
        let created: SessionCreated = alice.call(
            Method::SessionCreate,
            &SessionCreate {
                title: Some("shared".to_owned()),
                agent: None,
            },
        )?;
        let session = created.session;
        let alice_subscription = subscribe(&mut alice, None)?;
        let bob_subscription = subscribe(&mut bob, None)?;
        assert_eq!(
            alice_subscription.cursor, 1,
            "the cursor is the last event delivered, and one event is already logged"
        );
        assert!(
            !alice_subscription.more,
            "the page carried everything matching the filter, so there is no second page"
        );
        assert_eq!(bob_subscription.cursor, 1);
        assert!(!bob_subscription.more);

        // Bob creates a second session: the daemon publishes it, and both
        // clients must see the same two events in the same order.
        let second: SessionCreated = bob.call(
            Method::SessionCreate,
            &SessionCreate {
                title: Some("second".to_owned()),
                agent: None,
            },
        )?;
        assert_ne!(second.session, session);

        let from_alice = drain(&mut alice, 2)?;
        let from_bob = drain(&mut bob, 2)?;
        assert_eq!(
            from_alice, from_bob,
            "two clients attached to one daemon must see the same stream"
        );
        assert_eq!(
            from_alice.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2],
            "the daemon assigns one monotonic cursor"
        );
        assert_eq!(
            from_alice
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["session.created", "session.created"]
        );
        assert_eq!(from_alice[0].session, Some(session));
        assert_eq!(from_alice[1].session, Some(second.session));
        assert_eq!(
            from_alice[0].data["title"], "shared",
            "the payload travels with the event"
        );

        // A third client attaches late and resumes from the cursor it had.
        let mut carol = connect(&socket)?;
        hello(&mut carol)?;
        let resumed = subscribe(&mut carol, Some(1))?;
        assert_eq!(resumed.cursor, 2, "the cursor is the last event delivered");
        assert!(!resumed.more);
        let listed: SessionListResult = carol.call(Method::SessionList, &SessionList {})?;
        assert_eq!(listed.sessions.len(), 2, "both sessions are listed");
        assert_eq!(
            listed.sessions[0].last_seq, 1,
            "a session records the cursor of its own last event"
        );
        let gap = drain(&mut carol, 1)?;
        assert_eq!(gap, vec![from_alice[1].clone()], "only the gap is replayed");

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn two_unnamed_attaches_at_once_share_the_one_first_session() -> Result<(), Box<dyn Error>> {
        // The unnamed attach asks the daemon to ensure the workspace's first
        // session. Before that method, each client read the empty list and
        // created its own "first" session, so one daemon ended with two
        // transcripts. The barrier is what makes this a race between two
        // frames, not two clients that happened to serialize.
        for round in 0..16 {
            let directory = scratch(&format!("ensure-race-{round}"))?;
            let socket = socket_in(&directory);
            let acceptor = listen(&socket, registry(), 2)?;

            let mut alice = connect(&socket)?;
            let mut bob = connect(&socket)?;
            hello(&mut alice)?;
            hello(&mut bob)?;

            let barrier = std::sync::Barrier::new(2);
            let (left, right) = std::thread::scope(|scope| {
                let left = scope.spawn(|| {
                    barrier.wait();
                    alice.call::<_, SessionResumed>(Method::SessionEnsure, &SessionEnsure {})
                });
                let right = scope.spawn(|| {
                    barrier.wait();
                    bob.call::<_, SessionResumed>(Method::SessionEnsure, &SessionEnsure {})
                });
                (left.join(), right.join())
            });
            let left = left.map_err(|_| "the left client thread panicked")??;
            let right = right.map_err(|_| "the right client thread panicked")??;

            assert_eq!(
                left.session, right.session,
                "round {round}: two clients that attached together are on two sessions"
            );
            assert_eq!(
                left.last_seq, right.last_seq,
                "round {round}: both clients read the same cursor"
            );
            let listed: SessionListResult = alice.call(Method::SessionList, &SessionList {})?;
            assert_eq!(
                listed.sessions.len(),
                1,
                "round {round}: the daemon holds {} sessions after two attaches",
                listed.sessions.len(),
            );
            assert_eq!(listed.sessions[0].session, left.session);

            acceptor.join().map_err(|_| "the accept thread panicked")?;
            cleanup(&directory);
        }
        Ok(())
    }

    #[test]
    fn an_unknown_session_is_refused_by_name() -> Result<(), Box<dyn Error>> {
        let directory = scratch("unknown-session")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, registry(), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let refused = client.call::<_, SessionResumed>(
            Method::SessionResume,
            &SessionResume {
                session: SessionId::generate(),
            },
        );
        assert_eq!(
            refusal_code(refused)?,
            replen_base::replen_proto::error::Code::UnknownSession
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn the_socket_path_is_read_from_the_configuration() -> Result<(), Box<dyn Error>> {
        // An absolute state_dir, so the assertion needs no home directory and
        // no filesystem: the path is a value the configuration carries.
        let mut layers = Layers::new();
        layers.set("workspace.state_dir", "/var/lib/replen");
        let resolved = resolve(&layers)?;
        assert_eq!(
            socket_path(&resolved, None)?,
            PathBuf::from("/var/lib/replen/run/replen.sock"),
            "the socket lives under the configured state directory"
        );

        // The operator's choice wins over the configuration.
        assert_eq!(
            socket_path(&resolved, Some(Path::new("/run/replen/other.sock")))?,
            PathBuf::from("/run/replen/other.sock")
        );

        // The built-in default is a value in defaults.toml, not a constant in
        // the daemon: change the layer and the path changes.
        let mut moved = Layers::new();
        moved.set("workspace.state_dir", "/srv/replen-state");
        let moved = resolve(&moved)?;
        assert_eq!(
            socket_path(&moved, None)?,
            PathBuf::from("/srv/replen-state/run/replen.sock")
        );
        Ok(())
    }

    #[test]
    fn the_socket_is_reachable_only_by_its_owner() -> Result<(), Box<dyn Error>> {
        // The run directory does not exist yet, so `bind` creates it: that is
        // the production shape, `<state_dir>/run/replen.sock`.
        let directory = scratch("socket-mode")?;
        let socket = socket_in(&directory);
        let listener = bind(&socket)?;

        assert_eq!(
            mode_of(&socket)?,
            0o600,
            "the socket is readable and writable by its owner only: any local \
             user could otherwise connect, create sessions and read the stream"
        );
        let run_dir = socket.parent().ok_or("the socket has no parent")?;
        assert_eq!(
            mode_of(run_dir)?,
            0o700,
            "a 0600 socket in a world-readable directory is still enumerable"
        );

        drop(listener);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_world_writable_run_directory_is_refused_not_re_moded() -> Result<(), Box<dyn Error>> {
        // The dangerous version of the fix: `chmod` whatever the operator
        // pointed at. `--socket /tmp/replen.sock` would then take `/tmp` to 0700,
        // so a shared directory must fail loudly and be left alone.
        let directory = scratch("shared-run-dir")?;
        let run_dir = directory.join("run");
        fs::create_dir_all(&run_dir)?;
        set_mode(&run_dir, 0o777)?;
        let socket = socket_in(&directory);

        let error = bind(&socket)
            .err()
            .ok_or("the shared directory was accepted")?;
        match error {
            ServeError::SharedDirectory { found, .. } => assert_eq!(found, 0o777),
            other => return Err(format!("unexpected refusal: {other}").into()),
        }
        assert_eq!(
            mode_of(&run_dir)?,
            0o777,
            "a directory that is not the daemon's keeps the mode it had"
        );
        assert!(!socket.exists(), "nothing was bound");

        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_pre_existing_loose_run_directory_is_tightened() -> Result<(), Box<dyn Error>> {
        // The ordinary upgrade: a daemon restarted over a `run` directory an
        // older build left at 0755. The operator wants it fixed, not an error.
        let directory = scratch("loose-run-dir")?;
        let run_dir = directory.join("run");
        fs::create_dir_all(&run_dir)?;
        set_mode(&run_dir, 0o755)?;
        let socket = socket_in(&directory);

        let listener = bind(&socket)?;
        assert_eq!(mode_of(&run_dir)?, 0o700, "the run directory was tightened");
        assert_eq!(mode_of(&socket)?, 0o600, "and the socket is owner-only");

        drop(listener);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_symlinked_run_directory_is_refused() -> Result<(), Box<dyn Error>> {
        // `chmod` follows symlinks, so a link where the run directory belongs
        // could redirect the mode change at any target the owner can reach.
        let directory = scratch("symlink-run-dir")?;
        let real = directory.join("elsewhere");
        fs::create_dir_all(&real)?;
        set_mode(&real, 0o700)?;
        std::os::unix::fs::symlink(&real, directory.join("run"))?;
        let socket = socket_in(&directory);

        let error = bind(&socket).err().ok_or("the symlink was accepted")?;
        assert!(
            matches!(error, ServeError::Symlink { .. }),
            "unexpected refusal: {error}"
        );
        assert_eq!(
            mode_of(&real)?,
            0o700,
            "the link target keeps the mode it had"
        );

        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_symlinked_socket_is_refused_and_its_target_is_untouched() -> Result<(), Box<dyn Error>> {
        // `set_permissions` follows a symlink, so the mode change at the end
        // of `restrict_socket` would reach whatever the link names. The
        // refusal has to arrive before that, and the target's mode is the proof:
        // a target left at 0644 was never chmodded to the socket's 0600.
        let directory = scratch("symlink-socket")?;
        let target = directory.join("elsewhere");
        fs::write(&target, b"not a socket")?;
        set_mode(&target, 0o644)?;
        let socket = directory.join("run").join("replen.sock");
        fs::create_dir_all(socket.parent().ok_or("the socket has no parent")?)?;
        std::os::unix::fs::symlink(&target, &socket)?;

        let error = restrict_socket(&socket)
            .err()
            .ok_or("the symlink was accepted")?;
        match &error {
            ServeError::Symlink { path } => {
                assert_eq!(path, &socket, "the refusal names the link it refused");
            }
            other => return Err(format!("unexpected refusal: {other}").into()),
        }
        assert_eq!(
            mode_of(&target)?,
            0o644,
            "the refusal must not chmod the link's target"
        );

        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_socket_path_over_the_kernel_limit_is_refused_by_length() -> Result<(), Box<dyn Error>> {
        // The root is a value, not a fixture: the refusal must arrive before
        // the run directory exists, and the test must never ask the kernel to
        // bind a path that cannot fit. The long segment puts every path under
        // the root over the budget without creating anything.
        let root = Path::new(SOCKET_BASE)
            .join(format!("over-long-{}", std::process::id()))
            .join("x".repeat(SOCKET_LIMIT));
        let socket = socket_in(&root);
        let bytes = socket.as_os_str().len();
        assert!(
            bytes > SOCKET_LIMIT,
            "the test's path is {bytes} bytes, which the kernel would accept, so it proves \
             nothing: {}",
            socket.display()
        );

        let error = bind(&socket)
            .err()
            .ok_or("a path the kernel cannot hold was bound")?;
        match &error {
            ServeError::SocketPathTooLong {
                path,
                bytes: reported,
                limit,
            } => {
                assert_eq!(path, &socket, "the refusal names the path it refused");
                assert_eq!(*reported, bytes, "the refusal names the path's length");
                assert_eq!(*limit, SOCKET_LIMIT, "the refusal names the kernel's limit");
            }
            other => return Err(format!("unexpected refusal: {other}").into()),
        }

        let message = error.to_string();
        assert!(
            message.contains(&socket.display().to_string()),
            "the refusal does not name the path: {message}"
        );
        assert!(
            message.contains(&format!("{bytes} bytes")),
            "the refusal does not name the length: {message}"
        );
        assert!(
            message.contains(&format!("{SOCKET_LIMIT}-byte limit")),
            "the refusal does not name the limit: {message}"
        );
        assert!(
            !message.contains("stale"),
            "an over-long path must not be reported as a stale daemon: {message}"
        );
        assert!(
            !root.exists(),
            "the refusal came after the run directory was created: {}",
            root.display()
        );
        Ok(())
    }

    #[test]
    fn a_socket_path_at_the_kernel_limit_binds() -> Result<(), Box<dyn Error>> {
        // The platform fact is pinned here as well as in the fixture: with the
        // shared constant drifted down, `bind` would still refuse its own
        // "limit + 1" consistently and this test would stay green. The kernel
        // is the authority, `sun_path` is 108 bytes including the NUL, and 107
        // is the last path that binds.
        assert_eq!(
            SOCKET_LIMIT, 107,
            "Linux's sun_path is 108 bytes including the NUL, so a socket path is at most 107"
        );
        let directory = scratch("at-limit")?;
        let prefix = directory.path().as_os_str().len() + 1;
        let socket = directory.join(&"s".repeat(SOCKET_LIMIT - prefix));
        assert_eq!(socket.as_os_str().len(), SOCKET_LIMIT);

        // Exactly the limit must pass: a `>=` where the rule says `>` would
        // refuse the last path the kernel accepts.
        let listener = bind(&socket)?;
        assert!(socket.exists(), "binding creates the socket file");
        drop(listener);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_socket_path_one_byte_over_the_kernel_limit_is_refused() -> Result<(), Box<dyn Error>> {
        let directory = scratch("limit-plus-one")?;
        let prefix = directory.path().as_os_str().len() + 1;
        let socket = directory.join(&"s".repeat(SOCKET_LIMIT - prefix + 1));
        assert_eq!(socket.as_os_str().len(), SOCKET_LIMIT + 1);

        let error = bind(&socket)
            .err()
            .ok_or("a path one byte over the kernel limit was bound")?;
        match &error {
            ServeError::SocketPathTooLong {
                path,
                bytes: reported,
                limit,
            } => {
                assert_eq!(path, &socket, "the refusal names the path it refused");
                assert_eq!(*reported, SOCKET_LIMIT + 1);
                assert_eq!(*limit, SOCKET_LIMIT);
            }
            other => return Err(format!("unexpected refusal: {other}").into()),
        }
        assert!(!socket.exists(), "a refused path is never bound");
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_stale_socket_file_is_replaced_but_a_regular_file_is_not() -> Result<(), Box<dyn Error>> {
        let directory = scratch("stale-socket")?;
        let socket = socket_in(&directory);
        let first = bind(&socket)?;
        drop(first);
        assert!(
            socket.exists(),
            "dropping a listener leaves its socket file"
        );
        let second = bind(&socket)?;
        assert!(
            socket.exists(),
            "the stale socket was replaced by a new bind"
        );

        let not_socket = directory.join("run").join("not-a-socket");
        fs::write(&not_socket, b"keep me")?;
        let refused = bind(&not_socket)
            .err()
            .ok_or("a regular file was accepted")?;
        assert!(matches!(refused, ServeError::Bind { .. }));
        assert_eq!(
            fs::read(&not_socket)?,
            b"keep me",
            "a regular file is untouched"
        );

        drop(second);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_second_daemon_cannot_take_a_live_socket() -> Result<(), Box<dyn Error>> {
        // The companion of the length test: a short path that the kernel
        // refuses for a real reason keeps the Bind variant and its sentence,
        // because the two causes must not be confused.
        let directory = scratch("bind-twice")?;
        let socket = socket_in(&directory);
        let first = bind(&socket)?;
        assert!(socket.exists(), "binding creates the socket file");
        let second = bind(&socket);
        let error = second.err().ok_or("the second bind was expected to fail")?;
        match &error {
            ServeError::Bind { source, .. } => {
                assert_eq!(
                    source.kind(),
                    io::ErrorKind::AddrInUse,
                    "a live socket is refused by the kernel, not unlinked"
                );
            }
            other => return Err(format!("unexpected refusal: {other}").into()),
        }
        assert!(
            error
                .to_string()
                .contains("another daemon may hold it, or the file is stale"),
            "an ordinary bind failure keeps its own sentence: {error}"
        );
        drop(first);
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn one_accept_failure_does_not_end_the_daemon() {
        // `EMFILE`, `ECONNABORTED` and a signal-interrupted accept are all
        // transient: the workspace's daemon must outlive them.
        assert!(accept_recovers(1, io::ErrorKind::Interrupted));
        assert!(accept_recovers(1, io::ErrorKind::ConnectionAborted));
        assert!(accept_recovers(3, io::ErrorKind::Other));
        assert!(
            accept_recovers(
                MAX_CONSECUTIVE_ACCEPT_FAILURES - 1,
                io::ErrorKind::ConnectionAborted
            ),
            "a run shorter than the limit is still retried"
        );
        assert!(
            !accept_recovers(
                MAX_CONSECUTIVE_ACCEPT_FAILURES,
                io::ErrorKind::ConnectionAborted
            ),
            "a listener that fails this many times in a row is broken, not unlucky"
        );
    }

    #[test]
    fn a_marked_daemon_leaves_the_terminal_session() -> Result<(), Box<dyn Error>> {
        // `setsid` cannot be called in this process: it would detach the test
        // runner itself. So the probe runs in a child of the test binary, where
        // the marker can be set without touching this process's environment.
        // The child reports whether its session id is its own pid, which is the
        // definition of a session leader.
        let directory = scratch("detach")?;

        let marked = detach_child(&directory, "marked", DetachMode::Marked)?;
        assert_eq!(marked, "leader", "a daemon the client started must detach");

        let plain = detach_child(&directory, "plain", DetachMode::Unmarked)?;
        assert_eq!(
            plain, "attached",
            "a daemon started by hand keeps the terminal's session, because Ctrl-C is how \
             the person who started it stops it"
        );

        cleanup(&directory);
        Ok(())
    }

    /// Whether the detach probe is started with the client marker set.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DetachMode {
        Marked,
        Unmarked,
    }

    /// Run the detach probe in a child and read its one-word verdict.
    fn detach_child(
        directory: &Path,
        name: &str,
        mode: DetachMode,
    ) -> Result<String, Box<dyn Error>> {
        let report = directory.join(name);
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["--exact", DETACH_PROBE, "--ignored", "--nocapture"])
            .env("REPLEN_DETACH_REPORT", &report);
        if mode == DetachMode::Marked {
            command.env(DETACH_MARKER, "1");
        }
        let output = command.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("1 passed"),
            "the probe did not run, so this proves nothing: {stdout}{stderr}"
        );
        assert!(
            output.status.success(),
            "the detach probe failed: {stdout}{stderr}"
        );
        Ok(fs::read_to_string(&report)?.trim().to_owned())
    }

    #[test]
    #[ignore = "started by a_marked_daemon_leaves_the_terminal_session"]
    fn detach_probe() -> Result<(), Box<dyn Error>> {
        detach_if_started()?;
        let session = nix::unistd::getsid(None)?;
        let pid = nix::unistd::getpid();
        let verdict = if session == pid { "leader" } else { "attached" };
        let report = std::env::var_os("REPLEN_DETACH_REPORT")
            .ok_or("the probe needs REPLEN_DETACH_REPORT")?;
        fs::write(report, verdict)?;
        Ok(())
    }

    /// The name the detach test starts in a child of this binary.
    const DETACH_PROBE: &str = "server::serve::tests::detach_probe";

    #[test]
    fn the_command_line_parses_the_root_and_the_socket() -> Result<(), Box<dyn Error>> {
        let parsed = parse(
            ["--root", "/tmp/ws", "--socket", "/tmp/ws/replen.sock"]
                .into_iter()
                .map(String::from),
        )?;
        assert_eq!(
            parsed,
            Invocation::Serve {
                root: PathBuf::from("/tmp/ws"),
                socket: Some(PathBuf::from("/tmp/ws/replen.sock")),
                web_port: None,
                ask_policy: AskPolicy::Wait,
                trust_record: None,
            }
        );

        let trusted = parse(
            ["--trust-record", "/tmp/trust.toml"]
                .into_iter()
                .map(String::from),
        )?;
        assert!(matches!(
            trusted,
            Invocation::Serve {
                trust_record: Some(record),
                ..
            } if record.as_path() == Path::new("/tmp/trust.toml")
        ));
        assert!(parse(["--trust-record".to_owned()].into_iter()).is_err());

        let headless = parse(["--headless".to_owned()].into_iter())?;
        assert!(matches!(
            headless,
            Invocation::Serve {
                ask_policy: AskPolicy::Headless,
                ..
            }
        ));
        let answered = parse(["--answer".to_owned(), "dev".to_owned()].into_iter())?;
        assert!(matches!(
            answered,
            Invocation::Serve {
                ask_policy: AskPolicy::Operator(text),
                ..
            } if text == "dev"
        ));
        assert!(parse(["--answer".to_owned()].into_iter()).is_err());

        assert_eq!(parse(["--help".to_owned()].into_iter())?, Invocation::Help);
        assert!(parse(["--nope".to_owned()].into_iter()).is_err());
        assert!(parse(["--socket".to_owned()].into_iter()).is_err());
        Ok(())
    }

    #[test]
    fn a_malformed_frame_does_not_take_the_daemon_down() -> Result<(), Box<dyn Error>> {
        let directory = scratch("malformed")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, registry(), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        client.send_text("not json at all")?;
        let refusal = match client.read_message()? {
            Message::Response(response) => match response.outcome {
                Err(error) => error.data,
                Ok(value) => return Err(format!("expected a refusal, got {value}").into()),
            },
            other => return Err(format!("expected a refusal, got {other:?}").into()),
        };
        assert_eq!(
            refusal.code,
            replen_base::replen_proto::error::Code::MalformedFrame
        );
        // The connection is still usable, so one bad line cost one refusal.
        let listed: SessionListResult = client.call(Method::SessionList, &SessionList {})?;
        assert_eq!(
            listed.sessions,
            [] as [replen_base::replen_proto::method::SessionSummary; 0]
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    // ------------------------------------------------------ configuration

    /// Write one configuration file under the workspace's `<marker>` directory.
    fn settings_file(root: &Path, name: &str, text: &str) -> Result<(), io::Error> {
        fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        fs::write(root.join(WORKSPACE_MARKER).join(name), text)
    }

    /// A registry over one workspace layer, and no host global layer.
    ///
    /// `config_registry` discovers `~/.config/replen`, so a test's starting value
    /// would depend on the machine it runs on. The permission tests start from
    /// the built-in defaults, so they name the one layer they write.
    fn workspace_registry(root: &Path) -> Arc<dyn Backend> {
        registry_with_layers(
            root,
            Layers::new().with_workspace(root.join(WORKSPACE_MARKER)),
        )
    }

    /// `config.explain` over the socket, as the settings pane asks it.
    fn explain(client: &mut SocketClient, key: &str) -> Result<ConfigExplanation, ClientError> {
        client.call(
            Method::ConfigExplain,
            &ConfigExplain {
                key: key.to_owned(),
            },
        )
    }

    /// `config.set` over the socket, as the settings pane saves it.
    fn set(
        client: &mut SocketClient,
        key: &str,
        value: ConfigValue,
        hash: Option<&str>,
    ) -> Result<ConfigSetResult, ClientError> {
        client.call(
            Method::ConfigSet,
            &ConfigSet {
                key: key.to_owned(),
                value,
                layer: ConfigLayer::Workspace,
                hash: hash.map(str::to_owned),
            },
        )
    }

    /// `permissions.explain` over the socket, as `/permissions` asks it.
    fn permissions(
        client: &mut SocketClient,
        action: &str,
        resource: &str,
    ) -> Result<PermissionExplanation, ClientError> {
        client.call(
            Method::PermissionsExplain,
            &PermissionsExplain {
                action: action.to_owned(),
                resource: resource.to_owned(),
            },
        )
    }

    #[test]
    fn config_set_changes_one_line_and_the_next_explain_reads_it() -> Result<(), Box<dyn Error>> {
        let directory = scratch("config-set-write")?;
        let before = "\
# The git table.
# This comment is documentation, not decoration.

[git]
history = \"merge\"
";
        settings_file(&directory, "git.toml", before)?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let explained = explain(&mut client, "git.history")?;
        assert_eq!(explained.value, "merge");
        assert!(
            !explained.overrides_workspace,
            "a workspace file is not above the workspace layer, whatever its path is called"
        );
        let hash = explained.hash.ok_or("a workspace file has no hash")?;

        let written = set(
            &mut client,
            "git.history",
            ConfigValue::Text("rebase".to_owned()),
            Some(&hash),
        )?;
        assert_eq!(written.key, "git.history");
        assert_eq!(written.value, "rebase");
        assert!(
            written
                .path
                .ends_with(&format!("{WORKSPACE_MARKER}/git.toml")),
            "the result names the file that changed: {}",
            written.path
        );
        assert_ne!(written.hash, hash, "the file hash moved with the write");
        assert!(
            written
                .layer
                .contains(&format!("{WORKSPACE_MARKER}/git.toml")),
            "the layer that now sets it is the workspace file: {}",
            written.layer
        );

        let after = fs::read_to_string(directory.join(WORKSPACE_MARKER).join("git.toml"))?;
        assert_eq!(
            after.lines().filter(|line| line.starts_with('#')).count(),
            2,
            "the comment block survived: {after}"
        );
        assert!(after.contains("history = \"rebase\""), "{after}");
        assert_eq!(
            before.lines().count(),
            after.lines().count(),
            "a replacement changes one line, not the file's shape"
        );

        // The next call resolves the file on disk: no cached effective value.
        let explained = explain(&mut client, "git.history")?;
        assert_eq!(explained.value, "rebase");
        assert_eq!(explained.hash.as_deref(), Some(written.hash.as_str()));

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    /// A routing question at the weight `/model` asks it: the role form of
    /// `models.explain`, which is the router's own report.
    fn route(
        client: &mut SocketClient,
        role: &str,
        size: u8,
    ) -> Result<ModelsExplainResult, ClientError> {
        client.call(
            Method::ModelsExplain,
            &ModelsExplain {
                role: Some(role.to_owned()),
                size: Some(size),
                entry: None,
            },
        )
    }

    #[test]
    fn config_set_of_the_role_choice_changes_the_model_the_daemon_routes_next()
    -> Result<(), Box<dyn Error>> {
        // The `/model <name>` switch: `config.set` writes
        // `routing.roles.implementation`, the key the router reads for the
        // role's choice. The proof is the daemon's own routing report before
        // and after, not a local value the client kept.
        let directory = scratch("model-switch-route")?;
        settings_file(
            &directory,
            "workspace.toml",
            "[providers.catalog.mock]\nkind = \"mock\"\n\n\
             [routing]\napproved = [\"mock\"]\n\n\
             [routing.roles]\nimplementation = [\"flash\"]\n\n\
             [routing.models.flash]\nprovider = \"mock\"\nmodel = \"flash-1\"\n\
             context = 131072\ncost = \"low\"\nlanguages = [\"rust\"]\n\
             vision = false\nmax_size = 4\n\n\
             [routing.models.opus]\nprovider = \"mock\"\nmodel = \"opus-1\"\n\
             context = 131072\ncost = \"high\"\nlanguages = [\"rust\"]\n\
             vision = false\nmax_size = 6\n",
        )?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        // Before: the router chooses the configured first model.
        let before = route(&mut client, "implementation", 2)?;
        assert!(before.chosen, "the role has a route before the switch");
        assert_eq!(before.size, Some(2), "the answer echoes the weight asked");
        assert!(
            before.report.contains("mock/flash-1"),
            "before the switch the daemon reports flash: {}",
            before.report
        );

        // Write the choice the way `/model <name>` does: the session layer's
        // role list, with the hash `config.explain` answered for that key.
        let explained = explain(&mut client, "routing.roles.implementation")?;
        assert_eq!(explained.value, "[flash]");
        let hash = explained.hash.ok_or("the role key has no hash")?;
        let written = set(
            &mut client,
            "routing.roles.implementation",
            ConfigValue::List(vec!["opus".to_owned()]),
            Some(&hash),
        )?;
        assert_eq!(written.key, "routing.roles.implementation");
        assert_eq!(written.value, "[opus]");

        // After: the next routing question the daemon answers names the new
        // model. This is the daemon reading its own layers, not the value the
        // client sent back.
        let after = route(&mut client, "implementation", 2)?;
        assert!(after.chosen, "the switched role still has a route");
        assert!(
            after.report.contains("mock/opus-1"),
            "after the switch the daemon reports opus: {}",
            after.report
        );
        assert!(
            !after.report.contains("mock/flash-1"),
            "the old model is still on the route: {}",
            after.report
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_refuses_a_stale_hash_and_leaves_the_file_unchanged() -> Result<(), Box<dyn Error>>
    {
        let directory = scratch("config-set-stale")?;
        settings_file(&directory, "git.toml", "[git]\nhistory = \"merge\"\n")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let stale = explain(&mut client, "git.history")?.hash.ok_or("no hash")?;
        set(
            &mut client,
            "git.history",
            ConfigValue::Text("rebase".to_owned()),
            Some(&stale),
        )?;
        let after_first = fs::read_to_string(directory.join(WORKSPACE_MARKER).join("git.toml"))?;

        // A second client that read the same hash is told the file moved, and
        // the first client's value is still there.
        let refused = set(
            &mut client,
            "git.history",
            ConfigValue::Text("squash".to_owned()),
            Some(&stale),
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("changed since it was read"),
                    "the daemon's own words say why: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a stale hash was accepted".into()),
        }
        assert_eq!(
            fs::read_to_string(directory.join(WORKSPACE_MARKER).join("git.toml"))?,
            after_first,
            "a refused write changes nothing"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_refuses_a_credential_key_by_name() -> Result<(), Box<dyn Error>> {
        let directory = scratch("config-set-credential")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        // No explain first: the refusal must not need the key to exist, and it
        // must not read or create a layer file to say no.
        let refused = set(
            &mut client,
            "providers.catalog.groq.api_key",
            ConfigValue::Text("sk-not-a-setting".to_owned()),
            None,
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("providers.catalog.groq.api_key"),
                    "the refusal names the key: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("replen auth set"),
                    "the refusal says where a credential goes: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a credential key was accepted".into()),
        }
        assert!(
            !directory.join(WORKSPACE_MARKER).exists(),
            "a refused credential write creates nothing"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_refuses_a_startup_only_key_and_names_the_restart() -> Result<(), Box<dyn Error>> {
        let directory = scratch("config-set-startup")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let refused = set(
            &mut client,
            "workspace.state_dir",
            ConfigValue::Text("/var/lib/other".to_owned()),
            None,
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("restart"),
                    "a setting that needs a restart says so: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("workspace.state_dir"),
                    "{}",
                    refusal.message
                );
                assert!(
                    refusal
                        .message
                        .contains("`replen config set workspace.state_dir <value>`"),
                    "the sentence names the CLI verb that writes it: {}",
                    refusal.message
                );
                assert!(
                    !refusal.message.contains(":  "),
                    "the sentence has the artifact of a missing line continuation: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a startup-only key was accepted".into()),
        }
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_never_touches_the_project_layer_or_the_credentials_file()
    -> Result<(), Box<dyn Error>> {
        let directory = scratch("config-set-layers")?;
        let global = directory.join("global");
        let project = directory
            .join(WORKSPACE_MARKER)
            .join("projects")
            .join("demo");
        fs::create_dir_all(&global)?;
        fs::create_dir_all(&project)?;
        settings_file(&directory, "git.toml", "[git]\nhistory = \"merge\"\n")?;
        fs::write(project.join("git.toml"), "[git]\nhistory = \"squash\"\n")?;
        let credential = global.join("credentials.toml");
        fs::write(&credential, "[groq]\nkey = \"sk-not-a-setting\"\n")?;
        fs::set_permissions(&credential, fs::Permissions::from_mode(0o600))?;
        let credential_before = fs::read(&credential)?;
        let credential_mode = fs::metadata(&credential)?.permissions().mode() & 0o777;
        let credential_mtime = fs::metadata(&credential)?.modified()?;
        let project_before = fs::read(project.join("git.toml"))?;

        let layers = Layers::new()
            .with_global(&global)
            .with_workspace(directory.join(WORKSPACE_MARKER))
            .with_project(&project);
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, registry_with_layers(&directory, layers), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        // The effective value is the project layer's, and the write creates a
        // workspace definition that the project still overrides.
        let explained = explain(&mut client, "git.history")?;
        assert!(
            explained.layer.contains("projects"),
            "the fixture's effective layer is the project: {}",
            explained.layer
        );
        assert!(
            explained.overrides_workspace,
            "the project layer is above the workspace, so a save would be shadowed"
        );
        let written = set(
            &mut client,
            "git.history",
            ConfigValue::Text("rebase".to_owned()),
            explained.hash.as_deref(),
        )?;
        assert!(
            written
                .path
                .ends_with(&format!("{WORKSPACE_MARKER}/git.toml")),
            "the write lands in the workspace layer: {}",
            written.path
        );
        assert!(
            written.layer.contains("projects"),
            "the project layer still wins, and the result says so: {}",
            written.layer
        );
        assert!(
            written.overrides_workspace,
            "the pane is told the written value is still shadowed"
        );
        assert_eq!(
            fs::read(project.join("git.toml"))?,
            project_before,
            "the project layer is not a client write target"
        );
        assert_eq!(
            fs::read(&credential)?,
            credential_before,
            "the credentials file's bytes are untouched"
        );
        assert_eq!(
            fs::metadata(&credential)?.permissions().mode() & 0o777,
            credential_mode
        );
        assert_eq!(fs::metadata(&credential)?.modified()?, credential_mtime);

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_changes_what_the_same_key_explains_on_the_next_call() -> Result<(), Box<dyn Error>>
    {
        let directory = scratch("config-set-mode")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let before = explain(&mut client, "permissions.mode")?;
        assert_eq!(before.value, "allow");
        let written = set(
            &mut client,
            "permissions.mode",
            ConfigValue::Text("deny".to_owned()),
            before.hash.as_deref(),
        )?;
        assert_eq!(written.value, "deny");
        let after = explain(&mut client, "permissions.mode")?;
        assert_eq!(
            after.value, "deny",
            "the same resolved value the pane wrote is what explain reads"
        );
        assert!(
            after.layer.contains(&format!("{WORKSPACE_MARKER}/")),
            "the value now comes from the workspace layer: {}",
            after.layer
        );
        assert_eq!(
            after.overrode.first().map(|setting| setting.value.as_str()),
            Some("allow"),
            "the explanation names the value it overrode"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_permissions_mode_changes_what_the_next_permissions_explain_answers()
    -> Result<(), Box<dyn Error>> {
        // The coordinator's flow, and the one ADR-0012 decision 5 makes
        // testable: a write through the pane's own method is visible to the
        // broker on the next call. Before the write the class default answers
        // a read (`allow`); after it the written mode answers `deny`, and the
        // rule the mode produced is the one named.
        let directory = scratch("permissions-mode")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let before = permissions(&mut client, "fs.read", "notes.md")?;
        assert_eq!(
            before.decision,
            ProtocolDecision::Allow,
            "no `[permissions]` table is written, so the read class default answers"
        );
        assert_eq!(before.rule, None, "the class default is not a rule");

        let explained = explain(&mut client, "permissions.mode")?;
        assert_eq!(
            explained.value, "allow",
            "the built-in value is the value a write would set"
        );
        let written = set(
            &mut client,
            "permissions.mode",
            ConfigValue::Text("deny".to_owned()),
            explained.hash.as_deref(),
        )?;
        assert_eq!(written.value, "deny");
        assert!(
            written
                .path
                .ends_with(&format!("{WORKSPACE_MARKER}/permissions.toml")),
            "the pane writes the workspace's permission file: {}",
            written.path
        );

        let after = permissions(&mut client, "fs.read", "notes.md")?;
        assert_eq!(
            after.decision,
            ProtocolDecision::Deny,
            "the write is visible on the next call: {after:?}"
        );
        let rule = after.rule.as_deref().ok_or("the mode is a rule")?;
        assert!(
            rule.contains("fs.read") && rule.contains("deny"),
            "the rule names the action and the decision: {rule}"
        );
        assert_eq!(
            after.scope.as_deref(),
            Some("workspace"),
            "the rule came from the layer the pane wrote"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_permissions_deny_names_the_rule_and_its_layer() -> Result<(), Box<dyn Error>> {
        // The pane's three rows round-trip on the wire that carries them: a
        // rule written with `config.set` is the rule `permissions.explain`
        // names, with the layer it came from. The allow row is the rule that
        // answers every path the deny row does not name, so a daemon that
        // ignored `permissions.deny` would answer the blocked path with the
        // allow row and this test would read `allow` where it asserts `deny`.
        let directory = scratch("permissions-deny")?;
        settings_file(
            &directory,
            "permissions.toml",
            "[permissions]\nallow = [\"fs.write:**\"]\n",
        )?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let explained = explain(&mut client, "permissions.deny")?;
        set(
            &mut client,
            "permissions.deny",
            ConfigValue::List(vec!["fs.write:blocked/**".to_owned()]),
            explained.hash.as_deref(),
        )?;

        let denied = permissions(&mut client, "fs.write", "blocked/report.md")?;
        assert_eq!(denied.decision, ProtocolDecision::Deny);
        let rule = denied.rule.as_deref().ok_or("the deny rule is named")?;
        assert!(
            rule.contains("fs.write") && rule.contains("blocked/**") && rule.contains("deny"),
            "the rule names the action, the pattern and the decision: {rule}"
        );
        assert_eq!(
            denied.scope.as_deref(),
            Some("workspace"),
            "the rule came from the workspace layer"
        );

        // A path outside the deny pattern is still allowed by the allow row:
        // the write changed the one rule it named, not the table.
        let allowed = permissions(&mut client, "fs.write", "src/main.rs")?;
        assert_eq!(allowed.decision, ProtocolDecision::Allow);
        assert!(
            allowed
                .rule
                .as_deref()
                .is_some_and(|rule| rule.contains("fs.write allow") && rule.contains("**")),
            "the allow row is the rule that answers elsewhere: {allowed:?}"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_permissions_refuses_a_stale_hash_and_leaves_the_rule_alone()
    -> Result<(), Box<dyn Error>> {
        // The hash precondition is per file, not per key: two permission rows
        // live in one `permissions.toml`, so a client that read before another
        // wrote cannot clobber the second write with a stale hash.
        let directory = scratch("permissions-stale")?;
        settings_file(
            &directory,
            "permissions.toml",
            "[permissions]\nallow = [\"fs.write:**\"]\n",
        )?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let stale = explain(&mut client, "permissions.deny")?
            .hash
            .ok_or("no hash")?;
        set(
            &mut client,
            "permissions.deny",
            ConfigValue::List(vec!["fs.write:blocked/**".to_owned()]),
            Some(&stale),
        )?;
        let after_first =
            fs::read_to_string(directory.join(WORKSPACE_MARKER).join("permissions.toml"))?;

        let refused = set(
            &mut client,
            "permissions.allow",
            ConfigValue::List(vec!["fs.write:src/**".to_owned()]),
            Some(&stale),
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("changed since it was read"),
                    "the daemon's own words say why: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a stale hash was accepted".into()),
        }
        assert_eq!(
            fs::read_to_string(directory.join(WORKSPACE_MARKER).join("permissions.toml"))?,
            after_first,
            "a refused write changes nothing"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_lets_the_narrower_rule_win_not_the_restrictive_one()
    -> Result<(), Box<dyn Error>> {
        // The broker orders two rules inside a scope by containment, not by
        // which decision is stricter: an exact allow beats a broader deny.
        // A daemon that re-derived precedence with "deny wins" would answer
        // deny here, so this test is what says `permissions.explain` asked the
        // broker instead of formatting a second opinion.
        let directory = scratch("permissions-containment")?;
        settings_file(
            &directory,
            "permissions.toml",
            "[permissions]\nallow = [\"fs.write:blocked/ok.txt\"]\ndeny = [\"fs.write:blocked/**\"]\n",
        )?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let exact = permissions(&mut client, "fs.write", "blocked/ok.txt")?;
        assert_eq!(
            exact.decision,
            ProtocolDecision::Allow,
            "the exact allow governs a strict subset of the deny glob: {exact:?}"
        );
        assert!(
            exact
                .rule
                .as_deref()
                .is_some_and(|rule| rule.contains("blocked/ok.txt")),
            "the narrower rule is the one named: {exact:?}"
        );

        let sibling = permissions(&mut client, "fs.write", "blocked/other.txt")?;
        assert_eq!(sibling.decision, ProtocolDecision::Deny);
        assert!(
            sibling
                .rule
                .as_deref()
                .is_some_and(|rule| rule.contains("blocked/**")),
            "the broader deny answers what the exact allow does not cover: {sibling:?}"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_permissions_refuses_a_rule_that_can_never_match() -> Result<(), Box<dyn Error>> {
        // The write path validates with the same grammar the broker consumes,
        // so `set` does not report success for a rule the next explain refuses.
        // Nothing is written for a dead entry, and the live one goes through.
        let directory = scratch("config-set-dead-rule")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let refused = set(
            &mut client,
            "permissions.allow",
            ConfigValue::List(vec!["fs.write:../escape".to_owned()]),
            None,
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                println!(
                    "config.set dead rule: {}: {}",
                    refusal.code.text(),
                    refusal.message
                );
                assert!(
                    refusal.message.contains("fs.write:../escape"),
                    "the refusal names the entry: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("`..` component"),
                    "the refusal says why: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a dead rule was written".into()),
        }
        assert!(
            !directory
                .join(WORKSPACE_MARKER)
                .join("permissions.toml")
                .exists(),
            "a refused rule creates no file"
        );

        let written = set(
            &mut client,
            "permissions.allow",
            ConfigValue::List(vec!["fs.write:.git/**".to_owned()]),
            None,
        )?;
        assert_eq!(written.value, "[fs.write:.git/**]");

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_meets_every_layer_instead_of_letting_a_narrower_one_widen_it()
    -> Result<(), Box<dyn Error>> {
        // One daemon per case: the layer set is fixed when the registry is
        // built. The permission decision is the meet of every layer's own
        // table, so a narrower layer can restrict and never widen. A daemon
        // that consumed only the effective (highest) value would answer allow,
        // ask and ask for the first three cases.
        fn frame(
            global: &str,
            workspace: &str,
            action: &str,
            resource: &str,
        ) -> Result<PermissionExplanation, Box<dyn Error>> {
            let directory = scratch("permissions-layers")?;
            let global_dir = directory.join("global");
            fs::create_dir_all(&global_dir)?;
            fs::write(global_dir.join("permissions.toml"), global)?;
            settings_file(&directory, "permissions.toml", workspace)?;
            let layers = Layers::new()
                .with_global(&global_dir)
                .with_workspace(directory.join(WORKSPACE_MARKER));
            let socket = socket_in(&directory);
            let acceptor = listen(&socket, registry_with_layers(&directory, layers), 1)?;
            let mut client = connect(&socket)?;
            hello(&mut client)?;
            let answer = permissions(&mut client, action, resource)?;
            acceptor.join().map_err(|_| "the accept thread panicked")?;
            cleanup(&directory);
            Ok(answer)
        }

        let widened = frame(
            "[permissions]\nmode = \"deny\"\n",
            "[permissions]\nmode = \"allow\"\n",
            "fs.read",
            "notes.md",
        )?;
        println!("global deny + workspace allow: {widened:?}");
        assert_eq!(
            widened.decision,
            ProtocolDecision::Deny,
            "a workspace allow cannot lift a global deny: {widened:?}"
        );
        assert_eq!(
            widened.scope.as_deref(),
            Some("global"),
            "the global rule is the one that answers"
        );

        let lifted = frame(
            "[permissions]\ndeny = [\"fs.write:secret/**\"]\n",
            "[permissions]\ndeny = []\n",
            "fs.write",
            "secret/key.txt",
        )?;
        println!("global deny-list + workspace empty: {lifted:?}");
        assert_eq!(
            lifted.decision,
            ProtocolDecision::Deny,
            "an empty workspace list cannot lift a global deny: {lifted:?}"
        );
        assert_eq!(lifted.scope.as_deref(), Some("global"));

        let narrowed = frame(
            "[permissions]\nallow = [\"fs.write:src/**\"]\n",
            "[permissions]\ndeny = [\"fs.write:src/**\"]\n",
            "fs.write",
            "src/main.rs",
        )?;
        println!("workspace deny over global allow: {narrowed:?}");
        assert_eq!(
            narrowed.decision,
            ProtocolDecision::Deny,
            "a workspace deny narrows a global allow: {narrowed:?}"
        );
        assert_eq!(
            narrowed.scope.as_deref(),
            Some("workspace"),
            "the narrower rule is the one that answers"
        );

        Ok(())
    }

    #[test]
    fn permissions_explain_echoes_a_malformed_request_and_says_why() -> Result<(), Box<dyn Error>> {
        // The request did not parse, so the broker denies it before any rule is
        // read and no class default answers. The frame still says what it was
        // asked - the action and the resource as they arrived - and carries the
        // broker's refusal, so the pane can draw more than a bare decision.
        let directory = scratch("permissions-malformed")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let answer = permissions(&mut client, "fs.write", "../escape")?;
        println!("malformed resource: {answer:?}");
        assert_eq!(answer.decision, ProtocolDecision::Deny);
        assert_eq!(answer.rule, None);
        assert_eq!(answer.scope, None);
        assert_eq!(answer.action, "fs.write", "the action is echoed");
        assert_eq!(answer.resource, "../escape", "the resource is echoed");
        assert_eq!(
            answer.authority, None,
            "a parse refusal is not an authority"
        );
        let refusal = answer
            .refusal
            .as_deref()
            .ok_or("a malformed request carries the broker's refusal")?;
        assert!(
            refusal.contains("`..`"),
            "the refusal says what the parser refused: {refusal}"
        );
        assert!(
            refusal.contains("path.invalid"),
            "the refusal carries its stable code: {refusal}"
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_echoes_a_valid_action_with_an_impossible_resource()
    -> Result<(), Box<dyn Error>> {
        // The action is in the closed set and the resource cannot be: an
        // absolute path outside the broker's root. The answer names both as
        // they were asked, denies, and says why, rather than reading as a rule
        // that refused a request it never saw.
        let directory = scratch("permissions-impossible")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let answer = permissions(&mut client, "fs.read", "/etc/passwd")?;
        println!("impossible resource: {answer:?}");
        assert_eq!(answer.decision, ProtocolDecision::Deny);
        assert_eq!(answer.rule, None);
        assert_eq!(answer.scope, None);
        assert_eq!(answer.action, "fs.read");
        assert_eq!(answer.resource, "/etc/passwd");
        assert_eq!(answer.authority, None, "an escape is not an authority");
        let refusal = answer
            .refusal
            .as_deref()
            .ok_or("an impossible resource carries the broker's refusal")?;
        assert!(
            refusal.contains("resolves outside the workspace root"),
            "the refusal says why: {refusal}"
        );
        assert!(
            refusal.contains("path.outside_workspace"),
            "the refusal carries its stable code: {refusal}"
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_echoes_the_spelled_resource_of_a_parsed_request()
    -> Result<(), Box<dyn Error>> {
        // The broker normalizes `./notes.md` to `notes.md` and `.` to the root;
        // the frame echoes the request params instead, so the line names the
        // question the person asked rather than the broker's match text.
        let directory = scratch("permissions-spelled")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        for resource in ["./notes.md", "."] {
            let answer = permissions(&mut client, "fs.read", resource)?;
            println!("spelled resource {resource:?}: {answer:?}");
            assert_eq!(answer.decision, ProtocolDecision::Allow);
            assert_eq!(answer.rule, None);
            assert_eq!(answer.scope, None);
            assert_eq!(answer.action, "fs.read");
            assert_eq!(answer.resource, resource);
            assert_eq!(answer.refusal, None);
            assert_eq!(answer.authority, None);
        }
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_carries_the_authority_of_a_human_only_action()
    -> Result<(), Box<dyn Error>> {
        // This daemon's broker is the agent's: plan.write is refused to it
        // before a rule is read, and the frame carries the sentence rather
        // than reading as a class default.
        let directory = scratch("permissions-authority")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let answer = permissions(&mut client, "plan.write", "demo")?;
        println!("human-only action: {answer:?}");
        assert_eq!(answer.decision, ProtocolDecision::Deny);
        assert_eq!(answer.rule, None);
        assert_eq!(answer.scope, None);
        assert_eq!(answer.action, "plan.write");
        assert_eq!(answer.resource, "demo");
        assert_eq!(answer.refusal, None);
        assert_eq!(
            answer.authority.as_deref(),
            Some("only a human may perform this action")
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_refuses_a_rule_that_can_never_match() -> Result<(), Box<dyn Error>> {
        // The rule is in the file and the consumer refuses it by name: a
        // pattern no path request can contain is a permission nobody meant, and
        // leaving it in the policy would hide that until a request failed.
        let directory = scratch("permissions-dead-rule")?;
        settings_file(
            &directory,
            "permissions.toml",
            "[permissions]\nallow = [\"fs.write:../escape\"]\n",
        )?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, workspace_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let refused = permissions(&mut client, "fs.write", "notes.md");
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                println!(
                    "dead rule refusal: {}: {}",
                    refusal.code.text(),
                    refusal.message
                );
                assert!(
                    refusal.message.contains("fs.write:../escape"),
                    "the refusal names the entry: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("`..` component"),
                    "the refusal says why: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a dead rule was accepted".into()),
        }
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn permissions_explain_does_not_read_the_credentials_file() -> Result<(), Box<dyn Error>> {
        // P1.22's report: before `GLOBAL_FOREIGN`, a machine with a stored
        // credential failed every config explain with an unknown key. The
        // explain now answers from the same resolver, so the regression test
        // has to run through it: the table resolves, and neither frame carries
        // the value or the table name the credentials file holds.
        let directory = scratch("permissions-credentials")?;
        let global = directory.join("global");
        fs::create_dir_all(&global)?;
        let sentinel = "sk-live-not-a-setting-9f3";
        fs::write(
            global.join("credentials.toml"),
            format!("[groq]\nkey = \"{sentinel}\"\n"),
        )?;
        settings_file(
            &directory,
            "permissions.toml",
            "[permissions]\ndeny = [\"fs.write:secret/**\"]\n",
        )?;
        let layers = Layers::new()
            .with_global(&global)
            .with_workspace(directory.join(WORKSPACE_MARKER));
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, registry_with_layers(&directory, layers), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let mode = explain(&mut client, "permissions.mode")?;
        assert_eq!(
            mode.value, "allow",
            "a workspace with a credentials file still resolves its configuration"
        );
        let denied = permissions(&mut client, "fs.write", "secret/token.txt")?;
        assert_eq!(denied.decision, ProtocolDecision::Deny);
        let frame = replen_base::replen_proto::serde_json::to_string(&denied)?;
        assert!(
            !frame.contains(sentinel),
            "the credential value leaked: {frame}"
        );
        assert!(
            !frame.contains("groq"),
            "the credential table name leaked: {frame}"
        );

        // The credentials table is not a setting, so it is refused as unknown
        // rather than read: the refusal does not quote what it holds.
        let refused = explain(&mut client, "groq.key");
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    !refusal.message.contains(sentinel),
                    "the refusal quoted the credential: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a credential table was read as a setting".into()),
        }

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_creates_an_absent_open_map_child_after_explaining_it()
    -> Result<(), Box<dyn Error>> {
        // The settings pane's `+ add a key` row. `providers.catalog.groq.kind`
        // names a key no layer sets, and before this path the daemon refused
        // `config.explain` for it while `config.set` accepted the same key: the
        // pane's last row could not begin. This walks the wire that row walks,
        // over the daemon's own socket.
        let directory = scratch("config-set-add")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let explained = explain(&mut client, "providers.catalog.groq.kind")?;
        assert_eq!(explained.key, "providers.catalog.groq.kind");
        assert_eq!(explained.value, "unset", "no layer sets the key yet");
        assert!(
            explained
                .layer
                .ends_with(&format!("{WORKSPACE_MARKER}/providers.toml")),
            "the file a write would create it in: {}",
            explained.layer
        );
        assert_eq!(
            explained.hash, None,
            "the file does not exist, so the precondition is `no file`"
        );
        assert!(
            !explained.overrides_workspace,
            "the file a write would target is the workspace layer"
        );

        // The row saves what the person typed, with the hash the explanation
        // gave it (none), and the daemon creates the entry.
        let written = set(
            &mut client,
            "providers.catalog.groq.kind",
            ConfigValue::Text("openai".to_owned()),
            explained.hash.as_deref(),
        )?;
        assert_eq!(written.value, "openai");
        assert!(
            written
                .path
                .ends_with(&format!("{WORKSPACE_MARKER}/providers.toml")),
            "{}",
            written.path
        );
        let text = fs::read_to_string(directory.join(WORKSPACE_MARKER).join("providers.toml"))?;
        assert!(text.contains("[providers.catalog.groq]"), "{text}");
        assert!(text.contains("kind = \"openai\""), "{text}");

        // The next open explains the key with the file's value and hash, so a
        // second edit is an ordinary conflict-checked write.
        let again = explain(&mut client, "providers.catalog.groq.kind")?;
        assert_eq!(again.value, "openai");
        assert_eq!(again.hash.as_deref(), Some(written.hash.as_str()));

        // The fallback is only for open-map children: a typo stays unknown.
        let refused = client.call::<_, ConfigExplanation>(
            Method::ConfigExplain,
            &ConfigExplain {
                key: "git.histroy".to_owned(),
            },
        );
        match refused.err() {
            Some(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("not a configuration key"),
                    "{}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains("git.history"),
                    "the suggestion is still offered: {}",
                    refusal.message
                );
            }
            Some(other) => return Err(format!("unexpected: {other}").into()),
            None => return Err("a typo was explained as an editable key".into()),
        }

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_does_not_treat_a_projects_path_as_a_project_layer() -> Result<(), Box<dyn Error>>
    {
        // The false positive the pane had: a workspace at
        // `/home/me/projects/ws` contains `/projects/`, so inferring the layer
        // from the path marked its own workspace file as a project layer. The
        // daemon answers from the layer set it resolved.
        let directory = scratch("config-set-projects-path")?;
        let root = directory.join("projects").join("ws");
        fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        fs::write(
            root.join(WORKSPACE_MARKER).join("git.toml"),
            "[git]\nhistory = \"rebase\"\n",
        )?;
        let layers = Layers::new().with_workspace(root.join(WORKSPACE_MARKER));
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, registry_with_layers(&root, layers), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;

        let explained = explain(&mut client, "git.history")?;
        assert_eq!(explained.value, "rebase");
        assert!(
            explained.layer.contains("/projects/"),
            "the fixture's workspace path carries the word: {}",
            explained.layer
        );
        assert!(
            !explained.overrides_workspace,
            "the layer being edited is the workspace, not a project layer"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn config_set_two_clients_with_one_hash_leave_the_second_with_a_reason()
    -> Result<(), Box<dyn Error>> {
        let directory = scratch("config-set-race")?;
        settings_file(&directory, "git.toml", "[git]\nhistory = \"merge\"\n")?;
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, config_registry(&directory), 2)?;
        let mut first = connect(&socket)?;
        let mut second = connect(&socket)?;
        hello(&mut first)?;
        hello(&mut second)?;

        // Both read the file before either writes: the exact case the hash is
        // for. Only one value survives, and the other client is told.
        let hash = explain(&mut first, "git.history")?.hash.ok_or("no hash")?;
        let same = explain(&mut second, "git.history")?.hash.ok_or("no hash")?;
        assert_eq!(hash, same);
        let winner = set(
            &mut first,
            "git.history",
            ConfigValue::Text("rebase".to_owned()),
            Some(&hash),
        )?;
        let refused = set(
            &mut second,
            "git.history",
            ConfigValue::Text("squash".to_owned()),
            Some(&same),
        );
        match refused {
            Err(ClientError::Refusal(refusal)) => {
                assert!(
                    refusal.message.contains("git.history"),
                    "the refusal names the key: {}",
                    refusal.message
                );
                assert!(
                    refusal.message.contains(&winner.hash),
                    "the refusal names the hash the winner wrote ({}): {}",
                    winner.hash,
                    refusal.message
                );
                assert!(
                    refusal.message.contains("changed since it was read"),
                    "the refusal says what happened: {}",
                    refusal.message
                );
            }
            other => {
                return Err(format!("the second writer must learn why: {other:?}").into());
            }
        }
        let text = fs::read_to_string(directory.join(WORKSPACE_MARKER).join("git.toml"))?;
        assert_eq!(
            text.matches("history =").count(),
            1,
            "one definition remains: {text}"
        );
        assert!(
            text.contains("\"rebase\""),
            "the first write survived: {text}"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_headless_serve_refuses_an_untrusted_checkout_before_binding() -> Result<(), Box<dyn Error>>
    {
        let directory = scratch("serve-trust")?;
        let root = directory.join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER).join("workflows"))?;
        fs::write(
            root.join(WORKSPACE_MARKER).join("workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let record = scratch("serve-trust-record")?;
        let trust = record.join("trust.toml");
        let error = start_with_trust(&root, None, Some(&trust), AskPolicy::Wait, None)
            .err()
            .ok_or("a headless serve must refuse an untrusted checkout")?;
        match &error {
            ServeError::Untrusted { refusal } => {
                let rendered = refusal.to_string();
                assert!(
                    rendered.contains("workflow:board"),
                    "the refusal names the artifact: {rendered}"
                );
                assert!(
                    rendered.contains("replen trust accept workflow:board"),
                    "the refusal names the command: {rendered}"
                );
            }
            other => return Err(format!("expected the trust refusal, got {other:?}").into()),
        }
        assert!(
            !root.join(WORKSPACE_MARKER).join("run").exists() && !directory.join("run").exists(),
            "a refused start binds nothing"
        );
        cleanup(&directory);
        cleanup(&record);
        Ok(())
    }

    #[test]
    fn a_client_started_daemon_is_restricted_and_still_refuses_the_workflow()
    -> Result<(), Box<dyn Error>> {
        use replen_base::replen_config::{TrustGate, WorkflowLayers};

        let directory = scratch("serve-trust-detach")?;
        let root = directory.join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER).join("workflows"))?;
        fs::write(
            root.join(WORKSPACE_MARKER).join("workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let record = scratch("serve-trust-detach-record")?;
        let trust = record.join("trust.toml");

        // A hand-started daemon has no client to ask: it refuses.
        assert!(matches!(
            trust_opening(&root, Some(&trust), ClientOrigin::Operator),
            Err(ServeError::Untrusted { .. })
        ));

        // A client-started daemon serves, but only the request: the checkout's
        // workflow is still refused, not accepted by the marker.
        let opening = trust_opening(&root, Some(&trust), ClientOrigin::Client)?;
        let TrustOpening::Restricted(refusal) = opening else {
            return Err(
                "a client-started daemon over an untrusted checkout must be restricted".into(),
            );
        };
        assert!(
            refusal.to_string().contains("workflow:board"),
            "the restriction names the workflow: {refusal}"
        );
        let gate = TrustGate::new(&root, &trust)?;
        let gated = WorkflowLayers::for_workspace(&root).resolve_for_use(&gate)?;
        assert!(
            gated.source("board").is_none(),
            "the marker does not load an unaccepted workflow"
        );
        assert_eq!(
            gated.refused().len(),
            1,
            "the workflow is offered as a refusal, never as a loaded document"
        );
        assert!(
            !trust.exists(),
            "starting the daemon accepted nothing and wrote no record"
        );
        cleanup(&directory);
        cleanup(&record);
        Ok(())
    }

    #[derive(Default)]
    struct RecordingEvents {
        events: Mutex<Vec<PendingEvent>>,
    }

    impl Publisher for RecordingEvents {
        fn publish(
            &self,
            event: PendingEvent,
        ) -> Result<u64, replen_base::replen_proto::error::Refusal> {
            let mut events = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            events.push(event);
            Ok(events.len() as u64)
        }

        fn head(&self) -> u64 {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len() as u64
        }
    }

    #[test]
    fn reload_events_are_typed_and_diagnostic_names_kept_generation() {
        let recording = Arc::new(RecordingEvents::default());
        let publisher: Arc<dyn Publisher> = recording.clone();
        emit_reload_update(
            &publisher,
            3,
            ChangeSet {
                config: true,
                permissions: true,
                extensions: true,
            },
        );
        emit_config_diagnostic(&publisher, 3, "bad TOML in config.toml");
        let events = recording
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kinds: Vec<&str> = events.iter().map(PendingEvent::kind).collect();
        assert_eq!(
            kinds,
            vec![
                "config.changed",
                "permissions.changed",
                "extensions.reloaded",
                "config.diagnostic"
            ]
        );
        assert_eq!(events[0].data()["generation"], 3);
        assert_eq!(events[0].data()["permissions"], true);
        assert_eq!(events[3].data()["kept_generation"], 3);
        assert_eq!(events[3].data()["last_known_good"], true);
        assert!(
            events[3].data()["message"]
                .as_str()
                .is_some_and(|message| message.contains("bad TOML"))
        );
        drop(events);
    }

    #[test]
    fn last_known_good_cache_survives_an_invalid_config() -> Result<(), Box<dyn Error>> {
        let directory = scratch("serve-config-lkg")?;
        let layer = directory.join(WORKSPACE_MARKER);
        fs::create_dir_all(&layer)?;
        fs::write(
            layer.join("config.toml"),
            "schema_version = 1\n\n[git]\nhistory = \"merge\"\n",
        )?;
        fs::write(
            layer.join("permissions.toml"),
            "schema_version = 1\n\n[permissions]\nmode = \"allow\"\n",
        )?;
        let layers = Layers::new().with_workspace(&layer);
        let resolved = resolve(&layers)?;
        let cache = Arc::new(Mutex::new(Some(resolved)));
        fs::write(layer.join("config.toml"), "schema_version = 1\n[git\n")?;
        assert!(
            resolve(&layers).is_err(),
            "the fixture must be invalid on disk after the cache was primed"
        );
        let registry = served_registry(&directory, layers, None, AskPolicy::Wait)
            .with_config_cache(Arc::clone(&cache));
        let ctx = ProtoCallContext {
            events: Arc::new(SilentEvents),
            client: None,
        };
        let explanation = registry.permissions_explain(
            &ctx,
            PermissionsExplain {
                action: String::from("fs.read"),
                resource: String::from("src/**"),
            },
        )?;
        assert_eq!(
            explanation.action, "fs.read",
            "invalid reload must keep serving last-known-good permissions"
        );
        cleanup(&directory);
        Ok(())
    }

    /// A publisher that records nothing: the trust request publishes no event.
    struct SilentEvents;

    impl Publisher for SilentEvents {
        fn publish(
            &self,
            _event: PendingEvent,
        ) -> Result<u64, replen_base::replen_proto::error::Refusal> {
            Ok(0)
        }

        fn head(&self) -> u64 {
            0
        }
    }

    #[test]
    fn the_client_started_registry_answers_the_trust_request_from_its_record()
    -> Result<(), Box<dyn Error>> {
        let directory = scratch("serve-trust-registry")?;
        let root = directory.join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER).join("workflows"))?;
        fs::write(
            root.join(WORKSPACE_MARKER).join("workflows/board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let record = scratch("serve-trust-registry-record")?;
        let trust = record.join("trust.toml");

        // The client-marked opening is restricted, not refused...
        assert!(matches!(
            trust_opening(&root, Some(&trust), ClientOrigin::Client)?,
            TrustOpening::Restricted(_)
        ));
        // ...and the registry `start` would serve answers the request from the
        // same record, so the attached client can draw the delta.
        let registry = served_registry(
            &root,
            Layers::discover(&root, None),
            Some(&trust),
            AskPolicy::Wait,
        );
        let ctx = ProtoCallContext {
            events: Arc::new(SilentEvents),
            client: None,
        };
        let view = registry.workspace_trust_request(&ctx, WorkspaceTrustRequest::default())?;
        eprintln!(
            "served registry: {}",
            replen_base::replen_proto::serde_json::to_string_pretty(&view)
                .map_err(|error| error.to_string())?
        );
        assert_eq!(view.delta.len(), 1, "one workflow awaits a decision");
        assert_eq!(
            view.delta[0].artifact,
            format!("workflow:board@{WORKSPACE_MARKER}/workflows/board.toml")
        );
        assert_eq!(view.delta[0].state, TrustState::Pending);
        assert!(view.restricted.documents.workflows);
        assert!(view.pending);
        cleanup(&directory);
        cleanup(&record);
        Ok(())
    }
    #[test]
    fn unix_socket_peer_must_match_the_daemon_uid() -> Result<(), Box<dyn Error>> {
        let (server, _client) = UnixStream::pair()?;
        let expected = nix::unistd::geteuid().as_raw();
        check_peer_uid(&server, expected)?;
        let error = check_peer_uid(&server, expected.wrapping_add(1))
            .err()
            .ok_or("a different peer uid must be refused")?;
        match error {
            ServeError::Peer {
                found,
                expected: want,
            } => {
                assert_eq!(found, expected);
                assert_eq!(want, expected.wrapping_add(1));
            }
            other => return Err(format!("expected ServeError::Peer, got {other:?}").into()),
        }
        Ok(())
    }
    #[test]
    fn config_set_uses_generation_pipeline_and_emits_provider_change() -> Result<(), Box<dyn Error>>
    {
        let directory = scratch("generation-set")?;
        settings_file(
            &directory,
            "config.toml",
            "schema_version = 1\n\n\
             [providers.catalog.mock]\nkind = \"mock\"\n\
             default_model = \"mock-1\"\n\n\
             [routing]\napproved = [\"mock\"]\n",
        )?;
        let trust_dir = replen_base::replen_testkit::TempDir::new("generation-set-trust")?;
        let trust_path = trust_dir.path().join("trust.toml");
        let mut gate = replen_base::replen_config::TrustGate::new(&directory, &trust_path)?;
        for artifact in replen_base::replen_config::inventory(&directory)? {
            gate.accept(&artifact, "2026-12-25T00:00:00Z")?;
        }
        let layers = Layers::new().with_workspace(directory.join(WORKSPACE_MARKER));
        let builder_root = directory.to_path_buf();
        let state_dir = directory.join(WORKSPACE_MARKER).join("state");
        fs::create_dir_all(&state_dir)?;
        let builder: crate::server::generation::ProviderBuilder =
            Arc::new(move |resolved, _root, trust_path| {
                served_provider_build(
                    &builder_root,
                    trust_path,
                    resolved.config(),
                    &state_dir,
                    &Broker::new(),
                )
            });
        let manager = crate::server::generation::GenerationManager::new(
            layers.clone(),
            directory.to_path_buf(),
            Some(trust_path.clone()),
            builder,
        )?;
        let recording = Arc::new(RecordingEvents::default());
        let publisher: Arc<dyn Publisher> = recording.clone();
        manager.set_publisher(publisher);
        let cache = Arc::new(Mutex::new(Some(manager.resolved())));
        let registry = served_registry_with_generations(
            &directory,
            layers,
            Some(&trust_path),
            AskPolicy::Wait,
            Some(Arc::clone(&manager)),
        )
        .with_config_cache(cache);
        let socket = socket_in(&directory);
        let acceptor = listen(&socket, Arc::new(registry), 1)?;
        let mut client = connect(&socket)?;
        hello(&mut client)?;
        let before = explain(&mut client, "providers.timeout_ms")?;
        let written = set(
            &mut client,
            "providers.timeout_ms",
            ConfigValue::Integer(4321),
            before.hash.as_deref(),
        )?;
        assert_eq!(written.value, "4321");
        assert_eq!(manager.generation(), 2);
        let snapshot = manager.snapshot();
        let provider = snapshot
            .provider
            .as_ref()
            .ok_or("provider lost on reload")?;
        assert_eq!(provider.metadata().timeout_ms, 4321);
        let kinds: Vec<String> = recording
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|event| event.kind().to_owned())
            .collect();
        assert!(kinds.contains(&String::from("config.changed")), "{kinds:?}");
        assert!(
            kinds.contains(&String::from("providers.changed")),
            "{kinds:?}"
        );
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        cleanup(&directory);
        Ok(())
    }
}
