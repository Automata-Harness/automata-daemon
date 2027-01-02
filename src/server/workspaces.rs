// SPDX-License-Identifier: MIT OR Apache-2.0
//! One daemon process, many workspace runtimes.
//!
//! Each workspace keeps the single-workspace daemon's isolation: its own config,
//! trust, plugins, event log, protocol hub and private socket. This supervisor
//! owns the map, persists the machine workspace registry, starts a worker
//! thread per workspace and hands the web layer a control surface for adding
//! workspaces at runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::web::multi::{WorkspaceControl, WorkspaceEndpoint};
use replen_base::replen_plugins::PluginRuntime;
use replen_base::replen_proto::serde_json::{self, Value, json};

use crate::server::ask::AskPolicy;
use crate::server::serve::{self, ServeConfig, ServeError};

/// Registry file inside the machine state directory.
const REGISTRY_FILE: &str = "workspaces.json";

/// The daemon's workspace supervisor.
struct WorkspaceSupervisor {
    state_dir: PathBuf,
    trust_path: Option<PathBuf>,
    ask_policy: AskPolicy,
    web_port: u16,
    initial_plugins: Arc<PluginRuntime>,
    endpoints: Mutex<BTreeMap<PathBuf, WorkspaceEndpoint>>,
    starting: Mutex<BTreeSet<PathBuf>>,
    start_lock: Mutex<()>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for WorkspaceSupervisor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceSupervisor")
            .field("state_dir", &self.state_dir)
            .field(
                "workspaces",
                &self
                    .endpoints
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            )
            .finish_non_exhaustive()
    }
}

impl WorkspaceSupervisor {
    fn new(config: &ServeConfig, trust_path: Option<PathBuf>, ask_policy: AskPolicy) -> Self {
        Self {
            state_dir: std::env::var_os("REPLEN_STATE_DIR")
                .filter(|value| !value.is_empty())
                .map_or_else(|| config.state_dir.clone(), PathBuf::from),
            trust_path,
            ask_policy,
            web_port: config.web_port,
            initial_plugins: Arc::clone(&config.plugin_runtime),
            endpoints: Mutex::new(BTreeMap::new()),
            starting: Mutex::new(BTreeSet::new()),
            start_lock: Mutex::new(()),
            workers: Mutex::new(Vec::new()),
        }
    }

    fn initial_plugins(&self) -> Arc<PluginRuntime> {
        Arc::clone(&self.initial_plugins)
    }

    fn endpoints(&self) -> Vec<WorkspaceEndpoint> {
        self.endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn endpoint(&self, root: &Path) -> Option<WorkspaceEndpoint> {
        self.endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&canonical(root))
            .cloned()
    }

    fn install_built(
        &self,
        build: serve::WorkspaceBuild,
        socket: &Path,
        options: serve::ServeOptions,
    ) -> Result<WorkspaceEndpoint, ServeError> {
        let root = canonical(&build.config.root);
        let endpoint = WorkspaceEndpoint {
            root: root.clone(),
            socket: socket.to_path_buf(),
        };
        let config = build.config;
        let backend = build.backend;
        let handle = std::thread::Builder::new()
            .name(format!("replen-workspace-{}", workspace_key(&root)))
            .spawn(move || {
                if let Err(error) = serve::serve_with_options(&config, backend, options) {
                    eprintln!(
                        "replend: workspace {} stopped: {error}",
                        config.root.display()
                    );
                }
            })
            .map_err(|source| ServeError::Workspace {
                message: format!("cannot start the workspace worker: {source}"),
            })?;
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
        Self::wait_for_socket(socket)?;
        self.endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root, endpoint.clone());
        self.save_registry();
        Ok(endpoint)
    }

    fn ensure(&self, root: &Path) -> Result<WorkspaceEndpoint, ServeError> {
        let root = canonical(root);
        if let Some(endpoint) = self.endpoint(&root)
            && UnixStream::connect(&endpoint.socket).is_ok()
        {
            return Ok(endpoint);
        }
        let _lock = self
            .start_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(endpoint) = self.endpoint(&root)
            && UnixStream::connect(&endpoint.socket).is_ok()
        {
            return Ok(endpoint);
        }
        {
            let mut starting = self
                .starting
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !starting.insert(root.clone()) {
                return Err(ServeError::Workspace {
                    message: format!("workspace {} is already starting", root.display()),
                });
            }
        }
        let socket = self.socket_for(&root)?;
        remove_stale_socket(&socket);
        let build = serve::build_workspace(
            &root,
            Some(&socket),
            self.trust_path.as_deref(),
            self.ask_policy.clone(),
            Some(self.web_port),
        )?;
        let result = self.install_built(build, &socket, serve::ServeOptions::WORKSPACE);
        self.starting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&root);
        result
    }

    fn socket_for(&self, root: &Path) -> Result<PathBuf, ServeError> {
        let directory = self
            .state_dir
            .join("workspaces")
            .join(workspace_key(root))
            .join("run");
        replen_base::replen_config::ensure_run_directory(&directory).map_err(|source| {
            ServeError::Directory {
                path: directory.clone(),
                source: std::io::Error::other(source.to_string()),
            }
        })?;
        Ok(directory.join(replen_base::replen_config::SOCKET_FILE))
    }

    fn wait_for_socket(socket: &Path) -> Result<(), ServeError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if UnixStream::connect(socket).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ServeError::Workspace {
                    message: format!("workspace socket {} did not become ready", socket.display()),
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn load_registry(&self, skip: Option<&Path>) {
        let path = self.state_dir.join(REGISTRY_FILE);
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(registry) = serde_json::from_str::<Value>(&text) else {
            eprintln!("replend: ignoring malformed {}", path.display());
            return;
        };
        let roots: Vec<PathBuf> = registry
            .get("workspaces")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect();
        for root in roots {
            if skip.is_some_and(|skip| canonical(skip) == canonical(&root)) {
                continue;
            }
            if !root.is_dir() {
                eprintln!(
                    "replend: registered workspace {} is missing; keeping the entry",
                    root.display()
                );
                continue;
            }
            if self.endpoint(&root).is_some() {
                continue;
            }
            if let Err(error) = self.ensure(&root) {
                eprintln!(
                    "replend: cannot open registered workspace {}: {error}",
                    root.display()
                );
            }
        }
    }

    fn save_registry(&self) {
        let path = self.state_dir.join(REGISTRY_FILE);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let mut workspaces: BTreeSet<PathBuf> = self
            .endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(existing) = serde_json::from_str::<Value>(&text)
            && let Some(roots) = existing.get("workspaces").and_then(Value::as_array)
        {
            for root in roots.iter().filter_map(Value::as_str) {
                workspaces.insert(PathBuf::from(root));
            }
        }
        let workspaces: Vec<PathBuf> = workspaces.into_iter().collect();
        let registry = json!({
            "schema": 1,
            "workspaces": workspaces
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
        });
        let Ok(text) = serde_json::to_string_pretty(&registry) else {
            return;
        };
        let temporary = path.with_extension(format!("json.tmp-{}", std::process::id()));
        if fs::write(&temporary, text).is_err() {
            return;
        }
        let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&temporary, &path);
    }
}

struct SupervisorControl {
    supervisor: Arc<WorkspaceSupervisor>,
}

impl WorkspaceControl for SupervisorControl {
    fn ensure(&self, root: &Path) -> Result<WorkspaceEndpoint, String> {
        self.supervisor
            .ensure(root)
            .map_err(|error| error.to_string())
    }

    fn list(&self) -> Vec<WorkspaceEndpoint> {
        self.supervisor.endpoints()
    }
}

/// Start the multi-workspace daemon and block on its web surface.
///
/// # Errors
///
/// Returns the initial workspace's typed refusal, or a workspace start error.
pub fn start_multi(
    root: &Path,
    socket: Option<&Path>,
    web_port: Option<u16>,
    ask_policy: AskPolicy,
    trust_path: Option<&Path>,
) -> Result<(), ServeError> {
    serve::detach_if_started()?;
    crate::server::memory::spawn_logger();
    let initial = serve::build_workspace(root, socket, trust_path, ask_policy.clone(), web_port)?;
    let initial_socket = initial.config.socket.clone();
    let supervisor = Arc::new(WorkspaceSupervisor::new(
        &initial.config,
        trust_path.map(Path::to_path_buf),
        ask_policy,
    ));
    supervisor.load_registry(Some(&canonical(root)));
    supervisor.install_built(
        initial,
        &initial_socket,
        serve::ServeOptions::WORKSPACE_REMOTE,
    )?;
    if std::env::var_os("REPLEN_WEB_MANAGED").is_some() {
        loop {
            std::thread::park();
        }
    }
    let control: Arc<dyn WorkspaceControl> = Arc::new(SupervisorControl {
        supervisor: Arc::clone(&supervisor),
    });
    let plugins = supervisor.initial_plugins();
    let port = supervisor.web_port;
    crate::web::serve_multi(control, supervisor.endpoints(), port, plugins)
        .map_err(|message| ServeError::Workspace { message })
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn workspace_key(root: &Path) -> String {
    let text = root.to_string_lossy();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn remove_stale_socket(socket: &Path) {
    if !socket.exists() {
        return;
    }
    match UnixStream::connect(socket) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            let _ = fs::remove_file(socket);
        }
        Ok(_) | Err(_) => {}
    }
}
