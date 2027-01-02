//! Fixtures the daemon's socket tests share.
//!
//! One module rather than one copy per test module: the turn tests and the
//! serve tests both need a scratch directory, a bound socket, a client with a
//! deadline and a scripted provider, and two copies would drift the moment one
//! of them learned a new fixture. Everything here is test-only and holds no
//! host state it did not create.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_proto::client::{Client, ClientError};
use replen_base::replen_proto::event::EventEnvelope;
use replen_base::replen_proto::handshake::{ClientInfo, FeatureSet, Hello, Welcome};
use replen_base::replen_proto::method::{Method, Subscribe, Subscription};
use replen_base::replen_proto::server::{Backend, Hub, Limits};
use replen_base::replen_provider::{
    Capability, CapabilityTable, CompatibleProvider, HttpRequest, Response, ScriptedTransport,
    Transport,
};
use std::os::unix::net::UnixStream;

use crate::server::serve::{SOCKET_FILE, ServeError, attach, bind};
use crate::server::turn::{KernelLauncher, LaunchError, Launched, Registry};

/// How long a test waits for a frame before calling it a failure. This is the
/// transport's deadline, not a sleep: a test that reaches it is hung. The
/// margin over the slowest local run keeps parallel hosted runners from
/// turning scheduler contention into a false hang.
pub const DEADLINE: Duration = Duration::from_secs(60);

/// The model every scripted provider registers.
pub const MODEL: &str = "fixture-model";

/// A client connected to a daemon socket.
pub type SocketClient = Client<std::io::BufReader<UnixStream>, UnixStream>;

// The socket budget has one source: the helper H8.63 added. A literal here
// would be a second copy that drifts the day the platform or the numbering
// changes.
pub use replen_base::replen_testkit::socket::{BASE as SOCKET_BASE, PATH_LIMIT as SOCKET_LIMIT};

/// A scratch directory of this test run's own, short enough to hold a socket.
///
/// A socket path is bounded by the kernel, not by the disk: `sun_path` is 108
/// bytes on Linux including the terminating NUL, so a path of 108 or more fails
/// at `bind` with `path must be shorter than SUN_LEN`. The daemon's tests bind
/// `<scratch>/run/replen.sock`, so a scratch root that followed `REPLEN_TEST_TMPDIR`
/// made the caller's environment decide the socket's length: under a 57-byte
/// override the fixture paths were 120-125 bytes and eighteen `--bin replend`
/// tests failed before the code under test ran.
///
/// The name carries the process id and a counter, so two test binaries, or two
/// tests in one binary, cannot take each other's directory. It is created under
/// [`SOCKET_BASE`] - the helper's literal, so a long `TMPDIR` or
/// `REPLEN_TEST_TMPDIR` cannot move it - and the leaf is created rather than
/// reused so a collision is an error and not a directory shared with a stale
/// run. The socket path it will hold is measured before the directory exists: a
/// label that pushed the path over [`SOCKET_LIMIT`] is refused here, naming the
/// bytes, instead of failing later in `bind` with the kernel's opaque `SUN_LEN`
/// message.
///
/// The guard removes the directory when it drops, so a failing assertion does
/// not leave one behind. [`cleanup`] still exists for the tests that call it by
/// hand, and a drop after it is a no-op rather than a second removal.
pub fn scratch(label: &str) -> Result<Scratch, io::Error> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    let directory =
        Path::new(SOCKET_BASE).join(format!("replend-{}-{serial}-{label}", std::process::id()));
    let socket = socket_in(&directory);
    let bytes = socket.as_os_str().len();
    if bytes > SOCKET_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the socket path {} is {bytes} bytes, over the kernel's {SOCKET_LIMIT}: \
                 the label {label:?} is too long",
                socket.display()
            ),
        ));
    }
    fs::create_dir_all(SOCKET_BASE)?;
    fs::create_dir(&directory)?;
    Ok(Scratch {
        path: directory,
        removed: AtomicBool::new(false),
    })
}

/// A scratch directory that removes itself when it drops.
///
/// The guard exists so that a panicking test cleans up too: an explicit
/// `cleanup` at the end of a successful test is the happy path, and a failure
/// used to leave the directory in `/tmp/opencode` for good.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
    removed: AtomicBool,
}

impl Scratch {
    /// The directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn remove(&self) {
        if self.removed.swap(true, Ordering::Relaxed) {
            return;
        }
        match fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            // `cleanup` removed it first; the guard's drop is then a no-op.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if std::thread::panicking() => {
                // The test has already failed and is unwinding. Raising here
                // would abort the process and hide that failure, so the path
                // goes to stderr: visible, and not a second panic.
                eprintln!(
                    "replen-daemon: left the scratch directory at {} behind: {error}",
                    self.path.display()
                );
            }
            Err(error) => {
                panic!(
                    "cannot remove the scratch directory {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.remove();
    }
}

/// The socket path inside a scratch directory, in the production shape.
///
/// `<state_dir>/run/replen.sock`: the run directory is the daemon's own, which
/// `bind` creates `0700`. A test that put the socket straight in the scratch
/// directory would be testing a layout no daemon uses. The directory must be
/// one [`scratch`] made, or otherwise short enough that the joined path fits
/// [`SOCKET_LIMIT`]; [`scratch`] checks that before it creates anything.
pub fn socket_in(directory: &Path) -> PathBuf {
    directory.join("run").join(SOCKET_FILE)
}

/// Remove a test's scratch directory before its guard drops.
///
/// The [`Scratch`] guard is what makes a failing test clean up; this is the
/// explicit happy-path call the suites already make. A removal that fails is a
/// failed test: a scratch directory that survives silently is how thousands of
/// them accumulated in `/tmp` and took a session down with `EDQUOT`.
pub fn cleanup(directory: &Path) {
    if let Err(error) = fs::remove_dir_all(directory) {
        panic!(
            "cannot remove the scratch directory {}: {error}",
            directory.display()
        );
    }
}

/// A registry with no kernel launcher, for the tests that never prompt.
pub fn registry() -> Arc<dyn Backend> {
    Arc::new(Registry::new(Arc::new(NoKernels)))
}

/// A registry over the configuration found at `root`, with no launcher.
pub fn config_registry(root: &Path) -> Arc<dyn Backend> {
    Arc::new(Registry::with_root(Arc::new(NoKernels), root))
}

/// A registry over an explicit layer set, with no launcher.
///
/// A configuration test names the project or the global directory this way;
/// the daemon resolves the same layers it would have discovered.
pub fn registry_with_layers(
    root: &Path,
    layers: replen_base::replen_config::Layers,
) -> Arc<dyn Backend> {
    Arc::new(Registry::with_layers(Arc::new(NoKernels), root, layers))
}

/// A registry over an explicit layer set that serves the application surface.
///
/// The adapter is the desktop one over a recorded bus, so the methods, the gate
/// and the adapter are the production ones and only the bus is replayed.
///
/// # Errors
///
/// The application host's refusal when its artifact directory cannot be built.
pub fn registry_with_apps(
    root: &Path,
    layers: replen_base::replen_config::Layers,
    cassette: Arc<replen_base::replen_app::cassette::CassetteBus>,
) -> Result<Arc<dyn Backend>, Box<dyn Error>> {
    let host = crate::server::apps::AppHost::with_cassette(root, layers.clone(), cassette)?;
    Ok(Arc::new(
        Registry::with_layers(Arc::new(NoKernels), root, layers).with_apps(Arc::new(host)),
    ))
}

/// Bind a daemon socket and accept `connections` clients on it.
///
/// Binding happens before the thread starts, so a client that connects
/// afterwards cannot race the bind. The returned handle joins when the accepted
/// connections are attached, which is what a test waits on instead of sleeping.
pub fn listen(
    socket: &Path,
    backend: Arc<dyn Backend>,
    connections: usize,
) -> Result<JoinHandle<()>, ServeError> {
    let listener = bind(socket)?;
    let hub = Arc::new(Hub::new(
        backend,
        replen_base::replen_proto::handshake::ServerIdentity::new("replend", "test"),
        Limits::default(),
    ));
    Ok(std::thread::spawn(move || {
        for _ in 0..connections {
            match listener.accept() {
                Ok((stream, _address)) => {
                    // The daemon's own attach path, not a shortcut: this is the
                    // code `serve` runs for every connection.
                    let _ = attach(&hub, stream);
                }
                Err(_) => return,
            }
        }
    }))
}

/// Connect one client to a daemon socket, with a deadline on every read.
pub fn connect(socket: &Path) -> Result<SocketClient, Box<dyn Error>> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(DEADLINE))?;
    stream.set_write_timeout(Some(DEADLINE))?;
    Ok(Client::new(
        std::io::BufReader::new(stream.try_clone()?),
        stream,
    ))
}

/// Handshake as the daemon's test client.
pub fn hello(client: &mut SocketClient) -> Result<Welcome, ClientError> {
    client.handshake(Hello::new(
        replen_base::replen_core::PROTOCOL,
        ClientInfo::new("replend-test", Some("0.1.0".to_owned())),
        FeatureSet::server(),
    ))
}

/// Subscribe from `from` with no session filter.
pub fn subscribe(
    client: &mut SocketClient,
    from: Option<u64>,
) -> Result<Subscription, ClientError> {
    client.call(
        Method::Subscribe,
        &Subscribe {
            from,
            sessions: None,
        },
    )
}

/// Read `count` events.
pub fn drain(client: &mut SocketClient, count: usize) -> Result<Vec<EventEnvelope>, ClientError> {
    let mut events = Vec::with_capacity(count);
    for _ in 0..count {
        events.push(client.next_event()?);
    }
    Ok(events)
}

/// The code of the refusal a call produced, failing on anything else.
pub fn refusal_code<T>(
    outcome: Result<T, ClientError>,
) -> Result<replen_base::replen_proto::error::Code, Box<dyn Error>> {
    match outcome.err() {
        Some(ClientError::Refusal(refusal)) => Ok(refusal.code),
        Some(other) => Err(format!("expected a refusal, got {other}").into()),
        None => Err("expected a refusal, got a result".into()),
    }
}

/// A launcher that refuses every run, for the tests that never prompt.
///
/// It lives here rather than in `turn.rs` because the production daemon always
/// has a real launcher; only a registry exercised for `session.list` wants one
/// that cannot start an interpreter.
pub struct NoKernels;

impl KernelLauncher for NoKernels {
    fn launch(
        &self,
        _session: replen_base::replen_core::SessionId,
        _run: replen_base::replen_core::RunId,
    ) -> Result<Launched, LaunchError> {
        Err(LaunchError::new(
            replen_base::replen_errors::ErrorCode::KernelNotRunning,
            "this registry was built without a kernel launcher",
        ))
    }

    fn session_dir(
        &self,
        _session: replen_base::replen_core::SessionId,
    ) -> Result<Option<replen_base::replen_kernel::SessionDir>, LaunchError> {
        // This launcher writes no session state: it refuses every launch, so a
        // prompt it cannot run takes no cross-entry lock either.
        Ok(None)
    }
}

// ------------------------------------------------------------------ providers

/// One scripted provider and the transport it plays from.
pub struct Scripted {
    /// The provider the daemon is given.
    pub provider: Arc<dyn replen_base::replen_provider::Provider + Send + Sync>,
    /// The transport, so a test can assert how many bodies were played.
    pub transport: Arc<ScriptedTransport>,
}

struct Shared(Arc<ScriptedTransport>);

impl Transport for Shared {
    fn send(&self, request: HttpRequest) -> Result<Response, replen_base::replen_provider::Error> {
        self.0.send(request)
    }
}

/// A provider that plays `bodies`, one per model call, and a handle on what it
/// was asked.
pub fn scripted(bodies: Vec<String>) -> Scripted {
    scripted_steps(
        bodies
            .into_iter()
            .map(replen_base::replen_provider::Scripted::body)
            .collect(),
    )
}

/// A provider that plays explicit steps, so a test can script a refusal.
pub fn scripted_steps(steps: Vec<replen_base::replen_provider::Scripted>) -> Scripted {
    let transport = Arc::new(ScriptedTransport::new(steps));
    let provider = CompatibleProvider::new(
        Shared(Arc::clone(&transport)),
        "https://example/v1",
        CapabilityTable::new().with(MODEL, Capability::reference()),
    );
    Scripted {
        provider: Arc::new(provider),
        transport,
    }
}

/// A data chunk carrying text.
pub fn text_chunk(fragment: &str) -> String {
    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{fragment}\"}}}}]}}\n\n")
}

/// A data chunk that closes a turn with a reason.
pub fn finish_chunk(reason: &str) -> String {
    format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\n")
}

/// A complete answer.
pub fn answer(text: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        text_chunk(text),
        finish_chunk("stop")
    )
}

/// A JSON string literal, escaped enough for the arguments these tests write.
fn json_string(text: &str) -> String {
    replen_base::replen_proto::serde_json::Value::String(text.to_owned()).to_string()
}

/// A turn in which the model asks for one `repl` call with `code`.
pub fn repl_turn(code: &str) -> String {
    let arguments = replen_base::replen_proto::serde_json::json!({ "code": code }).to_string();
    format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\
         \"id\":\"call_1\",\"function\":{{\"name\":\"repl\",\"arguments\":{}}}}}]}}}}]}}\n\n\
         {}{}",
        json_string(&arguments),
        finish_chunk("tool_calls"),
        "data: [DONE]\n\n",
    )
}

// -------------------------------------------------------------------- kernels

/// The kernel launcher a test injects.
///
/// It is the production launcher - a real `python3 -m replen_runtime` - with an
/// explicit runtime package, a policy the test chose and a pass-through
/// launcher: the cell is a real cell and only the provider is scripted. The
/// containment half is [`contained_launcher`], which names the real
/// `replen-sandbox-exec`.
pub fn launcher(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
) -> Arc<dyn KernelLauncher> {
    launcher_with_skills(root, workspace, hermetic_skill_layers(root))
}

/// The skill layers a test reads when it is not about skills.
///
/// The workspace layer only: a test that read the host's `~/.config/replen/skills`
/// would change its answer on another machine, and the environment variable
/// `Layers::for_workspace` reads is process-wide while the test binary runs its
/// tests in parallel.
pub fn hermetic_skill_layers(root: &Path) -> replen_base::replen_skills::Layers {
    replen_base::replen_skills::Layers::new()
        .with_workspace(root.join(WORKSPACE_MARKER).join("skills"))
}

/// The real launcher over an explicit skill layer set, behind a pass-through.
pub fn launcher_with_skills(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
    skills: replen_base::replen_skills::Layers,
) -> Arc<dyn KernelLauncher> {
    let launcher = match pass_through_launcher(root) {
        Ok(path) => path,
        Err(error) => panic!("the pass-through launcher cannot be written: {error}"),
    };
    launcher_with_skills_and_launcher(root, workspace, skills, &launcher)
}

/// The real launcher over a test's own state directory.
///
/// The audit record (H8.13) is the one file the daemon writes outside the
/// workspace, under `[workspace] state_dir`. A launcher built without layers has
/// no configuration to resolve, so a test that wants the sink names the
/// directory here.
pub fn launcher_with_state(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
    state_dir: &Path,
) -> Arc<dyn KernelLauncher> {
    let launcher = match pass_through_launcher(root) {
        Ok(path) => path,
        Err(error) => panic!("the pass-through launcher cannot be written: {error}"),
    };
    Arc::new(
        crate::server::turn::PythonKernelLauncher::in_workspace(root)
            .with_runtime(python_runtime())
            .with_workspace(workspace)
            .with_skill_layers(hermetic_skill_layers(root))
            .with_launcher(launcher)
            .with_state_dir(state_dir)
            .with_env("REPLEN_GUARDRAILS", "off")
            .with_timeout(Duration::from_secs(10)),
    )
}

/// The real launcher over the production layer path.
///
/// `serve.rs` builds `PythonKernelLauncher::in_workspace(root).with_layers(...)`;
/// this is that shape with the test's own runtime and launcher, so the
/// `(None, Some(layers))` arm that resolves `[workspace] state_dir` is the one
/// under test. A launcher that resolved no sink would leave the cell without
/// `REPLEN_AUDIT_LOG`.
pub fn launcher_with_layers(
    root: &Path,
    layers: replen_base::replen_config::Layers,
) -> Arc<dyn KernelLauncher> {
    let launcher = match pass_through_launcher(root) {
        Ok(path) => path,
        Err(error) => panic!("the pass-through launcher cannot be written: {error}"),
    };
    Arc::new(
        crate::server::turn::PythonKernelLauncher::in_workspace(root)
            .with_runtime(python_runtime())
            .with_skill_layers(hermetic_skill_layers(root))
            .with_launcher(launcher)
            .with_layers(layers)
            .with_env("REPLEN_GUARDRAILS", "off")
            .with_timeout(Duration::from_secs(10)),
    )
}

/// The same real launcher with a named sandbox launcher in front.
pub fn launcher_with_skills_and_launcher(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
    skills: replen_base::replen_skills::Layers,
    launcher: &Path,
) -> Arc<dyn KernelLauncher> {
    launcher_with_skills_launcher_and_root(root, workspace, skills, launcher, None)
}

/// The same, with the pin root a test can name in a cell.
pub fn launcher_with_skills_launcher_and_root(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
    skills: replen_base::replen_skills::Layers,
    launcher: &Path,
    overlay_root: Option<&Path>,
) -> Arc<dyn KernelLauncher> {
    let mut builder = crate::server::turn::PythonKernelLauncher::in_workspace(root)
        .with_runtime(python_runtime())
        .with_workspace(workspace)
        .with_skill_layers(skills)
        .with_launcher(launcher);
    if let Some(overlay_root) = overlay_root {
        builder = builder.with_overlay_root(overlay_root);
    }
    Arc::new(builder.with_timeout(Duration::from_secs(10)))
}

/// The same launcher with the real `replen-sandbox-exec` in front of the kernel.
///
/// This is the launcher the daemon ships; a test that uses it proves the cell
/// is under the landlock ruleset rather than behind a script. The binary is
/// looked up beside the test executable, which is where `cargo test` puts the
/// workspace's bins when the gate built them.
pub fn contained_launcher(
    root: &Path,
    workspace: replen_base::replen_tools::fs::Workspace,
) -> Result<Arc<dyn KernelLauncher>, Box<dyn Error>> {
    Ok(launcher_with_skills_and_launcher(
        root,
        workspace,
        hermetic_skill_layers(root),
        &real_launcher()?,
    ))
}

/// The `replen-sandbox-exec` cargo built for this workspace.
///
/// A bin crate's test harness lives below `target/debug/build/<crate>/<hash>/`,
/// not beside the binary, so the ancestors are walked until the launcher is
/// found. A custom `CARGO_TARGET_DIR` still has it under the same target root.
pub fn real_launcher() -> Result<PathBuf, Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let mut directory = executable.parent();
    while let Some(candidate) = directory {
        let launcher = candidate.join("replen-sandbox-exec");
        if launcher.is_file() {
            return Ok(launcher);
        }
        directory = candidate.parent();
    }
    Err(format!(
        "no sandbox launcher above {}; run `cargo build -p replen-sandbox-exec --locked` \
         before this suite",
        executable.display()
    )
    .into())
}

/// A launcher that reads the profile's argv and execs the program unconfined.
const PASS_THROUGH_LAUNCHER: &str = r#"#!/bin/sh
# Test scaffolding, not a sandbox: read the profile's argv the way the real
# launcher does, then exec the program. The ruleset is exercised by
# `a_daemon_cell_is_confined_by_the_launcher`.
while [ $# -gt 0 ]; do
    case "$1" in
        --cwd|--net|--ro|--rx|--rw) shift 2 ;;
        --) shift; break ;;
        *) break ;;
    esac
done
exec "$@"
"#;

/// Write the pass-through launcher beside the workspace and answer its path.
///
/// The kernel's spawn execs this launcher, and that child can be forked from a
/// sibling test thread while this write is in flight: the child inherits the
/// write descriptor and the exec then fails with ETXTBSY. The shared installer
/// writes a non-executable `.source`, has `/bin/cp` create the destination as a
/// reaped child, then chmods it, so this process never holds a writer on the
/// file it runs. That is H8.14's class; this fixture is the daemon's instance
/// of it and was outside H8.26's first round.
fn pass_through_launcher(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let directory = root.parent().unwrap_or(root);
    replen_base::replen_testkit::executable::install(
        directory,
        "replen-sandbox-exec-pass-through",
        PASS_THROUGH_LAUNCHER,
    )
}

/// The runtime package beside this checkout or named by the test environment.
pub fn python_runtime() -> PathBuf {
    if let Some(explicit) = std::env::var_os("REPLEN_TEST_PYTHON_PATH") {
        let path = PathBuf::from(explicit);
        if path.join("replen_runtime/__init__.py").is_file() {
            return path;
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest.ancestors() {
        for candidate in [
            ancestor.join("python"),
            ancestor.join("base/python"),
            ancestor.join("replen-base/python"),
            ancestor.join("components/base/python"),
        ] {
            if candidate.join("replen_runtime/__init__.py").is_file() {
                return candidate;
            }
        }
    }
    panic!(
        "cannot find the Base python runtime; set REPLEN_TEST_PYTHON_PATH or check out replen-base/components/base beside the daemon repository"
    );
}

#[cfg(test)]
mod tests {
    use super::{SOCKET_BASE, SOCKET_LIMIT, cleanup, scratch, socket_in};
    use std::error::Error;
    use std::os::unix::net::UnixListener;

    /// A prefix longer than the whole socket budget, so a fixture that still
    /// followed the environment could not fit under it by luck.
    const LONG: &str = "/tmp/opencode/a-temporary-directory-that-is-deliberately-longer-than-\
                        the-one-hundred-and-seven-byte-socket-path-limit-linux-imposes";

    #[test]
    fn a_scratch_socket_fits_the_kernel_limit() -> Result<(), Box<dyn Error>> {
        // Pin the platform fact the helper's constant stands for, so a drifted
        // constant cannot pass by agreeing with itself.
        assert_eq!(
            SOCKET_LIMIT, 107,
            "Linux's sun_path is 108 bytes including the NUL, so a socket path is at most 107"
        );
        let directory = scratch("fits")?;
        let socket = socket_in(&directory);
        let bytes = socket.as_os_str().len();
        eprintln!(
            "replend-socket-len: path={} bytes={bytes} limit={SOCKET_LIMIT}",
            socket.display()
        );
        assert!(
            bytes <= SOCKET_LIMIT,
            "the socket path is {bytes} bytes, over the {SOCKET_LIMIT}-byte kernel limit: {}",
            socket.display()
        );
        assert!(
            socket.starts_with(SOCKET_BASE),
            "the socket path left the fixed base: {}",
            socket.display()
        );

        // The kernel, not the constant, is the authority: a path of exactly
        // the limit binds, and one byte more is refused with `InvalidInput`.
        let prefix = directory.path().as_os_str().len();
        let at_limit_name = "s".repeat(SOCKET_LIMIT - prefix - 1);
        let at_limit = directory.join(&at_limit_name);
        assert_eq!(at_limit.as_os_str().len(), SOCKET_LIMIT);
        let listener = UnixListener::bind(&at_limit)
            .map_err(|error| format!("a {SOCKET_LIMIT}-byte path must bind: {error}"))?;
        drop(listener);
        let over = directory.join(&format!("{at_limit_name}s"));
        assert_eq!(over.as_os_str().len(), SOCKET_LIMIT + 1);
        let error = UnixListener::bind(&over)
            .err()
            .ok_or("the kernel accepted a path one byte over the limit")?;
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "a path over the limit is refused, not bound: {error}"
        );
        Ok(())
    }

    #[test]
    fn a_label_past_the_limit_is_refused_by_measurement() -> Result<(), Box<dyn Error>> {
        // Measure the prefix instead of guessing it: the first fixture's socket
        // path minus its seven-byte label ("measure") is everything the next
        // label is added to. The serial may grow by a digit between the two
        // calls, so the label is long enough to be one byte over the limit even
        // then.
        let measured = scratch("measure")?;
        let measured_bytes = socket_in(&measured).as_os_str().len();
        let label = "x".repeat(SOCKET_LIMIT + 8 - measured_bytes);
        let error = scratch(&label).err().ok_or(
            "a label that pushes the socket path over the limit must be refused, not created",
        )?;
        let message = error.to_string();
        let (path, rest) = message
            .split_once(" is ")
            .ok_or_else(|| format!("the refusal does not name the byte count: {message}"))?;
        let path = path
            .strip_prefix("the socket path ")
            .ok_or_else(|| format!("the refusal does not name the path: {message}"))?;
        let (bytes, rest) = rest
            .split_once(" bytes, over the kernel's ")
            .ok_or_else(|| {
                format!("the refusal does not name the bytes and the limit: {message}")
            })?;
        let (limit, _) = rest
            .split_once(':')
            .ok_or_else(|| format!("the refusal does not name the limit: {message}"))?;
        assert_eq!(
            bytes.parse::<usize>()?,
            path.len(),
            "the refusal must name the measured byte count: {message}"
        );
        assert_eq!(
            limit.parse::<usize>()?,
            SOCKET_LIMIT,
            "the refusal must name the kernel's limit: {message}"
        );
        assert!(
            path.len() > SOCKET_LIMIT,
            "the refused path must be over the limit, not under it: {message}"
        );
        assert!(
            message.contains(&format!("the label {label:?}")),
            "the refusal must name the label that overflowed: {message}"
        );
        // Nothing was created: no directory under the base carries this label.
        let created = std::fs::read_dir(SOCKET_BASE)?
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains(&label));
        assert!(
            !created,
            "a refused label must not leave a directory under {SOCKET_BASE}"
        );
        cleanup(&measured);
        Ok(())
    }

    /// The child of [`a_long_environment_cannot_move_the_scratch_socket`]: a
    /// test process whose environment names a temporary directory longer than
    /// the limit, asserting the fixture ignored it.
    #[test]
    #[ignore = "spawned by a_long_environment_cannot_move_the_scratch_socket"]
    fn scratch_socket_under_a_long_environment() -> Result<(), Box<dyn Error>> {
        let long = std::env::var_os("REPLEN_TEST_TMPDIR")
            .ok_or("the child needs REPLEN_TEST_TMPDIR set to a long path")?;
        let directory = scratch("long-env")?;
        let socket = socket_in(&directory);
        let bytes = socket.as_os_str().len();
        eprintln!(
            "replend-socket-len: REPLEN_TEST_TMPDIR={} long_root_bytes={} path={} bytes={bytes} \
             limit={SOCKET_LIMIT}",
            long.to_string_lossy(),
            long.to_string_lossy().len(),
            socket.display()
        );
        assert!(
            bytes <= SOCKET_LIMIT,
            "the socket path followed the environment and is {bytes} bytes, over the \
             {SOCKET_LIMIT}-byte kernel limit: {}",
            socket.display()
        );
        assert!(
            socket.starts_with(SOCKET_BASE),
            "the socket path followed the environment out of the fixed base: {}",
            socket.display()
        );
        cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_long_environment_cannot_move_the_scratch_socket() -> Result<(), Box<dyn Error>> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "server::test_support::tests::scratch_socket_under_a_long_environment",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            // Both variables a fixture could have followed, set to a prefix
            // longer than the limit itself.
            .env("TMPDIR", LONG)
            .env("REPLEN_TEST_TMPDIR", LONG)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The marker is on stderr (the child eprintln!s it), and libtest writes
        // its own summary on stdout. A run that matched no test exits 0 with no
        // marker, which is why the marker is asserted before the status.
        let reported = format!("{stdout}{stderr}");
        assert!(
            reported.contains("replend-socket-len:"),
            "the child never reported the path, so the test name or the filter is wrong\n\
             stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            output.status.success(),
            "a long environment moved the socket path\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        eprintln!("{stderr}");
        Ok(())
    }
}
