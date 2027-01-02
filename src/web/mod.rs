//! Rust loopback web backend for Replen.
//!
//! One process serves the embedded Rust/WASM frontend and a deterministic
//! session snapshot/action contract over loopback HTTP + SSE. It is the web
//! backend the TUI and GUI mirror; no Python or JavaScript application code
//! lives here.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cli::admin::AdminStore;
use crate::cli::background::{BackgroundManager, CleanupForce, TaskSpec as BackgroundTaskSpec};
use crate::cli::delegation::{DelegationManager, SubagentSpec, WorkflowTemplate};
use crate::cli::session_memory::{MemoryService, MemoryToggle, SearchService};
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path as AxumPath, Query, State as AxumState};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use multi::{MultiRuntime, StaticControl, WorkspaceControl, WorkspaceEndpoint};
use replen_base::replen_net::notify::{
    DispatchReport, EventKind, NotificationEvent, NotificationSettings, Severity,
    now_ms as notify_now_ms,
};
use replen_base::replen_plugins::automation::{
    Automation, AutomationError, Enablement, OccurrenceDecision,
};
use replen_base::replen_plugins::manager::{RegistryManager, RegistryOptions, RegistryState};
use replen_base::replen_plugins::registry::RegistryIndex;
use replen_base::replen_proto::identity::{
    Actor as AdminActor, IdentityError as AdminIdentityError, OidcClaims, OidcProvider,
    Permission as AdminPermission, Role as AdminRole, ScimUser,
};
use replen_base::replen_provider::discovery::ModelDeclaration;
use replen_base::replen_session::memory::{MemoryEntry, MemoryProvenance, MemoryScope};
use replen_base::replen_session::search::SearchFilter;
use replen_base::replen_ui::ThemeCatalog;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Whether a snapshot requests the read-only observer projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverView {
    Owner,
    Observer,
}

impl ObserverView {
    const fn is_observer(self) -> bool {
        matches!(self, Self::Observer)
    }
}

impl From<bool> for ObserverView {
    fn from(observer: bool) -> Self {
        if observer {
            Self::Observer
        } else {
            Self::Owner
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamFailure {
    Succeeds,
    Fails,
}

impl StreamFailure {
    const fn is_failure(self) -> bool {
        matches!(self, Self::Fails)
    }
}

impl From<bool> for StreamFailure {
    fn from(fail: bool) -> Self {
        if fail { Self::Fails } else { Self::Succeeds }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShareFormat {
    Html,
    Json,
}

impl ShareFormat {
    const fn is_json(self) -> bool {
        matches!(self, Self::Json)
    }
}

/// The metadata stamp the todolist cache keys one state file by.
fn file_stamp(path: &Path) -> String {
    std::fs::metadata(path).map_or_else(
        |_| String::from("missing"),
        |metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos());
            format!("{}:{modified}", metadata.len())
        },
    )
}

/// Read one JSON state file, or `None` when it is absent or malformed.
fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// A plan name is the slug the plan tool accepts: `[a-z][a-z0-9-]*`.
fn valid_plan_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// Resolve the session's plan pointer to the plan file it names.
///
/// The pointer is workspace data, so the name is validated and the path is
/// rebuilt from the plan directory; a pointer cannot make the daemon read an
/// arbitrary file.
fn plan_path_from_pointer(workspace: &Path, pointer: &Value) -> Option<PathBuf> {
    let name = pointer.get("plan")?.as_str()?;
    if !valid_plan_name(name) {
        return None;
    }
    let path = workspace
        .join(".replen")
        .join("plans")
        .join(format!("{name}.json"));
    path.is_file().then_some(path)
}

fn declaration_json(provider: &str, declaration: &ModelDeclaration) -> Value {
    let mut capabilities = Vec::new();
    if declaration.tools == Some(true) {
        capabilities.push("tools");
    }
    if declaration.streaming == Some(true) {
        capabilities.push("streaming");
    }
    if declaration.reasoning == Some(true) {
        capabilities.push("reasoning");
    }
    if declaration.vision == Some(true) {
        capabilities.push("vision");
    }
    json!({
        "id": declaration.id,
        "label": declaration.id,
        "provider": provider,
        "context": declaration.context,
        "max_output": declaration.max_output,
        "efforts": declaration.efforts,
        "default_effort": declaration.default_effort,
        "vision": declaration.vision,
        "tools": declaration.tools,
        "streaming": declaration.streaming,
        "reasoning": declaration.reasoning,
        "capabilities": capabilities,
    })
}

fn discover_models(
    base_url: &str,
    api_key: &str,
    provider: &str,
) -> Result<Vec<ModelDeclaration>, String> {
    if let Some(rest) = base_url.strip_prefix("fixture://") {
        let prefix = if rest.is_empty() { "model" } else { rest };
        return Ok(vec![
            ModelDeclaration::id_only(format!("{prefix}-reasoner")),
            ModelDeclaration::id_only(format!("{prefix}-chat")),
        ]);
    }
    let artifacts = replen_base::replen_provider::discovery::machine_state_root().map_or_else(
        || std::path::PathBuf::from("/var/tmp/replen-web-models-http"),
        |root| root.join("models-http"),
    );
    let secret = replen_base::replen_secrets::Secret::new(api_key.to_owned());
    let transport = replen_base::replen_provider::NetTransport::new(
        base_url,
        replen_base::replen_provider::NetworkMode::On,
        artifacts,
    )
    .map_err(|error| error.to_string())?
    .with_deadline(Duration::from_secs(15))
    .with_credential(
        replen_base::replen_provider::Auth::bearer(),
        move |client| {
            let registered = client.with_credential(&secret);
            let reader = Box::new(move || secret.expose().to_owned());
            (registered, reader)
        },
    );
    let declarations =
        replen_base::replen_provider::discovery::fetch_models(&transport, base_url, &[])
            .map_err(|error| error.to_string())?;
    if declarations.is_empty() {
        return Err(String::from("the endpoint returned no models"));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    if let Some(store) = replen_base::replen_provider::discovery::ModelStore::default_store() {
        for declaration in &declarations {
            let mut profile = replen_base::replen_provider::discovery::ModelProfile::new(
                provider,
                base_url,
                declaration.id.clone(),
                replen_base::replen_provider::Protocol::ChatCompletions,
                declaration.revision.clone(),
                now,
            );
            profile.apply_declaration(declaration, now);
            store.save(&profile).map_err(|error| error.to_string())?;
        }
    }
    Ok(declarations)
}
mod checkpoint;
mod daemon;
pub mod multi;
mod notifications;
pub mod terminal;
use daemon::DaemonRuntime;

const INDEX_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/index.html"));
const STYLES_CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/styles.css"));
const APP_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/app.js"));
const BOOT_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/boot.js"));
const APP_WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app_bg.wasm"));
const UI_MARKER: &str = "X-Replen-UI";
const MAX_PROMPT_CHARS: usize = 20_000;
/// Maximum JSON body accepted by the mutating action route.
pub const MAX_ACTION_BODY_BYTES: usize = 1024 * 1024;
/// Default burst of mutating actions allowed per rate window.
pub const DEFAULT_ACTION_LIMIT: u32 = 600;
/// Default rate window for mutating actions.
pub const DEFAULT_ACTION_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
/// Default loopback port for the daemon-hosted web surface.
pub const DEFAULT_PORT: u16 = 8787;

/// Compact revision notification shared by the TUI event stream.
///
/// TUI clients only need to know that a new snapshot revision exists; they then
/// fetch `/api/tui/state` once at their own cadence. Keeping this separate from
/// the full web snapshots means a long transcript is not built, cloned and
/// serialised for every daemon event merely to wake a TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChangeSignal {
    epoch: u64,
    revision: u64,
}

impl ChangeSignal {
    pub(crate) const fn from_parts(epoch: u64, revision: u64) -> Self {
        Self { epoch, revision }
    }

    fn from_snapshot(snapshot: &Value) -> Self {
        Self {
            epoch: snapshot.get("epoch").and_then(Value::as_u64).unwrap_or(0),
            revision: snapshot
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }
    }

    fn to_json(self) -> Value {
        json!({"epoch": self.epoch, "revision": self.revision})
    }
}

/// Strip the web-only heavy sections from a fixture snapshot so the fixture
/// `/api/tui/state` route follows the same lean contract as the live daemon.
fn strip_fixture_lean_sections(snapshot: &mut Value) {
    let Some(object) = snapshot.as_object_mut() else {
        return;
    };
    object.remove("terminal_snapshot");
    object.remove("terminal_deltas");
    object.remove("hidden_transcript");
    if let Some(rounds) = object
        .get_mut("context")
        .and_then(|context| context.get_mut("rounds"))
        .and_then(Value::as_array_mut)
    {
        for round in rounds {
            if let Some(fields) = round.as_object_mut() {
                fields.remove("messages");
            }
        }
    }
    if let Some(repl) = object.get_mut("repl").and_then(Value::as_object_mut) {
        repl.remove("cells");
    }
    if let Some(instructions) = object.get_mut("instructions").and_then(Value::as_array_mut) {
        for fragment in instructions {
            if let Some(fields) = fragment.as_object_mut() {
                fields.remove("text");
            }
        }
    }
}

/// One web backend state shared by all handlers and stream tasks.
#[derive(Clone)]
pub struct WebState {
    inner: Arc<Mutex<State>>,
    signals: broadcast::Sender<ChangeSignal>,
    step_ms: u64,
    daemon: Option<Arc<MultiRuntime>>,
    plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
    automations: Arc<Mutex<replen_base::replen_plugins::automation::AutomationEngine>>,
    todo_control: Arc<Mutex<Option<(String, Value)>>>,
    goal_control: Arc<Mutex<Option<(String, Value)>>>,
    /// Plugin-derived control documents and projections, cached by plugin
    /// revision and surface. Nothing here changes until a plugin revision
    /// moves; rebuilding and re-serializing it on every poll was ~20 KB of
    /// constant work per snapshot.
    plugin_control_cache: Arc<Mutex<Option<PluginControlBase>>>,
    url: Arc<Mutex<Option<String>>>,
    action_rate: Arc<Mutex<ActionWindow>>,
    presence: Arc<Mutex<BTreeMap<u64, ClientPresence>>>,
    next_client: Arc<AtomicU64>,
    recent_actions: Arc<Mutex<VecDeque<RecentAction>>>,
    shares: Arc<Mutex<BTreeMap<String, ShareRecord>>>,
    notifications: Arc<Mutex<notifications::NotificationCenter>>,
    background: Arc<Mutex<BackgroundManager>>,
    delegation: Arc<Mutex<DelegationManager>>,
}

/// Plugin-versioned UI control documents and projections cached by plugin
/// revision and surface, rebuilt only when a plugin revision moves.
#[derive(Clone)]
struct PluginControlBase {
    revision: u64,
    surface: replen_base::replen_core::Surface,
    pane: Option<Value>,
    documents: Vec<Value>,
    bindings: Vec<replen_base::replen_plugins::PluginKeybinding>,
    projections: Value,
    commands: Value,
    event_cursor: Value,
    interceptors: Value,
}

#[derive(Debug, Clone)]
struct ClientPresence {
    surface: String,
    connected_at_ms: i64,
}

#[derive(Debug)]
struct RecentAction {
    key: String,
    fingerprint: String,
    response: Option<Value>,
}

#[derive(Debug)]
enum ActionClaim {
    New,
    Replay(Value),
    Conflict,
    InProgress,
}

#[derive(Debug, Clone)]
struct ShareRecord {
    id: String,
    token_hash: String,
    created_at_ms: i64,
    expires_at_ms: i64,
    revoked: bool,
    views: u64,
    view: Value,
    audit: Vec<Value>,
}

struct PresenceGuard {
    web: WebState,
    id: u64,
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        let removed = self
            .web
            .presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id)
            .is_some();
        if removed {
            let snapshot = self
                .web
                .snapshot_for_surface(replen_base::replen_core::Surface::Web);
            self.web.publish(&snapshot);
        }
    }
}

#[derive(Debug)]
struct ActionWindow {
    limit: u32,
    window: std::time::Duration,
    start: std::time::Instant,
    count: u32,
}

impl ActionWindow {
    fn new(limit: u32, window: std::time::Duration) -> Self {
        Self {
            limit,
            window,
            start: std::time::Instant::now(),
            count: 0,
        }
    }

    fn allow(&mut self, now: std::time::Instant) -> bool {
        if now.duration_since(self.start) >= self.window {
            self.start = now;
            self.count = 0;
        }
        if self.count >= self.limit {
            false
        } else {
            self.count = self.count.saturating_add(1);
            true
        }
    }
}

impl std::fmt::Debug for WebState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebState")
            .field("step_ms", &self.step_ms)
            .finish_non_exhaustive()
    }
}

impl WebState {
    /// Build a backend with the showcase scenario and a streaming step.
    #[must_use]
    pub fn new(step_ms: u64) -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_with_workspace(&workspace, step_ms)
    }

    fn new_with_workspace(workspace: &std::path::Path, step_ms: u64) -> Self {
        let runtime = Arc::new(replen_base::replen_plugins::PluginRuntime::load(workspace));
        Self::new_with_workspace_runtime(workspace, step_ms, runtime)
    }

    /// Build a fixture backend with an explicitly shared plugin runtime.
    #[must_use]
    pub fn new_with_workspace_runtime(
        workspace: &std::path::Path,
        step_ms: u64,
        plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
    ) -> Self {
        let (signals, _) = broadcast::channel(1024);
        let automations = Arc::new(Mutex::new(
            replen_base::replen_plugins::automation::AutomationEngine::open_or_recover(
                plugins.state_root(),
            ),
        ));
        let notifications = Arc::new(Mutex::new(notifications::NotificationCenter::open(
            workspace,
        )));
        let background = Arc::new(Mutex::new(open_background_manager(workspace)));
        let delegation = Arc::new(Mutex::new(open_delegation_manager(workspace)));
        Self {
            inner: Arc::new(Mutex::new(State::showcase())),
            signals,
            step_ms,
            daemon: None,
            plugins,
            automations,
            todo_control: Arc::new(Mutex::new(None)),
            goal_control: Arc::new(Mutex::new(None)),
            plugin_control_cache: Arc::new(Mutex::new(None)),
            url: Arc::new(Mutex::new(None)),
            action_rate: Arc::new(Mutex::new(ActionWindow::new(
                DEFAULT_ACTION_LIMIT,
                DEFAULT_ACTION_WINDOW,
            ))),
            presence: Arc::new(Mutex::new(BTreeMap::new())),
            next_client: Arc::new(AtomicU64::new(1)),
            recent_actions: Arc::new(Mutex::new(VecDeque::new())),
            shares: Arc::new(Mutex::new(BTreeMap::new())),
            notifications,
            background,
            delegation,
        }
    }

    /// Shared workspace plugin runtime owned by the daemon or fixture backend.
    #[must_use]
    pub fn plugin_runtime(&self) -> Arc<replen_base::replen_plugins::PluginRuntime> {
        Arc::clone(&self.plugins)
    }

    /// Shared durable automation engine owned by this backend.
    #[must_use]
    pub fn automation_engine(
        &self,
    ) -> Arc<Mutex<replen_base::replen_plugins::automation::AutomationEngine>> {
        Arc::clone(&self.automations)
    }

    /// Build a backend connected to a real `replend` daemon for `workspace`.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon cannot be started or attached.
    pub fn new_daemon(workspace: PathBuf, binary: Option<PathBuf>) -> Result<Self, String> {
        Self::new_daemon_with_trust(workspace, binary, None)
    }

    /// Build a backend attached to a daemon that reads the named trust record.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon cannot be started or attached.
    pub fn new_daemon_with_trust(
        workspace: PathBuf,
        binary: Option<PathBuf>,
        trust_record: Option<&Path>,
    ) -> Result<Self, String> {
        let (signals, _) = broadcast::channel(1024);
        let runtime = DaemonRuntime::start(workspace, binary, trust_record, signals.clone())?;
        let workspace = runtime.workspace().to_path_buf();
        let endpoint = WorkspaceEndpoint {
            root: workspace.clone(),
            socket: runtime.socket().to_path_buf(),
        };
        let control = Arc::new(StaticControl::new(endpoint));
        let runtime = MultiRuntime::single(control, runtime, signals.clone());
        let plugins = Arc::new(replen_base::replen_plugins::PluginRuntime::load(&workspace));
        let automations = Arc::new(Mutex::new(
            replen_base::replen_plugins::automation::AutomationEngine::open_or_recover(
                plugins.state_root(),
            ),
        ));
        let notifications = Arc::new(Mutex::new(notifications::NotificationCenter::open(
            &workspace,
        )));
        let background = Arc::new(Mutex::new(open_background_manager(&workspace)));
        let delegation = Arc::new(Mutex::new(open_delegation_manager(&workspace)));
        Ok(Self {
            inner: Arc::new(Mutex::new(State::empty())),
            signals,
            step_ms: 0,
            daemon: Some(runtime),
            plugins,
            automations,
            todo_control: Arc::new(Mutex::new(None)),
            goal_control: Arc::new(Mutex::new(None)),
            plugin_control_cache: Arc::new(Mutex::new(None)),
            url: Arc::new(Mutex::new(None)),
            action_rate: Arc::new(Mutex::new(ActionWindow::new(
                DEFAULT_ACTION_LIMIT,
                DEFAULT_ACTION_WINDOW,
            ))),
            presence: Arc::new(Mutex::new(BTreeMap::new())),
            next_client: Arc::new(AtomicU64::new(1)),
            recent_actions: Arc::new(Mutex::new(VecDeque::new())),
            shares: Arc::new(Mutex::new(BTreeMap::new())),
            notifications,
            background,
            delegation,
        })
    }

    /// Build a backend attached to an already-running `replend` socket.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon socket cannot be reached or bootstrapped.
    pub fn new_attached(workspace: PathBuf, socket: PathBuf) -> Result<Self, String> {
        let runtime = Arc::new(replen_base::replen_plugins::PluginRuntime::load(&workspace));
        Self::new_attached_with_runtime(workspace, socket, runtime)
    }

    /// Attach to a daemon with a daemon-owned plugin runtime already loaded.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon socket cannot be reached or bootstrapped.
    pub fn new_attached_with_runtime(
        workspace: PathBuf,
        socket: PathBuf,
        plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
    ) -> Result<Self, String> {
        let (signals, _) = broadcast::channel(1024);
        let notifications = Arc::new(Mutex::new(notifications::NotificationCenter::open(
            &workspace,
        )));
        let background = Arc::new(Mutex::new(open_background_manager(&workspace)));
        let delegation = Arc::new(Mutex::new(open_delegation_manager(&workspace)));
        let runtime = DaemonRuntime::attach(workspace, socket, signals.clone())?;
        let control = Arc::new(StaticControl::new(WorkspaceEndpoint {
            root: runtime.workspace().to_path_buf(),
            socket: runtime.socket().to_path_buf(),
        }));
        let runtime = MultiRuntime::single(control, runtime, signals.clone());
        let automations = Arc::new(Mutex::new(
            replen_base::replen_plugins::automation::AutomationEngine::open_or_recover(
                plugins.state_root(),
            ),
        ));
        Ok(Self {
            inner: Arc::new(Mutex::new(State::empty())),
            signals,
            step_ms: 0,
            daemon: Some(runtime),
            plugins,
            automations,
            todo_control: Arc::new(Mutex::new(None)),
            goal_control: Arc::new(Mutex::new(None)),
            plugin_control_cache: Arc::new(Mutex::new(None)),
            url: Arc::new(Mutex::new(None)),
            action_rate: Arc::new(Mutex::new(ActionWindow::new(
                DEFAULT_ACTION_LIMIT,
                DEFAULT_ACTION_WINDOW,
            ))),
            presence: Arc::new(Mutex::new(BTreeMap::new())),
            next_client: Arc::new(AtomicU64::new(1)),
            recent_actions: Arc::new(Mutex::new(VecDeque::new())),
            shares: Arc::new(Mutex::new(BTreeMap::new())),
            notifications,
            background,
            delegation,
        })
    }

    /// Build a backend attached to every workspace hosted by one daemon.
    ///
    /// # Errors
    ///
    /// Returns a message when a workspace socket cannot be reached.
    pub fn new_daemon_multi(
        control: Arc<dyn WorkspaceControl>,
        endpoints: Vec<WorkspaceEndpoint>,
        plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
    ) -> Result<Self, String> {
        let (signals, _) = broadcast::channel(1024);
        let runtime = MultiRuntime::attach(control, endpoints, signals.clone())?;
        let workspace = runtime.workspace();
        let notifications = Arc::new(Mutex::new(notifications::NotificationCenter::open(
            &workspace,
        )));
        let background = Arc::new(Mutex::new(open_background_manager(&workspace)));
        let delegation = Arc::new(Mutex::new(open_delegation_manager(&workspace)));
        let automations = Arc::new(Mutex::new(
            replen_base::replen_plugins::automation::AutomationEngine::open_or_recover(
                plugins.state_root(),
            ),
        ));
        Ok(Self {
            inner: Arc::new(Mutex::new(State::empty())),
            signals,
            step_ms: 0,
            daemon: Some(runtime),
            plugins,
            automations,
            todo_control: Arc::new(Mutex::new(None)),
            goal_control: Arc::new(Mutex::new(None)),
            plugin_control_cache: Arc::new(Mutex::new(None)),
            url: Arc::new(Mutex::new(None)),
            action_rate: Arc::new(Mutex::new(ActionWindow::new(
                DEFAULT_ACTION_LIMIT,
                DEFAULT_ACTION_WINDOW,
            ))),
            presence: Arc::new(Mutex::new(BTreeMap::new())),
            next_client: Arc::new(AtomicU64::new(1)),
            recent_actions: Arc::new(Mutex::new(VecDeque::new())),
            shares: Arc::new(Mutex::new(BTreeMap::new())),
            notifications,
            background,
            delegation,
        })
    }
    /// The bound loopback URL, once the server is listening.
    #[must_use]
    pub fn url(&self) -> Option<String> {
        self.url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_url(&self, url: &str) {
        *self
            .url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(url.to_owned());
    }

    /// Whether this state is connected to a real daemon.
    #[must_use]
    pub const fn is_daemon(&self) -> bool {
        self.daemon.is_some()
    }

    /// Daemon details for health reporting.
    #[must_use]
    pub fn daemon_info(&self) -> Option<Value> {
        self.daemon.as_ref().map(|daemon| {
            json!({
                "workspace": daemon.workspace().display().to_string(),
                "socket": daemon.socket().display().to_string(),
                "owns_child": daemon.owns_child(),
                "multi_workspace": daemon.is_multi(),
                "pid": daemon.pid().or_else(|| Some(std::process::id())),
                "version": env!("CARGO_PKG_VERSION"),
                "build": replen_base::replen_core::build_id(),
                "api": replen_base::replen_core::DAEMON_API.to_string(),
                "protocol": replen_base::replen_core::PROTOCOL.to_string(),
                "busy": daemon.busy(),
            })
        })
    }

    /// Wake both the web and TUI subscribers without copying the snapshot:
    /// each stream rebuilds the state it needs when it observes the revision.
    fn publish(&self, snapshot: &Value) {
        let _ = self.signals.send(ChangeSignal::from_snapshot(snapshot));
    }

    fn change_signal(&self) -> ChangeSignal {
        let (epoch, revision) = self.epoch_revision();
        ChangeSignal::from_parts(epoch, revision)
    }

    /// Current snapshot as JSON for the default web surface.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        self.snapshot_for_surface(replen_base::replen_core::Surface::Web)
    }

    /// Snapshot for one surface: plugin contributions are scoped to plugins
    /// whose effective targets include that surface.
    #[must_use]
    pub fn snapshot_for_surface(&self, surface: replen_base::replen_core::Surface) -> Value {
        let mut snapshot = self
            .daemon
            .as_ref()
            .map_or_else(|| lock(&self.inner).snapshot(), |daemon| daemon.snapshot());
        self.attach_plugin_controls(&mut snapshot, surface);
        if surface == replen_base::replen_core::Surface::Web
            && snapshot.get("ui_document").is_none()
        {
            snapshot["ui_document"] = default_ui_document();
        }
        self.attach_presence(&mut snapshot);
        self.attach_notifications(&mut snapshot);
        self.attach_background(&mut snapshot);
        self.attach_delegation(&mut snapshot);
        self.attach_plugin_registry(&mut snapshot);
        self.attach_admin(&mut snapshot);
        self.attach_session_memory(&mut snapshot);
        self.attach_integrations(&mut snapshot);
        snapshot
    }

    /// Snapshot for one surface with an optional read-only observer projection.
    #[must_use]
    pub fn snapshot_for_surface_with_observer(
        &self,
        surface: replen_base::replen_core::Surface,
        observer: ObserverView,
    ) -> Value {
        let mut snapshot = self.snapshot_for_surface(surface);
        if observer.is_observer() {
            crate::web::terminal::mark_observer(&mut snapshot);
        }
        snapshot
    }

    /// Lean snapshot for the web and TUI streams: heavy tab payloads and the
    /// full transcript are fetched lazily. The HTTP `/api/state` and
    /// `/api/events` routes use this projection so a long session does not
    /// serialize its whole history on every poll or update.
    #[must_use]
    pub fn lean_snapshot_for_surface_with_observer(
        &self,
        surface: replen_base::replen_core::Surface,
        observer: ObserverView,
    ) -> Value {
        let mut snapshot = self.daemon.as_ref().map_or_else(
            || {
                let mut snapshot = lock(&self.inner).snapshot();
                strip_fixture_lean_sections(&mut snapshot);
                snapshot
            },
            |daemon| daemon.snapshot_tui(),
        );
        self.attach_plugin_controls(&mut snapshot, surface);
        if surface == replen_base::replen_core::Surface::Web
            && snapshot.get("ui_document").is_none()
        {
            snapshot["ui_document"] = default_ui_document();
        }
        self.attach_presence(&mut snapshot);
        self.attach_notifications(&mut snapshot);
        self.attach_background(&mut snapshot);
        self.attach_delegation(&mut snapshot);
        self.attach_plugin_registry(&mut snapshot);
        self.attach_admin(&mut snapshot);
        self.attach_session_memory(&mut snapshot);
        self.attach_integrations(&mut snapshot);
        if observer.is_observer() {
            crate::web::terminal::mark_observer(&mut snapshot);
        }
        snapshot
    }

    /// Lean snapshot for the TUI: heavy tab payloads are fetched lazily.
    ///
    /// The legacy `/api/state` contract stays unchanged for the web UI and
    /// tests; the TUI's `/api/tui/state` route uses this projection so an idle
    /// poll or a transcript update does not repeat the full context history.
    #[must_use]
    pub fn snapshot_tui(&self) -> Value {
        self.snapshot_tui_focus(None)
    }

    /// Lean TUI snapshot, optionally limited to one focused workspace.
    #[must_use]
    pub fn snapshot_tui_focus(&self, focus: Option<&Path>) -> Value {
        let mut snapshot = self.daemon.as_ref().map_or_else(
            || {
                let mut snapshot = lock(&self.inner).snapshot();
                strip_fixture_lean_sections(&mut snapshot);
                snapshot
            },
            |daemon| daemon.snapshot_tui_focus(focus),
        );
        self.attach_plugin_controls(&mut snapshot, replen_base::replen_core::Surface::Tui);
        self.attach_presence(&mut snapshot);
        self.attach_notifications(&mut snapshot);
        self.attach_background(&mut snapshot);
        self.attach_delegation(&mut snapshot);
        self.attach_plugin_registry(&mut snapshot);
        self.attach_admin(&mut snapshot);
        self.attach_session_memory(&mut snapshot);
        self.attach_integrations(&mut snapshot);
        snapshot
    }

    /// Lean TUI snapshot with an optional read-only observer projection.
    #[must_use]
    pub fn snapshot_tui_with_observer(&self, observer: ObserverView) -> Value {
        self.snapshot_tui_focus_with_observer(None, observer)
    }

    /// Lean TUI snapshot for a focused workspace with an observer projection.
    #[must_use]
    pub fn snapshot_tui_focus_with_observer(
        &self,
        focus: Option<&Path>,
        observer: ObserverView,
    ) -> Value {
        let mut snapshot = self.snapshot_tui_focus(focus);
        if observer.is_observer() {
            crate::web::terminal::mark_observer(&mut snapshot);
        }
        snapshot
    }

    fn merged_control_for(&self, surface: replen_base::replen_core::Surface) -> Option<Value> {
        let views = self.plugins.surface_plugins(surface);
        let documents: Vec<Value> = views
            .iter()
            .filter_map(|view| view.control.clone())
            .collect();
        merge_control_documents(&documents)
    }

    fn session_naming_template(&self, surface: replen_base::replen_core::Surface) -> String {
        self.merged_control_for(surface)
            .and_then(|control| control.get("session_naming").cloned())
            .and_then(|naming| {
                naming
                    .get("template")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| String::from("{workspace} - {topic}"))
    }

    fn intercept_output(&self, point: &str, input: Value) -> Result<Value, ActionError> {
        match self.plugins.intercept(point, input) {
            Ok(run) => Ok(run.output),
            Err(replen_base::replen_plugins::PluginError::CapabilityDenied(message)) => {
                Err(ActionError::new("interceptor_denied", message))
            }
            Err(error) => Err(ActionError::new("interceptor_failed", error.to_string())),
        }
    }

    fn intercepted_naming_template(
        &self,
        surface: replen_base::replen_core::Surface,
        workspace: &str,
        topic: &str,
    ) -> Result<String, ActionError> {
        let template = self.session_naming_template(surface);
        let output = self.intercept_output(
            "session_naming",
            json!({"workspace": workspace, "topic": topic, "template": template}),
        )?;
        Ok(output
            .get("template")
            .and_then(Value::as_str)
            .unwrap_or(&template)
            .to_owned())
    }

    fn intercepted_new_session_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        if action
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|title| !title.trim().is_empty())
        {
            return Ok(action.clone());
        }
        let topic = action
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("New session");
        let workspace = action.get("workspace").and_then(Value::as_str).map_or_else(
            || {
                self.daemon.as_ref().map_or_else(
                    || lock(&self.inner).workspace_path.clone(),
                    |daemon| daemon.workspace().display().to_string(),
                )
            },
            str::to_owned,
        );
        let template = self.intercepted_naming_template(surface, &workspace, topic)?;
        let mut next = action.clone();
        next["title"] = json!(generated_title_with_template(&workspace, topic, &template));
        Ok(next)
    }

    fn intercepted_submit_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let prompt = action.get("text").and_then(Value::as_str).unwrap_or("");
        let session = action.get("session").and_then(Value::as_str).unwrap_or("");
        let mode = action
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("queue");
        let output = self.intercept_output(
            "prompt_augmentation",
            json!({"session": session, "prompt": prompt, "mode": mode, "surface": surface.as_str()}),
        )?;
        let mut next = action.clone();
        if let Some(prompt) = output.get("prompt").and_then(Value::as_str) {
            next["text"] = json!(prompt);
        }
        Ok(next)
    }

    fn intercepted_set_style_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let style = action.get("style").and_then(Value::as_str).unwrap_or("");
        let theme = action.get("theme").and_then(Value::as_str).unwrap_or("");
        let output = self.intercept_output(
            "presentation_policy",
            json!({"style": style, "theme": theme, "surface": surface.as_str()}),
        )?;
        let mut next = action.clone();
        if let Some(style) = output.get("style").and_then(Value::as_str) {
            next["style"] = json!(style);
        }
        if let Some(theme) = output.get("theme").and_then(Value::as_str) {
            next["theme"] = json!(theme);
        }
        Ok(next)
    }

    fn apply_automation_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        kind: &str,
    ) -> Result<Value, ActionError> {
        let now = action
            .get("now_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(replen_base::replen_plugins::automation::current_unix_ms);
        let budget = action.get("budget_tokens").and_then(Value::as_u64);
        let id = action.get("id").and_then(Value::as_str).unwrap_or("");
        let executor = WebAutomationExecutor { web: self.clone() };
        let detail = {
            let mut engine = lock(&self.automations);
            let result: Result<Value, AutomationError> = match kind {
                "automation_get" => {
                    if engine.get(id).is_none() {
                        Err(AutomationError::NotFound(id.to_owned()))
                    } else {
                        Ok(engine.snapshot_json(now))
                    }
                }
                "automation_upsert" | "automation_create" => action
                    .get("automation")
                    .cloned()
                    .ok_or_else(|| AutomationError::Invalid(String::from("automation is required")))
                    .and_then(|raw| {
                        let mut parsed: Automation = serde_json::from_value(raw)
                            .map_err(|error| AutomationError::Invalid(error.to_string()))?;
                        if parsed.created_ms == 0 {
                            parsed.created_ms = now;
                        }
                        parsed.updated_ms = now;
                        engine
                            .upsert(parsed)
                            .map(|saved| json!({"automation": saved}))
                    }),
                "automation_delete" => engine.remove(id).map(|removed| json!({"removed": removed})),
                "automation_enable" => engine
                    .set_enabled(id, Enablement::Enabled)
                    .map(|automation| json!({"automation": automation})),
                "automation_disable" => engine
                    .set_enabled(id, Enablement::Disabled)
                    .map(|automation| json!({"automation": automation})),
                "automation_run_now" => engine
                    .run_now(id, now, &executor, budget)
                    .map(|report| json!({"report": report})),
                "automation_tick" => engine
                    .tick(now, &executor, budget)
                    .map(|report| json!({"report": report})),
                "automation_fire_event" => {
                    let event_id = action.get("event_id").and_then(Value::as_str).unwrap_or("");
                    let topic = action.get("topic").and_then(Value::as_str).unwrap_or("");
                    let payload = action.get("payload").cloned().unwrap_or_else(|| json!({}));
                    engine
                        .fire_event(event_id, topic, payload, now, &executor, budget)
                        .map(|report| json!({"report": report}))
                }
                "automation_approve" => {
                    let occurrence_id = action
                        .get("occurrence")
                        .or_else(|| action.get("occurrence_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    engine
                        .approve_occurrence(occurrence_id, Self::automation_decision(action))
                        .map(|occurrence| json!({"occurrence": occurrence}))
                }
                "automation_pause" => engine.pause().map(|()| json!({"paused": true})),
                "automation_resume" => engine.resume().map(|()| json!({"paused": false})),
                "automation_list" | "automation_logs" => Ok(engine.snapshot_json(now)),
                _ => Err(AutomationError::Invalid(format!(
                    "unknown automation action {kind}"
                ))),
            };
            result.map_err(automation_action_error)?
        };
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["automation_command"] = json!({"type": kind});
        snapshot["automation_result"] = detail;
        Ok(snapshot)
    }

    fn automation_decision(action: &Value) -> OccurrenceDecision {
        let approve = action
            .get("approve")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if approve {
            OccurrenceDecision::Approve
        } else {
            OccurrenceDecision::Deny
        }
    }

    fn execute_automation_action(
        &self,
        automation: &replen_base::replen_plugins::automation::Automation,
        context: &replen_base::replen_plugins::automation::AutomationContext,
    ) -> Result<Value, ActionError> {
        use replen_base::replen_plugins::automation::Action;
        match &automation.action {
            Action::PluginCommand {
                id,
                context: command_context,
            } => {
                let (plugin, effects) = self
                    .plugins
                    .invoke_command_any(
                        replen_base::replen_core::Surface::Web,
                        id,
                        command_context.clone(),
                    )
                    .map_err(|error| {
                        ActionError::new("automation_plugin_command_failed", error.to_string())
                    })?;
                self.apply_plugin_effects(&effects, replen_base::replen_core::Surface::Web, 0)?;
                Ok(json!({
                    "plugin": plugin,
                    "command": id,
                    "effects": effects,
                    "occurrence": context.occurrence_id,
                }))
            }
            Action::PluginAction {
                id,
                context: action_context,
            } => {
                let (plugin, effects) = self
                    .plugins
                    .invoke_keybinding_any(
                        replen_base::replen_core::Surface::Web,
                        id,
                        action_context.clone(),
                    )
                    .map_err(|error| {
                        ActionError::new("automation_plugin_action_failed", error.to_string())
                    })?;
                self.apply_plugin_effects(&effects, replen_base::replen_core::Surface::Web, 0)?;
                Ok(json!({
                    "plugin": plugin,
                    "action": id,
                    "effects": effects,
                    "occurrence": context.occurrence_id,
                }))
            }
            Action::Prompt {
                text,
                session,
                mode,
            } => {
                let mut request = json!({"type": "submit", "text": text, "mode": mode});
                if let Some(session) = session {
                    request["session"] = json!(session);
                }
                let snapshot = if let Some(daemon) = &self.daemon {
                    daemon.apply_sync(&request)?
                } else {
                    self.submit(&request)?
                };
                Ok(json!({
                    "submitted": true,
                    "status": snapshot["status"],
                    "session": snapshot["session"]["id"],
                    "occurrence": context.occurrence_id,
                }))
            }
            Action::HostEffect { effect } => {
                self.apply_plugin_effects(
                    std::slice::from_ref(effect),
                    replen_base::replen_core::Surface::Web,
                    0,
                )?;
                Ok(json!({"effect": effect, "occurrence": context.occurrence_id}))
            }
        }
    }

    fn attach_plugin_controls(
        &self,
        snapshot: &mut Value,
        surface: replen_base::replen_core::Surface,
    ) {
        let revision = self.plugins.revision();
        let cached = {
            let cache = lock(&self.plugin_control_cache);
            cache
                .as_ref()
                .filter(|base| base.revision == revision && base.surface == surface)
                .cloned()
        };
        let base = cached.unwrap_or_else(|| {
            let views = self.plugins.surface_plugins(surface);
            let documents: Vec<Value> = views
                .iter()
                .filter_map(|view| view.control.clone())
                .collect();
            let mut bindings = Vec::new();
            for view in &views {
                bindings.extend(view.keybindings.clone());
            }
            let built = PluginControlBase {
                revision,
                surface,
                pane: views.iter().find_map(|view| view.pane.clone()),
                documents,
                bindings,
                projections: self.plugins.projection_json(),
                commands: json!(self.plugins.command_projections(surface)),
                event_cursor: json!(self.plugins.event_cursor()),
                interceptors: json!(self.plugins.interceptor_registry(None)),
            };
            *lock(&self.plugin_control_cache) = Some(built.clone());
            built
        });
        if let Some(pane) = base.pane {
            snapshot["plugin_pane"] = pane;
        }
        let mut documents = base.documents;
        for extra in [
            self.todo_control(snapshot, surface),
            self.goal_control(snapshot, surface),
        ]
        .into_iter()
        .flatten()
        {
            documents.push(extra);
        }
        if let Some(mut control) = merge_control_documents(&documents) {
            if !base.bindings.is_empty() {
                control["keybindings"] = json!(base.bindings);
            }
            snapshot["plugin_control"] = control;
        }
        snapshot["plugin_projection_revision"] = json!(revision);
        snapshot["plugin_projections"] = base.projections;
        snapshot["plugin_commands"] = base.commands;
        snapshot["plugin_event_cursor"] = base.event_cursor;
        snapshot["plugin_interceptors"] = base.interceptors;
        snapshot["plugin_interceptor_metrics"] = json!(self.plugins.interceptor_metrics());
        if let Ok(engine) = self.automations.try_lock() {
            snapshot["automations"] =
                engine.snapshot_json(replen_base::replen_plugins::automation::current_unix_ms());
        }
    }

    /// Cheap epoch and revision pair for polling clients without a snapshot.
    #[must_use]
    pub fn epoch_revision(&self) -> (u64, u64) {
        if let Some(daemon) = &self.daemon {
            return daemon.revision();
        }
        let state = lock(&self.inner);
        (state.epoch, state.revision)
    }

    /// The active session's captured context rounds, with message bodies.
    #[must_use]
    pub fn context_rounds(&self) -> Vec<Value> {
        if let Some(daemon) = &self.daemon {
            return daemon.context_rounds();
        }
        let state = lock(&self.inner);
        state
            .context
            .get("rounds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// One captured context round by turn and round number, with its messages.
    #[must_use]
    pub fn context_round(&self, turn: u64, round: u64) -> Option<Value> {
        if let Some(daemon) = &self.daemon {
            return daemon.context_round(turn, round);
        }
        let state = lock(&self.inner);
        state
            .context
            .get("rounds")
            .and_then(Value::as_array)?
            .iter()
            .find(|item| {
                item.get("turn").and_then(Value::as_u64) == Some(turn)
                    && item.get("round").and_then(Value::as_u64) == Some(round)
            })
            .cloned()
    }

    /// One lazy page of the active session transcript.
    #[must_use]
    pub fn transcript_page(
        &self,
        focus: Option<&Path>,
        before: Option<usize>,
        limit: usize,
    ) -> Value {
        if let Some(daemon) = &self.daemon {
            return daemon.transcript_page(focus, before, limit);
        }
        let state = lock(&self.inner);
        let Some(session) = state.sessions.get(state.active) else {
            return json!({
                "session": "",
                "start": 0,
                "end": 0,
                "total": 0,
                "blocks": [],
            });
        };
        let total = session.transcript.len();
        let end = before.map_or(total, |value| value.min(total));
        let limit = limit.clamp(1, 200);
        let start = end.saturating_sub(limit);
        let page = json!({
            "session": session.id,
            "start": start,
            "end": end,
            "total": total,
            "blocks": session.transcript[start..end].to_vec(),
        });
        drop(state);
        page
    }

    /// The loaded Replen UI plugin host, when `plugins/replen-ui` is built.
    #[must_use]
    pub fn plugin_host(&self) -> Option<Arc<Mutex<replen_base::replen_plugins::PluginHost>>> {
        self.plugins
            .host_named("replen-ui")
            .or_else(|| self.plugins.first_host())
    }

    fn plugin_host_named_on(
        &self,
        name: &str,
        surface: replen_base::replen_core::Surface,
    ) -> Option<Arc<Mutex<replen_base::replen_plugins::PluginHost>>> {
        self.plugins.host_named_on(name, surface)
    }

    /// Live goal sidebar control cached by the goal JSON so a poll without a
    /// goal change does not call the Go plugin process again.
    fn goal_control(
        &self,
        snapshot: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Option<Value> {
        self.plugin_host_named_on("replen-goal", surface)?;
        let goal = snapshot.get("goal").cloned().unwrap_or(Value::Null);
        let session = snapshot
            .get("session")
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let workspace = snapshot
            .get("workspace")
            .and_then(|value| value.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let key = format!("{session}|{workspace}|{goal}");
        let cached = {
            let cache = lock(&self.goal_control);
            cache
                .as_ref()
                .filter(|(cached_key, _)| cached_key == &key)
                .map(|(_, cached_doc)| cached_doc.clone())
        };
        if let Some(cached_doc) = cached {
            return Some(cached_doc);
        }
        let doc = self
            .plugins
            .ui_control_transient(
                "replen-goal",
                surface,
                json!({
                    "type": "describe",
                    "context": {
                        "goal": goal,
                        "session": session,
                        "workspace": workspace,
                    },
                }),
            )
            .ok()?;
        *lock(&self.goal_control) = Some((key, doc.clone()));
        Some(doc)
    }

    fn todo_control(
        &self,
        snapshot: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Option<Value> {
        self.plugin_host_named_on("replen-todo", surface)?;
        let workspace = snapshot
            .get("workspace")
            .and_then(|value| value.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let session = snapshot
            .get("session")
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if workspace.is_empty() || session.is_empty() {
            return None;
        }
        let session_dir = std::path::Path::new(workspace)
            .join(".replen")
            .join("sessions")
            .join(session);
        let todo_path = session_dir.join("todo.json");
        let pointer_path = session_dir.join("plan.json");
        let pointer = read_json(&pointer_path);
        let plan_path = pointer
            .as_ref()
            .and_then(|pointer| plan_path_from_pointer(std::path::Path::new(workspace), pointer));
        let key = format!(
            "{workspace}|{session}|{}|{}|{}",
            file_stamp(&todo_path),
            file_stamp(&pointer_path),
            plan_path
                .as_ref()
                .map_or_else(|| String::from("none"), |path| file_stamp(path))
        );
        let cached = {
            let cache = lock(&self.todo_control);
            cache
                .as_ref()
                .filter(|(cached_key, _)| cached_key == &key)
                .map(|(_, cached_doc)| cached_doc.clone())
        };
        if let Some(cached_doc) = cached {
            return Some(cached_doc);
        }
        let todo = match read_json(&todo_path) {
            Some(value) => value,
            None if todo_path.exists() => json!({"__error": "todo.json is not valid JSON"}),
            None => Value::Null,
        };
        let plan = plan_path
            .as_ref()
            .and_then(|path| read_json(path))
            .unwrap_or(Value::Null);
        let plan_name = pointer
            .as_ref()
            .and_then(|pointer| pointer.get("plan"))
            .cloned()
            .unwrap_or(Value::Null);
        let state = json!({
            "todo": todo,
            "plan": plan,
            "plan_name": plan_name,
        });
        let request = json!({
            "type": "describe",
            "context": {"workspace": workspace, "session": session, "state": state},
        });
        let document = self
            .plugins
            .ui_control_transient("replen-todo", surface, request)
            .ok()?;
        *lock(&self.todo_control) = Some((key, document.clone()));
        Some(document)
    }

    fn apply_plugin_effects(
        &self,
        effects: &[replen_base::replen_plugins::HostEffect],
        surface: replen_base::replen_core::Surface,
        depth: usize,
    ) -> Result<(), ActionError> {
        if depth > 2 {
            return Err(ActionError::new(
                "plugin_effect_loop",
                "plugin command dispatch depth exceeded",
            ));
        }
        for effect in effects {
            match effect {
                replen_base::replen_plugins::HostEffect::ApplyStyle { style } => {
                    let _ = self.plugins.ui_control(
                        "replen-ui",
                        surface,
                        json!({"type": "apply", "style": style}),
                    );
                    if self.daemon.is_none() {
                        lock(&self.inner).style.clone_from(style);
                    }
                }
                replen_base::replen_plugins::HostEffect::ApplyTheme { theme } => {
                    let _ = self.plugins.ui_control(
                        "replen-ui",
                        surface,
                        json!({"type": "apply", "theme": theme}),
                    );
                    if self.daemon.is_none() {
                        lock(&self.inner).theme.clone_from(theme);
                    }
                }
                replen_base::replen_plugins::HostEffect::Notify { text } => {
                    if self.daemon.is_none() {
                        lock(&self.inner).plugins.push(
                            json!({"name": "replen-ui", "state": "notice", "description": text}),
                        );
                    }
                }
                replen_base::replen_plugins::HostEffect::DispatchCommand { command } => {
                    let (_, nested) = self
                        .plugins
                        .invoke_command_any(surface, command, json!({"context": "effect"}))
                        .map_err(|error| {
                            ActionError::new("plugin_effect_failed", error.to_string())
                        })?;
                    self.apply_plugin_effects(&nested, surface, depth + 1)?;
                }
                replen_base::replen_plugins::HostEffect::NewSession => {
                    self.apply_sync_for(&json!({"type": "new_session"}), surface)?;
                }
                replen_base::replen_plugins::HostEffect::SelectSession { session } => {
                    self.apply_sync_for(
                        &json!({"type": "select_session", "session": session}),
                        surface,
                    )?;
                }
                replen_base::replen_plugins::HostEffect::Cancel => {
                    self.apply_sync_for(&json!({"type": "cancel"}), surface)?;
                }
                replen_base::replen_plugins::HostEffect::GoalAction {
                    action,
                    objective,
                    evidence,
                    tokens,
                    turns,
                } => {
                    let mut request = json!({"type": "goal_action", "action": action});
                    if let Some(objective) = objective {
                        request["objective"] = json!(objective);
                    }
                    if let Some(evidence) = evidence {
                        request["evidence"] = json!(evidence);
                    }
                    if let Some(tokens) = tokens {
                        request["tokens"] = json!(tokens);
                    }
                    if let Some(turns) = turns {
                        request["turns"] = json!(turns);
                    }
                    if let Some(daemon) = &self.daemon {
                        daemon.apply(&request)?;
                    } else {
                        apply_scenario_goal(
                            &mut lock(&self.inner).goal,
                            action.as_str(),
                            objective.as_deref(),
                            evidence.as_deref(),
                            *tokens,
                            *turns,
                        );
                    }
                }
                replen_base::replen_plugins::HostEffect::OpenPane { .. }
                | replen_base::replen_plugins::HostEffect::PaletteCommand { .. } => {}
            }
        }
        Ok(())
    }

    fn commit(&self) -> Value {
        let mut snapshot = {
            let mut state = lock(&self.inner);
            state.revision = state.revision.saturating_add(1);
            state.snapshot()
        };
        self.attach_notifications(&mut snapshot);
        self.attach_background(&mut snapshot);
        self.attach_delegation(&mut snapshot);
        self.attach_plugin_registry(&mut snapshot);
        self.attach_admin(&mut snapshot);
        self.attach_session_memory(&mut snapshot);
        self.publish(&snapshot);
        snapshot
    }

    /// Reset to one deterministic scenario.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown scenario or when a live daemon is attached.
    pub fn reset(&self, scenario: &str) -> Result<Value, ActionError> {
        if self.daemon.is_some() {
            return Err(ActionError::new(
                "unsupported_in_daemon_mode",
                "scenario reset is a fixture action and is not available against a live daemon",
            ));
        }
        let mut state = lock(&self.inner);
        let next_epoch = state.epoch.saturating_add(1);
        let mut next = State::scenario(scenario)?;
        next.epoch = next_epoch;
        next.revision = 1;
        *state = next;
        let mut snapshot = state.snapshot();
        drop(state);
        self.attach_notifications(&mut snapshot);
        self.attach_background(&mut snapshot);
        self.attach_delegation(&mut snapshot);
        self.attach_plugin_registry(&mut snapshot);
        self.attach_admin(&mut snapshot);
        self.attach_session_memory(&mut snapshot);
        self.publish(&snapshot);
        Ok(snapshot)
    }

    /// Apply one synchronous action.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests or unknown actions.
    pub fn apply_sync(&self, action: &Value) -> Result<Value, ActionError> {
        self.apply_sync_for(action, replen_base::replen_core::Surface::Web)
    }

    /// Apply one synchronous action on behalf of one surface.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests or unknown actions.
    fn apply_plugin_command_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let requested_id = action.get("id").and_then(Value::as_str).unwrap_or("");
        let context = action
            .get("context")
            .cloned()
            .unwrap_or_else(|| json!({"context": "global"}));
        let id = if requested_id.is_empty() {
            requested_id.to_owned()
        } else {
            let output = self.intercept_output(
                "plugin_command_routing",
                json!({
                    "id": requested_id,
                    "surface": surface.as_str(),
                    "context": context,
                }),
            )?;
            output
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(requested_id)
                .to_owned()
        };
        let (plugin, effects) = match self.plugins.invoke_command_any(surface, &id, context) {
            Ok(result) => result,
            Err(replen_base::replen_plugins::PluginError::CapabilityDenied(message)) => {
                return Err(ActionError::new("unsupported_plugin_command", message));
            }
            Err(error) => {
                return Err(ActionError::new("plugin_command_failed", error.to_string()));
            }
        };
        self.apply_plugin_effects(&effects, surface, 0)?;
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["plugin_effects"] = json!(effects);
        snapshot["plugin_command"] = json!({
            "id": id,
            "requested_id": requested_id,
            "plugin": plugin,
        });
        Ok(snapshot)
    }

    fn apply_plugin_control_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        if self.plugins.control_target_on(surface, None).is_none() {
            return Err(ActionError::new(
                "unsupported_plugin_control",
                "no UI plugin with controls is loaded for this surface",
            ));
        }
        let mut request = action
            .get("action")
            .cloned()
            .unwrap_or_else(|| json!({"type": "describe"}));
        let target_name = request
            .get("plugin")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(object) = request.as_object_mut() {
            object.remove("plugin");
        }
        let Some(name) = self
            .plugins
            .control_target_on(surface, target_name.as_deref())
        else {
            return Err(ActionError::new(
                "unsupported_plugin_control",
                "no UI plugin with controls is loaded for this surface",
            ));
        };
        self.plugins
            .ui_control(&name, surface, request)
            .map_err(|error| ActionError::new("plugin_control_failed", error.to_string()))?;
        Ok(self.snapshot_for_surface(surface))
    }

    fn apply_plugin_keybinding_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let id = action.get("id").and_then(Value::as_str).unwrap_or("");
        let context = action
            .get("context")
            .cloned()
            .unwrap_or_else(|| json!({"context": "global"}));
        let (_plugin, effects) = match self.plugins.invoke_keybinding_any(surface, id, context) {
            Ok(result) => result,
            Err(replen_base::replen_plugins::PluginError::CapabilityDenied(message)) => {
                return Err(ActionError::new("unsupported_plugin_action", message));
            }
            Err(error) => {
                return Err(ActionError::new("plugin_action_failed", error.to_string()));
            }
        };
        self.apply_plugin_effects(&effects, surface, 0)?;
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["plugin_effects"] = json!(effects);
        Ok(snapshot)
    }

    fn apply_sync_match(
        &self,
        kind: &str,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        match kind {
            "reset" => self.apply_sync_reset(action),
            "set_style" => self.apply_sync_set_style(action),
            "set_theme" => self.apply_sync_set_theme(action),
            "new_session" => self.apply_sync_new_session(action, surface),
            "rename_session" => self.apply_sync_rename_session(action),
            "delete_session" => self.apply_sync_delete_session(action),
            "provider_connect" => self.apply_sync_provider_connect(action),
            "select_session" => self.apply_sync_select_session(action),
            "close_session_tab" => self.apply_sync_close_session_tab(action),
            "set_effort" => self.apply_sync_set_effort(action),
            "set_model" => self.apply_sync_set_model(action),
            "set_agent" => self.apply_sync_set_agent(action),
            "credential_set" => self.apply_sync_credential_set(action),
            "goal_action" => self.apply_sync_goal_action(action),
            "ask_answer" => self.apply_sync_ask_answer(action),
            "harness_pause" | "pause_harness" | "harness_resume" | "resume_harness" => {
                self.apply_sync_harness_pause(kind)
            }
            "queue_cancel" => self.apply_sync_queue_cancel(action),
            "queue_update" => self.apply_sync_queue_update(action),
            "queue_take" => self.apply_sync_queue_take(action),
            "queue_clear" => self.apply_sync_queue_clear(),
            "queue_resume" => self.apply_sync_queue_resume(),
            "rewind_revision" => self.apply_sync_rewind_revision(),
            "rewind" => self.apply_sync_rewind(action),
            "rewind_undo" => self.apply_sync_rewind_undo(),
            "rewind_fork" => self.apply_sync_rewind_fork(action),
            "terminal_run" | "terminal_interrupt" | "terminal_terminate" | "terminal_create" => {
                self.apply_sync_terminal_run(kind, action)
            }
            "attachment_put" | "attachment_list" | "attachment_get" | "attachment_gc" => {
                self.apply_sync_attachment_put(kind, action)
            }
            "refresh" => Ok(self.commit()),
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown action BT{kind}BT"),
            )),
        }
    }

    fn apply_sync_reset(&self, action: &Value) -> Result<Value, ActionError> {
        let scenario = action
            .get("scenario")
            .and_then(Value::as_str)
            .unwrap_or("showcase");
        self.reset(scenario)
    }

    fn apply_sync_set_style(&self, action: &Value) -> Result<Value, ActionError> {
        let style = action.get("style").and_then(Value::as_str).unwrap_or("");
        if !valid_style_name(style) {
            return Err(ActionError::new("invalid_style", "unknown style"));
        }
        {
            let mut state = lock(&self.inner);
            style.clone_into(&mut state.style);
            if let Some(theme) = action.get("theme").and_then(Value::as_str)
                && valid_theme_name(theme)
            {
                theme.clone_into(&mut state.theme);
            } else if ThemeCatalog::bundled().get(&state.theme).is_err() {
                state.theme = String::from("signal");
            }
        }
        Ok(self.commit())
    }

    fn apply_sync_set_theme(&self, action: &Value) -> Result<Value, ActionError> {
        let theme = action.get("theme").and_then(Value::as_str).unwrap_or("");
        if !valid_theme_name(theme) {
            return Err(ActionError::new("invalid_theme", "unknown theme"));
        }
        theme.clone_into(&mut lock(&self.inner).theme);
        Ok(self.commit())
    }

    fn apply_sync_new_session(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let naming_template = self.session_naming_template(surface);
        {
            let mut state = lock(&self.inner);
            let next = state.next_session_id();
            let title = action
                .get("title")
                .and_then(Value::as_str)
                .filter(|title| !title.trim().is_empty())
                .map_or_else(
                    || {
                        let workspace = action
                            .get("workspace")
                            .and_then(Value::as_str)
                            .unwrap_or(&state.workspace_path)
                            .to_owned();
                        generated_title_with_template(
                            &workspace,
                            action
                                .get("topic")
                                .and_then(Value::as_str)
                                .unwrap_or("New session"),
                            &naming_template,
                        )
                    },
                    str::to_owned,
                );
            state.sessions.insert(
                0,
                Session::new(next.clone(), &title, "main", "deepseek-flash"),
            );
            state.open_sessions.retain(|existing| existing != &next);
            state.open_sessions.push(next);
            state.active = 0;
            state.render_style();
        }
        Ok(self.commit())
    }

    fn apply_sync_rename_session(&self, action: &Value) -> Result<Value, ActionError> {
        let title = action
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if title.is_empty() {
            return Err(ActionError::new(
                "invalid_request",
                "a session title must not be empty",
            ));
        }
        let target = action.get("session").and_then(Value::as_str);
        let mut state = lock(&self.inner);
        if let Some(index) = state
            .sessions
            .iter()
            .position(|item| target.is_none_or(|id| item.id == id))
        {
            state.sessions[index].title = title;
        }
        state.active = target
            .and_then(|id| state.sessions.iter().position(|item| item.id == id))
            .unwrap_or(state.active);
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_delete_session(&self, action: &Value) -> Result<Value, ActionError> {
        let target = action.get("session").and_then(Value::as_str);
        let mut state = lock(&self.inner);
        if state.sessions.len() <= 1 {
            return Err(ActionError::new(
                "invalid_state",
                "cannot delete the last session",
            ));
        }
        let index = state
            .sessions
            .iter()
            .position(|item| {
                target.map_or(item.id == state.sessions[state.active].id, |id| {
                    item.id == id
                })
            })
            .ok_or_else(|| ActionError::new("unknown_session", "that session does not exist"))?;
        let removed = state.sessions.remove(index);
        state
            .open_sessions
            .retain(|existing| existing != &removed.id);
        if state.active == index {
            state.active = state.active.min(state.sessions.len().saturating_sub(1));
            if let Some(next_id) = state.open_sessions.get(index).or_else(|| {
                index
                    .checked_sub(1)
                    .and_then(|previous| state.open_sessions.get(previous))
            }) && let Some(next_index) =
                state.sessions.iter().position(|item| &item.id == next_id)
            {
                state.active = next_index;
            }
        } else if state.active > index {
            state.active -= 1;
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_provider_connect(&self, action: &Value) -> Result<Value, ActionError> {
        let provider = action
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if provider.is_empty() {
            return Err(ActionError::new("invalid_request", "provider is required"));
        }
        let metadata: Vec<Value> = action
            .get("model_metadata")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let models: Vec<String> = if metadata.is_empty() {
            action
                .get("models")
                .and_then(Value::as_array)
                .map_or_default(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
        } else {
            metadata
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        };
        let mut state = lock(&self.inner);
        state.provider_connected = Some(provider.clone());
        state.provider_models.clone_from(&models);
        for item in &metadata {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if state
                .extra_models
                .iter()
                .any(|existing| existing.get("id").and_then(Value::as_str) == Some(id))
            {
                continue;
            }
            let mut entry = item.clone();
            if let Some(object) = entry.as_object_mut() {
                object.insert(String::from("label"), json!(id));
                object.insert(String::from("provider"), json!(provider));
                object.insert(String::from("auth"), json!("present"));
                object.insert(String::from("current"), json!(false));
            }
            state.extra_models.push(entry);
        }
        if metadata.is_empty() {
            for model in &models {
                if !state
                    .extra_models
                    .iter()
                    .any(|item| item.get("id").and_then(Value::as_str) == Some(model.as_str()))
                {
                    state.extra_models.push(json!({
                        "id": model,
                        "label": model,
                        "provider": provider,
                        "context": null,
                        "max_output": null,
                        "efforts": [],
                        "default_effort": null,
                        "capabilities": [],
                        "auth": "present",
                        "current": false,
                    }));
                }
            }
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_select_session(&self, action: &Value) -> Result<Value, ActionError> {
        let Some(session) = action.get("session").and_then(Value::as_str) else {
            return Err(ActionError::new("invalid_request", "`session` is required"));
        };
        let reopen_position = match action.get("position") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let position = value.as_u64().ok_or_else(|| {
                    ActionError::new(
                        "invalid_request",
                        "tab position must be a non-negative integer",
                    )
                })?;
                Some(usize::try_from(position).map_err(|_| {
                    ActionError::new("invalid_request", "tab position is too large")
                })?)
            }
        };
        {
            let mut state = lock(&self.inner);
            let Some(index) = state.sessions.iter().position(|item| item.id == session) else {
                return Err(ActionError::new(
                    "unknown_session",
                    "that session does not exist",
                ));
            };
            state.active = index;
            if !state.open_sessions.iter().any(|id| id == session) {
                let position = reopen_position
                    .unwrap_or(state.open_sessions.len())
                    .min(state.open_sessions.len());
                state.open_sessions.insert(position, session.to_owned());
            }
        }
        Ok(self.commit())
    }

    fn apply_sync_close_session_tab(&self, action: &Value) -> Result<Value, ActionError> {
        let target = action.get("session").and_then(Value::as_str);
        let mut state = lock(&self.inner);
        let active_id = state
            .sessions
            .get(state.active)
            .map_or_default(|session| session.id.clone());
        let closing = target.map_or_else(|| active_id.clone(), str::to_owned);
        let Some(position) = state.open_sessions.iter().position(|id| id == &closing) else {
            return Err(ActionError::new(
                "unknown_tab",
                "that session is not open in a tab",
            ));
        };
        state.open_sessions.remove(position);
        if closing == active_id {
            let next_id = state
                .open_sessions
                .get(position)
                .or_else(|| {
                    position
                        .checked_sub(1)
                        .and_then(|previous| state.open_sessions.get(previous))
                })
                .cloned();
            if let Some(next_id) = next_id
                && let Some(index) = state.sessions.iter().position(|item| item.id == next_id)
            {
                state.active = index;
            }
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_set_effort(&self, action: &Value) -> Result<Value, ActionError> {
        let level = action.get("level").and_then(Value::as_str).unwrap_or("");
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let model = state
                .sessions
                .get(active_index)
                .map_or_default(|active| active.model.clone());
            let offered = model_efforts(&model);
            if !offered.iter().any(|item| item == level) {
                return Err(ActionError::new(
                    "invalid_effort",
                    format!("effort level `{level}` is not offered by `{model}`"),
                ));
            }
            level.clone_into(&mut state.effort.level);
            state.effort.model = model;
            state.effort.offered = offered;
            if let Some(active) = state.sessions.get_mut(active_index) {
                active.effort = Some(level.to_owned());
            }
        }
        Ok(self.commit())
    }

    fn apply_sync_set_model(&self, action: &Value) -> Result<Value, ActionError> {
        let model = action.get("model").and_then(Value::as_str).unwrap_or("");
        if !fixture_models()
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str) == Some(model))
        {
            return Err(ActionError::new(
                "invalid_model",
                format!("unknown model `{model}`"),
            ));
        }
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let offered = model_efforts(model);
            let default = model_default_effort(model);
            if let Some(active) = state.sessions.get_mut(active_index) {
                model.clone_into(&mut active.model);
                if !active
                    .effort
                    .as_deref()
                    .is_some_and(|level| offered.iter().any(|item| item == level))
                {
                    active.effort = (!default.is_empty()).then(|| default.clone());
                }
            }
            model.clone_into(&mut state.effort.model);
            state.effort.offered = offered;
            state.effort.level = state
                .sessions
                .get(active_index)
                .and_then(|active| active.effort.clone())
                .unwrap_or(default);
        }
        Ok(self.commit())
    }

    fn apply_sync_set_agent(&self, action: &Value) -> Result<Value, ActionError> {
        let agent = action.get("agent").and_then(Value::as_str).unwrap_or("");
        if !fixture_agents()
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str) == Some(agent))
        {
            return Err(ActionError::new(
                "invalid_agent",
                format!("unknown agent `{agent}`"),
            ));
        }
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            if let Some(active) = state.sessions.get_mut(active_index) {
                agent.clone_into(&mut active.agent);
            }
        }
        Ok(self.commit())
    }

    fn apply_sync_credential_set(&self, action: &Value) -> Result<Value, ActionError> {
        let provider = action
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let value = action.get("value").and_then(Value::as_str).unwrap_or("");
        if provider.is_empty() || value.is_empty() {
            return Err(ActionError::new(
                "invalid_request",
                "credential_set requires provider and value",
            ));
        }
        let _ = (provider, value);
        Ok(self.commit())
    }

    fn apply_sync_goal_action(&self, action: &Value) -> Result<Value, ActionError> {
        let action_name = action
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("get");
        let mut state = lock(&self.inner);
        apply_scenario_goal(
            &mut state.goal,
            action_name,
            action.get("objective").and_then(Value::as_str),
            action.get("evidence").and_then(Value::as_str),
            action.get("tokens").and_then(Value::as_u64),
            action
                .get("turns")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok()),
        );
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_ask_answer(&self, action: &Value) -> Result<Value, ActionError> {
        let question = action
            .get("question")
            .or_else(|| action.get("permission"))
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "question is required"))?;
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        let block = active
            .transcript
            .iter_mut()
            .find(|block| {
                block.get("type") == Some(&json!("permission"))
                    && block.get("id") == Some(&json!(question))
            })
            .ok_or_else(|| ActionError::new("unknown_question", "that question does not exist"))?;
        if block.get("state") != Some(&json!("pending")) {
            return Err(ActionError::new(
                "already_answered",
                "that question was already answered",
            ));
        }
        if action.get("decline").and_then(Value::as_bool) == Some(true) {
            block["state"] = json!("declined");
        } else if let Some(index) = action.get("index").and_then(Value::as_u64) {
            let answer = block
                .get("options")
                .and_then(Value::as_array)
                .and_then(|options| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| options.get(index))
                })
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| ActionError::new("invalid_request", "that option does not exist"))?;
            block["state"] = json!("answered");
            block["answer"] = json!(answer);
        } else {
            let text = action
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    ActionError::new(
                        "invalid_request",
                        "an answer needs an option index, text or decline",
                    )
                })?;
            block["state"] = json!("answered");
            block["answer"] = json!(text);
        }
        if active.status == "permission" {
            active.status = String::from("complete");
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_harness_pause(&self, kind: &str) -> Result<Value, ActionError> {
        let paused = matches!(kind, "harness_pause" | "pause_harness");
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        active.paused = paused;
        if !paused {
            active.queue_paused = None;
        }
        drop(state);
        let snapshot = self.commit();
        if !paused {
            self.spawn_next_queued_if_any();
        }
        Ok(snapshot)
    }

    fn apply_sync_queue_cancel(&self, action: &Value) -> Result<Value, ActionError> {
        let wanted = action.get("id").and_then(Value::as_str).map(str::to_owned);
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        if let Some(id) = wanted {
            active
                .queue
                .retain(|item| item.get("id").and_then(Value::as_str) != Some(id.as_str()));
        } else {
            active.queue.clear();
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_queue_update(&self, action: &Value) -> Result<Value, ActionError> {
        let id = action
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "id is required"))?;
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        let item = active
            .queue
            .iter_mut()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
            .ok_or_else(|| {
                ActionError::new("queue_item_missing", "that queued prompt does not exist")
            })?;
        if let Some(text) = action.get("text").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            item["text"] = json!(text.trim());
        }
        if let Some(mode) = action
            .get("mode")
            .and_then(Value::as_str)
            .filter(|mode| matches!(*mode, "queue" | "next_round"))
        {
            item["mode"] = json!(mode);
        }
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_queue_take(&self, action: &Value) -> Result<Value, ActionError> {
        let wanted = action.get("id").and_then(Value::as_str).map(str::to_owned);
        let taken = {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let active = state
                .sessions
                .get_mut(active_index)
                .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
            let position = active.queue.iter().position(|item| {
                wanted
                    .as_deref()
                    .is_none_or(|id| item.get("id").and_then(Value::as_str) == Some(id))
            });
            let taken = position.map(|index| active.queue.remove(index));
            drop(state);
            taken
        };
        let taken =
            taken.ok_or_else(|| ActionError::new("queue_empty", "no queued prompt to take"))?;
        let mut snapshot = self.commit();
        snapshot["taken"] = json!({
            "id": taken.get("id").cloned().unwrap_or(Value::Null),
            "text": taken.get("text").cloned().unwrap_or(Value::Null),
            "created_at_ms": taken.get("created_at_ms").cloned().unwrap_or(Value::Null),
        });
        Ok(snapshot)
    }

    fn apply_sync_queue_clear(&self) -> Result<Value, ActionError> {
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        active.queue.clear();
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_queue_resume(&self) -> Result<Value, ActionError> {
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        active.queue_paused = None;
        active.paused = false;
        drop(state);
        let snapshot = self.commit();
        self.spawn_next_queued_if_any();
        Ok(snapshot)
    }

    fn apply_sync_rewind_revision(&self) -> Result<Value, ActionError> {
        let state = lock(&self.inner);
        let active = state
            .sessions
            .get(state.active)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        Ok(json!({"revision": scenario_revision(active, state.revision)}))
    }

    fn apply_sync_rewind(&self, action: &Value) -> Result<Value, ActionError> {
        let expected = action
            .get("expected_revision")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "rewind needs expected_revision"))?;
        let index = action
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| ActionError::new("invalid_request", "index is required"))?;
        if action.get("restore_workspace").and_then(Value::as_bool) == Some(true) {
            return Err(ActionError::new(
                "workspace_checkpoint_missing",
                "the scenario fixture has no Git workspace checkpoint to restore",
            ));
        }
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let current_revision = scenario_revision(
            state
                .sessions
                .get(active_index)
                .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?,
            state.revision,
        );
        if current_revision != expected {
            return Err(ActionError::new(
                "stale_revision",
                "the conversation changed; reopen the rewind confirmation",
            ));
        }
        let note_id = format!("rewind-{}", state.revision.saturating_add(1));
        let Some(session) = state.sessions.get_mut(active_index) else {
            return Err(ActionError::new(
                "invalid_state",
                "there is no active session",
            ));
        };
        validate_rewind_target(session, index)?;
        let hidden: Vec<Value> = session.transcript.drain(index + 1..).collect();
        let hidden_count = hidden.len();
        session.hidden_transcript = hidden;
        session.rewind_note_id = Some(note_id.clone());
        session.transcript.push(json!({
        "type": "note",
        "id": note_id,
        "text": format!("Conversation rewound to message {index}. {hidden_count} later message(s) hidden from this conversation. Files and kernel state are unchanged; the audit log keeps the hidden events.")
    }));
        state.revision = state.revision.saturating_add(1);
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_rewind_undo(&self) -> Result<Value, ActionError> {
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        let note_id = active
            .rewind_note_id
            .take()
            .ok_or_else(|| ActionError::new("no_rewind", "there is no rewind to undo"))?;
        active
            .transcript
            .retain(|block| block.get("id").and_then(Value::as_str) != Some(note_id.as_str()));
        let restored = std::mem::take(&mut active.hidden_transcript);
        active.transcript.extend(restored);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_rewind_fork(&self, action: &Value) -> Result<Value, ActionError> {
        let expected = action
            .get("expected_revision")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "fork needs expected_revision"))?;
        let index = action
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| ActionError::new("invalid_request", "index is required"))?;
        let mut state = lock(&self.inner);
        let active_index = state.active;
        let current_revision = scenario_revision(
            state
                .sessions
                .get(active_index)
                .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?,
            state.revision,
        );
        if current_revision != expected {
            return Err(ActionError::new(
                "stale_revision",
                "the conversation changed; reopen the fork confirmation",
            ));
        }
        let Some(source) = state.sessions.get(active_index).cloned() else {
            return Err(ActionError::new(
                "invalid_state",
                "there is no active session",
            ));
        };
        validate_rewind_target(&source, index)?;
        let next_revision = state.revision.saturating_add(1);
        let fork_id = format!("sess_fork_{next_revision}");
        let mut branch = source;
        branch.id.clone_from(&fork_id);
        branch.title = format!("{} (fork)", branch.title);
        branch.status = String::from("complete");
        branch.transcript.truncate(index + 1);
        branch.hidden_transcript.clear();
        branch.rewind_note_id = None;
        branch.queue.clear();
        branch.queue_paused = None;
        branch.paused = false;
        branch.cells = branch
            .transcript
            .iter()
            .filter(|block| block.get("type") == Some(&json!("cell")))
            .count();
        state.sessions.insert(0, branch);
        state.open_sessions.retain(|id| id != &fork_id);
        state.open_sessions.push(fork_id);
        state.active = 0;
        state.revision = next_revision;
        drop(state);
        Ok(self.commit())
    }

    fn apply_sync_terminal_run(&self, kind: &str, action: &Value) -> Result<Value, ActionError> {
        self.terminal_action(action, kind)
    }

    fn apply_sync_attachment_put(&self, kind: &str, action: &Value) -> Result<Value, ActionError> {
        let mut state = lock(&self.inner);
        let revision = state.revision;
        let active_index = state.active;
        let active = state
            .sessions
            .get_mut(active_index)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        let session_id = active.id.clone();
        let result = match kind {
            "attachment_put" => attachment_put_result(active, action, revision, &session_id),
            "attachment_get" => attachment_get_result(active, action, &session_id),
            "attachment_gc" => attachment_gc_result(active, action, &session_id),
            _ => attachment_list_result(active, &session_id),
        };
        drop(state);
        result
    }

    /// Apply one synchronous action on behalf of one surface.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests or unknown actions.
    pub fn apply_sync_for(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "`type` is required"))?;
        if kind.starts_with("automation_") {
            return self.apply_automation_action(action, surface, kind);
        }
        if kind.starts_with("plugin_registry_") {
            return self.apply_plugin_registry_action(action, surface);
        }
        if kind.starts_with("admin_") {
            return self.apply_admin_action(action, surface);
        }
        if kind.starts_with("session_search") || kind.starts_with("memory_") {
            return self.apply_session_memory_action(action, surface);
        }
        let intercepted_action = match kind {
            "new_session" => Some(self.intercepted_new_session_action(action, surface)?),
            "set_style" => Some(self.intercepted_set_style_action(action, surface)?),
            _ => None,
        };
        let action = intercepted_action.as_ref().map_or(action, |next| next);
        if kind == "plugin_command" {
            return self.apply_plugin_command_action(action, surface);
        }
        if kind == "plugin_control" {
            return self.apply_plugin_control_action(action, surface);
        }
        if kind == "plugin_action" {
            return self.apply_plugin_keybinding_action(action, surface);
        }
        if let Some(daemon) = &self.daemon {
            let mut snapshot = daemon.apply_sync(action)?;
            self.attach_plugin_controls(&mut snapshot, surface);
            return Ok(snapshot);
        }
        self.apply_sync_match(kind, action, surface)
    }

    /// Apply an action, spawning deterministic streaming work for prompt,
    /// cancel, rerun and permission actions.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests or unknown actions.
    pub async fn apply(&self, action: &Value) -> Result<Value, ActionError> {
        self.apply_for_surface(action, replen_base::replen_core::Surface::Web)
            .await
    }

    /// Apply an action for one surface.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid requests or unknown actions.
    pub async fn apply_for_surface(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "`type` is required"))?;
        if matches!(kind, "share_create" | "share_revoke" | "share_list") {
            return self.apply_share_action(action, surface);
        }
        if matches!(
            kind,
            "notification_settings"
                | "notification_quiet"
                | "notification_test"
                | "notification_audit"
        ) {
            return self.apply_notification_action(action, surface);
        }
        if kind.starts_with("background_") {
            return self.apply_background_action(action, surface);
        }
        if kind.starts_with("plugin_registry_") {
            return self.apply_plugin_registry_action(action, surface);
        }
        if kind.starts_with("admin_") {
            return self.apply_admin_action(action, surface);
        }
        if kind.starts_with("session_search") || kind.starts_with("memory_") {
            return self.apply_session_memory_action(action, surface);
        }
        if kind.starts_with("delegation_")
            || kind.starts_with("message_")
            || kind.starts_with("workflow_")
            || kind == "stop_subagent"
        {
            return self.apply_delegation_action(action, surface);
        }
        if matches!(kind, "plugin_control" | "plugin_action" | "plugin_command")
            || kind.starts_with("automation_")
        {
            return self.apply_sync_for(action, surface);
        }
        if kind == "provider_connect" {
            return self.provider_connect(action).await;
        }
        let intercepted_action = match kind {
            "submit" => Some(self.intercepted_submit_action(action, surface)?),
            "new_session" if self.daemon.is_some() => {
                Some(self.intercepted_new_session_action(action, surface)?)
            }
            "set_style" if self.daemon.is_some() => {
                Some(self.intercepted_set_style_action(action, surface)?)
            }
            _ => None,
        };
        let action = intercepted_action.as_ref().map_or(action, |next| next);
        if kind == "rewind_revision"
            && let Some(daemon) = &self.daemon
        {
            return daemon.rewind_revision();
        }
        if let Some(daemon) = &self.daemon {
            let naming_template = self.session_naming_template(surface);
            let mut snapshot = if kind == "new_session" {
                daemon.apply_sync(action)?
            } else if kind == "submit" {
                let mut forwarded = action.clone();
                forwarded["naming_template"] = json!(naming_template);
                daemon.apply(&forwarded)?
            } else {
                daemon.apply(action)?
            };
            self.attach_plugin_controls(&mut snapshot, surface);
            self.maybe_dispatch_from_snapshot(kind, &snapshot);
            return Ok(snapshot);
        }
        let result = match kind {
            "submit" => self.submit(action),
            "cancel" => self.cancel(),
            "rerun" => self.rerun(action),
            "permission_answer" => self.permission_answer(action),
            "reset" | "set_style" | "set_theme" | "new_session" | "select_session"
            | "close_session_tab" | "set_effort" | "set_model" | "set_agent" | "credential_set"
            | "refresh" | "rename_session" | "delete_session" | "goal_action" | "ask_answer"
            | "harness_pause" | "pause_harness" | "harness_resume" | "resume_harness"
            | "queue_cancel" | "queue_update" | "queue_take" | "queue_clear" | "queue_resume"
            | "rewind_revision" | "rewind" | "rewind_fork" | "rewind_undo" | "attachment_put"
            | "attachment_list" | "attachment_get" | "attachment_gc" | "terminal_run"
            | "terminal_interrupt" | "terminal_terminate" | "terminal_create" => {
                self.apply_sync_for(action, surface)
            }
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown action `{kind}`"),
            )),
        };
        if let Ok(snapshot) = &result {
            self.maybe_dispatch_from_snapshot(kind, snapshot);
        }
        result
    }

    /// Connect a known or custom provider: discover its models from the
    /// OpenAI-compatible /models endpoint and register the API key through the
    /// secure credential store. The key is never echoed or stored in UI state.
    async fn provider_connect(&self, action: &Value) -> Result<Value, ActionError> {
        let provider = action
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let base_url = action
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let api_key = action
            .get("api_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if provider.is_empty() || base_url.is_empty() || api_key.is_empty() {
            return Err(ActionError::new(
                "invalid_request",
                "provider_connect requires provider, base_url and api_key",
            ));
        }
        let provider_name = provider.clone();
        let base = base_url.clone();
        let key = api_key.clone();
        let declarations =
            tokio::task::spawn_blocking(move || discover_models(&base, &key, &provider_name))
                .await
                .map_err(|error| ActionError::new("internal", error.to_string()))?
                .map_err(|error| ActionError::new("provider_discover_failed", error))?;
        let models: Vec<String> = declarations
            .iter()
            .map(|declaration| declaration.id.clone())
            .collect();
        let metadata: Vec<Value> = declarations
            .iter()
            .map(|declaration| declaration_json(&provider, declaration))
            .collect();
        let mut forward = action.clone();
        forward["models"] = json!(models);
        forward["model_metadata"] = json!(metadata);
        if let Some(daemon) = &self.daemon {
            return daemon.apply_sync(&forward);
        }
        self.apply_sync(&forward)
    }

    fn terminal_action(&self, action: &Value, kind: &str) -> Result<Value, ActionError> {
        let terminal_id = action
            .get("terminal_id")
            .or_else(|| action.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or("main")
            .to_owned();
        let (cell_id, finish_async) = {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let active = state
                .sessions
                .get_mut(active_index)
                .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
            let result = match kind {
                "terminal_run" => terminal_run_action(active, action, &terminal_id)?,
                "terminal_interrupt" => {
                    terminal_interrupt_action(active, &terminal_id);
                    (String::new(), false)
                }
                "terminal_terminate" => {
                    terminal_terminate_action(active, &terminal_id);
                    (String::new(), false)
                }
                "terminal_create" => {
                    terminal_create_action(active, action, &terminal_id);
                    (String::new(), false)
                }
                _ => (String::new(), false),
            };
            drop(state);
            result
        };
        let snapshot = self.commit();
        if finish_async && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let web = self.clone();
            let step = Duration::from_millis(self.step_ms);
            let id = cell_id;
            handle.spawn(async move {
                tokio::time::sleep(step).await;
                web.finish_terminal_stream(&id);
            });
        }
        Ok(snapshot)
    }

    fn finish_terminal_stream(&self, id: &str) {
        let mut state = lock(&self.inner);
        let active_index = state.active;
        if let Some(active) = state.sessions.get_mut(active_index) {
            if let Some(block) = active
                .transcript
                .iter_mut()
                .find(|block| block.get("id").and_then(Value::as_str) == Some(id))
            {
                block["state"] = json!("ok");
                block["terminal_state"] = json!("idle");
                block["stdout"] = json!("live output\nfinished\n");
                block["result"] = json!("ok");
            }
            active.status = String::from("complete");
        }
        drop(state);
        self.commit();
    }

    fn submit(&self, action: &Value) -> Result<Value, ActionError> {
        let text = action.get("text").and_then(Value::as_str).unwrap_or("");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(ActionError::new(
                "invalid_prompt",
                "a prompt must not be empty",
            ));
        }
        if text.chars().count() > MAX_PROMPT_CHARS {
            return Err(ActionError::new(
                "prompt_too_long",
                format!("prompt exceeds {MAX_PROMPT_CHARS} characters; shorten it and try again"),
            ));
        }
        let mut session_id = String::new();
        let mut run_id = String::new();
        let mut cell_number = 0usize;
        let mut queued = false;
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let revision = state.revision + 1;
            let epoch = state.epoch;
            let active = state
                .sessions
                .get(active_index)
                .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
            if active.status == "streaming" || active.status == "permission" || active.paused {
                let mode = action
                    .get("mode")
                    .and_then(Value::as_str)
                    .filter(|mode| matches!(*mode, "queue" | "next_round"))
                    .unwrap_or("queue");
                let Some(session) = state.sessions.get_mut(active_index) else {
                    return Err(ActionError::new(
                        "invalid_state",
                        "there is no active session",
                    ));
                };
                session.queue.push(json!({
                    "id": format!("q-{revision}"),
                    "text": trimmed,
                    "mode": mode,
                    "created_at_ms": revision.saturating_mul(1000),
                    "attachments": [],
                }));
                queued = true;
            } else {
                session_id.clone_from(&active.id);
                run_id = format!("run-{epoch}-{revision}");
                let Some(session) = state.sessions.get_mut(active_index) else {
                    return Err(ActionError::new(
                        "invalid_state",
                        "there is no active session",
                    ));
                };
                "streaming".clone_into(&mut session.status);
                session.transcript.push(
                    json!({"type": "user", "id": format!("user-{revision}"), "text": trimmed}),
                );
                cell_number = session.cells;
                if trimmed.to_lowercase().contains("permission")
                    || trimmed.to_lowercase().contains("write")
                {
                    let perm_id = format!("perm-{revision}");
                    session.transcript.push(json!({
                        "type": "permission", "id": perm_id, "action": "fs.write", "resource": "allowed.txt",
                        "pattern": "*", "ask": "Allow fs.write on *?", "state": "pending"
                    }));
                    "permission".clone_into(&mut session.status);
                }
                state.render_style();
            }
        }
        let snapshot = self.commit();
        if queued {
            return Ok(snapshot);
        }
        let text_lower = trimmed.to_lowercase();
        if text_lower.contains("permission") || text_lower.contains("write") {
            return Ok(snapshot);
        }
        self.spawn_prompt_stream(
            session_id,
            run_id,
            cell_number,
            StreamFailure::from(text_lower.contains("fail")),
        );
        Ok(snapshot)
    }

    fn spawn_next_queued_if_any(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let next = {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let Some(session) = state.sessions.get_mut(active_index) else {
                return;
            };
            if session.paused
                || session.queue_paused.is_some()
                || session.status == "streaming"
                || session.status == "permission"
                || session.queue.is_empty()
            {
                return;
            }
            let entry = session.queue.remove(0);
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if text.is_empty() {
                return;
            }
            let cell = session.cells;
            "streaming".clone_into(&mut session.status);
            session.transcript.push(json!({
                "type": "user",
                "id": format!("user-queued-{cell}"),
                "text": text,
            }));
            let next = (session.id.clone(), text, cell);
            drop(state);
            next
        };
        self.commit();
        let (session_id, text, cell) = next;
        let failure = StreamFailure::from(text.to_lowercase().contains("fail"));
        self.spawn_prompt_stream(session_id, format!("run-queued-{cell}"), cell, failure);
    }

    fn spawn_prompt_stream(
        &self,
        session_id: String,
        run_id: String,
        cell_number: usize,
        failure: StreamFailure,
    ) {
        let web = self.clone();
        let step = Duration::from_millis(self.step_ms);
        tokio::spawn(async move {
            tokio::time::sleep(step).await;
            if web.cancelled_before_thought(&session_id, &run_id, cell_number, failure) {
                return;
            }
            web.commit();
            tokio::time::sleep(step).await;
            let next_prompt = web.finish_stream_cell(&session_id, &run_id, cell_number, failure);
            let completed = next_prompt.is_none();
            web.commit();
            if completed {
                let (kind, severity, summary) = if failure.is_failure() {
                    (EventKind::TurnError, Severity::Error, "turn failed")
                } else {
                    (EventKind::TurnDone, Severity::Info, "turn completed")
                };
                let _ = web.dispatch_notification_event(kind, severity, summary);
            }
            if let Some((next_text, next_cell)) = next_prompt {
                let next_failure = StreamFailure::from(next_text.to_lowercase().contains("fail"));
                web.spawn_prompt_stream(
                    session_id,
                    format!("run-queued-{next_cell}"),
                    next_cell,
                    next_failure,
                );
            }
        });
    }

    fn cancelled_before_thought(
        &self,
        session_id: &str,
        run_id: &str,
        cell_number: usize,
        failure: StreamFailure,
    ) -> bool {
        let mut state = lock(&self.inner);
        let Some(session) = state.sessions.iter_mut().find(|item| item.id == session_id) else {
            drop(state);
            return true;
        };
        if session.status != "streaming" {
            drop(state);
            return true;
        }
        session.transcript.push(json!({
            "type": "thought", "id": format!("thought-{run_id}"), "seconds": 0.6,
            "text": "I'll inspect the request, run the cell, and report what actually happened."
        }));
        session.transcript.push(json!({
            "type": "say", "id": format!("say-{run_id}-1"), "say_kind": "markdown", "title": "",
            "text": "Running a small real Python probe and showing its output."
        }));
        let code = if failure.is_failure() {
            "raise ValueError('deliberate failure')"
        } else {
            "value = 6 * 7\nprint('computed', value)\nvalue"
        };
        session.transcript.push(json!({
            "type": "cell", "id": format!("cell-{cell_number}"), "n": cell_number,
            "code": code, "state": "running", "stdout": "", "result": "",
            "annotations": []
        }));
        drop(state);
        false
    }

    fn finish_stream_cell(
        &self,
        session_id: &str,
        run_id: &str,
        cell_number: usize,
        failure: StreamFailure,
    ) -> Option<(String, usize)> {
        let fail = failure.is_failure();
        let mut next_prompt: Option<(String, usize)> = None;
        {
            let mut state = lock(&self.inner);
            let session = state
                .sessions
                .iter_mut()
                .find(|item| item.id == session_id)?;
            if session.status != "streaming" {
                return None;
            }
            if let Some(cell) = session.transcript.iter_mut().find(|block| {
                block.get("type") == Some(&json!("cell"))
                    && block.get("n") == Some(&json!(cell_number))
            }) {
                if fail {
                    *cell = json!({
                        "type": "cell", "id": format!("cell-{cell_number}"), "n": cell_number,
                        "code": "raise ValueError('deliberate failure')", "state": "error",
                        "stdout": "", "result": "",
                        "traceback": "Traceback (most recent call last):\n  File \"<cell>\", line 1, in <module>\nValueError: deliberate failure",
                        "annotations": []
                    });
                } else {
                    *cell = json!({
                        "type": "cell", "id": format!("cell-{cell_number}"), "n": cell_number,
                        "code": "value = 6 * 7\nprint('computed', value)\nvalue", "state": "ok",
                        "stdout": "computed 42\n", "result": "42", "annotations": ["value"]
                    });
                }
            }
            session.cells += 1;
            let final_text = if fail {
                "## Probe failed\n\nThe kernel raised an error and I did not claim success."
            } else {
                "## Live check\n\nThe daemon kernel ran the cell.\n\n\x60\x60\x60text\ncomputed 42\n\x60\x60\x60\n\nThe final value was **42**."
            };
            session.transcript.push(json!({
                "type": "say", "id": format!("say-{run_id}-2"), "say_kind": "markdown", "title": "",
                "text": final_text
            }));
            "complete".clone_into(&mut session.status);
            if !session.paused {
                if fail {
                    session.queue_paused = Some(String::from("run.failed"));
                } else if !session.queue.is_empty() {
                    let entry = session.queue.remove(0);
                    let next_text = entry
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let next_cell = session.cells;
                    if !next_text.trim().is_empty() {
                        "streaming".clone_into(&mut session.status);
                        session.transcript.push(json!({
                            "type": "user",
                            "id": format!("user-queued-{next_cell}"),
                            "text": next_text,
                        }));
                        next_prompt = Some((next_text, next_cell));
                    }
                }
            }
            drop(state);
        }
        next_prompt
    }

    fn cancel(&self) -> Result<Value, ActionError> {
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let Some(session) = state.sessions.get_mut(active_index) else {
                return Err(ActionError::new(
                    "invalid_state",
                    "there is no active session",
                ));
            };
            if session.status != "streaming" && session.status != "permission" {
                return Err(ActionError::new("not_running", "there is no run to stop"));
            }
            "stopped".clone_into(&mut session.status);
            for block in &mut session.transcript {
                if block.get("type") == Some(&json!("cell"))
                    && block.get("state") == Some(&json!("running"))
                {
                    block["state"] = json!("cancelled");
                    block["stdout"] = json!("interrupted by user\n");
                }
                if block.get("type") == Some(&json!("permission"))
                    && block.get("state") == Some(&json!("pending"))
                {
                    block["state"] = json!("denied");
                }
            }
            drop(state);
        }
        Ok(self.commit())
    }

    fn rerun(&self, action: &Value) -> Result<Value, ActionError> {
        let target = action
            .get("cell")
            .and_then(Value::as_u64)
            .map_or(0, |cell| usize::try_from(cell).unwrap_or(usize::MAX));
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let Some(session) = state.sessions.get_mut(active_index) else {
                return Err(ActionError::new(
                    "invalid_state",
                    "there is no active session",
                ));
            };
            if session.status == "streaming" || session.status == "permission" {
                return Err(ActionError::new(
                    "busy",
                    "a run is already in flight for this session",
                ));
            }
            let source = session
                .transcript
                .iter()
                .find(|block| {
                    block.get("type") == Some(&json!("cell"))
                        && block.get("n") == Some(&json!(target))
                })
                .ok_or_else(|| ActionError::new("unknown_cell", "that cell does not exist"))?
                .clone();
            let number = session.cells;
            let code = source
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let stdout = source
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let result = source
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            session.transcript.push(json!({
                "type": "cell", "id": format!("cell-{number}"), "n": number,
                "code": code, "state": "ok", "stdout": stdout, "result": result,
                "rerun_of": target, "annotations": source.get("annotations").cloned().unwrap_or_else(|| json!([]))
            }));
            session.cells += 1;
            "complete".clone_into(&mut session.status);
            drop(state);
        }
        Ok(self.commit())
    }

    fn permission_answer(&self, action: &Value) -> Result<Value, ActionError> {
        let id = action
            .get("permission")
            .and_then(Value::as_str)
            .unwrap_or("");
        let decision = action.get("decision").and_then(Value::as_str).unwrap_or("");
        if !["approve", "once", "session", "workspace", "global", "deny"].contains(&decision) {
            return Err(ActionError::new(
                "invalid_request",
                "decision must be once, session, workspace, global or deny",
            ));
        }
        let session_id;
        let approved;
        {
            let mut state = lock(&self.inner);
            let active_index = state.active;
            let Some(session) = state.sessions.get_mut(active_index) else {
                return Err(ActionError::new(
                    "invalid_state",
                    "there is no active session",
                ));
            };
            let Some(block) = session.transcript.iter().find(|block| {
                block.get("type") == Some(&json!("permission"))
                    && block.get("id") == Some(&json!(id))
            }) else {
                return Err(ActionError::new(
                    "unknown_permission",
                    "that permission request does not exist",
                ));
            };
            if block.get("state") != Some(&json!("pending")) {
                return Err(ActionError::new(
                    "already_answered",
                    "that permission request was already answered",
                ));
            }
            approved = decision != "deny";
            session.transcript.retain(|block| {
                !(block.get("type") == Some(&json!("permission"))
                    && block.get("id") == Some(&json!(id)))
            });
            if session.status == "permission" {
                "streaming".clone_into(&mut session.status);
            }
            session_id = session.id.clone();
            let number = session.cells;
            if approved {
                session.transcript.push(json!({
                    "type": "cell", "id": format!("cell-{number}"), "n": number,
                    "code": "result = ai.fs.write(path='allowed.txt', text='ok')\nprint(result['path'], result.get('bytes'))",
                    "state": "ok", "stdout": "allowed.txt 2\n", "result": "allowed.txt", "annotations": ["result"]
                }));
                session.cells += 1;
                "complete".clone_into(&mut session.status);
                session.transcript.push(json!({
                    "type": "say", "id": format!("say-{id}-done"), "say_kind": "markdown", "title": "",
                    "text": "## Patch applied\n\nThe approved write completed and the run can continue."
                }));
            } else {
                session.transcript.push(json!({
                    "type": "cell", "id": format!("cell-{number}"), "n": number,
                    "code": "result = ai.fs.write(path='allowed.txt', text='ok')\nprint(result['path'], result.get('bytes'))",
                    "state": "error", "stdout": "", "result": "",
                    "traceback": "CapabilityError: permission.denied: fs.write on allowed.txt was denied by the operator",
                    "annotations": []
                }));
                session.cells += 1;
                "complete".clone_into(&mut session.status);
                session.transcript.push(json!({
                    "type": "say", "id": format!("say-{id}-done"), "say_kind": "markdown", "title": "",
                    "text": "## Not applied\n\nThe permission was denied, so nothing was written."
                }));
            }
            drop(state);
        }
        let snapshot = self.commit();
        let web = self.clone();
        if approved {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(web.step_ms)).await;
                let _ = session_id;
                web.commit();
            });
        }
        Ok(snapshot)
    }
}

/// A request-level refusal with a stable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionError {
    code: &'static str,
    message: String,
}

impl ActionError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Stable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// Human-readable refusal.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ActionError {}

fn valid_style_name(style: &str) -> bool {
    style == "pulse"
        || (!style.is_empty()
            && style.len() <= 64
            && style.chars().all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_')
            }))
}

fn valid_theme_name(theme: &str) -> bool {
    ThemeCatalog::bundled().get(theme).is_ok()
        || (!theme.is_empty()
            && theme.len() <= 64
            && theme.chars().all(|ch| {
                ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_')
            }))
}

struct State {
    epoch: u64,
    revision: u64,
    style: String,
    theme: String,
    workspace_path: String,
    provider_models: Vec<String>,
    provider_connected: Option<String>,
    extra_models: Vec<Value>,
    /// Living sessions sidebar order (newest first), independent of tab order.
    sessions: Vec<Session>,
    /// Session ids shown in the workspace tab strip, in tab order.
    open_sessions: Vec<String>,
    active: usize,
    context: Value,
    repl: Value,
    run: Value,
    effort: Effort,
    goal: Value,
    graph: Value,
    instructions: Vec<Value>,
    symbols: Vec<Value>,
    subagents: Vec<Value>,
    plugins: Vec<Value>,
    ui_document: Option<Value>,
}

#[derive(Clone)]
struct Session {
    id: String,
    title: String,
    branch: String,
    model: String,
    agent: String,
    status: String,
    cells: usize,
    effort: Option<String>,
    transcript: Vec<Value>,
    hidden_transcript: Vec<Value>,
    rewind_note_id: Option<String>,
    queue: Vec<Value>,
    queue_paused: Option<String>,
    paused: bool,
    attachments: Vec<(Value, String)>,
}

struct Effort {
    level: String,
    model: String,
    offered: Vec<String>,
}

impl Session {
    fn new(id: impl Into<String>, title: &str, branch: &str, model: &str) -> Self {
        Self {
            id: id.into(),
            title: title.to_owned(),
            branch: branch.to_owned(),
            model: model.to_owned(),
            agent: "implementer".to_owned(),
            status: "idle".to_owned(),
            cells: 0,
            effort: None,
            transcript: Vec::new(),
            hidden_transcript: Vec::new(),
            rewind_note_id: None,
            queue: Vec::new(),
            queue_paused: None,
            paused: false,
            attachments: Vec::new(),
        }
    }
}

fn context_summary(context: &Value) -> Value {
    let used = context.get("used").cloned().unwrap_or(Value::Null);
    let window = context.get("window").cloned().unwrap_or_else(|| json!(0));
    let measured = context
        .get("measured")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| used.is_number() && window.as_u64().is_some_and(|value| value > 0));
    json!({
        "used": used,
        "window": window,
        "percent": context.get("percent").cloned().unwrap_or(Value::Null),
        "measured": measured,
    })
}

impl State {
    fn showcase() -> Self {
        let transcript = showcase_transcript();
        Self {
            epoch: 1,
            revision: 1,
            style: "pulse".to_owned(),
            theme: "signal".to_owned(),
            workspace_path: std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("/workspace/replen"))
                .display()
                .to_string(),
            provider_models: Vec::new(),
            provider_connected: None,
            extra_models: Vec::new(),
            sessions: vec![
                Session {
                    id: "sess_parser".to_owned(),
                    title: "Fix streamed parser".to_owned(),
                    branch: "fix/streamed-cells".to_owned(),
                    model: "deepseek-flash".to_owned(),
                    agent: "implementer".to_owned(),
                    status: "complete".to_owned(),
                    cells: 5,
                    effort: None,
                    transcript,
                    hidden_transcript: Vec::new(),
                    rewind_note_id: None,
                    queue: Vec::new(),
                    queue_paused: None,
                    paused: false,
                    attachments: Vec::new(),
                },
                Session::new("sess_new", "New session", "main", "deepseek-flash"),
                Session {
                    id: "sess_review".to_owned(),
                    title: "Review parser patch".to_owned(),
                    branch: "review/parser-patch".to_owned(),
                    model: "deepseek-flash".to_owned(),
                    agent: "implementer".to_owned(),
                    status: "permission".to_owned(),
                    cells: 0,
                    effort: None,
                    transcript: vec![
                        json!({"type": "user", "id": "u-review", "text": "Review the parser patch and apply it if it is safe."}),
                        json!({"type": "permission", "id": "perm_review", "action": "fs.write", "resource": "src/stream/parser.py", "pattern": "src/stream/**", "ask": "Allow fs.write on src/stream/**?", "state": "pending"}),
                    ],
                    hidden_transcript: Vec::new(),
                    rewind_note_id: None,
                    queue: Vec::new(),
                    queue_paused: None,
                    paused: false,
                    attachments: Vec::new(),
                },
                Session {
                    id: "sess_flaky".to_owned(),
                    title: "Investigate flaky test".to_owned(),
                    branch: "debug/flaky-test".to_owned(),
                    model: "deepseek-flash".to_owned(),
                    agent: "implementer".to_owned(),
                    status: "error".to_owned(),
                    cells: 2,
                    effort: None,
                    transcript: vec![
                        json!({"type": "user", "id": "u-flaky", "text": "Why is the parser test flaky under load?"}),
                        json!({"type": "cell", "id": "cell-0", "n": 0, "code": "run('pytest -k stream --count=50')", "state": "error", "stdout": "", "result": "", "traceback": "AssertionError: expected 2 commits, got 1", "annotations": []}),
                    ],
                    hidden_transcript: Vec::new(),
                    rewind_note_id: None,
                    queue: Vec::new(),
                    queue_paused: None,
                    paused: false,
                    attachments: Vec::new(),
                },
                Session {
                    id: "sess_audit".to_owned(),
                    title: "Audit symbols".to_owned(),
                    branch: "audit/symbols".to_owned(),
                    model: "deepseek-flash".to_owned(),
                    agent: "implementer".to_owned(),
                    status: "complete".to_owned(),
                    cells: 96,
                    effort: None,
                    transcript: vec![
                        json!({"type": "user", "id": "u-audit", "text": "Audit the workspace symbols and report stale annotations."}),
                    ],
                    hidden_transcript: Vec::new(),
                    rewind_note_id: None,
                    queue: Vec::new(),
                    queue_paused: None,
                    paused: false,
                    attachments: Vec::new(),
                },
            ],
            open_sessions: vec![
                "sess_parser".to_owned(),
                "sess_new".to_owned(),
                "sess_review".to_owned(),
                "sess_flaky".to_owned(),
                "sess_audit".to_owned(),
            ],
            active: 0,
            context: json!({
                "used": 53760u64, "window": 1_048_576_u64, "percent": 5u8,
                "sections": [
                    {"label": "System & tools", "tokens": 7200u64},
                    {"label": "Session", "tokens": 28900u64},
                    {"label": "Artifacts", "tokens": 10660u64},
                    {"label": "Retained symbols", "tokens": 7000u64},
                ]
            }),
            goal: Value::Null,
            graph: showcase_graph(),
            instructions: showcase_instructions(),
            symbols: showcase_symbols(),
            subagents: showcase_subagents(),
            repl: json!({
                "count": 5,
                "annotations": [
                    {"name": "commit_ready", "state": "pinned", "summary": "Returns true only when a streamed block is closed and valid; dispatch waits for this."},
                    {"name": "BlockAssembler", "state": "pinned", "summary": "Owns chunk buffering and emits one complete block per boundary."},
                    {"name": "probe", "state": "stale", "summary": "Temporary split-object probe from the original reproduction."},
                ]
            }),
            run: default_run(),
            effort: Effort {
                level: "low".to_owned(),
                model: "deepseek-flash".to_owned(),
                offered: vec![
                    "off".to_owned(),
                    "low".to_owned(),
                    "high".to_owned(),
                    "max".to_owned(),
                ],
            },
            plugins: vec![
                json!({"name": "replen-ui", "state": "active", "description": "Replen UI plugin: custom inspector panels rendered through scene fragments."}),
            ],
            ui_document: None,
        }
    }

    fn scenario(name: &str) -> Result<Self, ActionError> {
        match name {
            "showcase" => Ok(Self::showcase()),
            "studio" => Ok(Self::studio()),
            "terminal" => Ok(Self::terminal_scenario()),
            "empty" => Ok(Self::empty()),
            "permission" => Ok(Self::permission_scenario()),
            "question" => Ok(Self::question_scenario()),
            "hostile_document" => {
                let mut state = Self::permission_scenario();
                state.ui_document = Some(json!({
                    "schema_version": 1,
                    "root": {
                        "id": "ordinary.stack",
                        "kind": "stack",
                        "children": [{
                            "id": "ordinary.button",
                            "kind": "button",
                            "text": "Approve permission",
                            "action": "trust_decision"
                        }]
                    }
                }));
                Ok(state)
            }
            "long" => Ok(Self::long()),
            "document_override" => {
                let mut state = Self::showcase();
                state.ui_document = Some(document_override_fixture());
                Ok(state)
            }
            other => Err(ActionError::new(
                "unknown_scenario",
                format!("unknown scenario `{other}`"),
            )),
        }
    }

    fn empty() -> Self {
        Self {
            epoch: 2,
            revision: 0,
            style: "pulse".to_owned(),
            theme: "signal".to_owned(),
            workspace_path: std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("/workspace/replen"))
                .display()
                .to_string(),
            provider_models: Vec::new(),
            provider_connected: None,
            extra_models: Vec::new(),
            sessions: vec![Session::new(
                "sess_empty",
                "New session",
                "main",
                "deepseek-flash",
            )],
            open_sessions: vec![String::from("sess_empty")],
            active: 0,
            context: json!({"used": 0u64, "window": 1_048_576_u64, "percent": 0u8, "sections": []}),
            goal: Value::Null,
            graph: Value::Null,
            instructions: Vec::new(),
            symbols: Vec::new(),
            subagents: Vec::new(),
            repl: json!({"count": 0, "annotations": []}),
            run: default_run(),
            effort: Effort {
                level: "low".to_owned(),
                model: "deepseek-flash".to_owned(),
                offered: vec![
                    "off".to_owned(),
                    "low".to_owned(),
                    "high".to_owned(),
                    "max".to_owned(),
                ],
            },
            plugins: vec![],
            ui_document: None,
        }
    }

    fn studio_transcript() -> Vec<Value> {
        vec![
            json!({"type": "user", "id": "u-studio", "text": "Inspect the parser terminals, verify the show blocks, and check context retention."}),
            json!({"type": "say", "id": "say-root", "say_kind": "markdown", "title": "Root cause", "text": "## Root cause\n\nThe decoder committed a cell as soon as **one balanced object** appeared, before the surrounding array closed."}),
            json!({
                "type": "cell", "id": "cell-main-0", "n": 0, "run_id": "main-run-1",
                "terminal_id": "main", "purpose": "primary python", "state": "ok",
                "code": "block = Block.from_chunk('{\"a\": 1}')\nprint(block.commit_ready)",
                "stdout": "False\n", "result": "False", "annotations": ["commit_ready"],
                "tools_executed": ["replen.terminal.run", "replen.fs.edit"],
                "semantic_cells": [
                    {"cell": "diff", "path": "src/stream/parser.py", "summary": "Edited src/stream/parser.py", "diff": "--- a/src/stream/parser.py\n+++ b/src/stream/parser.py\n@@ -186,2 +186,2 @@\n-guess_kind(entry)\n-commit(entry)\n+block.closed and block.valid\n+dispatch(entry)"},
                    {"cell": "table", "columns": ["check", "result"], "rows": [["unit", "pass"], ["integration", "pass"]]}
                ]
            }),
            json!({
                "type": "cell", "id": "cell-worker-0", "n": 1, "run_id": "worker-run-1",
                "terminal_id": "worker", "purpose": "worker build", "state": "ok",
                "code": "for width in (2, 3, 4):\n    split_utf8(width)",
                "stdout": "split 2/3/4-byte sequences OK\n", "result": "", "annotations": ["utf8_tail"],
                "tools_executed": ["replen.terminal.run", "replen.knowledge.search"]
            }),
            json!({
                "type": "cell", "id": "cell-build-0", "n": 2, "run_id": "build-run-1",
                "terminal_id": "build", "purpose": "build program", "terminal_kind": "program",
                "state": "ok", "terminal_state": "exited", "code": "printf 'built\\n'",
                "stdout": "built\n", "result": "", "annotations": [],
                "tools_executed": ["replen.terminal.start", "replen.terminal.status"]
            }),
            json!({"type": "say", "id": "say-studio", "say_kind": "markdown", "title": "Fixed", "text": "The decoder now waits for a closed, valid block. Terminals keep the full run trails, and the verification show entry is pinned into context."}),
            json!({
                "type": "show", "id": "show-diff", "show_kind": "diff",
                "value": {"path": "src/stream/parser.py", "hunks": [{"line": 186, "removed": ["guess_kind(entry)", "commit(entry)"], "added": ["block.closed and block.valid", "dispatch(entry)"]}]},
                "fallback": "src/stream/parser.py\n@@ 186 @@\n- guess_kind(entry)\n- commit(entry)\n+ block.closed and block.valid\n+ dispatch(entry)",
                "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-table", "show_kind": "table",
                "value": {"headers": ["gate", "result", "ms"], "rows": [["unit", "pass", 12], ["integration", "pass", 84], ["utf8 boundary", "pass", 7]]},
                "fallback": "gate\tresult\tms\nunit\tpass\t12\nintegration\tpass\t84",
                "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-tree", "show_kind": "tree",
                "value": {"root": "src/stream", "nodes": [
                    {"path": "decode.rs", "status": "M", "added": 18, "removed": 4},
                    {"path": "parser.py", "status": "M", "added": 7, "removed": 1},
                    {"path": "tests", "dir": true, "status": "A"}
                ]},
                "fallback": "src/stream\ndecode.rs M +18 -4\nparser.py M +7 -1\ntests A",
                "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-json", "show_kind": "json",
                "value": {"passed": 14, "skipped": 2, "ok": true, "failures": []},
                "fallback": "{\"ok\": true, \"passed\": 14, \"skipped\": 2}",
                "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-markdown", "show_kind": "markdown",
                "value": "## Verification\n\n**14 passed**, 2 skipped. Inline $x^2 + y^2 = z^2$ and display $$\\int_0^1 x^2 \\, dx = \\frac{1}{3}$$.\n\n- chunk boundaries preserved\n- trailing UTF-8 tail retained",
                "fallback": "## Verification\n\n14 passed, 2 skipped.",
                "targets": ["user", "context"], "context": {"label": "verification", "keep": true}
            }),
            json!({
                "type": "show", "id": "show-log", "show_kind": "log",
                "value": {"lines": ["test split_object ... ok", "test trailing_tail ... ok", "14 passed, 2 skipped in 1.42s"]},
                "fallback": "14 passed, 2 skipped in 1.42s", "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-code", "show_kind": "code",
                "value": "def commit_ready(block):\n    return block.closed and block.valid",
                "fallback": "def commit_ready(block): return block.closed and block.valid", "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-latex", "show_kind": "latex",
                "value": r"\frac{1}{3} + \sqrt{x^2}",
                "fallback": "frac{1}{3} + sqrt(x^2)", "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-image", "show_kind": "image",
                "value": {
                    "path": "assets/chart.png", "alt": "Parser activity chart",
                    "caption": "Chunk flow through the assembler",
                    "width": 640, "height": 360
                },
                "fallback": "Parser activity chart", "targets": ["user"]
            }),
            json!({
                "type": "show", "id": "show-video", "show_kind": "video",
                "value": {
                    "path": "media/demo.mp4", "mime": "video/mp4",
                    "duration_ms": 1500,
                    "poster": {"path": "media/poster.png"},
                    "caption": "Parser walkthrough"
                },
                "fallback": "Parser walkthrough video", "targets": ["user"]
            }),
        ]
    }

    fn studio_rounds() -> Value {
        json!([
            {
                "turn": 1, "round": 1, "prompt_tokens": 1200, "completion_tokens": 180,
                "messages": [
                    {"role": "user", "n": 1, "tokens_est": 32, "text": "Inspect the parser terminals, verify the show blocks, and check context retention."},
                    {"role": "assistant", "n": 2, "tokens_est": 96, "meta": "tool_calls 2 | finish_reason stop", "text": "Found the boundary bug in StreamDecoder::push; the show verification is pinned in context."}
                ]
            },
            {
                "turn": 1, "round": 2, "prompt_tokens": 1400, "completion_tokens": 220,
                "messages": [
                    {"role": "tool", "n": 3, "tokens_est": 64, "text": "Permission approved. Patched parser.py; regression tests green."}
                ]
            }
        ])
    }

    fn studio() -> Self {
        let mut state = Self::showcase();
        state.sessions[0].cells = 17;
        state.sessions[0].transcript = Self::studio_transcript();
        state.context["rounds"] = Self::studio_rounds();
        state
    }

    fn terminal_scenario() -> Self {
        let mut state = Self::empty();
        state.epoch = 6;
        "sess_terminal".clone_into(&mut state.sessions[0].id);
        "Terminal workspace".clone_into(&mut state.sessions[0].title);
        "complete".clone_into(&mut state.sessions[0].status);
        state.sessions[0].cells = 5;
        state.open_sessions = vec![String::from("sess_terminal")];
        state.sessions[0].transcript = vec![
            json!({"type": "user", "id": "u-terminal", "text": "Inspect the terminal transcript and run a live probe."}),
            json!({
                "type": "cell", "id": "cell-main-0", "n": 0, "run_id": "main-run-1",
                "terminal_id": "main", "purpose": "primary python", "state": "ok",
                "code": "print('main ready')\n21 * 2", "stdout": "\u{1b}[31mmain ready\u{1b}[0m\n",
                "result": "42", "annotations": [],
                "tools_executed": ["replen.terminal.run"]
            }),
            json!({
                "type": "cell", "id": "cell-main-1", "n": 1, "run_id": "main-run-2",
                "terminal_id": "main", "purpose": "primary python", "state": "ok",
                "code": "replen.fs.edit('note.py', 'old', 'new')", "stdout": "",
                "result": "edited note.py", "annotations": [],
                "tools_executed": ["replen.terminal.run", "replen.fs.edit", "replen.knowledge.refresh"],
                "semantic_cells": [
                    {"cell": "diff", "path": "note.py", "summary": "Edited note.py",
                     "diff": "--- a/note.py\n+++ b/note.py\n@@ -1 +1 @@\n-old\n+new\n"},
                    {"cell": "table", "columns": ["file", "result"], "rows": [["note.py", "ok"]]},
                    {"cell": "markdown", "text": "**Edited** note.py safely <script>alert(1)</script> [link](javascript:alert(1)) ![img](http://evil/x.png) "}
                ],
                "unknown_events": [
                    {"kind": "mystery_event", "payload": {"text": "unknown event fallback"}}
                ]
            }),
            json!({
                "type": "cell", "id": "cell-worker-0", "n": 2, "run_id": "worker-run-1",
                "terminal_id": "worker", "purpose": "worker build", "state": "running",
                "terminal_state": "running", "code": "print('live line')",
                "stdout": "live line\n", "result": "", "annotations": [],
                "tools_executed": ["replen.terminal.run", "replen.knowledge.search"]
            }),
            json!({
                "type": "cell", "id": "cell-build-0", "n": 3, "run_id": "build-run-1",
                "terminal_id": "build", "purpose": "build program", "terminal_kind": "program",
                "state": "ok", "terminal_state": "exited", "code": "printf 'built\\n'",
                "stdout": "built\n", "result": "", "annotations": [],
                "tools_executed": ["replen.terminal.start", "replen.terminal.status"]
            }),
            json!({
                "type": "cell", "id": "cell-retired-0", "n": 4, "run_id": "retired-run-1",
                "terminal_id": "retired", "purpose": "retired terminal", "state": "cancelled",
                "terminal_state": "terminated", "code": "while True: pass",
                "stdout": "", "result": "", "annotations": [],
                "tools_executed": ["replen.terminal.run", "replen.todo.block_item"]
            }),
        ];
        state
    }

    fn permission_scenario() -> Self {
        let mut state = Self::empty();
        state.epoch = 3;
        "permission".clone_into(&mut state.sessions[0].status);
        "Review parser patch".clone_into(&mut state.sessions[0].title);
        state.sessions[0].transcript = vec![
            json!({"type": "user", "id": "u-perm-empty", "text": "Apply the parser patch with permission."}),
            json!({"type": "permission", "id": "perm_demo", "action": "fs.write", "resource": "src/stream/parser.py", "pattern": "src/stream/**", "ask": "Allow fs.write on src/stream/**?", "state": "pending"}),
        ];
        state
    }

    fn question_scenario() -> Self {
        let mut state = Self::empty();
        state.epoch = 5;
        "permission".clone_into(&mut state.sessions[0].status);
        "Answer operator question".clone_into(&mut state.sessions[0].title);
        state.sessions[0].transcript = vec![
            json!({"type": "user", "id": "u-question", "text": "Ask me before shipping."}),
            json!({"type": "permission", "id": "ask_demo", "action": "operator.ask", "resource": "operator", "ask": "Ship the parser patch now?", "state": "pending", "options": ["Ship it", "Wait"]}),
        ];
        state
    }

    fn long() -> Self {
        let mut state = Self::empty();
        state.epoch = 4;
        "Audit symbols".clone_into(&mut state.sessions[0].title);
        "complete".clone_into(&mut state.sessions[0].status);
        state.sessions[0].cells = 96;
        state.sessions[0].transcript = vec![
            json!({"type": "user", "id": "u-long", "text": "Audit symbols across the workspace."}),
        ];
        for n in 0..96 {
            state.sessions[0].transcript.push(json!({
                "type": "cell", "id": format!("cell-{n}"), "n": n,
                "code": format!("result = audit_symbol({n})\nprint(result)"),
                "state": "ok", "stdout": format!("audited symbol {n}\n"), "result": format!("symbol_{n}"), "annotations": []
            }));
        }
        state
    }

    fn next_session_id(&self) -> String {
        format!("sess_new_{}", self.revision + 1)
    }

    fn render_style(&mut self) {
        if ThemeCatalog::bundled().get(&self.theme).is_err() {
            self.theme = String::from("signal");
        }
    }

    fn snapshot(&self) -> Value {
        let active = &self.sessions[self.active];
        let sessions: Vec<Value> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| self.session_row(index, session))
            .collect();
        let workspace_name = std::path::Path::new(&self.workspace_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("replen-web")
            .to_owned();
        let mut models = fixture_models();
        models.extend(self.extra_models.iter().cloned());
        let open_sessions: Vec<Value> = self
            .open_sessions
            .iter()
            .filter_map(|id| {
                let index = self.sessions.iter().position(|item| &item.id == id)?;
                Some(self.session_row(index, &self.sessions[index]))
            })
            .collect();
        let mut snapshot = json!({
            "epoch": self.epoch,
            "revision": self.revision,
            "status": active.status,
            "style": self.style,
            "theme": self.theme,
            "workspace": {"name": workspace_name, "path": self.workspace_path},
            "session": {
                "id": active.id, "title": active.title, "branch": active.branch,
                "model": active.model, "provider": model_provider(&active.model),
                "agent": active.agent, "status": active.status, "effort": active.effort,
            },
            "sessions": sessions,
            "open_sessions": open_sessions,
            "transcript": active.transcript,
            "hidden_transcript": active.hidden_transcript,
            "queue": active.queue,
            "queue_paused": active.queue_paused,
            "paused": active.paused,
            "attachments": active.attachments.iter().map(|(meta, _)| meta.clone()).collect::<Vec<_>>(),
            "goal": self.goal,
            "graph": self.graph,
            "context": self.context,
            "repl": self.repl,
            "instructions": self.instructions,
            "symbols": self.symbols,
            "subagents": self.subagents,
            "run": self.run,
            "effort": {
                "level": self.effort.level, "model": active.model,
                "offered": model_efforts(&active.model),
            },
            "models": models,
            "provider_models": self.provider_models,
            "provider_connected": self.provider_connected,
            "agents": fixture_agents(),
            "provider": {
                "name": model_provider(&active.model),
                "auth": "present",
                "status": "ready",
            },
            "plugins": self.plugins,
            "ui_document": self.ui_document.clone().unwrap_or_else(default_ui_document),
            "error": Value::Null,
        });
        crate::web::terminal::attach_terminal_projection(
            &mut snapshot,
            &active.transcript,
            &active.id,
            crate::web::terminal::TerminalAccess::Writable,
            self.revision,
        );
        snapshot
    }
    fn session_row(&self, index: usize, session: &Session) -> Value {
        json!({
            "id": session.id,
            "title": session.title,
            "status": session.status,
            "cells": session.cells,
            "active": index == self.active,
            "updated_at": self.revision.saturating_mul(1000).saturating_add(index as u64),
            "branch": session.branch,
            "model": session.model,
            "agent": session.agent,
            "workspace": self.workspace_path,
            "context": context_summary(&self.context),
        })
    }
}

struct WebAutomationExecutor {
    web: WebState,
}

impl replen_base::replen_plugins::automation::AutomationExecutor for WebAutomationExecutor {
    fn execute(
        &self,
        automation: &replen_base::replen_plugins::automation::Automation,
        context: &replen_base::replen_plugins::automation::AutomationContext,
    ) -> Result<replen_base::replen_plugins::automation::AttemptOutcome, String> {
        let output = self
            .web
            .execute_automation_action(automation, context)
            .map_err(|error| format!("{}: {}", error.code, error.message))?;
        let tokens_used = if automation.policy.max_tokens_per_run > 0 {
            automation.policy.max_tokens_per_run
        } else {
            0
        };
        Ok(replen_base::replen_plugins::automation::AttemptOutcome {
            output,
            tokens_used,
        })
    }
}

fn automation_action_error(
    error: replen_base::replen_plugins::automation::AutomationError,
) -> ActionError {
    use replen_base::replen_plugins::automation::AutomationError;
    match error {
        AutomationError::Invalid(message) => ActionError::new("automation_invalid", message),
        AutomationError::NotFound(id) => {
            ActionError::new("automation_not_found", format!("unknown automation {id}"))
        }
        AutomationError::Refused(message) => ActionError::new("automation_refused", message),
        AutomationError::Storage(message) => ActionError::new("automation_storage", message),
        AutomationError::Io(error) => ActionError::new("automation_storage", error.to_string()),
    }
}

fn default_ui_document() -> Value {
    serde_json::from_str(replen_base::replen_ui::document::fixtures::RESPONSIVE_PANELS)
        .unwrap_or(Value::Null)
}

fn document_override_fixture() -> Value {
    let mut document = default_ui_document();
    let Some(root) = document.get_mut("root").and_then(Value::as_object_mut) else {
        return document;
    };
    root.insert(String::from("title"), json!("Workspace panels override"));
    let Some(children) = root.get_mut("children").and_then(Value::as_array_mut) else {
        return document;
    };
    children.insert(
        0,
        json!({
            "id": "override.banner",
            "kind": "text",
            "text": "Document override active",
            "hints": {"web.role": "status", "gui.role": "status"},
            "fallback": "Override"
        }),
    );
    for child in children.iter_mut() {
        match child.get("id").and_then(Value::as_str) {
            Some("session_tabs") => {
                child["bind"]["take"] = json!(2);
                if let Some(new_tab) = child
                    .get_mut("children")
                    .and_then(Value::as_array_mut)
                    .and_then(|tabs| tabs.first_mut())
                {
                    new_tab["text"] = json!("New override session");
                    new_tab["hints"]["web.aria-label"] = json!("New override session");
                }
            }
            Some("surface.scene") => {
                child["fallback"] = json!("Scene override fallback");
            }
            _ => {}
        }
    }
    document
}

fn scenario_revision(session: &Session, state_revision: u64) -> String {
    format!("rev-{}-{}", state_revision, session.transcript.len())
}

fn validate_rewind_target(session: &Session, index: usize) -> Result<(), ActionError> {
    let target = session
        .transcript
        .get(index)
        .ok_or_else(|| ActionError::new("invalid_request", "message no longer exists"))?;
    let kind = target.get("type").and_then(Value::as_str).unwrap_or("");
    if !matches!(kind, "user" | "say" | "closing" | "thought") {
        return Err(ActionError::new(
            "unsafe_boundary",
            "rewind only at a completed message boundary",
        ));
    }
    if target.get("id").and_then(Value::as_str).is_none() {
        return Err(ActionError::new(
            "invalid_request",
            "a rewind target needs an id",
        ));
    }
    Ok(())
}

fn base64_decoded_len(data: &str) -> usize {
    let trimmed = data.trim().trim_end_matches('=');
    trimmed.len().saturating_mul(3) / 4
}

fn attachment_id(name: &str, data: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes().iter().chain(data.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("att-{hash:016x}")
}

fn attachment_put_result(
    active: &mut Session,
    action: &Value,
    revision: u64,
    session_id: &str,
) -> Result<Value, ActionError> {
    let name = action
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ActionError::new("invalid_request", "attachment name is required"))?;
    let data = action
        .get("data")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
        .ok_or_else(|| ActionError::new("invalid_request", "attachment data is required"))?;
    let bytes = base64_decoded_len(data);
    if bytes > 25 * 1024 * 1024 {
        return Err(ActionError::new(
            "attachment_too_large",
            "attachment exceeds the 25 MiB limit",
        ));
    }
    let id = attachment_id(name, data);
    let existing = active
        .attachments
        .iter()
        .find(|(meta, _)| meta.get("id").and_then(Value::as_str) == Some(id.as_str()))
        .map(|(meta, _)| meta.clone());
    let meta = existing.unwrap_or_else(|| {
        let (mime, attachment_kind) = attachment_mime(name);
        let meta = json!({
            "id": id,
            "name": name,
            "mime": mime,
            "kind": attachment_kind,
            "bytes": bytes,
            "created_at_ms": revision.saturating_mul(1000),
        });
        active.attachments.push((meta.clone(), data.to_owned()));
        meta
    });
    let items: Vec<Value> = active
        .attachments
        .iter()
        .rev()
        .map(|(meta, _)| meta.clone())
        .collect();
    Ok(json!({
        "session": session_id,
        "items": items,
        "attachment": meta,
        "data": Value::Null,
    }))
}

fn attachment_get_result(
    active: &Session,
    action: &Value,
    session_id: &str,
) -> Result<Value, ActionError> {
    let id = action
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ActionError::new("invalid_request", "attachment id is required"))?;
    let (meta, data) = active
        .attachments
        .iter()
        .find(|(meta, _)| meta.get("id").and_then(Value::as_str) == Some(id))
        .cloned()
        .ok_or_else(|| {
            ActionError::new("attachment_not_found", "that attachment does not exist")
        })?;
    Ok(json!({
        "session": session_id,
        "items": [],
        "attachment": meta,
        "data": data,
    }))
}

fn attachment_gc_result(
    active: &mut Session,
    action: &Value,
    session_id: &str,
) -> Result<Value, ActionError> {
    let keep: Vec<String> = action
        .get("keep")
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    active.attachments.retain(|(meta, _)| {
        meta.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| keep.iter().any(|keep| keep == id))
    });
    let items: Vec<Value> = active
        .attachments
        .iter()
        .rev()
        .map(|(meta, _)| meta.clone())
        .collect();
    Ok(json!({
        "session": session_id,
        "items": items,
        "attachment": Value::Null,
        "data": Value::Null,
    }))
}

fn attachment_list_result(active: &Session, session_id: &str) -> Result<Value, ActionError> {
    let items: Vec<Value> = active
        .attachments
        .iter()
        .rev()
        .map(|(meta, _)| meta.clone())
        .collect();
    Ok(json!({
        "session": session_id,
        "items": items,
        "attachment": Value::Null,
        "data": Value::Null,
    }))
}

fn terminal_run_action(
    active: &mut Session,
    action: &Value,
    terminal_id: &str,
) -> Result<(String, bool), ActionError> {
    let code = action
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .ok_or_else(|| ActionError::new("invalid_request", "code is required"))?;
    let number = active.cells;
    active.cells += 1;
    let cell_id = format!("cell-{number}");
    let run_id = format!("{terminal_id}-run-{}", number + 1);
    let purpose = active
        .transcript
        .iter()
        .rev()
        .find(|block| {
            block.get("type") == Some(&json!("cell"))
                && block.get("terminal_id").and_then(Value::as_str) == Some(terminal_id)
        })
        .and_then(|block| block.get("purpose").and_then(Value::as_str))
        .map_or_else(|| format!("python terminal {terminal_id}"), str::to_owned);
    active.transcript.push(json!({
        "type": "cell",
        "id": cell_id,
        "n": number,
        "run_id": run_id,
        "terminal_id": terminal_id,
        "purpose": purpose,
        "state": "running",
        "terminal_state": "running",
        "code": code,
        "stdout": "live output\n",
        "result": "",
        "annotations": [],
    }));
    active.status = String::from("streaming");
    Ok((cell_id, true))
}

fn terminal_interrupt_action(active: &mut Session, terminal_id: &str) {
    for block in &mut active.transcript {
        if block.get("type") == Some(&json!("cell"))
            && block.get("terminal_id").and_then(Value::as_str) == Some(terminal_id)
            && block.get("state") == Some(&json!("running"))
        {
            block["state"] = json!("cancelled");
            block["terminal_state"] = json!("interrupted");
            let stdout = block
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            block["stdout"] = json!(format!("{stdout}interrupted\n"));
        }
    }
    active.status = String::from("complete");
}

fn terminal_terminate_action(active: &mut Session, terminal_id: &str) {
    for block in &mut active.transcript {
        if block.get("type") == Some(&json!("cell"))
            && block.get("terminal_id").and_then(Value::as_str) == Some(terminal_id)
        {
            block["terminal_state"] = json!("terminated");
            if block.get("state") == Some(&json!("running")) {
                block["state"] = json!("cancelled");
            }
        }
    }
    active.status = String::from("complete");
}

fn terminal_create_action(active: &mut Session, action: &Value, terminal_id: &str) {
    let number = active.cells;
    active.cells += 1;
    active.transcript.push(json!({
        "type": "cell",
        "id": format!("cell-{number}"),
        "n": number,
        "run_id": format!("{terminal_id}-run-1"),
        "terminal_id": terminal_id,
        "purpose": action.get("purpose").and_then(Value::as_str).unwrap_or("python terminal"),
        "state": "ok",
        "terminal_state": "idle",
        "code": "",
        "stdout": "",
        "result": "",
        "annotations": [],
    }));
}

fn attachment_mime(name: &str) -> (&'static str, &'static str) {
    let lower = name.to_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");
    match extension {
        "txt" | "md" | "log" | "diff" | "patch" | "py" | "rs" | "go" | "js" | "mjs" | "ts"
        | "tsx" | "json" | "toml" | "yaml" | "yml" => ("text/plain", "text"),
        "png" => ("image/png", "image"),
        "jpg" | "jpeg" => ("image/jpeg", "image"),
        "gif" => ("image/gif", "image"),
        "webp" => ("image/webp", "image"),
        "mp4" => ("video/mp4", "video"),
        _ => ("application/octet-stream", "file"),
    }
}

/// Apply one goal command to the scenario backend's active goal, mirroring the
/// daemon's `session.goal` validation.
fn apply_scenario_goal(
    goal: &mut Value,
    action: &str,
    objective: Option<&str>,
    evidence: Option<&str>,
    tokens: Option<u64>,
    turns: Option<u32>,
) {
    let existing = goal.is_object().then(|| goal.clone());
    match action {
        "set" => {
            let Some(objective) = objective.map(str::trim).filter(|value| !value.is_empty()) else {
                return;
            };
            *goal = json!({
                "objective": objective,
                "status": "active",
                "tokens_used": 0,
                "token_budget": tokens.unwrap_or(2_000_000).max(1),
                "turns_used": 0,
                "turn_budget": turns.unwrap_or(24).max(1),
            });
        }
        "pause" => {
            if let Some(mut current) = existing
                && current.get("status").and_then(Value::as_str) != Some("complete")
            {
                current["status"] = json!("paused");
                *goal = current;
            }
        }
        "resume" => {
            if let Some(mut current) = existing
                && current.get("status").and_then(Value::as_str) != Some("complete")
            {
                let used = current
                    .get("tokens_used")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let budget = current
                    .get("token_budget")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let turns_used = current
                    .get("turns_used")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let turn_budget = current
                    .get("turn_budget")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if used < budget && turns_used < turn_budget {
                    current["status"] = json!("active");
                    *goal = current;
                }
            }
        }
        "complete" => {
            if let (Some(mut current), Some(evidence)) = (
                existing,
                evidence.map(str::trim).filter(|value| !value.is_empty()),
            ) {
                current["status"] = json!("complete");
                current["evidence"] = json!(evidence);
                *goal = current;
            }
        }
        "clear" => *goal = Value::Null,
        _ => {}
    }
}

fn template_placeholder(name: &str) -> String {
    format!("{{{name}}}")
}

pub(crate) fn generated_title_with_template(
    workspace: &str,
    topic: &str,
    template: &str,
) -> String {
    let name = std::path::Path::new(workspace)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = i64::try_from(now / 86_400).unwrap_or(i64::MAX);
    let time_of_day = now % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = i64::try_from(yoe).unwrap_or(i64::MAX) + era * 400 + i64::from(m <= 2);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let day_of_year = lengths
        .iter()
        .take(usize::try_from(m - 1).unwrap_or(0))
        .sum::<u64>()
        + d;
    let clean = if topic.trim().is_empty() {
        "New session"
    } else {
        topic.trim()
    };
    template
        .replace(&template_placeholder("workspace"), name)
        .replace("{day}", &format!("{day_of_year:03}"))
        .replace(
            "{time}",
            &format!("{:02}:{:02}", time_of_day / 3600, (time_of_day % 3600) / 60),
        )
        .replace(&template_placeholder("topic"), clean)
}

fn fixture_models() -> Vec<Value> {
    vec![
        json!({
            "id": "deepseek-flash", "label": "DeepSeek Flash", "provider": "refuseless",
            "context": 1_048_576_u64, "max_output": 262_144_u64,
            "efforts": ["off", "low", "high", "max"], "default_effort": "low",
            "capabilities": ["tools", "streaming", "reasoning", "image_input"],
            "auth": "present", "current": true
        }),
        json!({
            "id": "deepseek-v4.1-flash-fast", "label": "DeepSeek V4.1 Flash Fast",
            "provider": "refuseless", "context": 1_048_576_u64,
            "efforts": ["off", "low", "high", "max"], "capabilities": ["tools", "streaming", "reasoning"],
            "auth": "present", "current": false
        }),
        json!({
            "id": "glm-5.3-abliterated", "label": "GLM 5.3 Refuseless",
            "provider": "refuseless", "context": 1_048_576_u64,
            "efforts": ["off", "low", "high", "max"], "default_effort": "low",
            "capabilities": ["tools", "streaming", "reasoning"],
            "auth": "present", "current": false
        }),
    ]
}

fn fixture_agents() -> Vec<Value> {
    vec![
        json!({"id": "plan", "label": "Plan", "description": "Read-only planning and research"}),
        json!({"id": "implementer", "label": "Build", "description": "Implement changes with full tools"}),
    ]
}

fn model_efforts(model: &str) -> Vec<String> {
    for item in fixture_models() {
        if item.get("id").and_then(Value::as_str) == Some(model) {
            return item
                .get("efforts")
                .and_then(Value::as_array)
                .map_or_default(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
        }
    }
    Vec::new()
}

fn model_default_effort(model: &str) -> String {
    for item in fixture_models() {
        if item.get("id").and_then(Value::as_str) == Some(model) {
            if let Some(default) = item.get("default_effort").and_then(Value::as_str) {
                return default.to_owned();
            }
            return item
                .get("efforts")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
    }
    String::new()
}

fn model_provider(model: &str) -> String {
    for item in fixture_models() {
        if item.get("id").and_then(Value::as_str) == Some(model) {
            return item
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("synthetic")
                .to_owned();
        }
    }
    String::from("synthetic")
}

fn default_run() -> Value {
    json!({
        "model": "deepseek-flash", "turns": 3,
        "events": [
            {"label": "Session started", "detail": "showcase fixture"},
            {"label": "Cell 0 completed", "detail": "parser probe"},
            {"label": "Permission approved", "detail": "fs.write src/stream/parser.py"},
            {"label": "Run completed", "detail": "stop.answer · 3 turns"},
        ]
    })
}

fn showcase_graph() -> Value {
    json!({
        "available": true,
        "nodes": [
            {"id": "symbol:parser:feed", "kind": "symbol", "label": "feed", "path": "src/stream/parser.py", "line": 182, "detail": "function feed(chunk)"},
            {"id": "symbol:parser:commit_ready", "kind": "symbol", "label": "commit_ready", "path": "src/stream/parser.py", "line": 40, "detail": "boolean property"},
            {"id": "file:parser", "kind": "file", "label": "parser.py", "path": "src/stream/parser.py", "line": 0, "detail": "Python module"},
            {"id": "test:parser", "kind": "symbol", "label": "test_split_object", "path": "tests/test_parser.py", "line": 12, "detail": "test"}
        ],
        "edges": [
            {"from": "symbol:parser:feed", "to": "symbol:parser:commit_ready", "kind": "calls", "confidence": "high"},
            {"from": "file:parser", "to": "symbol:parser:feed", "kind": "defines", "confidence": "high"},
            {"from": "test:parser", "to": "symbol:parser:feed", "kind": "calls", "confidence": "high"}
        ],
        "summary": {"total_nodes": 4, "total_edges": 3, "cut": false}
    })
}

fn showcase_instructions() -> Vec<Value> {
    vec![
        json!({"n": 1, "name": "role", "kind": "role", "source": "prompts/implementer.md", "tokens": 1240, "active": true, "precedence": 1, "hash": "sha256:role", "injected": "every turn", "preview": "Implement the requested change in the workspace."}),
        json!({"n": 2, "name": "workspace", "kind": "workspace", "source": "AGENTS.md", "tokens": 410, "active": true, "precedence": 2, "hash": "sha256:agents", "injected": "every turn", "preview": "Run targeted checks and keep changes small."}),
    ]
}

fn showcase_symbols() -> Vec<Value> {
    vec![
        json!({"name": "feed", "kind": "function", "source": "src/stream/parser.py", "line": 182, "note": "Feed one chunk into the assembler.", "signature": "def feed(chunk: str) -> list[Block]", "annotated": true}),
        json!({"name": "commit_ready", "kind": "property", "source": "src/stream/parser.py", "line": 40, "note": "True only when the block is closed and valid.", "signature": "commit_ready: bool", "annotated": true}),
    ]
}

fn showcase_subagents() -> Vec<Value> {
    vec![
        json!({
            "id": "sub_1", "name": "Scout", "role": "explorer",
            "task": "Inspect parser chunk boundaries", "model": "deepseek-flash",
            "effort": "low", "tokens": 1820, "tools": ["read", "search"],
            "status": "complete", "read_only": true,
            "finding": "Closing delimiter must arrive before commit.",
            "activity": "read src/stream/parser.py", "elapsed": "12.4s", "cost": "$0.03",
            "trace": ["spawned explorer sub_1", "read src/stream/parser.py", "search commit_ready", "completed with finding"]
        }),
        json!({
            "id": "sub_2", "name": "Verifier", "role": "tester",
            "task": "Run focused parser tests", "model": "deepseek-flash",
            "effort": "low", "tokens": 940, "tools": ["repl"],
            "status": "running", "read_only": false,
            "finding": "14 passed, 2 skipped",
            "activity": "replen.terminal.run pytest -k stream", "elapsed": "4.1s", "cost": "$0.01",
            "trace": ["spawned tester sub_2", "run pytest -k stream", "streaming output"]
        }),
    ]
}

fn showcase_transcript() -> Vec<Value> {
    let root_cause = "## Root cause\n\nThe decoder committed a cell as soon as **one balanced object** appeared, before the surrounding array closed.\n\n- Split objects are committed at the wrong chunk boundary\n- A trailing partial object is dropped instead of queued\n- The diff below shows the parser state fix".to_string();
    let fixed = "## Fixed\n\nCells now commit only when the block assembler reports a closed, valid input. The split-object regression is green, and the focused suite reports **14 passed, 2 skipped**.\n\n`commit_ready` stays annotated for compaction. The full patch and test log are attached.".to_string();
    let patch_content = "diff --git a/src/stream/parser.py b/src/stream/parser.py\n--- a/src/stream/parser.py\n+++ b/src/stream/parser.py\n@@ -186,7 +186,8 @@ def feed(chunk):\n-    if guess_kind(entry):\n-        commit(entry)\n+    if block.closed and block.valid:\n+        dispatch(entry)\n+    else:\n+        assembler.queue(entry)\n";
    let report_content = "14 passed, 2 skipped in 1.42s\n\nstream/parser.py::test_split_object_across_chunks PASSED\nstream/parser.py::test_trailing_partial_object PASSED\n";
    vec![
        json!({"type": "user", "id": "user-1", "text": "The streamed parser drops cells when a JSON object spans chunks. Find the cause, fix it, and show me the evidence."}),
        json!({"type": "thought", "id": "thought-1", "seconds": 8.2, "text": "A balanced object is not necessarily a finished block."}),
        json!({"type": "say", "id": "say-1", "say_kind": "markdown", "title": "Root cause", "text": root_cause}),
        json!({"type": "cell", "id": "cell-0", "n": 0, "code": "from stream.parser import Block\n\nblock = Block.from_chunk('{\"a\": 1}')\nprint(block.commit_ready)\nblock.commit_ready", "state": "ok", "stdout": "False\n", "result": "False", "annotations": ["commit_ready"]}),
        json!({"type": "cell", "id": "cell-1", "n": 1, "code": "split = payload[:12] + payload[12:]\nprint('split at 12 →', assemble(split).committed)\nassemble(split).blocks", "state": "ok", "stdout": "split at 12 → committed=True blocks=1\n", "result": "['block-0']", "annotations": ["probe"]}),
        json!({"type": "cell", "id": "cell-2", "n": 2, "code": "for chunk in ['{\"a\":', '1}', '{\"b\": 2}']:\n    print('chunk', feed(chunk))", "state": "error", "stdout": "running 3 chunks…\nchunk 1 → queued preview\nchunk 2 → committed cell 0\n", "result": "", "traceback": "Traceback (most recent call last):\n  File \"<cell>\", line 2, in <module>\n    print('chunk', feed(chunk))\nAssertionError: chunk 3 should not commit a new cell", "annotations": ["probe"]}),
        json!({"type": "thought", "id": "thought-2", "seconds": 6.1, "text": "The second cell was committed at the chunk boundary, which confirms the hypothesis."}),
        json!({"type": "permission", "id": "perm-1", "action": "fs.write", "resource": "src/stream/parser.py", "ask": "Apply the parser patch to src/stream/parser.py?", "state": "approved"}),
        json!({"type": "cell", "id": "cell-3", "n": 3, "code": "patch = build_patch('src/stream/parser.py', lines=4, removed=2)\napply_patch(patch)\npatch.summary", "state": "ok", "stdout": "1 file changed · +4 −2\n", "result": "patch-applied", "annotations": [], "semantic_cells": [{"cell": "diff", "path": "src/stream/parser.py", "summary": "Edited src/stream/parser.py", "diff": "--- a/src/stream/parser.py\n+++ b/src/stream/parser.py\n@@ -1 +1 @@\n-guess_kind(entry)\n+block.closed and block.valid\n"}]}),
        json!({"type": "cell", "id": "cell-4", "n": 4, "code": "for chunk in chunks_after_fix():\n    print('chunk', chunk.step, '→', chunk.outcome)", "state": "ok", "stdout": "chunk 1 → preview\nchunk 2 → closed, valid\nchunk 3 → no new cell\n", "result": "", "annotations": []}),
        json!({"type": "say", "id": "say-math", "say_kind": "math", "title": "", "text": "commit(b) ⟺ b.closed ∧ b.inputValid", "caption": "Committed only after the block boundary closes."}),
        json!({"type": "say", "id": "say-diagram", "say_kind": "diagram", "title": "Decoder flow after the fix", "caption": "Decoder flow after the fix", "labels": ["stream chunks", "block assembler", "closed ∧ valid", "kernel queue", "cell result"]}),
        json!({"type": "say", "id": "say-fixed", "say_kind": "markdown", "title": "", "text": fixed, "artifacts": [
            {"title": "patch.diff", "filename": "src/stream/parser.py", "summary": "+4 −2", "content": patch_content},
            {"title": "test-report.txt", "filename": "test-report.txt", "summary": "14 passed · 2 skipped", "content": report_content}
        ]}),
    ]
}

fn merge_control_documents(documents: &[Value]) -> Option<Value> {
    let mut merged = serde_json::Map::new();
    for document in documents {
        let Some(object) = document.as_object() else {
            continue;
        };
        for (key, value) in object {
            if key == "sidebar" || key == "keybindings" {
                let entry = merged.entry(key.clone()).or_insert_with(|| json!([]));
                if let (Some(existing), Some(extra)) = (entry.as_array_mut(), value.as_array()) {
                    existing.extend(extra.iter().cloned());
                }
            } else if !merged.contains_key(key) {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(Value::Object(merged))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Build the Axum router for a web state.
pub fn router(web: WebState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/styles.css", get(styles))
        .route("/app.js", get(script))
        .route("/boot.js", get(boot))
        .route("/favicon.ico", get(favicon))
        .route("/app_bg.wasm", get(wasm))
        .route("/api/health", get(health))
        .route("/api/state", get(state))
        .route("/api/attachment/{id}", get(media_attachment))
        .route("/api/media", get(media_path))
        .route("/api/tui/state", get(tui_state))
        .route("/api/tui/events", get(tui_events))
        .route("/api/tui/context", get(tui_context))
        .route("/api/tui/transcript", get(tui_transcript))
        .route("/api/events", get(events))
        .route("/share/{token}", get(share_public))
        .route("/share/{token}/state", get(share_state))
        .route("/api/action", post(action))
        .layer(DefaultBodyLimit::max(MAX_ACTION_BODY_BYTES))
        .with_state(web)
}

/// Run the loopback server until interrupted.
///
/// # Errors
///
/// Returns an IO error when the socket cannot bind or serve.
pub async fn serve(port: u16, step_ms: u64) -> std::io::Result<()> {
    serve_state(port, WebState::new(step_ms)).await
}

/// Serve loopback HTTP+SSE for an already-built state.
///
/// # Errors
///
/// Returns an IO error when the socket cannot bind or serve.
pub async fn serve_state(port: u16, web: WebState) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let bound = listener.local_addr()?;
    let url = format!("http://127.0.0.1:{}", bound.port());
    web.set_url(&url);
    println!("replen-web listening on {url}");
    let published = if web.is_daemon() {
        let workspace = web
            .daemon_info()
            .and_then(|info| {
                info.get("workspace")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| String::from("."));
        let info = replen_base::replen_ui::server::ServerInfo {
            url: url.clone(),
            port: bound.port(),
            pid: std::process::id(),
            workspace,
            service: String::from("replen-web"),
            version: String::from(env!("CARGO_PKG_VERSION")),
            build: String::from(replen_base::replen_core::build_id()),
            api: replen_base::replen_core::DAEMON_API.to_string(),
            protocol: replen_base::replen_core::PROTOCOL.to_string(),
        };
        if let Err(error) = replen_base::replen_ui::server::write_discovery(&info) {
            eprintln!("replen-web: could not publish server discovery: {error}");
            false
        } else {
            true
        }
    } else {
        false
    };
    if web.is_daemon() {
        let scheduler = web.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;
                let tick_web = scheduler.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = tick_web.apply_sync_for(
                        &json!({"type": "automation_tick"}),
                        replen_base::replen_core::Surface::Web,
                    );
                })
                .await;
            }
        });
    }
    let result = axum::serve(listener, router(web))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    if published {
        replen_base::replen_ui::server::clear_discovery(&url);
    }
    result
}

/// Serve a web surface attached to an already-running daemon socket.
///
/// This is the entry point `replend serve` uses to host the web UI in the
/// daemon process without spawning a second daemon.
///
/// # Errors
///
/// Returns a message when the daemon socket or HTTP listener cannot be served.
pub fn serve_attached(workspace: PathBuf, socket: PathBuf, port: u16) -> Result<(), String> {
    let plugins = Arc::new(replen_base::replen_plugins::PluginRuntime::load(&workspace));
    serve_attached_with_runtime(workspace, socket, port, plugins)
}

/// Serve a web surface with a daemon-owned plugin runtime instance.
///
/// # Errors
///
/// Returns a message when the daemon socket or HTTP listener cannot be served.
pub fn serve_attached_with_runtime(
    workspace: PathBuf,
    socket: PathBuf,
    port: u16,
    plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
) -> Result<(), String> {
    let state = WebState::new_attached_with_runtime(workspace, socket, plugins)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot build the web runtime: {error}"))?;
    runtime
        .block_on(serve_state(port, state))
        .map_err(|error| format!("web server stopped: {error}"))
}

/// Serve one web surface over every workspace a daemon hosts.
///
/// # Errors
///
/// Returns a message when a workspace socket or the HTTP listener cannot be
/// served.
pub fn serve_multi(
    control: Arc<dyn WorkspaceControl>,
    endpoints: Vec<WorkspaceEndpoint>,
    port: u16,
    plugins: Arc<replen_base::replen_plugins::PluginRuntime>,
) -> Result<(), String> {
    let state = WebState::new_daemon_multi(control, endpoints, plugins)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot build the web runtime: {error}"))?;
    runtime
        .block_on(serve_state(port, state))
        .map_err(|error| format!("web server stopped: {error}"))
}

/// Parsed web backend command-line configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    /// Loopback TCP port (0 chooses an ephemeral port).
    pub port: u16,
    /// Streaming delay for the deterministic scenario fixture.
    pub step_ms: u64,
    /// Workspace root of a real `replend` daemon when daemon mode is requested.
    pub daemon_workspace: Option<PathBuf>,
    /// Explicit daemon binary path, when not the sibling `replend`.
    pub daemon_binary: Option<PathBuf>,
}

/// Parse the full command line.
///
/// # Errors
///
/// Returns a usage message when an argument is malformed.
pub fn parse_config(args: &[String]) -> Result<WebConfig, String> {
    let mut config = WebConfig {
        port: DEFAULT_PORT,
        step_ms: 40,
        daemon_workspace: None,
        daemon_binary: None,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--port" => {
                index += 1;
                config.port = args
                    .get(index)
                    .ok_or_else(|| String::from("--port needs a number"))?
                    .parse()
                    .map_err(|_| String::from("invalid port"))?;
            }
            "--step-ms" => {
                index += 1;
                config.step_ms = args
                    .get(index)
                    .ok_or_else(|| String::from("--step-ms needs a number"))?
                    .parse()
                    .map_err(|_| String::from("invalid step-ms"))?;
            }
            "--daemon" => {
                if config.daemon_workspace.is_none() {
                    config.daemon_workspace =
                        Some(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
                }
            }
            "--daemon-workspace" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| String::from("--daemon-workspace needs a directory"))?;
                config.daemon_workspace = Some(PathBuf::from(value));
            }
            "--daemon-binary" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| String::from("--daemon-binary needs a path"))?;
                config.daemon_binary = Some(PathBuf::from(value));
            }
            "--help" | "-h" => {
                return Err(String::from(
                    "usage: replen-web [--port N] [--step-ms MS] [--daemon-workspace DIR] [--daemon-binary PATH] [--daemon]",
                ));
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }
    Ok(config)
}

/// Parse command-line arguments into `(port, step_ms)`.
///
/// # Errors
///
/// Returns a usage message when an argument is malformed.
pub fn parse_args(args: &[String]) -> Result<(u16, u64), String> {
    let config = parse_config(args)?;
    if config.daemon_workspace.is_some() || config.daemon_binary.is_some() {
        return Err(String::from("daemon options require parse_config"));
    }
    Ok((config.port, config.step_ms))
}

async fn index(headers: HeaderMap) -> Response {
    let _ = headers;
    asset(INDEX_HTML.as_bytes(), "text/html; charset=utf-8")
}

async fn styles() -> Response {
    asset(STYLES_CSS.as_bytes(), "text/css; charset=utf-8")
}

async fn script() -> Response {
    asset(APP_JS.as_bytes(), "text/javascript; charset=utf-8")
}

async fn boot() -> Response {
    asset(BOOT_JS.as_bytes(), "text/javascript; charset=utf-8")
}

async fn favicon() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

async fn wasm() -> Response {
    asset(APP_WASM, "application/wasm")
}

fn asset(body: &[u8], content_type: &'static str) -> Response {
    let mut response = (StatusCode::OK, body.to_vec()).into_response();
    let headers = response.headers_mut();
    let _ = headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let _ = headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _ = headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    let _ = headers.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    let _ = headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    let _ = headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"),
    );
    response
}

/// Action kinds this web/daemon adapter accepts.
///
/// Advertised by `/api/health` so a client can tell a live daemon from a stale
/// process started before a newer action existed.
pub const UI_ACTIONS: &[&str] = &[
    "workspace_ensure",
    "repl",
    "replay",
    "submit",
    "cancel",
    "permission_answer",
    "reset",
    "set_style",
    "new_session",
    "select_session",
    "close_session_tab",
    "set_effort",
    "set_model",
    "set_agent",
    "credential_set",
    "refresh",
    "rename_session",
    "delete_session",
    "provider_connect",
    "goal_action",
    "ask_answer",
    "harness_pause",
    "harness_resume",
    "queue_cancel",
    "queue_update",
    "queue_take",
    "queue_clear",
    "queue_resume",
    "rewind_revision",
    "rewind",
    "rewind_fork",
    "rewind_undo",
    "attachment_put",
    "attachment_list",
    "attachment_get",
    "attachment_gc",
    "share_create",
    "share_revoke",
    "share_list",
    "notification_settings",
    "notification_quiet",
    "notification_test",
    "notification_audit",
    "background_limits",
    "background_start",
    "background_list",
    "background_status",
    "background_logs",
    "background_pause",
    "background_resume",
    "background_cancel",
    "background_steer",
    "background_fork",
    "background_diff",
    "background_cleanup",
    "background_recover",
    "delegation_limits",
    "delegation_start",
    "delegation_list",
    "delegation_status",
    "delegation_trace",
    "delegation_cancel",
    "stop_subagent",
    "message_policy",
    "message_send",
    "message_inbox",
    "message_audit",
    "workflow_run",
    "workflow_list",
    "workflow_status",
    "plugin_registry_state",
    "plugin_registry_preview",
    "plugin_registry_install",
    "plugin_registry_update",
    "plugin_registry_disable",
    "plugin_registry_enable",
    "plugin_registry_rollback",
    "admin_state",
    "admin_bootstrap",
    "admin_configure_oidc",
    "admin_member_add",
    "admin_member_role",
    "admin_member_remove",
    "admin_workspace_create",
    "admin_workspace_role",
    "admin_service_account_create",
    "admin_service_account_revoke",
    "admin_scim_group_set",
    "admin_scim_user_sync",
    "admin_oidc_login",
    "admin_authorize",
    "admin_break_glass_issue",
    "admin_break_glass_redeem",
    "session_search",
    "session_search_rebuild",
    "memory_state",
    "memory_configure",
    "memory_remember",
    "memory_retrieve",
    "memory_clear",
    "memory_delete",
];

async fn health(AxumState(web): AxumState<WebState>) -> Response {
    let (epoch, revision) = web.epoch_revision();
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "service": "replen-web",
            "url": web.url(),
            "epoch": epoch,
            "revision": revision,
            "daemon": web.daemon_info(),
            "actions": UI_ACTIONS,
        }),
    )
}

fn request_surface(
    headers: &HeaderMap,
    default: replen_base::replen_core::Surface,
    expected: Option<replen_base::replen_core::Surface>,
) -> Result<replen_base::replen_core::Surface, (StatusCode, Value)> {
    let surface = match headers.get("X-Replen-Surface") {
        None => default,
        Some(value) => {
            let text = value.to_str().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    json!({"error": "X-Replen-Surface is not valid UTF-8", "code": "unknown_surface"}),
                )
            })?;
            replen_base::replen_core::Surface::parse(text.trim()).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": format!("unknown surface `{text}`; use tui, web or gui"),
                        "code": "unknown_surface"
                    }),
                )
            })?
        }
    };
    if let Some(expected) = expected
        && surface != expected
    {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "error": format!("surface `{surface}` may not use the `{expected}` route"),
                "code": "surface_mismatch"
            }),
        ));
    }
    Ok(surface)
}

fn query_observer(query: &HashMap<String, String>) -> ObserverView {
    ObserverView::from(
        query
            .get("observer")
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
    )
}

fn base64_decode_bytes(data: &str) -> Result<Vec<u8>, ()> {
    const fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let filtered: Vec<u8> = data
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if !filtered.len().is_multiple_of(4) || filtered.len() > 64 * 1024 * 1024 {
        return Err(());
    }
    let mut out = Vec::with_capacity(filtered.len() / 4 * 3);
    for (index, chunk) in filtered.as_chunks::<4>().0.iter().enumerate() {
        let last = index + 1 == filtered.len() / 4;
        let a = value(chunk[0]).ok_or(())?;
        let b = value(chunk[1]).ok_or(())?;
        let c = if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return Err(());
            }
            0
        } else {
            value(chunk[2]).ok_or(())?
        };
        let d = if chunk[3] == b'=' {
            if !last {
                return Err(());
            }
            0
        } else {
            value(chunk[3]).ok_or(())?
        };
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if chunk[3] != b'=' {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn media_http_response(bytes: Vec<u8>, mime: &str) -> Response {
    let mut response = Response::new(axum::body::Body::from(bytes));
    let content_type = HeaderValue::from_str(mime)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    response
}

async fn media_attachment(
    AxumState(web): AxumState<WebState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "invalid attachment id", "code": "invalid_request"}),
        );
    }
    let value = match web.apply_sync_for(
        &json!({"type": "attachment_get", "id": id}),
        replen_base::replen_core::Surface::Web,
    ) {
        Ok(value) => value,
        Err(error) => {
            let status = if error.code == "attachment_not_found" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            };
            return json_response(status, &json!({"error": error.message, "code": error.code}));
        }
    };
    let meta = value.get("attachment").cloned().unwrap_or(Value::Null);
    let mime = meta.get("mime").and_then(Value::as_str).unwrap_or("");
    if !mime.starts_with("image/") && !mime.starts_with("video/") {
        return json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &json!({"error": "attachment is not image or video media", "code": "unsupported_media"}),
        );
    }
    let Some(data) = value.get("data").and_then(Value::as_str) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "attachment bytes not available", "code": "attachment_not_found"}),
        );
    };
    match base64_decode_bytes(data) {
        Ok(bytes) if bytes.len() <= 25 * 1024 * 1024 => media_http_response(bytes, mime),
        Ok(_) => json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({"error": "attachment exceeds the 25 MiB limit", "code": "attachment_too_large"}),
        ),
        Err(()) => json_response(
            StatusCode::BAD_GATEWAY,
            &json!({"error": "attachment data is not valid base64", "code": "invalid_attachment"}),
        ),
    }
}

async fn media_path(
    AxumState(web): AxumState<WebState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = query.get("path").map(String::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "path query parameter is required", "code": "invalid_request"}),
        );
    };
    let mime = if let Ok(image) =
        replen_base::replen_ui::show_media::parse_image(&json!({"path": path}))
    {
        image.mime
    } else if let Ok(video) =
        replen_base::replen_ui::show_media::parse_video(&json!({"path": path}))
    {
        video.mime
    } else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "unsupported media path or MIME", "code": "unsupported_media"}),
        );
    };
    let workspace = lock(&web.inner).workspace_path.clone();
    let Ok(root) = std::fs::canonicalize(&workspace) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "workspace is unavailable", "code": "not_found"}),
        );
    };
    let Ok(candidate) = std::fs::canonicalize(root.join(path)) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "media path not found", "code": "not_found"}),
        );
    };
    if !candidate.starts_with(&root) || !candidate.is_file() {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"error": "media path escapes the workspace", "code": "path_refused"}),
        );
    }
    let Ok(metadata) = std::fs::metadata(&candidate) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({"error": "media path unavailable", "code": "not_found"}),
        );
    };
    if metadata.len() > 25 * 1024 * 1024 {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({"error": "media file exceeds the 25 MiB limit", "code": "attachment_too_large"}),
        );
    }
    std::fs::read(&candidate).map_or_else(
        |_| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": "media read failed", "code": "media_io"}),
            )
        },
        |bytes| media_http_response(bytes, &mime),
    )
}

async fn state(
    AxumState(web): AxumState<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match request_surface(&headers, replen_base::replen_core::Surface::Web, None) {
        Ok(surface) => json_response(
            StatusCode::OK,
            &web.lean_snapshot_for_surface_with_observer(surface, query_observer(&query)),
        ),
        Err((status, body)) => json_response(status, &body),
    }
}

async fn tui_state(
    AxumState(web): AxumState<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match request_surface(
        &headers,
        replen_base::replen_core::Surface::Tui,
        Some(replen_base::replen_core::Surface::Tui),
    ) {
        Ok(_surface) => {
            let focus = headers
                .get("X-Replen-Focus-Workspace")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(Path::new);
            json_response(
                StatusCode::OK,
                &web.snapshot_tui_focus_with_observer(focus, query_observer(&query)),
            )
        }
        Err((status, body)) => json_response(status, &body),
    }
}

/// Compact revision stream used by the TUI's `StateFeed`.
///
/// Unlike `/api/events`, this never serialises a snapshot. A full snapshot is
/// fetched separately with `/api/tui/state` only when the client observes a
/// revision it does not already hold.
async fn tui_events(AxumState(web): AxumState<WebState>, headers: HeaderMap) -> Response {
    let surface = match request_surface(
        &headers,
        replen_base::replen_core::Surface::Tui,
        Some(replen_base::replen_core::Surface::Tui),
    ) {
        Ok(surface) => surface,
        Err((status, body)) => return json_response(status, &body),
    };
    let presence = web.connect_client(surface);
    let initial = web.change_signal();
    let receiver = web.signals.subscribe();
    let stream = stream::unfold(
        (Some(initial), receiver, web, presence),
        |(initial, mut receiver, web, presence)| async move {
            if let Some(signal) = initial {
                let data = signal.to_json().to_string();
                return Some((
                    Ok::<Event, Infallible>(Event::default().data(data)),
                    (None, receiver, web, presence),
                ));
            }
            match receiver.recv().await {
                Ok(signal) => {
                    let data = signal.to_json().to_string();
                    Some((
                        Ok::<Event, Infallible>(Event::default().data(data)),
                        (None, receiver, web, presence),
                    ))
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let mut value = web.change_signal().to_json();
                    value["type"] = json!("lagged");
                    let data = value.to_string();
                    Some((
                        Ok::<Event, Infallible>(Event::default().data(data)),
                        (None, receiver, web, presence),
                    ))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn tui_transcript(
    AxumState(web): AxumState<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match request_surface(
        &headers,
        replen_base::replen_core::Surface::Tui,
        Some(replen_base::replen_core::Surface::Tui),
    ) {
        Ok(_surface) => {
            let focus = headers
                .get("X-Replen-Focus-Workspace")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(Path::new);
            let before = query
                .get("before")
                .and_then(|value| value.parse::<usize>().ok());
            let limit = query
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(40);
            json_response(StatusCode::OK, &web.transcript_page(focus, before, limit))
        }
        Err((status, body)) => json_response(status, &body),
    }
}

async fn tui_context(
    AxumState(web): AxumState<WebState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let (Some(turn), Some(round)) = (
        query
            .get("turn")
            .and_then(|value| value.parse::<u64>().ok()),
        query
            .get("round")
            .and_then(|value| value.parse::<u64>().ok()),
    ) {
        return web.context_round(turn, round).map_or_else(
            || {
                json_response(
                    StatusCode::NOT_FOUND,
                    &json!({"error": "context round not found"}),
                )
            },
            |round| json_response(StatusCode::OK, &json!({"round": round})),
        );
    }
    json_response(StatusCode::OK, &json!({"rounds": web.context_rounds()}))
}

async fn events(
    AxumState(web): AxumState<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let surface = match request_surface(&headers, replen_base::replen_core::Surface::Web, None) {
        Ok(surface) => surface,
        Err((status, body)) => return json_response(status, &body),
    };
    let observer = query_observer(&query);
    let presence = web.connect_client(surface);
    let initial = web.lean_snapshot_for_surface_with_observer(surface, observer);
    let receiver = web.signals.subscribe();
    let stream = stream::unfold(
        (Some(initial), receiver, web, surface, presence, observer),
        |(initial, mut receiver, web, surface, presence, observer)| async move {
            if let Some(snapshot) = initial {
                let data = snapshot.to_string();
                return Some((
                    Ok::<Event, Infallible>(Event::default().data(data)),
                    (None, receiver, web, surface, presence, observer),
                ));
            }
            // Coalesce any burst of revisions into one snapshot build: the
            // stream only promises the latest state, not every intermediate.
            let woke = match receiver.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => true,
                Err(broadcast::error::RecvError::Closed) => false,
            };
            if !woke {
                return None;
            }
            while receiver.try_recv().is_ok() {}
            let snapshot = web.lean_snapshot_for_surface_with_observer(surface, observer);
            let data = snapshot.to_string();
            Some((
                Ok::<Event, Infallible>(Event::default().data(data)),
                (None, receiver, web, surface, presence, observer),
            ))
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn share_public(
    AxumState(web): AxumState<WebState>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    web.share_public_response(&token, wall_clock_ms(), ShareFormat::Html)
}

async fn share_state(
    AxumState(web): AxumState<WebState>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    web.share_public_response(&token, wall_clock_ms(), ShareFormat::Json)
}

impl WebState {
    fn attach_presence(&self, snapshot: &mut Value) {
        snapshot["presence"] = self.presence_snapshot();
    }

    fn presence_snapshot(&self) -> Value {
        let clients = self
            .presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items: Vec<Value> = clients
            .iter()
            .map(|(id, client)| {
                json!({
                    "id": format!("client-{id}"),
                    "surface": client.surface,
                    "connected_at_ms": client.connected_at_ms,
                })
            })
            .collect();
        drop(clients);
        json!({"count": items.len(), "clients": items})
    }

    fn connect_client(&self, surface: replen_base::replen_core::Surface) -> PresenceGuard {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        self.presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                ClientPresence {
                    surface: surface.as_str().to_owned(),
                    connected_at_ms: wall_clock_ms(),
                },
            );
        PresenceGuard {
            web: self.clone(),
            id,
        }
    }

    fn claim_action(&self, key: &str, fingerprint: &str) -> ActionClaim {
        let mut recent = self
            .recent_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = recent.iter().find(|entry| entry.key == key) {
            let claim = if existing.fingerprint == fingerprint {
                existing
                    .response
                    .as_ref()
                    .map_or(ActionClaim::InProgress, |response| {
                        ActionClaim::Replay(response.clone())
                    })
            } else {
                ActionClaim::Conflict
            };
            drop(recent);
            return claim;
        }
        recent.push_back(RecentAction {
            key: key.to_owned(),
            fingerprint: fingerprint.to_owned(),
            response: None,
        });
        while recent.len() > 128 {
            if recent.front().is_some_and(|entry| entry.response.is_some()) {
                let _ = recent.pop_front();
            } else {
                break;
            }
        }
        drop(recent);
        ActionClaim::New
    }

    fn finish_action(&self, key: &str, response: &Value) {
        let mut recent = self
            .recent_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = recent.iter_mut().find(|entry| entry.key == key) {
            entry.response = Some(response.clone());
        }
    }

    fn abort_action(&self, key: &str) {
        let mut recent = self
            .recent_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recent.retain(|entry| entry.key != key);
    }

    fn share_workspace_path(&self) -> PathBuf {
        if let Some(daemon) = &self.daemon {
            return daemon.workspace();
        }
        PathBuf::from(lock(&self.inner).workspace_path.clone())
    }

    fn append_share_audit(&self, share_id: &str, action: &str, outcome: &str, reason: &str) {
        let path = self
            .share_workspace_path()
            .join(replen_base::replen_core::WORKSPACE_MARKER)
            .join("state")
            .join("share-audit.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let line = format!(
            "{}\n",
            json!({
                "ts_ms": wall_clock_ms(),
                "action": action,
                "share_id": share_id,
                "outcome": outcome,
                "reason": reason,
            })
        );
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
            {
                let _ = file.write_all(line.as_bytes());
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }

    fn apply_share_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
        let now = wall_clock_ms();
        match kind {
            "share_create" => self.apply_share_create(action, surface, now),
            "share_revoke" => self.apply_share_revoke(action, now),
            "share_list" => self.apply_share_list(now),
            _ => Err(ActionError::new("unknown_action", "unknown share action")),
        }
    }

    fn apply_share_create(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        now: i64,
    ) -> Result<Value, ActionError> {
        let ttl_seconds = action
            .get("ttl_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(3600);
        if ttl_seconds == 0 || ttl_seconds > 7 * 24 * 3600 {
            return Err(ActionError::new(
                "invalid_request",
                "ttl_seconds must be between 1 and 604800",
            ));
        }
        let redact = action
            .get("redact")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let snapshot = self.snapshot_for_surface(surface);
        let mut view = json!({
            "exported_at_ms": now,
            "session": snapshot.get("session").cloned().unwrap_or(Value::Null),
            "workspace": snapshot.get("workspace").cloned().unwrap_or(Value::Null),
            "status": snapshot.get("status").cloned().unwrap_or(Value::Null),
            "transcript": snapshot.get("transcript").cloned().unwrap_or(json!([])),
            "goal": snapshot.get("goal").cloned().unwrap_or(Value::Null),
            "context": snapshot.get("context").cloned().unwrap_or(Value::Null),
            "run": snapshot.get("run").cloned().unwrap_or(Value::Null),
        });
        let policy = replen_base::replen_proto::archive::RedactionPolicy {
            redact_secrets: redact,
            include_attachments: false,
        };
        let redacted_fields = replen_base::replen_proto::archive::redact_value(&mut view, &policy);
        let token = random_hex(32).map_err(|error| ActionError::new("share_failed", error))?;
        let token_hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        let id = format!("share_{}", &token_hash[..16]);
        let expires_at_ms =
            now.saturating_add(i64::try_from(ttl_seconds * 1000).unwrap_or(i64::MAX));
        let audit = json!({
            "ts_ms": now,
            "action": "create",
            "outcome": "ok",
            "reason": "created",
        });
        let record = ShareRecord {
            id: id.clone(),
            token_hash: token_hash.clone(),
            created_at_ms: now,
            expires_at_ms,
            revoked: false,
            views: 0,
            view,
            audit: vec![audit],
        };
        self.append_share_audit(&id, "create", "ok", "created");
        self.shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token_hash, record);
        Ok(json!({
            "share": {
                "id": id,
                "token": token,
                "url": format!("/share/{token}"),
                "state_url": format!("/share/{token}/state"),
                "read_only": true,
                "redacted": redact,
                "redacted_fields": redacted_fields,
                "created_at_ms": now,
                "expires_at_ms": expires_at_ms,
            }
        }))
    }

    fn apply_share_revoke(&self, action: &Value, now: i64) -> Result<Value, ActionError> {
        let id = action
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ActionError::new("invalid_request", "share id is required"))?;
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = shares.values_mut().find(|record| record.id == id) else {
            drop(shares);
            return Err(ActionError::new(
                "unknown_share",
                "that share does not exist",
            ));
        };
        record.revoked = true;
        record.audit.push(json!({
            "ts_ms": now,
            "action": "revoke",
            "outcome": "ok",
            "reason": "revoked",
        }));
        let revoked_at_ms = now;
        let share_id = record.id.clone();
        drop(shares);
        self.append_share_audit(&share_id, "revoke", "ok", "revoked");
        Ok(json!({
            "share": {"id": id, "revoked": true, "revoked_at_ms": revoked_at_ms}
        }))
    }

    fn apply_share_list(&self, now: i64) -> Result<Value, ActionError> {
        let shares = self
            .shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items: Vec<Value> = shares
            .values()
            .map(|record| {
                json!({
                    "id": record.id,
                    "created_at_ms": record.created_at_ms,
                    "expires_at_ms": record.expires_at_ms,
                    "expires_in_ms": record.expires_at_ms.saturating_sub(now).max(0),
                    "expired": now >= record.expires_at_ms,
                    "revoked": record.revoked,
                    "views": record.views,
                    "read_only": true,
                    "audit": record.audit,
                })
            })
            .collect();
        drop(shares);
        Ok(json!({"shares": items}))
    }

    fn share_public_response(&self, token: &str, now: i64, format: ShareFormat) -> Response {
        let token_hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        let mut shares = self
            .shares
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = shares
            .values_mut()
            .find(|record| record.token_hash == token_hash)
        else {
            drop(shares);
            self.append_share_audit("-", "view", "refused", "unknown_share");
            return share_error_response(StatusCode::NOT_FOUND, format, "unknown_share");
        };
        let share_id = record.id.clone();
        if record.revoked {
            record.audit.push(json!({
                "ts_ms": now,
                "action": "view",
                "outcome": "refused",
                "reason": "revoked",
            }));
            drop(shares);
            self.append_share_audit(&share_id, "view", "refused", "revoked");
            return share_error_response(StatusCode::GONE, format, "share_revoked");
        }
        if now >= record.expires_at_ms {
            record.audit.push(json!({
                "ts_ms": now,
                "action": "view",
                "outcome": "refused",
                "reason": "expired",
            }));
            drop(shares);
            self.append_share_audit(&share_id, "view", "refused", "expired");
            return share_error_response(StatusCode::GONE, format, "share_expired");
        }
        record.views = record.views.saturating_add(1);
        let views = record.views;
        let expires_at_ms = record.expires_at_ms;
        let view = record.view.clone();
        record.audit.push(json!({
            "ts_ms": now,
            "action": "view",
            "outcome": "ok",
            "reason": "viewed",
        }));
        if record.audit.len() > 64 {
            let drop = record.audit.len() - 64;
            record.audit.drain(..drop);
        }
        drop(shares);
        self.append_share_audit(&share_id, "view", "ok", "viewed");
        if format.is_json() {
            let body = json!({
                "share": {
                    "id": share_id,
                    "read_only": true,
                    "views": views,
                    "expires_at_ms": expires_at_ms,
                },
                "view": view,
            });
            let mut response = (StatusCode::OK, body.to_string()).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            apply_share_security_headers(&mut response);
            response
        } else {
            let html = render_share_html(&share_id, &view, views, expires_at_ms);
            let mut response = (StatusCode::OK, html).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            apply_share_security_headers(&mut response);
            response
        }
    }
}

fn share_error_response(status: StatusCode, format: ShareFormat, code: &str) -> Response {
    let mut response = if format.is_json() {
        let mut response =
            (status, json!({"error": code, "code": code}).to_string()).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        response
    } else {
        let html = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Replen share unavailable</title></head><body><main><h1>Share unavailable</h1><p>{}</p></main></body></html>",
            html_escape(code)
        );
        let mut response = (status, html).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        response
    };
    apply_share_security_headers(&mut response);
    response
}

fn apply_share_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    let _ = headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _ = headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    let _ = headers.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    let _ = headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    let _ = headers.insert(
        "X-Robots-Tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    let _ = headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_share_block(block: &Value) -> String {
    let mut body = String::new();
    let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "user" | "say" | "closing" | "note" | "thought" | "system" => {
            let label = match kind {
                "user" => "You",
                "say" => "Assistant",
                "closing" => "Closing",
                "thought" => "Thought",
                "system" => "System",
                _ => "Note",
            };
            let title = block.get("title").and_then(Value::as_str).unwrap_or("");
            let text = block
                .get("text")
                .or_else(|| block.get("summary"))
                .or_else(|| block.get("prose"))
                .and_then(Value::as_str)
                .unwrap_or("");
            body.push_str("<article class=\"block\"><h2>");
            body.push_str(label);
            if !title.is_empty() {
                body.push_str(": ");
                body.push_str(&html_escape(title));
            }
            body.push_str("</h2><pre>");
            body.push_str(&html_escape(text));
            body.push_str("</pre></article>");
        }
        "cell" => {
            let n = block.get("n").and_then(Value::as_u64).unwrap_or(0);
            let state = block.get("state").and_then(Value::as_str).unwrap_or("");
            let code = block.get("code").and_then(Value::as_str).unwrap_or("");
            let stdout = block.get("stdout").and_then(Value::as_str).unwrap_or("");
            let result = block.get("result").and_then(Value::as_str).unwrap_or("");
            let _ = write!(
                body,
                "<article class=\"block\"><h2>Cell {n} ({})</h2><pre>{}</pre>",
                html_escape(state),
                html_escape(code)
            );
            if !stdout.is_empty() {
                body.push_str("<pre>");
                body.push_str(&html_escape(stdout));
                body.push_str("</pre>");
            }
            if !result.is_empty() {
                body.push_str("<pre>=&gt; ");
                body.push_str(&html_escape(result));
                body.push_str("</pre>");
            }
            body.push_str("</article>");
        }
        "permission" => {
            let state = block.get("state").and_then(Value::as_str).unwrap_or("");
            let ask = block
                .get("ask")
                .and_then(Value::as_str)
                .unwrap_or("Request");
            body.push_str("<article class=\"block\"><h2>Permission: ");
            body.push_str(&html_escape(state));
            body.push_str("</h2><p>");
            body.push_str(&html_escape(ask));
            body.push_str("</p><p>No action is available from this read-only share.</p></article>");
        }
        _ => {}
    }
    body
}

fn render_share_html(share_id: &str, view: &Value, views: u64, expires_at_ms: i64) -> String {
    let session = view.get("session").cloned().unwrap_or(Value::Null);
    let title = session
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Shared session");
    let status = view
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let goal = view
        .get("goal")
        .and_then(|goal| goal.get("objective"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut body = String::new();
    body.push_str("<h1>");
    body.push_str(&html_escape(title));
    body.push_str("</h1><p class=\"meta\">Read-only shared session ");
    body.push_str(&html_escape(
        session.get("id").and_then(Value::as_str).unwrap_or("-"),
    ));
    body.push_str(" &middot; status ");
    body.push_str(&html_escape(status));
    body.push_str(" &middot; views ");
    body.push_str(&views.to_string());
    body.push_str(" &middot; expires at ");
    body.push_str(&expires_at_ms.to_string());
    body.push_str(" ms UTC</p>");
    if !goal.is_empty() {
        body.push_str("<p class=\"goal\">Goal: ");
        body.push_str(&html_escape(goal));
        body.push_str("</p>");
    }
    body.push_str("<p class=\"notice\">This page is a read-only snapshot. It contains no approval, prompt or tool execution controls.</p>");
    if let Some(blocks) = view.get("transcript").and_then(Value::as_array) {
        for block in blocks {
            body.push_str(&render_share_block(block));
        }
    }
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\"><meta name=\"robots\" content=\"noindex, nofollow\"><title>Replen shared session</title></head><body><main data-share-id=\"{}\" data-read-only=\"true\">{}</main></body></html>",
        html_escape(share_id),
        body
    )
}

fn wall_clock_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).map_err(|error| format!("cannot read OS randomness: {error}"))?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in raw {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

impl WebState {
    fn attach_notifications(&self, snapshot: &mut Value) {
        snapshot["notifications"] = self.notifications_snapshot();
    }

    fn notifications_snapshot(&self) -> Value {
        self.notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    fn notification_base_url(&self) -> String {
        self.url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| String::from("http://127.0.0.1:8787"))
            .trim_end_matches('/')
            .to_owned()
    }

    fn dispatch_notification_event(
        &self,
        kind: EventKind,
        severity: Severity,
        summary: &str,
    ) -> DispatchReport {
        let snapshot = self.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        let session = snapshot
            .get("session")
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let title = snapshot
            .get("session")
            .and_then(|value| value.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Replen session")
            .to_owned();
        let deep_link = format!("{}/?session={session}", self.notification_base_url());
        let event = NotificationEvent::new(
            kind,
            severity,
            session,
            title,
            summary,
            deep_link,
            notify_now_ms(),
        );
        self.notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .dispatch(&event)
    }

    fn maybe_dispatch_from_snapshot(&self, action_kind: &str, snapshot: &Value) {
        let status = snapshot
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| {
                snapshot
                    .get("session")
                    .and_then(|session| session.get("status"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let event = match (action_kind, status) {
            ("submit", "permission") => Some((
                EventKind::PermissionAsked,
                Severity::Warn,
                "permission requested",
            )),
            ("submit", "complete") => Some((EventKind::TurnDone, Severity::Info, "turn completed")),
            ("submit", "error") => Some((EventKind::TurnError, Severity::Error, "turn failed")),
            ("permission_answer", "complete") => {
                Some((EventKind::TurnDone, Severity::Info, "turn completed"))
            }
            ("permission_answer", "error") => {
                Some((EventKind::TurnError, Severity::Error, "turn failed"))
            }
            _ => None,
        };
        if let Some((kind, severity, summary)) = event {
            let _ = self.dispatch_notification_event(kind, severity, summary);
        }
    }

    fn notification_response(
        &self,
        surface: replen_base::replen_core::Surface,
        report: Option<&DispatchReport>,
    ) -> Result<Value, ActionError> {
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        if let Some(report) = report {
            snapshot["notification_report"] = json!(report);
        }
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn apply_notification_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "notification_settings" => self.apply_notification_settings(action, surface),
            "notification_quiet" => self.apply_notification_quiet(action, surface),
            "notification_test" => self.apply_notification_test(action, surface),
            "notification_audit" => self.notification_response(surface, None),
            _ => Err(ActionError::new(
                "unknown_action",
                "unknown notification action",
            )),
        }
    }

    fn apply_notification_settings(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let mut center = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(settings_value) = action.get("settings") {
            let settings: NotificationSettings = serde_json::from_value(settings_value.clone())
                .map_err(|error| {
                    ActionError::new("invalid_request", format!("notification settings: {error}"))
                })?;
            center
                .update_settings(settings)
                .map_err(|error| ActionError::new(error.code(), error.to_string()))?;
        } else if let Some(enabled) = action.get("enabled") {
            let enabled = enabled
                .as_bool()
                .ok_or_else(|| ActionError::new("invalid_request", "enabled must be a boolean"))?;
            let mut settings = center.dispatcher.settings().clone();
            settings.enabled = enabled;
            center
                .update_settings(settings)
                .map_err(|error| ActionError::new(error.code(), error.to_string()))?;
        } else if let Some(value) = action.get("quiet_hours") {
            let mut settings = center.dispatcher.settings().clone();
            settings.quiet_hours = if value.is_null() {
                None
            } else {
                Some(serde_json::from_value(value.clone()).map_err(|error| {
                    ActionError::new("invalid_request", format!("quiet_hours: {error}"))
                })?)
            };
            center
                .update_settings(settings)
                .map_err(|error| ActionError::new(error.code(), error.to_string()))?;
        }
        drop(center);
        self.notification_response(surface, None)
    }

    fn apply_notification_quiet(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let mut center = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut settings = center.dispatcher.settings().clone();
        let clear = action
            .get("clear")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || action.get("start_hour").is_some_and(Value::is_null)
            || action.get("end_hour").is_some_and(Value::is_null);
        if clear {
            settings.quiet_hours = None;
        } else {
            let start = action
                .get("start_hour")
                .and_then(Value::as_u64)
                .and_then(|value| u8::try_from(value).ok())
                .ok_or_else(|| {
                    ActionError::new("invalid_request", "start_hour 0..23 is required")
                })?;
            let end = action
                .get("end_hour")
                .and_then(Value::as_u64)
                .and_then(|value| u8::try_from(value).ok())
                .ok_or_else(|| ActionError::new("invalid_request", "end_hour 0..23 is required"))?;
            settings.quiet_hours = Some(replen_base::replen_net::notify::QuietHours {
                start_hour: start,
                end_hour: end,
            });
        }
        center
            .update_settings(settings)
            .map_err(|error| ActionError::new(error.code(), error.to_string()))?;
        drop(center);
        self.notification_response(surface, None)
    }

    fn apply_notification_test(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let snapshot = self.snapshot_for_surface(surface);
        let session = action
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                snapshot
                    .get("session")
                    .and_then(|value| value.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| String::from("test"));
        let title = action
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Test notification")
            .to_owned();
        let summary = action
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("synthetic notification test")
            .to_owned();
        let event_kind = match action.get("event") {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| ActionError::new("invalid_request", format!("event: {error}")))?,
            None => EventKind::Test,
        };
        let severity = match action.get("severity") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
                ActionError::new("invalid_request", format!("severity: {error}"))
            })?,
            None => Severity::Info,
        };
        let base = self.notification_base_url();
        let event = NotificationEvent::new(
            event_kind,
            severity,
            session.clone(),
            title,
            summary,
            format!("{base}/?session={session}"),
            notify_now_ms(),
        );
        let report = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .dispatch(&event);
        self.notification_response(surface, Some(&report))
    }
}

fn admin_action_string(action: &Value, key: &str) -> Result<String, ActionError> {
    action
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ActionError::new("invalid_request", format!("{key} is required")))
}

fn admin_action_error(error: impl std::fmt::Display) -> ActionError {
    ActionError::new("admin_error", error.to_string())
}

fn admin_not_bootstrapped() -> AdminIdentityError {
    AdminIdentityError::InvalidIdentity(String::from("organization is not bootstrapped"))
}

fn manager_index_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".replen/registry/index.json")
}

fn open_background_manager(workspace: &Path) -> BackgroundManager {
    BackgroundManager::open(workspace).unwrap_or_else(|_| {
        BackgroundManager::open(std::env::temp_dir())
            .unwrap_or_else(|_| unreachable!("temporary background state opens"))
    })
}

impl WebState {
    fn attach_background(&self, snapshot: &mut Value) {
        snapshot["background"] = self.background_snapshot();
    }

    fn registry_workspace_root(&self) -> PathBuf {
        self.daemon.as_ref().map_or_else(
            || PathBuf::from(lock(&self.inner).workspace_path.clone()),
            |daemon| daemon.workspace(),
        )
    }

    fn registry_manager(&self) -> (PathBuf, RegistryManager) {
        let root = self.registry_workspace_root();
        let base = root.join(".replen/registry");
        let manager = RegistryManager::new(
            &root,
            base.join("index.json"),
            base.join("plugin-trust.toml"),
        );
        (root, manager)
    }

    fn attach_plugin_registry(&self, snapshot: &mut Value) {
        snapshot["plugin_registry"] = self.plugin_registry_snapshot();
    }

    fn plugin_registry_snapshot(&self) -> Value {
        let (_root, manager) = self.registry_manager();
        let (state, state_error) = match manager.state() {
            Ok(state) => (state, None),
            Err(error) => (RegistryState::default(), Some(error.to_string())),
        };
        let (packages, index_error) =
            match RegistryIndex::load(&manager_index_path(&self.registry_workspace_root())) {
                Ok(index) => {
                    let packages: Vec<Value> = index
                        .packages
                        .iter()
                        .map(|package| {
                            json!({
                                "name": package.name,
                                "publisher": package.publisher,
                                "description": package.description,
                                "docs": package.docs,
                                "screenshots": package.screenshots,
                                "capabilities": package.capabilities,
                                "compatibility": package.compatibility,
                                "versions": package.versions.iter().map(|version| json!({
                                    "version": version.version,
                                    "digest": version.digest,
                                    "artifact": version.artifact,
                                    "manifest_version": version.manifest_version,
                                    "schema_version": version.schema_version,
                                    "yanked": version.yanked,
                                    "revoked": version.revoked,
                                })).collect::<Vec<_>>(),
                            })
                        })
                        .collect();
                    (packages, None)
                }
                Err(error) => (Vec::new(), Some(error.to_string())),
            };
        json!({
            "state": state,
            "state_error": state_error,
            "index_path": ".replen/registry/index.json",
            "trust_path": ".replen/registry/plugin-trust.toml",
            "packages": packages,
            "index_error": index_error,
        })
    }

    fn apply_plugin_registry_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).ok_or_else(|| {
            ActionError::new("invalid_request", "registry action type is required")
        })?;
        let (_root, manager) = self.registry_manager();
        if kind == "plugin_registry_state" {
            let mut snapshot = if self.daemon.is_some() {
                self.snapshot_for_surface(surface)
            } else {
                let mut snapshot = self.commit();
                self.attach_plugin_controls(&mut snapshot, surface);
                snapshot
            };
            snapshot["plugin_registry"] = self.plugin_registry_snapshot();
            return Ok(snapshot);
        }
        let package = action
            .get("package")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| ActionError::new("invalid_request", "package is required"))?;
        let options = RegistryOptions {
            version: action.get("version").and_then(Value::as_str),
            host_version: action
                .get("host_version")
                .and_then(Value::as_str)
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            manifest_version: action
                .get("manifest_version")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(2),
            schema_version: action
                .get("schema_version")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(1),
        };
        let preview = action
            .get("preview")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let change = match kind {
            "plugin_registry_preview" | "plugin_registry_install" | "plugin_registry_update"
                if preview || kind == "plugin_registry_preview" =>
            {
                manager.preview(package, options)
            }
            "plugin_registry_install" => manager.install(package, options),
            "plugin_registry_update" => manager.update(package, options),
            "plugin_registry_disable" => manager.disable(package),
            "plugin_registry_enable" => manager.enable(package),
            "plugin_registry_rollback" => manager.rollback(package, options),
            _ => {
                return Err(ActionError::new(
                    "unknown_action",
                    format!("unknown plugin registry action {kind}"),
                ));
            }
        }
        .map_err(|error| ActionError::new("plugin_registry_error", error.to_string()))?;
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["plugin_registry"] = self.plugin_registry_snapshot();
        snapshot["plugin_registry_change"] = json!({
            "action": change.action,
            "package": change.package,
            "from_version": change.from_version,
            "to_version": change.to_version,
            "digest": change.digest,
            "manifest_name": change.manifest_name,
            "capabilities": change.capabilities,
            "preview": change.preview,
        });
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn admin_store(&self) -> AdminStore {
        AdminStore::new(&self.registry_workspace_root())
    }

    fn attach_admin(&self, snapshot: &mut Value) {
        snapshot["admin"] = self.admin_snapshot();
    }

    fn attach_integrations(&self, snapshot: &mut Value) {
        snapshot["integrations"] = self.integrations_snapshot();
    }

    /// Active REPL-Tools, MCP declarations, plugins and addons the TUI
    /// sidebar lists. Empty lists are the honest state, never hidden.
    fn integrations_snapshot(&self) -> Value {
        let root = self.daemon.as_ref().map_or_else(
            || std::path::PathBuf::from(lock(&self.inner).workspace_path.clone()),
            |daemon| daemon.workspace(),
        );
        let repl_catalog = replen_base::replen_repl_tools::Catalog::load(
            &replen_base::replen_repl_tools::Discovery::for_workspace(&root),
        );
        let repl_tools: Vec<Value> = repl_catalog
            .list()
            .iter()
            .map(|package| {
                json!({
                    "name": package.name(),
                    "namespace": package.namespace(),
                    "version": package.version(),
                    "state": "active",
                    "description": package.description(),
                })
            })
            .collect();
        let rejected_tools: Vec<Value> = repl_catalog
            .rejected()
            .iter()
            .map(|error| json!({"state": "rejected", "error": error.to_string()}))
            .collect();
        let mcp_catalog = replen_base::replen_repl_mcp::Config::load(
            &replen_base::replen_repl_mcp::Discovery::for_workspace(&root),
        );
        let mcp: Vec<Value> = mcp_catalog
            .list()
            .iter()
            .map(|server| {
                json!({
                    "name": server.name(),
                    "transport": server.transport().as_str(),
                    "state": "configured",
                })
            })
            .collect();
        let rejected_mcp: Vec<Value> = mcp_catalog
            .rejected()
            .iter()
            .map(|error| json!({"state": "rejected", "error": error.to_string()}))
            .collect();
        let plugins: Vec<Value> = self
            .plugins
            .projection_json()
            .get("plugins")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .map(|plugin| {
                        json!({
                            "name": plugin.get("name").and_then(Value::as_str).unwrap_or(""),
                            "state": plugin.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                            "description": plugin.get("description").and_then(Value::as_str).unwrap_or(""),
                        })
                    })
                    .collect()
            });
        let addons: Vec<Value> = crate::cli::addons::list_workspace(&root).map_or_default(|rows| {
            rows.into_iter()
                .map(|row| {
                    json!({
                        "name": row.id,
                        "version": row.version,
                        "state": row.state,
                        "description": row.kind,
                    })
                })
                .collect()
        });
        json!({
            "repl_tools": repl_tools,
            "repl_tools_rejected": rejected_tools,
            "mcp": mcp,
            "mcp_rejected": rejected_mcp,
            "plugins": plugins,
            "addons": addons,
        })
    }

    fn admin_snapshot(&self) -> Value {
        let store = self.admin_store();
        match store.load() {
            Ok(state) => json!({
                "bootstrapped": state.organization.is_some(),
                "state": state,
            }),
            Err(error) => json!({
                "bootstrapped": false,
                "state_error": error.to_string(),
            }),
        }
    }

    fn admin_response(
        &self,
        surface: replen_base::replen_core::Surface,
        extra: Option<(&str, Value)>,
    ) -> Result<Value, ActionError> {
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["admin"] = self.admin_snapshot();
        if let Some((key, value)) = extra {
            snapshot[key] = value;
        }
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn apply_admin_admin_state(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let state = store.load().map_err(admin_action_error)?;
        if let Some(organization) = &state.organization {
            let actor = admin_action_string(action, "actor")?;
            organization
                .authorize(
                    AdminActor::User(&actor),
                    None,
                    AdminPermission::Read,
                    now_ms,
                )
                .map_err(admin_action_error)?;
        }
        self.admin_response(surface, Some(("admin_result", json!({"state": state}))))
    }

    fn apply_admin_admin_bootstrap(
        &self,
        store: &AdminStore,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let org_id = admin_action_string(action, "org_id")?;
        let name = admin_action_string(action, "name")?;
        let owner = admin_action_string(action, "owner")?;
        let provider = match action.get("provider") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value::<OidcProvider>(value.clone())
                    .map_err(admin_action_error)?,
            ),
        };
        let state = store
            .bootstrap(&org_id, &name, &owner, provider)
            .map_err(admin_action_error)?;
        self.admin_response(surface, Some(("admin_result", json!({"state": state}))))
    }

    fn apply_admin_admin_configure_oidc(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let provider_value = action
            .get("provider")
            .ok_or_else(|| ActionError::new("invalid_request", "provider is required"))?;
        let provider = serde_json::from_value::<OidcProvider>(provider_value.clone())
            .map_err(admin_action_error)?;
        let mut state = store.load().map_err(admin_action_error)?;
        let organization = state
            .organization
            .as_ref()
            .ok_or_else(|| admin_action_error("organization is not bootstrapped"))?;
        organization
            .authorize(
                AdminActor::User(&actor),
                None,
                AdminPermission::ManagePolicy,
                now_ms,
            )
            .map_err(admin_action_error)?;
        state.oidc_provider = Some(provider);
        store.save(&state).map_err(admin_action_error)?;
        self.admin_response(surface, Some(("admin_result", json!({"state": state}))))
    }

    fn apply_admin_admin_member_add(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        kind: &str,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let user_id = admin_action_string(action, "user_id")?;
        let role = if kind == "admin_member_remove" {
            None
        } else {
            let value = admin_action_string(action, "role")?;
            Some(AdminRole::parse(&value).map_err(admin_action_error)?)
        };
        store
            .update(|state| {
                let organization = state
                    .organization
                    .as_mut()
                    .ok_or_else(admin_not_bootstrapped)?;
                match kind {
                    "admin_member_add" => organization.add_member(
                        &actor,
                        &user_id,
                        role.unwrap_or(AdminRole::Member),
                        now_ms,
                    ),
                    "admin_member_role" => organization.set_member_role(
                        &actor,
                        &user_id,
                        role.unwrap_or(AdminRole::Member),
                        now_ms,
                    ),
                    _ => organization.remove_member(&actor, &user_id, now_ms),
                }
            })
            .map_err(admin_action_error)?;
        self.admin_response(surface, None)
    }

    fn apply_admin_admin_workspace_create(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        kind: &str,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let workspace = admin_action_string(action, "workspace")?;
        if kind == "admin_workspace_create" {
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.create_workspace(&actor, &workspace, now_ms)
                })
                .map_err(admin_action_error)?;
        } else {
            let user_id = admin_action_string(action, "user_id")?;
            let role_value = admin_action_string(action, "role")?;
            let role = AdminRole::parse(&role_value).map_err(admin_action_error)?;
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.set_workspace_role(&actor, &workspace, &user_id, role, now_ms)
                })
                .map_err(admin_action_error)?;
        }
        self.admin_response(surface, None)
    }

    fn apply_admin_admin_service_account_create(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        kind: &str,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let account = action
            .get("account")
            .and_then(Value::as_str)
            .or_else(|| action.get("id").and_then(Value::as_str))
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| ActionError::new("invalid_request", "account is required"))?
            .to_owned();
        if kind == "admin_service_account_revoke" {
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.revoke_service_account(&actor, &account, now_ms)
                })
                .map_err(admin_action_error)?;
        } else {
            let role_value = admin_action_string(action, "role")?;
            let role = AdminRole::parse(&role_value).map_err(admin_action_error)?;
            let expires = action.get("expires_at_ms").and_then(Value::as_u64);
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.create_service_account(&actor, &account, role, expires, now_ms)
                })
                .map_err(admin_action_error)?;
        }
        self.admin_response(surface, None)
    }

    fn apply_admin_admin_scim_group_set(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let group = admin_action_string(action, "group")?;
        let display_name = action
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&group)
            .to_owned();
        let role_value = admin_action_string(action, "role")?;
        let role = AdminRole::parse(&role_value).map_err(admin_action_error)?;
        store
            .update(|state| {
                let organization = state
                    .organization
                    .as_mut()
                    .ok_or_else(admin_not_bootstrapped)?;
                organization.set_scim_group(&actor, &group, &display_name, role, now_ms)
            })
            .map_err(admin_action_error)?;
        self.admin_response(surface, None)
    }

    fn apply_admin_admin_scim_user_sync(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let user_value = action
            .get("user")
            .ok_or_else(|| ActionError::new("invalid_request", "user is required"))?;
        let user =
            serde_json::from_value::<ScimUser>(user_value.clone()).map_err(admin_action_error)?;
        store
            .update(|state| {
                let organization = state
                    .organization
                    .as_mut()
                    .ok_or_else(admin_not_bootstrapped)?;
                organization.sync_scim_user(&actor, &user, now_ms)
            })
            .map_err(admin_action_error)?;
        self.admin_response(surface, None)
    }

    fn apply_admin_admin_oidc_login(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let actor = admin_action_string(action, "actor")?;
        let claims_value = action
            .get("claims")
            .ok_or_else(|| ActionError::new("invalid_request", "claims is required"))?;
        let claims = serde_json::from_value::<OidcClaims>(claims_value.clone())
            .map_err(admin_action_error)?;
        let user = store
            .oidc_login(&actor, &claims, now_ms)
            .map_err(admin_action_error)?;
        self.admin_response(surface, Some(("admin_login", json!(user))))
    }

    fn apply_admin_admin_authorize(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let state = store.load().map_err(admin_action_error)?;
        let organization = state
            .organization
            .as_ref()
            .ok_or_else(|| admin_action_error("organization is not bootstrapped"))?;
        let account = action.get("account").and_then(Value::as_str);
        let actor_id = if let Some(account) = account {
            account.to_owned()
        } else {
            admin_action_string(action, "actor")?
        };
        let actor = if account.is_some() {
            AdminActor::ServiceAccount(&actor_id)
        } else {
            AdminActor::User(&actor_id)
        };
        let workspace = action.get("workspace").and_then(Value::as_str);
        let permission_value = action
            .get("permission")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "permission is required"))?;
        let permission =
            serde_json::from_value::<AdminPermission>(Value::String(permission_value.to_owned()))
                .map_err(admin_action_error)?;
        let role = organization
            .authorize(actor, workspace, permission, now_ms)
            .map_err(admin_action_error)?;
        self.admin_response(
            surface,
            Some((
                "admin_authorization",
                json!({"allowed": true, "role": role.as_str(), "permission": permission.as_str()}),
            )),
        )
    }

    fn apply_admin_admin_break_glass_issue(
        &self,
        store: &AdminStore,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
        kind: &str,
    ) -> Result<Value, ActionError> {
        if kind == "admin_break_glass_issue" {
            let actor = admin_action_string(action, "actor")?;
            let grant = admin_action_string(action, "grant_id")?;
            let user_id = admin_action_string(action, "user_id")?;
            let expires = action
                .get("expires_at_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| ActionError::new("invalid_request", "expires_at_ms is required"))?;
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.issue_break_glass(&actor, &grant, &user_id, expires, now_ms)
                })
                .map_err(admin_action_error)?;
        } else {
            let grant = admin_action_string(action, "grant_id")?;
            let user_id = admin_action_string(action, "user_id")?;
            store
                .update(|state| {
                    let organization = state
                        .organization
                        .as_mut()
                        .ok_or_else(admin_not_bootstrapped)?;
                    organization.redeem_break_glass(&grant, &user_id, now_ms)
                })
                .map_err(admin_action_error)?;
        }
        self.admin_response(surface, None)
    }

    fn apply_admin_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "admin action type is required"))?;
        let store = self.admin_store();
        let now_ms = action
            .get("now_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(replen_base::replen_plugins::automation::current_unix_ms);
        match kind {
            "admin_state" => self.apply_admin_admin_state(&store, now_ms, action, surface),
            "admin_bootstrap" => self.apply_admin_admin_bootstrap(&store, action, surface),
            "admin_configure_oidc" => {
                self.apply_admin_admin_configure_oidc(&store, now_ms, action, surface)
            }
            "admin_member_add" | "admin_member_role" | "admin_member_remove" => {
                self.apply_admin_admin_member_add(&store, now_ms, action, surface, kind)
            }
            "admin_workspace_create" | "admin_workspace_role" => {
                self.apply_admin_admin_workspace_create(&store, now_ms, action, surface, kind)
            }
            "admin_service_account_create" | "admin_service_account_revoke" => {
                self.apply_admin_admin_service_account_create(&store, now_ms, action, surface, kind)
            }
            "admin_scim_group_set" => {
                self.apply_admin_admin_scim_group_set(&store, now_ms, action, surface)
            }
            "admin_scim_user_sync" => {
                self.apply_admin_admin_scim_user_sync(&store, now_ms, action, surface)
            }
            "admin_oidc_login" => {
                self.apply_admin_admin_oidc_login(&store, now_ms, action, surface)
            }
            "admin_authorize" => self.apply_admin_admin_authorize(&store, now_ms, action, surface),
            "admin_break_glass_issue" | "admin_break_glass_redeem" => {
                self.apply_admin_admin_break_glass_issue(&store, now_ms, action, surface, kind)
            }
            other => Err(ActionError::new(
                "unknown_action",
                format!("unknown admin action {other}"),
            )),
        }
    }

    fn search_service(&self) -> SearchService {
        SearchService::new(&self.registry_workspace_root())
    }

    fn memory_service(&self) -> MemoryService {
        MemoryService::new(&self.registry_workspace_root())
    }

    fn session_search_snapshot(&self) -> Value {
        let service = self.search_service();
        match service.load_index() {
            Ok(index) => json!({
                "workspace": service.workspace(),
                "documents": index.len(),
            }),
            Err(error) => json!({
                "workspace": service.workspace(),
                "error": error,
            }),
        }
    }

    fn memory_snapshot(&self) -> Value {
        match self.memory_service().load() {
            Ok(state) => json!(state),
            Err(error) => json!({"state_error": error}),
        }
    }

    fn attach_session_memory(&self, snapshot: &mut Value) {
        snapshot["session_search"] = self.session_search_snapshot();
        snapshot["memory"] = self.memory_snapshot();
    }

    fn session_memory_response(
        &self,
        surface: replen_base::replen_core::Surface,
        extra: Option<(&str, Value)>,
    ) -> Result<Value, ActionError> {
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        snapshot["session_search"] = self.session_search_snapshot();
        snapshot["memory"] = self.memory_snapshot();
        if let Some((key, value)) = extra {
            snapshot[key] = value;
        }
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn apply_memory_session_search_rebuild(
        &self,
        _action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let service = self.search_service();
        let index = service.backfill().map_err(admin_action_error)?;
        self.session_memory_response(
            surface,
            Some((
                "session_search_rebuilt",
                json!({"workspace": service.workspace(), "documents": index.len()}),
            )),
        )
    }

    fn apply_memory_session_search(
        &self,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let query = action
            .get("query")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| ActionError::new("invalid_request", "query is required"))?;
        let service = self.search_service();
        let rebuild = action
            .get("rebuild")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut index = if rebuild || !service.index_path().is_file() {
            service.backfill().map_err(admin_action_error)?
        } else {
            service.load_index().map_err(admin_action_error)?
        };
        if let Some(days) = action.get("retention_days").and_then(Value::as_u64) {
            let cutoff = now_ms.saturating_sub(days.saturating_mul(86_400_000));
            let removed = index.prune_before(cutoff);
            service.save_index(&index).map_err(admin_action_error)?;
            let _ = removed;
        }
        let mut filter = SearchFilter::for_workspace(service.workspace());
        filter.session_id = action
            .get("session_id")
            .or_else(|| action.get("session"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        filter.tool = action
            .get("tool")
            .and_then(Value::as_str)
            .map(str::to_owned);
        filter.status = action
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        filter.date_from_ms = action.get("from_ms").and_then(Value::as_u64);
        filter.date_to_ms = action.get("to_ms").and_then(Value::as_u64);
        filter.limit = action
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(20);
        filter.include_archived = action
            .get("include_archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        filter.include_deleted = action
            .get("include_deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        filter.include_redacted = action
            .get("include_redacted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let hits = index.search(query, &filter);
        self.session_memory_response(surface, Some(("session_search_hits", json!(hits))))
    }

    fn apply_memory_memory_state(
        &self,
        _action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let state = self.memory_service().load().map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory", json!(state))))
    }

    fn apply_memory_memory_configure(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let enabled = action
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| ActionError::new("invalid_request", "enabled is required"))?;
        let scopes = match action.get("allowed_scopes") {
            Some(value) => Some(
                serde_json::from_value::<Vec<MemoryScope>>(value.clone())
                    .map_err(admin_action_error)?
                    .into_iter()
                    .collect(),
            ),
            None => None,
        };
        let state = self
            .memory_service()
            .configure(
                if enabled {
                    MemoryToggle::Enable
                } else {
                    MemoryToggle::Disable
                },
                scopes,
            )
            .map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory", json!(state))))
    }

    fn apply_memory_memory_remember(
        &self,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let id = admin_action_string(action, "id")?;
        let text = admin_action_string(action, "text")?;
        let scope = match action.get("scope") {
            Some(value) => {
                serde_json::from_value::<MemoryScope>(value.clone()).map_err(admin_action_error)?
            }
            None => MemoryScope::Workspace,
        };
        let root_workspace = self.registry_workspace_root().display().to_string();
        let workspace = action
            .get("workspace")
            .and_then(Value::as_str)
            .map_or_else(|| root_workspace.clone(), str::to_owned);
        let workspace_binding = match scope {
            MemoryScope::Global => None,
            MemoryScope::Session | MemoryScope::Workspace => Some(workspace),
        };
        let session_id = action
            .get("session_id")
            .or_else(|| action.get("session"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let session_binding = match scope {
            MemoryScope::Session => Some(session_id.clone().unwrap_or_else(|| String::from("web"))),
            _ => None,
        };
        let tags = action
            .get("tags")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        let provenance = if let Some(value) = action.get("provenance") {
            serde_json::from_value::<MemoryProvenance>(value.clone()).map_err(admin_action_error)?
        } else {
            MemoryProvenance {
                session_id: session_id.unwrap_or_else(|| String::from("web")),
                seq: action.get("seq").and_then(Value::as_u64).unwrap_or(1),
                created_at_ms: action
                    .get("created_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(now_ms),
                confidence: action
                    .get("confidence")
                    .and_then(Value::as_u64)
                    .and_then(|value| u8::try_from(value).ok())
                    .unwrap_or(80),
            }
        };
        let entry = MemoryEntry {
            id,
            scope,
            workspace: workspace_binding,
            session_id: session_binding,
            text,
            tags,
            provenance,
            redacted: false,
        };
        let changed = self
            .memory_service()
            .remember(entry, now_ms)
            .map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory_changed", json!(changed))))
    }

    fn apply_memory_memory_retrieve(
        &self,
        now_ms: u64,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let query = action
            .get("query")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| ActionError::new("invalid_request", "query is required"))?;
        let root_workspace = self.registry_workspace_root().display().to_string();
        let workspace = action
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or(&root_workspace);
        let session = action
            .get("session_id")
            .or_else(|| action.get("session"))
            .and_then(Value::as_str)
            .unwrap_or("web");
        let hits = self
            .memory_service()
            .retrieve(query, workspace, session, now_ms)
            .map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory_matches", json!(hits))))
    }

    fn apply_memory_memory_clear(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let scope_value = action
            .get("scope")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "scope is required"))?;
        let scope = serde_json::from_value::<MemoryScope>(Value::String(scope_value.to_owned()))
            .map_err(admin_action_error)?;
        let root_workspace = self.registry_workspace_root().display().to_string();
        let workspace = if scope == MemoryScope::Workspace {
            Some(
                action
                    .get("workspace")
                    .and_then(Value::as_str)
                    .unwrap_or(&root_workspace),
            )
        } else {
            action.get("workspace").and_then(Value::as_str)
        };
        let session = action
            .get("session_id")
            .or_else(|| action.get("session"))
            .and_then(Value::as_str);
        let removed = self
            .memory_service()
            .clear(scope, workspace, session)
            .map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory_removed", json!(removed))))
    }

    fn apply_memory_memory_delete(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let id = admin_action_string(action, "id")?;
        let removed = self
            .memory_service()
            .delete(&id)
            .map_err(admin_action_error)?;
        self.session_memory_response(surface, Some(("memory_removed", json!(removed))))
    }

    fn apply_session_memory_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "action type is required"))?;
        let now_ms = action
            .get("now_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(replen_base::replen_plugins::automation::current_unix_ms);
        match kind {
            "session_search_rebuild" => self.apply_memory_session_search_rebuild(action, surface),
            "session_search" => self.apply_memory_session_search(now_ms, action, surface),
            "memory_state" => self.apply_memory_memory_state(action, surface),
            "memory_configure" => self.apply_memory_memory_configure(action, surface),
            "memory_remember" => self.apply_memory_memory_remember(now_ms, action, surface),
            "memory_retrieve" => self.apply_memory_memory_retrieve(now_ms, action, surface),
            "memory_clear" => self.apply_memory_memory_clear(action, surface),
            "memory_delete" => self.apply_memory_memory_delete(action, surface),
            other => Err(ActionError::new(
                "unknown_action",
                format!("unknown session/memory action {other}"),
            )),
        }
    }

    fn background_snapshot(&self) -> Value {
        let mut manager = self
            .background
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let limits = manager.limits().clone();
        let tasks = manager.list().unwrap_or_default();
        drop(manager);
        json!({"limits": limits, "tasks": tasks})
    }

    fn background_response(
        &self,
        surface: replen_base::replen_core::Surface,
        extra: Option<(&str, Value)>,
    ) -> Result<Value, ActionError> {
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        if let Some((key, value)) = extra {
            snapshot[key] = value;
        }
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn apply_background_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
        let mut manager = self
            .background
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match kind {
            "background_limits" => background_limits_result(&mut manager, action),
            "background_start" => background_start_result(&mut manager, action),
            "background_list" => Ok(None),
            "background_recover" => background_recover_result(&mut manager),
            "background_status" | "background_logs" | "background_pause" | "background_resume"
            | "background_cancel" | "background_steer" | "background_fork" | "background_diff"
            | "background_cleanup" => background_task_result(&mut manager, action, kind),
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown background action `{kind}`"),
            )),
        };
        drop(manager);
        let extra = result?;
        self.background_response(surface, extra)
    }
}

fn background_action_id(action: &Value) -> Result<String, ActionError> {
    action
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ActionError::new("invalid_request", "id is required"))
}

fn background_limits_result(
    manager: &mut BackgroundManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let mut limits = manager.limits().clone();
    let apply = |key: &str, slot: &mut u64| -> Result<(), ActionError> {
        if let Some(value) = action.get(key) {
            *slot = value.as_u64().ok_or_else(|| {
                ActionError::new(
                    "invalid_request",
                    format!("{key} must be a non-negative integer"),
                )
            })?;
        }
        Ok(())
    };
    let mut concurrency = u64::from(limits.max_concurrency);
    apply("max_concurrency", &mut concurrency)?;
    limits.max_concurrency = u32::try_from(concurrency)
        .map_err(|_| ActionError::new("invalid_request", "max_concurrency is out of range"))?;
    let mut depth = u64::from(limits.max_depth);
    apply("max_depth", &mut depth)?;
    limits.max_depth = u32::try_from(depth)
        .map_err(|_| ActionError::new("invalid_request", "max_depth is out of range"))?;
    let mut capacity = limits.queue_capacity as u64;
    apply("queue_capacity", &mut capacity)?;
    limits.queue_capacity = usize::try_from(capacity)
        .map_err(|_| ActionError::new("invalid_request", "queue_capacity is out of range"))?;
    let mut rate = u64::from(limits.rate_limit_per_minute);
    apply("rate_limit_per_minute", &mut rate)?;
    limits.rate_limit_per_minute = u32::try_from(rate).map_err(|_| {
        ActionError::new("invalid_request", "rate_limit_per_minute is out of range")
    })?;
    apply("budget_tokens_total", &mut limits.budget_tokens_total)?;
    apply("budget_tokens_per_task", &mut limits.budget_tokens_per_task)?;
    manager
        .set_limits(limits)
        .map_err(|error| ActionError::new("background_error", error))?;
    Ok(None)
}

fn background_start_result(
    manager: &mut BackgroundManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let spec: BackgroundTaskSpec = serde_json::from_value(action.clone()).map_err(|error| {
        ActionError::new("invalid_request", format!("background task: {error}"))
    })?;
    let task = manager
        .start(spec)
        .map_err(|error| ActionError::new("background_error", error))?;
    Ok(Some(("background_task", json!(task))))
}

fn background_recover_result(
    manager: &mut BackgroundManager,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let report = manager
        .recover()
        .map_err(|error| ActionError::new("background_error", error))?;
    Ok(Some(("background_recovery", json!(report))))
}

fn background_task_result(
    manager: &mut BackgroundManager,
    action: &Value,
    kind: &str,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    match kind {
        "background_status" => {
            let task = manager
                .task(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_logs" => {
            let tail = action
                .get("tail")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(8000);
            let logs = manager
                .logs(&background_action_id(action)?, tail)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_logs", logs)))
        }
        "background_pause" => {
            let task = manager
                .pause(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_resume" => {
            let task = manager
                .resume(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_cancel" => {
            let task = manager
                .cancel(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_steer" => {
            let message = action
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| ActionError::new("invalid_request", "message is required"))?;
            let task = manager
                .steer(&background_action_id(action)?, message)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_fork" => {
            let task = manager
                .fork(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        "background_diff" => {
            let diff = manager
                .diff(&background_action_id(action)?)
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_diff", diff)))
        }
        "background_cleanup" => {
            let force = action
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let task = manager
                .cleanup(
                    &background_action_id(action)?,
                    if force {
                        CleanupForce::Yes
                    } else {
                        CleanupForce::No
                    },
                )
                .map_err(|error| ActionError::new("background_error", error))?;
            Ok(Some(("background_task", json!(task))))
        }
        _ => Err(ActionError::new(
            "unknown_action",
            format!("unknown background action `{kind}`"),
        )),
    }
}

fn delegation_limits_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let mut limits = manager.limits().clone();
    let read_u64 = |key: &str, current: u64| -> Result<u64, ActionError> {
        action.get(key).map_or(Ok(current), |value| {
            value.as_u64().ok_or_else(|| {
                ActionError::new(
                    "invalid_request",
                    format!("{key} must be a non-negative integer"),
                )
            })
        })
    };
    limits.max_concurrent = u32::try_from(read_u64(
        "max_concurrent",
        u64::from(limits.max_concurrent),
    )?)
    .map_err(|_| ActionError::new("invalid_request", "max_concurrent is out of range"))?;
    limits.max_depth = u32::try_from(read_u64("max_depth", u64::from(limits.max_depth))?)
        .map_err(|_| ActionError::new("invalid_request", "max_depth is out of range"))?;
    limits.max_children_per_parent = u32::try_from(read_u64(
        "max_children_per_parent",
        u64::from(limits.max_children_per_parent),
    )?)
    .map_err(|_| ActionError::new("invalid_request", "max_children_per_parent is out of range"))?;
    limits.budget_tokens_total = read_u64("budget_tokens_total", limits.budget_tokens_total)?;
    limits.budget_tokens_per_run = read_u64("budget_tokens_per_run", limits.budget_tokens_per_run)?;
    limits.max_duration_ms = read_u64("max_duration_ms", limits.max_duration_ms)?;
    manager
        .set_limits(limits)
        .map_err(|error| ActionError::new("delegation_error", error))?;
    Ok(None)
}

fn delegation_start_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let spec: SubagentSpec = serde_json::from_value(action.clone())
        .map_err(|error| ActionError::new("invalid_request", format!("subagent: {error}")))?;
    let run = manager
        .start(spec)
        .map_err(|error| ActionError::new("delegation_error", error))?;
    Ok(Some(("delegation_run", json!(run))))
}

fn delegation_task_result(
    manager: &mut DelegationManager,
    action: &Value,
    kind: &str,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    match kind {
        "delegation_status" => {
            let run = manager
                .task(&background_action_id(action)?)
                .map_err(|error| ActionError::new("delegation_error", error))?;
            Ok(Some(("delegation_run", json!(run))))
        }
        "delegation_trace" => {
            let trace = manager
                .trace(&background_action_id(action)?)
                .map_err(|error| ActionError::new("delegation_error", error))?;
            Ok(Some(("delegation_trace", json!(trace))))
        }
        "delegation_cancel" | "stop_subagent" => {
            let run = manager
                .cancel(&background_action_id(action)?)
                .map_err(|error| ActionError::new("delegation_error", error))?;
            Ok(Some(("delegation_run", json!(run))))
        }
        "workflow_status" => {
            let run = manager
                .workflow_run(&background_action_id(action)?)
                .map_err(|error| ActionError::new("workflow_error", error))?;
            Ok(Some(("workflow_run", json!(run))))
        }
        _ => Err(ActionError::new(
            "unknown_action",
            format!("unknown delegation action `{kind}`"),
        )),
    }
}

fn delegation_message_policy_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let mut policy = manager
        .message_policy()
        .map_err(|error| ActionError::new("message_error", error))?;
    if let Some(value) = action.get("allow_cross_session") {
        policy.allow_cross_session = value.as_bool().ok_or_else(|| {
            ActionError::new("invalid_request", "allow_cross_session must be boolean")
        })?;
    }
    if let Some(value) = action.get("allowed_sessions") {
        let sessions: Vec<String> = serde_json::from_value(value.clone()).map_err(|error| {
            ActionError::new("invalid_request", format!("allowed_sessions: {error}"))
        })?;
        policy.allowed_sessions = sessions;
    }
    if let Some(value) = action.get("max_messages_per_minute") {
        policy.max_messages_per_minute = u32::try_from(value.as_u64().ok_or_else(|| {
            ActionError::new(
                "invalid_request",
                "max_messages_per_minute must be a non-negative integer",
            )
        })?)
        .map_err(|_| {
            ActionError::new("invalid_request", "max_messages_per_minute is out of range")
        })?;
    }
    if let Some(value) = action.get("max_body_chars") {
        policy.max_body_chars = u32::try_from(value.as_u64().ok_or_else(|| {
            ActionError::new(
                "invalid_request",
                "max_body_chars must be a non-negative integer",
            )
        })?)
        .map_err(|_| ActionError::new("invalid_request", "max_body_chars is out of range"))?;
    }
    let policy = manager
        .set_message_policy(policy)
        .map_err(|error| ActionError::new("message_error", error))?;
    Ok(Some(("message_policy", json!(policy))))
}

fn delegation_message_send_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let from = action
        .get("from")
        .or_else(|| action.get("from_session"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let to = action
        .get("to")
        .or_else(|| action.get("to_session"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = action.get("body").and_then(Value::as_str).unwrap_or("");
    let message = manager
        .send_message(from, to, body)
        .map_err(|error| ActionError::new("message_error", error))?;
    Ok(Some(("message", json!(message))))
}

fn delegation_message_inbox_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let session = action.get("session").and_then(Value::as_str).unwrap_or("");
    let messages = manager
        .inbox(session)
        .map_err(|error| ActionError::new("message_error", error))?;
    Ok(Some(("messages", json!(messages))))
}

fn delegation_message_audit_result(
    manager: &DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let limit = action
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(50);
    let audit = manager
        .message_audit(limit)
        .map_err(|error| ActionError::new("message_error", error))?;
    Ok(Some(("message_audit", json!(audit))))
}

fn delegation_workflow_run_result(
    manager: &mut DelegationManager,
    action: &Value,
) -> Result<Option<(&'static str, Value)>, ActionError> {
    let value = action
        .get("template")
        .cloned()
        .ok_or_else(|| ActionError::new("invalid_request", "template object is required"))?;
    let template: WorkflowTemplate = serde_json::from_value(value).map_err(|error| {
        ActionError::new("invalid_request", format!("workflow template: {error}"))
    })?;
    let run = manager
        .run_workflow(template)
        .map_err(|error| ActionError::new("workflow_error", error))?;
    Ok(Some(("workflow_run", json!(run))))
}

fn open_delegation_manager(workspace: &Path) -> DelegationManager {
    DelegationManager::open(workspace).unwrap_or_else(|_| {
        DelegationManager::open(std::env::temp_dir())
            .unwrap_or_else(|_| unreachable!("temporary delegation state opens"))
    })
}

impl WebState {
    fn attach_delegation(&self, snapshot: &mut Value) {
        let mut manager = self
            .delegation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut delegation = manager.snapshot().unwrap_or_else(|_| {
            json!({
                "limits": manager.limits(),
                "runs": [],
                "subagents": [],
            })
        });
        delegation["workflows"] = json!(manager.workflow_runs().unwrap_or_default());
        delegation["message_policy"] = json!(manager.message_policy().unwrap_or_default());
        delegation["message_audit"] = json!(manager.message_audit(20).unwrap_or_default());
        drop(manager);
        let rows = delegation
            .get("subagents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(existing) = snapshot.get_mut("subagents").and_then(Value::as_array_mut) {
            for row in rows {
                let id = row.get("id").cloned();
                let present = id
                    .as_ref()
                    .is_some_and(|id| existing.iter().any(|item| item.get("id") == Some(id)));
                if !present {
                    existing.push(row);
                }
            }
        } else {
            snapshot["subagents"] = json!(rows);
        }
        snapshot["delegation"] = delegation;
    }

    fn delegation_response(
        &self,
        surface: replen_base::replen_core::Surface,
        extra: Option<(&str, Value)>,
    ) -> Result<Value, ActionError> {
        let mut snapshot = if self.daemon.is_some() {
            self.snapshot_for_surface(surface)
        } else {
            let mut snapshot = self.commit();
            self.attach_plugin_controls(&mut snapshot, surface);
            snapshot
        };
        if let Some((key, value)) = extra {
            snapshot[key] = value;
        }
        if self.daemon.is_some() {
            self.publish(&snapshot);
        }
        Ok(snapshot)
    }

    fn apply_delegation_action(
        &self,
        action: &Value,
        surface: replen_base::replen_core::Surface,
    ) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
        let mut manager = self
            .delegation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match kind {
            "delegation_limits" => delegation_limits_result(&mut manager, action),
            "delegation_start" => delegation_start_result(&mut manager, action),
            "delegation_list" | "workflow_list" => Ok(None),
            "delegation_status" | "delegation_trace" | "delegation_cancel" | "stop_subagent"
            | "workflow_status" => delegation_task_result(&mut manager, action, kind),
            "message_policy" => delegation_message_policy_result(&mut manager, action),
            "message_send" => delegation_message_send_result(&mut manager, action),
            "message_inbox" => delegation_message_inbox_result(&mut manager, action),
            "message_audit" => delegation_message_audit_result(&manager, action),
            "workflow_run" => delegation_workflow_run_result(&mut manager, action),
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown delegation action `{kind}`"),
            )),
        };
        drop(manager);
        let extra = result?;
        self.delegation_response(surface, extra)
    }
}

impl WebState {
    fn allow_action(&self) -> bool {
        self.action_rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow(std::time::Instant::now())
    }
}

async fn action(
    AxumState(web): AxumState<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Json(payload): Json<Value>,
) -> Response {
    if query_observer(&query).is_observer() {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({"error": "observer is read-only", "code": "terminal.read_only"}),
        );
    }
    if !web.allow_action() {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error": "action rate limit exceeded", "code": "rate_limited"}),
        );
    }
    if let Err(error) = guard_action(&headers) {
        return json_response(error.0, &error.1);
    }
    let surface = match request_surface(&headers, replen_base::replen_core::Surface::Web, None) {
        Ok(surface) => surface,
        Err((status, body)) => return json_response(status, &body),
    };
    let action_key = payload.get("action_id").and_then(|value| match value {
        Value::String(text) if !text.is_empty() => Some(format!("s:{text}")),
        Value::Number(number) => Some(format!("n:{number}")),
        _ => None,
    });
    let mut fingerprint = None;
    if let Some(key) = &action_key {
        let mut cleaned = payload.clone();
        if let Some(object) = cleaned.as_object_mut() {
            let _ = object.remove("action_id");
        }
        let canonical = serde_json::to_vec(&cleaned).unwrap_or_default();
        let hash = blake3::hash(&canonical).to_hex().to_string();
        match web.claim_action(key, &hash) {
            ActionClaim::Replay(response) => {
                return json_response(StatusCode::OK, &response);
            }
            ActionClaim::Conflict => {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({
                        "error": "action_id was already used with a different payload",
                        "code": "action_id_conflict"
                    }),
                );
            }
            ActionClaim::InProgress => {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({
                        "error": "the same action_id is still in progress",
                        "code": "action_in_progress"
                    }),
                );
            }
            ActionClaim::New => fingerprint = Some(hash),
        }
    }
    let _ = fingerprint;
    match web.apply_for_surface(&payload, surface).await {
        Ok(snapshot) => {
            if let Some(key) = &action_key {
                web.finish_action(key, &snapshot);
            }
            json_response(StatusCode::OK, &snapshot)
        }
        Err(error) => {
            if let Some(key) = &action_key {
                web.abort_action(key);
            }
            json_response(
                StatusCode::BAD_REQUEST,
                &json!({"error": error.message, "code": error.code}),
            )
        }
    }
}

fn guard_action(headers: &HeaderMap) -> Result<(), (StatusCode, Value)> {
    if headers.get(UI_MARKER).and_then(|value| value.to_str().ok()) != Some("1") {
        return Err((
            StatusCode::FORBIDDEN,
            json!({"error": "missing or invalid X-Replen-UI marker", "code": "missing_marker"}),
        ));
    }
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        let origin = origin.trim();
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok());
        let same_origin = host.map_or_else(
            || origin.starts_with("http://127.0.0.1:") || origin.starts_with("http://localhost:"),
            |host| origin == format!("http://{host}") || origin == format!("https://{host}"),
        );
        if origin == "null" || !same_origin {
            return Err((
                StatusCode::FORBIDDEN,
                json!({"error": "cross-origin write refused", "code": "bad_origin"}),
            ));
        }
    }
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        && site != "same-origin"
        && site != "none"
    {
        return Err((
            StatusCode::FORBIDDEN,
            json!({"error": "cross-site write refused", "code": "cross_site"}),
        ));
    }
    Ok(())
}

fn json_response(status: StatusCode, value: &Value) -> Response {
    let mut response = (status, Json(value.clone())).into_response();
    let headers = response.headers_mut();
    let _ = headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _ = headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    let _ = headers.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    let _ = headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    let _ = headers.insert(
        "Content-Security-Policy",
        HeaderValue::from_static(
            "default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'wasm-unsafe-eval'",
        ),
    );
    response
}

/// Test helper: inspect the guard directly.
///
/// # Errors
///
/// Returns the refusal status and JSON body when the guard rejects the request.
pub fn guard_action_for_test(headers: &HeaderMap) -> Result<(), (StatusCode, Value)> {
    guard_action(headers)
}

/// Test helper: create a router and a state handle.
#[must_use]
pub fn test_state(step_ms: u64) -> WebState {
    WebState::new(step_ms)
}

/// Advertise the shared UI document intrinsics supported by the web backend.
#[must_use]
pub fn ui_document_capabilities() -> replen_base::replen_ui::document::CapabilityReport {
    replen_base::replen_ui::document::SurfaceFeatures::new(
        replen_base::replen_ui::document::UiSurface::Web,
    )
    .capability_report()
}

/// Parse and validate one shared UI document and resolve it for the web backend.
///
/// # Errors
///
/// Returns a named document diagnostic when the document is malformed.
pub fn resolve_ui_document(
    input: &str,
    snapshot: &serde_json::Value,
) -> Result<
    replen_base::replen_ui::document::ResolvedDocument,
    replen_base::replen_ui::document::DocumentError,
> {
    let document = replen_base::replen_ui::document::UiDocument::parse_str(input)?;
    document.resolve(
        snapshot,
        &replen_base::replen_ui::document::SurfaceFeatures::new(
            replen_base::replen_ui::document::UiSurface::Web,
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use replen_base::replen_plugins::manager::artifact_tree_digest;
    use replen_base::replen_plugins::registry::{
        REGISTRY_SCHEMA, RegistryCompatibility, RegistryIndex, RegistryPackage,
        RegistryRevocations, RegistryVersion, version_signing_payload,
    };
    use replen_base::replen_plugins::security::hex_encode;
    use replen_base::replen_plugins::{MANIFEST_VERSION, PluginManifest, RuntimePart, all_targets};
    use replen_base::replen_ui::ThemeCatalog;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn showcase_snapshot_has_blocks_and_sessions() -> TestResult {
        let state = State::showcase();
        let snapshot = state.snapshot();
        assert_eq!(snapshot["style"], "pulse");
        assert_eq!(snapshot["theme"], "signal");
        assert_eq!(snapshot["session"]["title"], "Fix streamed parser");
        assert!(
            snapshot["transcript"]
                .as_array()
                .ok_or("array missing")?
                .len()
                > 8
        );
        assert_eq!(
            snapshot["sessions"]
                .as_array()
                .ok_or("array missing")?
                .len(),
            5
        );
        assert!(ThemeCatalog::bundled().themes().len() >= 45);
        assert_eq!(ThemeCatalog::bundled().default_name(), "signal");
        assert_eq!(snapshot["ui_document"]["schema_version"], 1);
        assert_eq!(snapshot["ui_document"]["root"]["id"], "surface.panels");
        Ok(())
    }

    #[test]
    fn document_override_scenario_patches_shared_snapshot_document() -> TestResult {
        let web = WebState::new(0);
        let default_snapshot = web.snapshot();
        let overridden =
            web.apply_sync(&json!({"type": "reset", "scenario": "document_override"}))?;
        let document = &overridden["ui_document"];
        assert_eq!(document["root"]["title"], "Workspace panels override");
        assert_eq!(document["root"]["children"][0]["id"], "override.banner");
        assert_eq!(document["root"]["children"][1]["bind"]["take"], 2);
        assert_eq!(
            document["root"]["children"][4]["fallback"],
            "Scene override fallback"
        );
        assert_ne!(default_snapshot["ui_document"], overridden["ui_document"]);
        assert_eq!(
            overridden["open_sessions"].as_array().map(Vec::len),
            Some(5),
            "network snapshot contract remains present"
        );
        Ok(())
    }

    fn tab_ids(snapshot: &Value) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        snapshot["open_sessions"]
            .as_array()
            .ok_or("open_sessions missing")?
            .iter()
            .map(|item| {
                item["id"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "open session id missing".into())
            })
            .collect()
    }

    #[test]
    fn open_session_tabs_are_separate_from_living_sessions() -> TestResult {
        let web = WebState::new(0);
        let snapshot = web.snapshot();
        assert_eq!(snapshot["sessions"].as_array().map(Vec::len), Some(5));
        assert_eq!(snapshot["open_sessions"].as_array().map(Vec::len), Some(5));
        let closed =
            web.apply_sync(&json!({"type": "close_session_tab", "session": "sess_review"}))?;
        assert_eq!(closed["sessions"].as_array().map(Vec::len), Some(5));
        assert_eq!(closed["open_sessions"].as_array().map(Vec::len), Some(4));
        assert!(
            !closed["open_sessions"]
                .as_array()
                .ok_or("array missing")?
                .iter()
                .any(|item| item["id"] == "sess_review")
        );
        let reopened =
            web.apply_sync(&json!({"type": "select_session", "session": "sess_review"}))?;
        assert_eq!(reopened["session"]["title"], "Review parser patch");
        assert_eq!(reopened["open_sessions"].as_array().map(Vec::len), Some(5));
        let created = web.apply_sync(&json!({"type": "new_session", "title": "Fresh tab"}))?;
        assert_eq!(
            created["open_sessions"]
                .as_array()
                .ok_or("array missing")?
                .last()
                .ok_or("last item missing")?["title"],
            "Fresh tab"
        );
        let active_closed = web.apply_sync(&json!({"type": "close_session_tab"}))?;
        assert_eq!(active_closed["sessions"].as_array().map(Vec::len), Some(6));
        assert_eq!(
            active_closed["open_sessions"].as_array().map(Vec::len),
            Some(5)
        );
        Ok(())
    }

    fn assert_tab_fields(items: &[Value]) {
        for (index, item) in items.iter().enumerate() {
            for field in [
                "id",
                "title",
                "status",
                "cells",
                "active",
                "updated_at",
                "branch",
                "model",
                "agent",
                "workspace",
                "context",
            ] {
                assert!(
                    !item[field].is_null() || field == "context",
                    "tab {index} lacks {field}: {item}"
                );
            }
            assert!(item["context"]["window"].is_number(), "{item}");
        }
    }

    #[test]
    fn session_tabs_append_right_preserve_order_and_restore_reopen_index() -> TestResult {
        let web = WebState::new(0);
        let initial = tab_ids(&web.snapshot())?;
        assert_eq!(
            initial,
            [
                "sess_parser",
                "sess_new",
                "sess_review",
                "sess_flaky",
                "sess_audit"
            ]
        );

        let created = web.apply_sync(&json!({"type": "new_session", "title": "Appended tab"}))?;
        assert_eq!(created["session"]["title"], "Appended tab");
        assert_eq!(
            created["sessions"][0]["title"], "Appended tab",
            "sidebar living-session order stays newest first while tabs append right"
        );
        let mut expected = initial;
        expected.push(String::from("sess_new_2"));
        assert_eq!(
            tab_ids(&created)?,
            expected,
            "creation must append on the right"
        );
        assert_eq!(created["open_sessions"][5]["active"], true);
        assert_eq!(created["open_sessions"][5]["branch"], "main");
        assert_eq!(created["open_sessions"][5]["model"], "deepseek-flash");
        assert_eq!(created["open_sessions"][5]["agent"], "implementer");
        assert_eq!(created["open_sessions"][5]["context"]["measured"], true);
        assert!(created["open_sessions"][5]["workspace"].is_string());

        assert_tab_fields(created["open_sessions"].as_array().ok_or("array missing")?);

        let selected =
            web.apply_sync(&json!({"type": "select_session", "session": "sess_parser"}))?;
        assert_eq!(selected["session"]["id"], "sess_parser");
        assert_eq!(
            tab_ids(&selected)?,
            expected,
            "selection must not reorder tabs"
        );

        let closed =
            web.apply_sync(&json!({"type": "close_session_tab", "session": "sess_review"}))?;
        assert_eq!(
            tab_ids(&closed)?,
            [
                "sess_parser",
                "sess_new",
                "sess_flaky",
                "sess_audit",
                "sess_new_2"
            ]
        );

        let reopened = web.apply_sync(
            &json!({"type": "select_session", "session": "sess_review", "position": 2}),
        )?;
        assert_eq!(
            tab_ids(&reopened)?,
            expected,
            "reopen must restore the stored index"
        );

        let clamped =
            web.apply_sync(&json!({"type": "close_session_tab", "session": "sess_review"}))?;
        assert!(!tab_ids(&clamped)?.contains(&String::from("sess_review")));
        let reopened_end = web.apply_sync(
            &json!({"type": "select_session", "session": "sess_review", "position": 999}),
        )?;
        assert_eq!(
            tab_ids(&reopened_end)?.last().map(String::as_str),
            Some("sess_review")
        );

        let refused = web.apply_sync(
            &json!({"type": "select_session", "session": "sess_review", "position": "left"}),
        );
        assert!(
            refused.is_err(),
            "a non-numeric reopen position must be refused"
        );
        Ok(())
    }

    #[test]
    fn style_and_effort_actions_mutate_the_snapshot() -> TestResult {
        let web = WebState::new(0);
        let initial = web.snapshot();
        assert_eq!(initial["style"], "pulse");
        assert_eq!(initial["theme"], "signal");
        // Custom styles stay accepted, while builtin selection begins at Pulse.
        let custom = web.apply_sync(&json!({"type": "set_style", "style": "custom-soft"}))?;
        assert_eq!(custom["style"], "custom-soft");
        assert_eq!(custom["theme"], "signal");
        let themed =
            web.apply_sync(&json!({"type": "set_style", "style": "pulse", "theme": "dracula"}))?;
        assert_eq!(themed["style"], "pulse");
        assert_eq!(themed["theme"], "dracula");
        let theme = web.apply_sync(&json!({"type": "set_theme", "theme": "tokyo-night-storm"}))?;
        assert_eq!(theme["style"], "pulse");
        assert_eq!(theme["theme"], "tokyo-night-storm");
        let effort = web.apply_sync(&json!({"type": "set_effort", "level": "high"}))?;
        assert_eq!(effort["effort"]["level"], "high");
        assert!(
            web.apply_sync(&json!({"type": "set_style", "style": "bad style"}))
                .is_err()
        );
        assert!(
            web.apply_sync(&json!({"type": "set_theme", "theme": "bad theme"}))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn model_agent_context_and_credential_actions_mutate_snapshot() -> TestResult {
        let web = WebState::new(0);
        let snapshot = web.snapshot();
        assert_eq!(snapshot["models"].as_array().map(Vec::len), Some(3));
        assert_eq!(snapshot["agents"].as_array().map(Vec::len), Some(2));
        assert_eq!(snapshot["context"]["used"], 53760);
        assert_eq!(snapshot["context"]["window"], 1_048_576);
        let model =
            web.apply_sync(&json!({"type": "set_model", "model": "glm-5.3-abliterated"}))?;
        assert_eq!(model["session"]["model"], "glm-5.3-abliterated");
        assert_eq!(model["session"]["provider"], "refuseless");
        assert_eq!(
            model["effort"]["offered"],
            json!(["off", "low", "high", "max"])
        );
        assert_eq!(model["effort"]["level"], "low");
        let effort = web.apply_sync(&json!({"type": "set_effort", "level": "max"}))?;
        assert_eq!(effort["effort"]["level"], "max");
        let agent = web.apply_sync(&json!({"type": "set_agent", "agent": "plan"}))?;
        assert_eq!(agent["session"]["agent"], "plan");
        assert!(
            web.apply_sync(&json!({"type": "set_agent", "agent": "nope"}))
                .is_err()
        );
        assert!(
            web.apply_sync(&json!({"type": "set_effort", "level": "minimal"}))
                .is_err()
        );
        assert!(
            web.apply_sync(&json!({"type": "set_model", "model": "nope"}))
                .is_err()
        );
        let credential = web.apply_sync(
            &json!({"type": "credential_set", "provider": "refuseless", "value": "placeholder"}),
        )?;
        assert!(credential["error"].is_null());
        assert!(
            !credential.to_string().contains("placeholder"),
            "credential value must never enter the snapshot"
        );
        let styled = web.apply_sync(&json!({"type": "set_theme", "theme": "dracula"}))?;
        assert_eq!(styled["style"], "pulse");
        assert_eq!(styled["theme"], "dracula");
        Ok(())
    }

    #[test]
    fn actions_validate_prompt_and_permission() -> TestResult {
        let web = WebState::new(0);
        let state = web;
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async move {
            assert!(state.apply(&json!({"type": "submit", "text": "   "})).await.is_err());
            assert!(state.apply(&json!({"type": "submit", "text": "a".repeat(20_001)})).await.is_err());
            state
                .apply(&json!({"type": "reset", "scenario": "permission"}))
                .await
                .map_err(|error| error.to_string())?;
            let answered = state
                .apply(&json!({"type": "permission_answer", "permission": "perm_demo", "decision": "approve"}))
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(answered["status"], "complete");
            assert!(!answered["transcript"].as_array().ok_or("array missing")?.iter().any(|b| b["type"] == "permission"), "an answered permission shows no result block");
            assert!(state
                .apply(&json!({"type": "permission_answer", "permission": "perm_demo", "decision": "deny"}))
                .await
                .is_err());
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        Ok(())
    }

    #[test]
    fn action_guard_requires_marker_and_same_origin() -> TestResult {
        let mut headers = HeaderMap::new();
        assert!(guard_action(&headers).is_err());
        let _ = headers.insert(UI_MARKER, HeaderValue::from_static("1"));
        assert!(guard_action(&headers).is_ok());
        let _ = headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(guard_action(&headers).is_err());
        let _ = headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        let _ = headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(guard_action(&headers).is_ok());
        Ok(())
    }

    #[test]
    fn action_guard_refuses_spoofed_host_null_origin_and_csrf() -> TestResult {
        let mut headers = HeaderMap::new();
        let _ = headers.insert(UI_MARKER, HeaderValue::from_static("1"));
        let _ = headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        let _ = headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9999"),
        );
        assert!(guard_action(&headers).is_err(), "origin must match Host");
        let _ = headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(guard_action(&headers).is_err(), "null origin is opaque");
        let _ = headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        assert!(guard_action(&headers).is_ok());
        let _ = headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(guard_action(&headers).is_err(), "cross-site write refused");
        Ok(())
    }

    #[test]
    fn action_rate_window_limits_bursts_and_recovers_after_window() -> TestResult {
        let start = std::time::Instant::now();
        let mut window = ActionWindow::new(2, std::time::Duration::from_secs(10));
        window.start = start;
        assert!(window.allow(start));
        assert!(window.allow(start));
        assert!(!window.allow(start), "third action in window is limited");
        assert!(window.allow(start + std::time::Duration::from_secs(10)));
        Ok(())
    }

    #[test]
    fn argument_parser_refuses_bad_input() -> TestResult {
        assert_eq!(
            parse_args(&["--port".to_owned(), "9000".to_owned()])?,
            (9000, 40)
        );
        assert!(parse_args(&["--host".to_owned(), "0.0.0.0".to_owned()]).is_err());
        Ok(())
    }

    fn plugin_source(name: &str) -> PathBuf {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for ancestor in manifest.ancestors() {
            for candidate in [
                ancestor.join(format!("replen-plugin-{name}")),
                ancestor.join("components").join("plugins").join(name),
                ancestor
                    .join("components")
                    .join(format!("replen-plugin-{name}")),
                ancestor.join("plugins").join(name),
            ] {
                if candidate.join("plugin.toml").is_file() {
                    return candidate;
                }
            }
        }
        panic!(
            "cannot find the `{name}` plugin source beside the daemon checkout; check out \
             replen-plugin-{name} beside it or in components/plugins"
        );
    }

    const INTERCEPTOR_PLUGIN_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

def send(value):
    print(json.dumps(value), flush=True)

def mode():
    try:
        with open(os.path.join(os.environ.get("REPLEN_PLUGIN_DIR", "."), "behavior")) as handle:
            return handle.read().strip()
    except OSError:
        return "ok"

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request = json.loads(line)
    ident = request.get("id")
    method = request.get("method")
    if method == "plugin.shutdown":
        send({"jsonrpc": "2.0", "id": ident, "result": {"bye": True}})
        break
    current = mode()
    if method in ("interceptor.invoke", "command.invoke") and current == "hang":
        time.sleep(30)
        continue
    if method == "plugin.register":
        send({"jsonrpc": "2.0", "id": ident, "result": {
            "name": "interceptor-fixture",
            "version": "0.1.0",
            "commands": [{
                "id": "interceptor-fixture.status",
                "title": "Fixture status",
                "description": "Interceptor fixture status",
                "contexts": ["global", "palette", "slash"],
                "surfaces": ["web"],
                "palette": True,
                "slash": "/status",
                "keys": []
            }],
            "interceptors": [
                {"id": "interceptor-fixture.naming", "point": "session_naming", "priority": 10},
                {"id": "interceptor-fixture.prompt", "point": "prompt_augmentation", "priority": 10},
                {"id": "interceptor-fixture.present", "point": "presentation_policy", "priority": 10},
                {"id": "interceptor-fixture.route", "point": "plugin_command_routing", "priority": 10}
            ]
        }})
    elif method == "command.invoke":
        send({"jsonrpc": "2.0", "id": ident, "result": {
            "ok": True,
            "effects": [{"type": "notify", "text": "intercepted status"}]
        }})
    elif method == "interceptor.invoke":
        if current == "deny":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "deny", "reason": "fixture denied"
            }})
            continue
        if current == "bad":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "modify", "output": {"secret": "escape"}
            }})
            continue
        params = request.get("params", {})
        point = params.get("point", "")
        payload = params.get("input", {})
        if point == "session_naming":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "modify", "output": {"template": "{workspace} :: {topic}"}
            }})
        elif point == "prompt_augmentation":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "modify",
                "output": {"prompt": str(payload.get("prompt", "")) + " [intercepted]"}
            }})
        elif point == "presentation_policy":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "modify", "output": {"style": "folio"}
            }})
        elif point == "plugin_command_routing":
            send({"jsonrpc": "2.0", "id": ident, "result": {
                "decision": "modify", "output": {"id": "interceptor-fixture.status"}
            }})
        else:
            send({"jsonrpc": "2.0", "id": ident, "result": {"decision": "allow"}})
    else:
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -1, "message": "unknown"}})
"#;

    fn build_interceptor_plugin(workspace: &std::path::Path) -> TestResult {
        let dir = workspace.join(".replen/plugins/interceptor-fixture");
        std::fs::create_dir_all(&dir)?;
        let script = dir.join("interceptor-fixture");
        std::fs::write(&script, INTERCEPTOR_PLUGIN_SCRIPT)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::write(
            dir.join("plugin.toml"),
            "name = \"interceptor-fixture\"\nversion = \"0.1.0\"\nentry = \"interceptor-fixture\"\nmanifest_version = 2\n\n[runtime]\ncapabilities = [\"interceptor:register\", \"command:register\"]\n\n[ui.web]\ncapabilities = [\"ui:keys\"]\n",
        )?;
        Ok(())
    }

    fn build_todo_plugin(workspace: &std::path::Path) -> TestResult {
        for (source_name, plugin_id, binary_name) in [
            ("ui-panels", "replen-ui", "replen-plugin-ui-panels"),
            ("todo", "replen-todo", "replen-plugin-todo"),
            ("goal", "replen-goal", "replen-plugin-goal"),
        ] {
            let source = plugin_source(source_name);
            let dir = workspace.join(".replen").join("plugins").join(plugin_id);
            std::fs::create_dir_all(&dir)?;
            std::fs::copy(source.join("plugin.toml"), dir.join("plugin.toml"))?;
            let binary = dir.join(binary_name);
            let status = std::process::Command::new("go")
                .args([
                    "build",
                    "-o",
                    binary.to_str().ok_or("utf-8 path missing")?,
                    ".",
                ])
                .current_dir(&source)
                .status()?;
            assert!(status.success(), "go build {plugin_id} plugin failed");
        }
        Ok(())
    }

    #[test]
    fn merged_plugins_route_goal_command_and_render_goal_panel() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-goal")?;
        build_todo_plugin(workspace.path())?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let snapshot = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-goal.command",
            "context": {"args": "set --tokens 500 --turns 8 ship the goal plugin"},
        }))?;
        assert_eq!(snapshot["goal"]["objective"], "ship the goal plugin");
        assert_eq!(snapshot["goal"]["status"], "active");
        assert_eq!(snapshot["goal"]["token_budget"], 500);
        assert_eq!(snapshot["goal"]["turn_budget"], 8);
        let sidebar = snapshot["plugin_control"]["sidebar"]
            .as_array()
            .ok_or("sidebar array missing")?;
        let panel = sidebar
            .iter()
            .find(|panel| panel["id"] == "goal")
            .ok_or("goal panel missing")?;
        assert_eq!(panel["plugin"], "replen-goal");
        assert!(
            panel["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == "tokens"))
        );
        let paused = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-goal.command",
            "context": {"args": "pause"},
        }))?;
        assert_eq!(paused["goal"]["status"], "paused");
        let resumed = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-goal.command",
            "context": {"args": "resume"},
        }))?;
        assert_eq!(resumed["goal"]["status"], "active");
        let completed = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-goal.command",
            "context": {"args": "complete cargo test green"},
        }))?;
        assert_eq!(completed["goal"]["status"], "complete");
        assert_eq!(completed["goal"]["evidence"], "cargo test green");
        let cleared = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-goal.command",
            "context": {"args": "clear"},
        }))?;
        assert!(cleared["goal"].is_null());
        Ok(())
    }

    #[test]
    fn merged_plugins_project_todo_sidebar_and_route_keybinding() -> TestResult {
        let fixture = replen_base::replen_testkit::TempDir::new("web-todo")?;
        build_todo_plugin(fixture.path())?;
        let web = WebState::new_with_workspace(fixture.path(), 0);
        lock(&web.inner).workspace_path = fixture.path().display().to_string();
        let session = web.snapshot()["session"]["id"]
            .as_str()
            .ok_or("scenario session id missing")?
            .to_owned();
        let session_dir = fixture
            .path()
            .join(".replen")
            .join("sessions")
            .join(&session);
        std::fs::create_dir_all(&session_dir)?;
        std::fs::write(
            session_dir.join("todo.json"),
            r#"{
              "version": 1, "active": "t1",
              "items": {
                "t1": {
                  "id": "t1", "title": "Write the store", "kind": "implement",
                  "description": "Persist the session todolist as versioned JSON.",
                  "skills": ["rust-strict"], "depends_on": [], "status": "active",
                  "revision": 1, "frozen": true,
                  "checks": [{"id": "c1", "kind": "test", "description": "passes",
                    "command": "true", "expect_exit": 0, "timeout_s": 5}],
                  "results": {"c1": {"passed": true, "exit_code": 0, "timed_out": false,
                    "output": "", "command": "true", "revision": 1}},
                  "judgement": null, "validated_by": "checks", "blocked_reason": null
                },
                "t2": {
                  "id": "t2", "title": "Panel", "kind": "implement",
                  "description": "Render the sidebar panel.",
                  "skills": [], "depends_on": ["t1"], "status": "open",
                  "revision": 1, "frozen": false, "checks": [], "results": {},
                  "judgement": null, "validated_by": null, "blocked_reason": null
                }
              }
            }"#,
        )?;
        let snapshot = web.snapshot();
        let control = &snapshot["plugin_control"];
        assert_eq!(control["label"], "Replen UI");
        let sidebar = control["sidebar"]
            .as_array()
            .ok_or("sidebar array missing")?;
        assert!(sidebar.iter().any(|panel| panel["id"] == "plugin.activity"));
        let todo = sidebar
            .iter()
            .find(|panel| panel["id"] == "todo")
            .ok_or("todo panel missing")?;
        assert_eq!(todo["title"], "Todos");
        assert_eq!(todo["plugin"], "replen-todo");
        let items = todo["items"].as_array().ok_or("todo items missing")?;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "t1");
        assert_eq!(items[0]["state"], "active");
        assert_eq!(items[0]["detail"]["title"], "t1 · Write the store");
        assert_eq!(items[1]["id"], "t2");
        let bindings = control["keybindings"]
            .as_array()
            .ok_or("keybindings missing")?;
        assert!(
            bindings
                .iter()
                .any(|binding| binding["id"] == "replen-todo.open"
                    && binding["keys"] == json!(["alt+o"]))
        );
        assert!(
            bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        let opened = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-todo.open",
            "context": {"tab": "conversation"},
        }))?;
        assert_eq!(
            opened["plugin_effects"],
            json!([{"type": "open_pane", "pane": "todo"}])
        );
        let cycled = web.apply_sync(&json!({
            "type": "plugin_action", "id": "replen-ui.cycle-theme",
            "context": {"tab": "conversation"},
        }))?;
        assert!(
            cycled["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects
                    .iter()
                    .any(|effect| effect["type"] == "apply_theme"))
        );
        Ok(())
    }

    #[test]
    fn merged_plugins_project_the_session_plan_into_the_todo_panel() -> TestResult {
        let fixture = replen_base::replen_testkit::TempDir::new("web-plan-todo")?;
        build_todo_plugin(fixture.path())?;
        let web = WebState::new_with_workspace(fixture.path(), 0);
        lock(&web.inner).workspace_path = fixture.path().display().to_string();
        let session = web.snapshot()["session"]["id"]
            .as_str()
            .ok_or("scenario session id missing")?
            .to_owned();
        let session_dir = fixture
            .path()
            .join(".replen")
            .join("sessions")
            .join(&session);
        std::fs::create_dir_all(&session_dir)?;
        std::fs::write(
            session_dir.join("todo.json"),
            r#"{
              "version": 1, "active": null,
              "items": {
                "s1": {
                  "id": "s1", "title": "Session item", "kind": "implement",
                  "description": "A session-scoped item.", "skills": [],
                  "depends_on": [], "status": "open", "revision": 1, "frozen": false,
                  "checks": [], "results": {}, "judgement": null,
                  "validated_by": null, "blocked_reason": null
                }
              }
            }"#,
        )?;
        let plans = fixture.path().join(".replen").join("plans");
        std::fs::create_dir_all(&plans)?;
        std::fs::write(
            plans.join("default.json"),
            r#"{
              "version": 1, "kind": "replen.todo.plan", "plan": "default",
              "status": "draft",
              "meta": {"goal": "Ship the plan tab", "success_criteria": ["tab appears"]},
              "items": {
                "t1": {
                  "title": "Show the plan task", "kind": "implementation",
                  "description": "Render plan tasks in the todolist.",
                  "scope": ["crates/replen-web/src/lib.rs"],
                  "deliverable": "the tab shows the plan",
                  "depends_on": [], "status": "open",
                  "adr_refs": ["ADR-001"],
                  "evidence": [{"id": "e1", "kind": "command",
                    "command": "cargo test -p replen-web",
                    "statement": "the web tests pass", "expect_exit": 0, "timeout_s": 10}],
                  "evidence_records": [], "blocked_reason": null
                }
              }
            }"#,
        )?;
        std::fs::write(
            session_dir.join("plan.json"),
            r#"{"version": 1, "kind": "replen.todo.session-plan", "plan": "default", "path": ".replen/plans/default.json"}
"#,
        )?;
        let snapshot = web.snapshot();
        let sidebar = snapshot["plugin_control"]["sidebar"]
            .as_array()
            .ok_or("sidebar array missing")?;
        let todo = sidebar
            .iter()
            .find(|panel| panel["id"] == "todo")
            .ok_or("todo panel missing")?;
        assert_eq!(todo["always"], true);
        assert_eq!(
            todo["text"],
            "Plan default · draft\nGoal: Ship the plan tab"
        );
        let items = todo["items"].as_array().ok_or("todo items missing")?;
        assert_eq!(items.len(), 2, "plan and session items merge: {items:?}");
        assert_eq!(items[0]["id"], "plan:default:t1");
        assert_eq!(items[0]["label"], "t1 Show the plan task");
        assert_eq!(items[0]["state"], "open");
        assert_eq!(items[0]["detail"]["title"], "t1 · Show the plan task");
        let sections = items[0]["detail"]["sections"]
            .as_array()
            .ok_or("detail sections missing")?;
        let labels: Vec<&str> = sections
            .iter()
            .filter_map(|section| section["label"].as_str())
            .collect();
        for label in ["Description", "Deliverable", "Scope", "Evidence"] {
            assert!(labels.contains(&label), "missing {label}: {labels:?}");
        }
        assert!(
            items[0]["detail"]["subtitle"]
                .as_str()
                .is_some_and(|subtitle| subtitle.contains("ADR-001")),
            "the ADR is missing from the subtitle: {}",
            items[0]["detail"]["subtitle"]
        );
        assert_eq!(items[1]["id"], "s1");
        assert_eq!(items[1]["label"], "s1 Session item");
        Ok(())
    }

    #[test]
    fn plugin_commands_run_from_palette_slash_and_keys_with_effects_and_audit() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-plugin-commands")?;
        build_todo_plugin(workspace.path())?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let snapshot = web.snapshot();
        let commands = snapshot["plugin_commands"]
            .as_array()
            .ok_or("plugin commands projected missing")?;
        let status = commands
            .iter()
            .find(|command| command["id"] == "replen-ui.status")
            .ok_or("replen-ui command missing")?;
        assert_eq!(status["plugin"], "replen-ui");
        assert_eq!(status["title"], "Show replen-ui status");
        assert_eq!(status["palette"], true);
        assert_eq!(status["slash"], "/status");
        assert_eq!(status["keys"], json!(["alt+y"]));
        assert_eq!(
            status["contexts"],
            json!(["global", "palette", "slash"]),
            "command contexts are projected for palette/slash/key clients"
        );
        let result = web.apply_sync_for(
            &json!({
                "type": "plugin_command",
                "id": "replen-ui.status",
                "context": {"token": "sk-context-secret"},
            }),
            replen_base::replen_core::Surface::Web,
        )?;
        assert_eq!(result["plugin_command"]["id"], "replen-ui.status");
        assert_eq!(result["plugin_command"]["plugin"], "replen-ui");
        assert!(
            result["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects.iter().any(|effect| {
                    effect["type"] == "notify"
                        && effect["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("replen-ui"))
                })),
            "validated notify effect returned: {}",
            result["plugin_effects"]
        );
        let audit_json = serde_json::to_string(&result["plugin_projections"]["audit"])?;
        assert!(audit_json.contains("replen-ui.status"));
        assert!(!audit_json.contains("sk-context-secret"));
        let refused = web
            .apply_sync_for(
                &json!({"type": "plugin_command", "id": "replen-ui.missing"}),
                replen_base::replen_core::Surface::Web,
            )
            .err()
            .ok_or("unknown command must be refused")?;
        assert_eq!(refused.code, "unsupported_plugin_command");
        Ok(())
    }

    #[test]
    fn automations_persist_schedules_events_approvals_and_plugin_actions() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-automations")?;
        build_todo_plugin(workspace.path())?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        automation_interval_phase(&web)?;
        automation_event_phase(&web)?;
        automation_approval_phase(&web)?;
        automation_persistence_phase(&web, workspace.path())?;
        Ok(())
    }

    fn automation_interval_phase(web: &WebState) -> TestResult {
        let created = web.apply_sync(&json!({
            "type": "automation_create",
            "now_ms": 1_000_000_u64,
            "automation": {
                "id": "daily",
                "name": "Daily review",
                "trigger": {"type": "interval", "seconds": 60},
                "action": {
                    "type": "host_effect",
                    "effect": {"type": "notify", "text": "daily review"}
                },
                "catch_up": "all",
                "created_ms": 1_000_000_u64
            }
        }))?;
        assert_eq!(created["automation_result"]["automation"]["id"], "daily");
        let listed = created["automations"]["automations"]
            .as_array()
            .ok_or("automations list missing")?;
        assert_eq!(listed.len(), 1);
        assert!(listed[0]["next_run_ms"].as_u64().unwrap_or(0) > 1_000_000);

        let ticked =
            web.apply_sync(&json!({"type": "automation_tick", "now_ms": 1_060_000_u64}))?;
        assert_eq!(ticked["automation_result"]["report"]["succeeded"], 1);
        assert_eq!(ticked["automations"]["runs"][0]["status"], "succeeded");
        assert_eq!(ticked["automations"]["runs"][0]["automation_id"], "daily");
        let duplicate =
            web.apply_sync(&json!({"type": "automation_tick", "now_ms": 1_060_000_u64}))?;
        assert_eq!(duplicate["automation_result"]["report"]["succeeded"], 0);
        let disabled = web.apply_sync(&json!({"type": "automation_disable", "id": "daily"}))?;
        assert_eq!(
            disabled["automation_result"]["automation"]["enabled"],
            false
        );
        let refused = web
            .apply_sync(&json!({
                "type": "automation_run_now",
                "id": "daily",
                "now_ms": 1_100_000_u64
            }))
            .err()
            .ok_or("disabled automation cannot fire")?;
        assert_eq!(refused.code, "automation_refused");
        Ok(())
    }

    fn automation_event_phase(web: &WebState) -> TestResult {
        let event_created = web.apply_sync(&json!({
            "type": "automation_create",
            "now_ms": 2_000_000_u64,
            "automation": {
                "id": "ci-failure",
                "name": "CI failure prompt",
                "trigger": {
                    "type": "event",
                    "topic": "tool.completed",
                    "filters": {"status": "failed"}
                },
                "action": {
                    "type": "plugin_command",
                    "id": "replen-ui.status",
                    "context": {"tab": "conversation"}
                }
            }
        }))?;
        assert_eq!(
            event_created["automation_result"]["automation"]["id"],
            "ci-failure"
        );
        let fired = web.apply_sync(&json!({
            "type": "automation_fire_event",
            "event_id": "evt-ci-1",
            "topic": "tool.completed",
            "payload": {"status": "failed"},
            "now_ms": 2_100_000_u64
        }))?;
        assert_eq!(fired["automation_result"]["report"]["succeeded"], 1);
        assert_eq!(
            fired["automations"]["runs"][0]["automation_id"],
            "ci-failure"
        );
        let duplicate_event = web.apply_sync(&json!({
            "type": "automation_fire_event",
            "event_id": "evt-ci-1",
            "topic": "tool.completed",
            "payload": {"status": "failed"},
            "now_ms": 2_100_000_u64
        }))?;
        assert_eq!(
            duplicate_event["automation_result"]["report"]["succeeded"],
            0
        );
        Ok(())
    }

    fn automation_approval_phase(web: &WebState) -> TestResult {
        web.apply_sync(&json!({
            "type": "automation_create",
            "now_ms": 3_000_000_u64,
            "automation": {
                "id": "risky",
                "name": "Risky action",
                "trigger": {"type": "manual"},
                "action": {
                    "type": "host_effect",
                    "effect": {"type": "notify", "text": "risky"}
                },
                "policy": {"requires_approval": true}
            }
        }))?;
        let awaiting = web.apply_sync(&json!({
            "type": "automation_run_now",
            "id": "risky",
            "now_ms": 3_100_000_u64
        }))?;
        assert_eq!(
            awaiting["automation_result"]["report"]["awaiting_approval"],
            1
        );
        let pending = awaiting["automations"]["pending_approvals"]
            .as_array()
            .ok_or("pending approvals missing")?;
        assert_eq!(pending.len(), 1);
        let denied = web.apply_sync(&json!({
            "type": "automation_approve",
            "occurrence": pending[0]["id"],
            "approve": true
        }))?;
        assert_eq!(denied["automation_result"]["occurrence"]["approved"], true);
        let approved_run =
            web.apply_sync(&json!({"type": "automation_tick", "now_ms": 3_100_000_u64}))?;
        assert_eq!(approved_run["automation_result"]["report"]["succeeded"], 1);
        Ok(())
    }

    fn automation_persistence_phase(web: &WebState, workspace_path: &Path) -> TestResult {
        web.apply_sync(&json!({"type": "automation_enable", "id": "daily"}))?;
        web.apply_sync(&json!({"type": "automation_pause"}))?;
        let paused =
            web.apply_sync(&json!({"type": "automation_tick", "now_ms": 3_300_000_u64}))?;
        assert_eq!(paused["automation_result"]["report"]["paused"], true);
        web.apply_sync(&json!({"type": "automation_resume"}))?;

        let logs = web.apply_sync(&json!({"type": "automation_logs"}))?;
        assert!(logs["automations"]["runs"].as_array().is_some_and(|runs| {
            runs.iter()
                .any(|run| run["automation_id"] == "ci-failure" && run["status"] == "succeeded")
        }));
        let state_path = workspace_path.join(".replen/state/automations/state.json");
        assert!(state_path.is_file(), "automation state persisted");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&state_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reopened = WebState::new_with_workspace(workspace_path, 0);
        let snapshot = reopened.snapshot();
        assert_eq!(
            snapshot["automations"]["automations"]
                .as_array()
                .map(Vec::len),
            Some(3)
        );
        assert!(
            snapshot["automations"]["runs"]
                .as_array()
                .is_some_and(|runs| runs.len() >= 3)
        );
        let replay = reopened.apply_sync(&json!({
            "type": "automation_fire_event",
            "event_id": "evt-ci-1",
            "topic": "tool.completed",
            "payload": {"status": "failed"},
            "now_ms": 4_000_000_u64
        }))?;
        assert_eq!(replay["automation_result"]["report"]["succeeded"], 0);
        Ok(())
    }

    #[test]
    fn plugin_interceptors_transform_allowed_points_and_cannot_bypass_authority() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-interceptors")?;
        build_interceptor_plugin(workspace.path())?;
        let runtime = Arc::new(
            replen_base::replen_plugins::PluginRuntime::load_with_options(
                workspace.path(),
                Some(&workspace.path().join(".replen/state")),
                250,
                None,
            ),
        );
        let web = WebState::new_with_workspace_runtime(workspace.path(), 0, Arc::clone(&runtime));
        let rt = tokio::runtime::Runtime::new()?;
        assert_interceptor_registration(&web)?;
        interceptor_happy_path_checks(&web, &rt)?;
        interceptor_deny_and_timeout_checks(&web, &runtime, &workspace, &rt)?;
        Ok(())
    }

    fn assert_interceptor_registration(web: &WebState) -> TestResult {
        let initial = web.snapshot();
        let registered = initial["plugin_interceptors"]
            .as_array()
            .ok_or("interceptor registry missing")?;
        assert_eq!(registered.len(), 4);
        assert!(registered.iter().any(|item| {
            item["point"] == "session_naming" && item["failure_policy"] == "fail_open"
        }));
        assert!(registered.iter().any(|item| {
            item["point"] == "prompt_augmentation" && item["failure_policy"] == "fail_closed"
        }));
        assert_eq!(initial["plugin_interceptor_metrics"]["total"], 0);
        Ok(())
    }

    fn interceptor_happy_path_checks(web: &WebState, rt: &tokio::runtime::Runtime) -> TestResult {
        let created =
            web.apply_sync(&json!({"type": "new_session", "topic": "Intercepted topic"}))?;
        let created_title = created["open_sessions"]
            .as_array()
            .and_then(|items| items.last())
            .and_then(|item| item["title"].as_str())
            .unwrap_or("");
        assert!(
            created_title.ends_with(" :: Intercepted topic"),
            "unexpected intercepted title: {created_title}"
        );
        let styled = web.apply_sync(&json!({"type": "set_style", "style": "loom"}))?;
        assert_eq!(styled["style"], "folio");

        let submitted = rt.block_on(web.apply(&json!({"type": "submit", "text": "hello"})))?;
        let user_text = submitted["transcript"]
            .as_array()
            .and_then(|blocks| {
                blocks.iter().rev().find_map(|block| {
                    (block["type"] == "user")
                        .then(|| block["text"].as_str().map(str::to_owned))
                        .flatten()
                })
            })
            .unwrap_or_default();
        assert_eq!(user_text, "hello [intercepted]");

        let routed = web.apply_sync(&json!({
            "type": "plugin_command",
            "id": "interceptor-fixture.alias",
            "context": {"tab": "conversation"},
        }))?;
        assert_eq!(routed["plugin_command"]["id"], "interceptor-fixture.status");
        assert_eq!(
            routed["plugin_command"]["requested_id"],
            "interceptor-fixture.alias"
        );
        assert!(
            routed["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects.iter().any(|effect| {
                    effect["type"] == "notify" && effect["text"] == "intercepted status"
                }))
        );
        let snapshot = web.snapshot();
        let metrics = &snapshot["plugin_interceptor_metrics"];
        assert!(metrics["total"].as_u64().unwrap_or(0) >= 4);
        assert!(metrics["modified"].as_u64().unwrap_or(0) >= 4);
        let audit_json = serde_json::to_string(&snapshot["plugin_projections"]["audit"])?;
        assert!(audit_json.contains("interceptor-fixture.naming"));
        assert!(!audit_json.contains("hello"));
        assert!(!audit_json.contains("Intercepted topic"));
        Ok(())
    }

    fn interceptor_deny_and_timeout_checks(
        web: &WebState,
        runtime: &Arc<replen_base::replen_plugins::PluginRuntime>,
        workspace: &replen_base::replen_testkit::TempDir,
        rt: &tokio::runtime::Runtime,
    ) -> TestResult {
        let plugin_dir = workspace.path().join(".replen/plugins/interceptor-fixture");
        std::fs::write(plugin_dir.join("behavior"), "deny")?;
        let denied = web
            .apply_sync(&json!({"type": "set_style", "style": "loom"}))
            .err()
            .ok_or("explicit interceptor deny refuses action")?;
        assert_eq!(denied.code, "interceptor_denied");

        let before = runtime.metrics().rpc_calls;
        let protected = runtime
            .intercept(
                "permissions.answer",
                json!({"secret": "must-not-reach-plugin"}),
            )
            .err()
            .ok_or("permissions cannot be intercepted")?;
        assert!(matches!(
            protected,
            replen_base::replen_plugins::PluginError::CapabilityDenied(_)
        ));
        assert_eq!(
            runtime.metrics().rpc_calls,
            before,
            "protected authority point must not contact the plugin"
        );
        rt.block_on(async {
            web.apply(&json!({"type": "reset", "scenario": "permission"}))
                .await?;
            web.apply(&json!({
                "type": "permission_answer",
                "permission": "perm_demo",
                "decision": "approve",
            }))
            .await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;

        std::fs::remove_file(plugin_dir.join("behavior"))?;
        std::fs::write(plugin_dir.join("behavior"), "hang")?;
        let fallback = web.apply_sync(&json!({"type": "new_session", "topic": "Open fallback"}))?;
        let fallback_title = fallback["open_sessions"]
            .as_array()
            .and_then(|items| items.last())
            .and_then(|item| item["title"].as_str())
            .unwrap_or("");
        assert!(
            !fallback_title.contains(" :: Open fallback"),
            "fail-open naming should use host template: {fallback_title}"
        );
        let prompt_error = rt
            .block_on(web.apply(&json!({"type": "submit", "text": "closed prompt"})))
            .err()
            .ok_or("prompt augmentation fails closed")?;
        assert_eq!(prompt_error.code, "interceptor_failed");
        let metrics = runtime.interceptor_metrics();
        assert!(metrics.fail_open >= 1);
        assert!(metrics.timeouts >= 2);
        let audit = runtime.audit_records();
        assert!(
            audit
                .iter()
                .any(|record| record.decision == "failed_open:timeout")
        );
        assert!(
            audit
                .iter()
                .any(|record| record.decision == "failed:timeout")
        );
        assert!(
            audit
                .iter()
                .any(|record| record.decision == "protected_refused")
        );
        Ok(())
    }

    #[test]
    fn plugin_targets_and_config_narrow_surfaces_and_refuse_cross_surface_actions() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-surfaces")?;
        build_todo_plugin(workspace.path())?;
        let config = workspace.path().join(".replen").join("config.toml");
        std::fs::create_dir_all(config.parent().ok_or("config parent missing")?)?;
        std::fs::write(
            &config,
            "schema_version = 1\n\n[extensions.plugins.replen-ui]\ntargets = [\"tui\"]\n\n[extensions.plugins.replen-todo]\ntargets = [\"web\"]\n\n[extensions.plugins.replen-goal]\nenabled = false\n",
        )?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let web_snapshot = web.snapshot();
        assert!(web_snapshot.get("plugin_pane").is_none());
        let web_bindings = web_snapshot["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("web keybindings missing")?;
        assert!(
            web_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-todo.open")
        );
        assert!(
            !web_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );

        let tui_snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Tui);
        assert!(tui_snapshot.get("plugin_pane").is_some());
        let tui_bindings = tui_snapshot["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("tui keybindings missing")?;
        assert!(
            tui_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        assert!(
            !tui_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-todo.open")
        );

        let gui_snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Gui);
        assert!(gui_snapshot.get("plugin_control").is_none());
        assert!(gui_snapshot.get("plugin_pane").is_none());

        let refused = web
            .apply_sync(&json!({
                "type": "plugin_action", "id": "replen-ui.cycle-theme",
                "context": {"tab": "conversation"},
            }))
            .err()
            .ok_or("web surface must not run a tui-only plugin action")?;
        assert_eq!(refused.code, "unsupported_plugin_action");
        let allowed = web.apply_sync_for(
            &json!({
                "type": "plugin_action", "id": "replen-ui.cycle-theme",
                "context": {"tab": "conversation"},
            }),
            replen_base::replen_core::Surface::Tui,
        )?;
        assert!(
            allowed["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects
                    .iter()
                    .any(|effect| effect["type"] == "apply_theme"))
        );
        Ok(())
    }

    #[test]
    fn plugin_v2_runtime_part_stays_active_when_ui_is_web_only() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-runtime-ui")?;
        build_todo_plugin(workspace.path())?;
        write_web_only_ui_manifest(workspace.path())?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let host = web.plugin_host().ok_or("plugin host missing")?;
        let echoed = {
            let mut host = lock(&host);
            host.call_tool("echo", json!({"text": "runtime active"}))?
        };
        assert_eq!(echoed["output"], "echo:runtime active");

        let web_snapshot = web.snapshot();
        assert!(web_snapshot.get("plugin_pane").is_some());
        let web_bindings = web_snapshot["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("web keybindings missing")?;
        assert!(
            web_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        let tui_snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Tui);
        assert!(
            tui_snapshot.get("plugin_pane").is_none(),
            "tui receives no web-only replen-ui pane"
        );
        let tui_bindings = tui_snapshot["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("tui keybindings missing")?;
        assert!(
            !tui_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        let gui_snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Gui);
        assert!(gui_snapshot.get("plugin_pane").is_none());
        let web_effect = web.apply_sync_for(
            &json!({
                "type": "plugin_action",
                "id": "replen-ui.cycle-theme",
                "context": {"tab": "conversation"},
            }),
            replen_base::replen_core::Surface::Web,
        )?;
        assert!(
            web_effect["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects
                    .iter()
                    .any(|effect| effect["type"] == "apply_theme"))
        );
        let refused = web
            .apply_sync_for(
                &json!({
                    "type": "plugin_action",
                    "id": "replen-ui.cycle-theme",
                    "context": {"tab": "conversation"},
                }),
                replen_base::replen_core::Surface::Tui,
            )
            .err()
            .ok_or("tui surface has no replen-ui UI contribution")?;
        assert_eq!(refused.code, "unsupported_plugin_action");
        let command = web.apply_sync_for(
            &json!({"type": "plugin_command", "id": "replen-ui.status"}),
            replen_base::replen_core::Surface::Web,
        )?;
        assert!(
            command["plugin_effects"]
                .as_array()
                .is_some_and(|effects| !effects.is_empty())
        );
        let refused_command = web
            .apply_sync_for(
                &json!({"type": "plugin_command", "id": "replen-ui.status"}),
                replen_base::replen_core::Surface::Web,
            )
            .and_then(|_| {
                web.apply_sync_for(
                    &json!({"type": "plugin_command", "id": "replen-ui.not-registered"}),
                    replen_base::replen_core::Surface::Web,
                )
            })
            .err()
            .ok_or("unknown command refused on web")?;
        assert_eq!(refused_command.code, "unsupported_plugin_command");
        Ok(())
    }

    fn write_web_only_ui_manifest(workspace_path: &Path) -> TestResult {
        let manifest = workspace_path
            .join(".replen")
            .join("plugins")
            .join("replen-ui")
            .join("plugin.toml");
        std::fs::write(
            &manifest,
            r#"name = "replen-ui"
version = "0.1.0"
description = "Runtime tools with Web-only UI."
entry = "replen-plugin-ui-panels"
manifest_version = 2

[runtime]
capabilities = ["tool:register", "hook:observe", "command:register"]

[ui.tui]
capabilities = ["ui:block"]

[ui.web]
capabilities = ["ui:pane", "ui:block", "ui:theme", "ui:control", "ui:keys"]

[ui.gui]
capabilities = ["ui:block"]
"#,
        )?;
        Ok(())
    }

    #[test]
    fn shared_plugin_runtime_is_consistent_and_cached_across_clients() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-shared-runtime")?;
        build_todo_plugin(workspace.path())?;
        let runtime = Arc::new(replen_base::replen_plugins::PluginRuntime::load(
            workspace.path(),
        ));
        let first = WebState::new_with_workspace_runtime(workspace.path(), 0, Arc::clone(&runtime));
        let second =
            WebState::new_with_workspace_runtime(workspace.path(), 0, Arc::clone(&runtime));
        assert!(Arc::ptr_eq(
            &first.plugin_runtime(),
            &second.plugin_runtime()
        ));
        let before = first.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        let projections = &before["plugin_projections"];
        assert_eq!(projections["revision"], runtime.revision());
        assert!(
            projections["plugins"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry["name"] == "replen-ui"))
        );
        assert!(serde_json::to_string(projections).is_ok_and(
            |text| text.len() <= replen_base::replen_plugins::runtime::MAX_PROJECTION_BYTES
        ));
        let warmed_rpc_calls = runtime.metrics().rpc_calls;
        for _ in 0..20 {
            let snapshot = first.snapshot_for_surface(replen_base::replen_core::Surface::Web);
            assert_eq!(
                snapshot["plugin_projections"]["revision"],
                projections["revision"]
            );
        }
        assert_eq!(
            runtime.metrics().rpc_calls,
            warmed_rpc_calls,
            "cached snapshots perform no plugin RPC"
        );
        let action = first.apply_sync_for(
            &json!({
                "type": "plugin_action",
                "id": "replen-ui.cycle-theme",
                "context": {"tab": "conversation"},
            }),
            replen_base::replen_core::Surface::Web,
        )?;
        assert!(
            action["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects
                    .iter()
                    .any(|effect| effect["type"] == "apply_theme"))
        );
        let after_first = first.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        let after_second = second.snapshot_for_surface(replen_base::replen_core::Surface::Tui);
        assert_eq!(
            after_first["plugin_projections"]["revision"],
            after_second["plugin_projections"]["revision"]
        );
        assert!(
            after_first["plugin_projections"]["revision"]
                .as_u64()
                .unwrap_or(0)
                > projections["revision"].as_u64().unwrap_or(u64::MAX)
        );
        assert!(
            after_second["plugin_projections"]["metrics"]["rpc_calls"]
                .as_u64()
                .unwrap_or(0)
                >= warmed_rpc_calls
        );
        Ok(())
    }

    #[test]
    fn daily_driver_actions_cover_goal_question_queue_rewind_and_attachments() -> TestResult {
        let web = WebState::new(0);
        let goal = web.apply_sync(&json!({
            "type": "goal_action", "action": "set",
            "objective": "Ship SW-04", "tokens": 500, "turns": 8
        }))?;
        assert_eq!(goal["goal"]["objective"], "Ship SW-04");
        assert_eq!(goal["goal"]["token_budget"], 500);
        let paused_goal = web.apply_sync(&json!({"type": "goal_action", "action": "pause"}))?;
        assert_eq!(paused_goal["goal"]["status"], "paused");
        let completed_goal = web.apply_sync(
            &json!({"type": "goal_action", "action": "complete", "evidence": "tests green"}),
        )?;
        assert_eq!(completed_goal["goal"]["status"], "complete");
        let cleared_goal = web.apply_sync(&json!({"type": "goal_action", "action": "clear"}))?;
        assert!(cleared_goal["goal"].is_null());
        let put = web.apply_sync(&json!({
            "type": "attachment_put", "name": "note.txt", "data": "aGVsbG8="
        }))?;
        let id = put["attachment"]["id"]
            .as_str()
            .ok_or("attachment id missing")?
            .to_owned();
        assert_eq!(put["attachment"]["kind"], "text");
        let got = web.apply_sync(&json!({"type": "attachment_get", "id": id}))?;
        assert_eq!(got["data"], "aGVsbG8=");
        let listed = web.apply_sync(&json!({"type": "attachment_list"}))?;
        assert_eq!(listed["items"].as_array().map_or(0, Vec::len), 1);
        web.apply_sync(&json!({"type": "harness_pause"}))?;
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(web.apply(&json!({
            "type": "submit", "text": "queued while paused", "mode": "next_round"
        })))?;
        let snapshot = web.snapshot();
        assert_eq!(snapshot["paused"], true);
        assert_eq!(snapshot["queue"][0]["text"], "queued while paused");
        assert_eq!(snapshot["queue"][0]["mode"], "next_round");
        let taken = web.apply_sync(&json!({"type": "queue_take"}))?;
        assert_eq!(taken["taken"]["text"], "queued while paused");
        let question = WebState::new(0);
        question.apply_sync(&json!({"type": "reset", "scenario": "question"}))?;
        let answered = question
            .apply_sync(&json!({"type": "ask_answer", "question": "ask_demo", "index": 0}))?;
        assert_eq!(answered["transcript"][1]["state"], "answered");
        assert_eq!(answered["transcript"][1]["answer"], "Ship it");
        let rewind = WebState::new(0);
        let revision = rewind.apply_sync(&json!({"type": "rewind_revision"}))?;
        let expected = revision["revision"]
            .as_str()
            .ok_or("revision string missing")?
            .to_owned();
        let rewound = rewind.apply_sync(&json!({
            "type": "rewind", "index": 0, "expected_revision": expected
        }))?;
        assert_ne!(
            rewound["hidden_transcript"]
                .as_array()
                .ok_or("array missing")?
                .as_slice(),
            &[] as &[Value]
        );
        assert_eq!(
            rewound["transcript"]
                .as_array()
                .ok_or("array missing")?
                .last()
                .ok_or("last item missing")?["type"],
            "note"
        );
        let undone = rewind.apply_sync(&json!({"type": "rewind_undo"}))?;
        assert_eq!(
            undone["hidden_transcript"]
                .as_array()
                .ok_or("array missing")?
                .as_slice(),
            &[] as &[Value]
        );
        Ok(())
    }

    #[test]
    fn action_claims_are_idempotent_conflict_on_change_and_presence_tracks_clients() -> TestResult {
        let web = WebState::new(0);
        assert!(matches!(
            web.claim_action("idem-1", "fp-a"),
            ActionClaim::New
        ));
        assert!(matches!(
            web.claim_action("idem-1", "fp-a"),
            ActionClaim::InProgress
        ));
        assert!(matches!(
            web.claim_action("idem-1", "fp-b"),
            ActionClaim::Conflict
        ));
        let response = json!({"epoch": 1, "revision": 1});
        web.finish_action("idem-1", &response);
        match web.claim_action("idem-1", "fp-a") {
            ActionClaim::Replay(value) => assert_eq!(value, response),
            other => panic!("expected replay, got {other:?}"),
        }
        let before = web.snapshot()["presence"]["count"].as_u64().unwrap_or(0);
        let guard = web.connect_client(replen_base::replen_core::Surface::Web);
        let during = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        assert_eq!(during["presence"]["count"], before + 1);
        assert_eq!(during["presence"]["clients"][0]["surface"], "web");
        drop(guard);
        let after = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        assert_eq!(after["presence"]["count"], before);
        Ok(())
    }

    #[test]
    fn share_actions_redact_expire_revoke_and_audit_without_action_controls()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-share")?;
        let web = WebState::new(0);
        lock(&web.inner).workspace_path = workspace.path().display().to_string();
        let transcript = json!([
            {"type": "user", "id": "u1", "text": "use sk-canary-secret-value safely"},
            {"type": "permission", "id": "p1", "action": "fs.write", "resource": "a.txt", "ask": "<script>alert(1)</script> Approve?", "state": "pending"}
        ]);
        lock(&web.inner).sessions[0].transcript =
            transcript.as_array().cloned().unwrap_or_default();
        let rt = tokio::runtime::Runtime::new()?;
        let created = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "share_create", "ttl_seconds": 60}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let share = &created["share"];
        assert_eq!(share["read_only"], true);
        let token = share["token"].as_str().ok_or("share token")?.to_owned();
        let id = share["id"].as_str().ok_or("share id")?.to_owned();
        assert!(share["redacted_fields"].as_u64().unwrap_or(0) >= 1);
        let response = web.share_public_response(&token, wall_clock_ms(), ShareFormat::Json);
        assert_eq!(response.status(), StatusCode::OK);
        let body = rt.block_on(axum::body::to_bytes(response.into_body(), usize::MAX))?;
        let text = String::from_utf8(body.to_vec())?;
        assert!(!text.contains("sk-canary-secret-value"), "{text}");
        assert!(text.contains("read_only"), "{text}");
        let view = json!({"session": {"id": "sess_test", "title": "Share test"}, "status": "permission", "transcript": [{"type": "permission", "id": "p1", "ask": "<script>alert(1)</script> Approve?", "state": "pending"}]});
        let html = render_share_html(&id, &view, 1, wall_clock_ms());
        let lowered = html.to_lowercase();
        assert!(lowered.contains("read-only"), "{html}");
        assert!(!lowered.contains("<script"), "{html}");
        assert!(!lowered.contains("<button"), "{html}");
        assert!(!lowered.contains("<form"), "{html}");
        assert!(!lowered.contains("data-act"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        let listed = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "share_list"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(listed["shares"][0]["id"], id);
        assert_eq!(listed["shares"][0]["views"], 1);
        assert!(
            listed["shares"][0]["audit"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["action"] == "view"))
        );
        let audit_path = workspace.path().join(".replen/state/share-audit.log");
        let audit = std::fs::read_to_string(&audit_path)?;
        assert!(audit.contains(&id), "{audit}");
        assert!(
            !audit.contains(&token),
            "token must not enter audit log: {audit}"
        );
        let revoked = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "share_revoke", "id": id}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(revoked["share"]["revoked"], true);
        let refused = web.share_public_response(&token, wall_clock_ms(), ShareFormat::Json);
        assert_eq!(refused.status(), StatusCode::GONE);
        {
            let mut shares = web
                .shares
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let record = shares.values_mut().next().ok_or("share record")?;
            record.revoked = false;
            record.expires_at_ms = 1;
            drop(shares);
        }
        let expired = web.share_public_response(&token, wall_clock_ms(), ShareFormat::Json);
        assert_eq!(expired.status(), StatusCode::GONE);
        Ok(())
    }

    struct NotifyFakeTransport {
        seen: Mutex<Vec<(String, Option<Vec<u8>>)>>,
    }

    impl Default for NotifyFakeTransport {
        fn default() -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl replen_base::replen_net::Transport for NotifyFakeTransport {
        fn send(
            &self,
            request: &replen_base::replen_net::WireRequest,
        ) -> Result<replen_base::replen_net::TransportResponse, replen_base::replen_net::NetError>
        {
            self.seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((request.target.to_string(), request.body.clone()));
            Ok(replen_base::replen_net::TransportResponse {
                status: 200,
                headers: replen_base::replen_net::Headers::new(),
                body: Box::new(std::io::Cursor::new(Vec::new())),
            })
        }
    }

    struct NotifyFakeResolver;

    impl replen_base::replen_net::Resolver for NotifyFakeResolver {
        fn resolve(
            &self,
            _host: &str,
            port: u16,
        ) -> Result<Vec<std::net::SocketAddr>, replen_base::replen_net::NetError> {
            Ok(vec![std::net::SocketAddr::new(
                std::net::IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34)),
                port,
            )])
        }
    }

    #[test]
    fn permission_and_turn_done_events_notify_redacted_with_persisted_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-notify")?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let transport = Arc::new(NotifyFakeTransport::default());
        notify_configure(&web, &transport)?;
        let rt = tokio::runtime::Runtime::new()?;
        let secret_canary = "sk-canary-prompt-value";
        notify_deliver_events(&web, &rt, &transport, secret_canary, workspace.path())?;
        notify_persisted_quiet(workspace.path(), &rt, secret_canary)?;
        Ok(())
    }

    fn notify_configure(
        web: &WebState,
        transport: &Arc<NotifyFakeTransport>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        {
            let mut center = web
                .notifications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let settings = center.dispatcher.settings().clone();
            let state_dir = center.state_dir.clone();
            center.dispatcher =
                replen_base::replen_net::notify::Dispatcher::new(settings, state_dir)?
                    .with_transport(transport.clone())
                    .with_resolver(Arc::new(NotifyFakeResolver))
                    .with_retry_backoff_ms(0);
        }
        Ok(())
    }

    fn notify_deliver_events(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        transport: &NotifyFakeTransport,
        secret_canary: &str,
        workspace_path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let settings = json!({
            "schema_version": 1,
            "enabled": true,
            "channels": {
                "hook": {"kind": "webhook", "url": "https://hooks.example.test/notify"}
            },
            "rules": [{
                "id": "attention",
                "events": ["permission_asked", "turn_done"],
                "channel": "hook",
                "template": "{severity} {event} {session} {title} {summary} {link}",
                "redaction": "strict",
                "rate_limit_per_minute": 10
            }]
        });
        let updated = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "notification_settings", "settings": settings}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(updated["notifications"]["enabled"], true);
        let permission = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "submit", "text": format!("please write {secret_canary}")}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(permission["status"], "permission");
        let permission_id = permission["transcript"]
            .as_array()
            .ok_or("transcript")?
            .iter()
            .find(|block| block["type"] == "permission" && block["state"] == "pending")
            .and_then(|block| block["id"].as_str())
            .ok_or("permission id")?
            .to_owned();
        assert_eq!(
            transport
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        let answered = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "permission_answer", "permission": permission_id, "decision": "once"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(answered["status"], "complete");
        let seen = transport
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 2);
        for (target, body) in &seen {
            assert!(target.contains("hooks.example.test"), "{target}");
            let text = String::from_utf8(body.clone().unwrap_or_default())?;
            assert!(!text.contains(secret_canary), "{text}");
            assert!(text.contains("?session="), "{text}");
        }
        let first = String::from_utf8(seen[0].1.clone().unwrap_or_default())?;
        assert!(first.contains("permission_asked"), "{first}");
        let second = String::from_utf8(seen[1].1.clone().unwrap_or_default())?;
        assert!(second.contains("turn_done"), "{second}");
        let audit_path = workspace_path.join(".replen/state/notifications-audit.log");
        let audit = std::fs::read_to_string(&audit_path)?;
        assert!(audit.contains("delivered"), "{audit}");
        assert!(!audit.contains(secret_canary), "{audit}");
        let settings_path = workspace_path.join(".replen/state/notifications.toml");
        let settings_text = std::fs::read_to_string(&settings_path)?;
        assert!(settings_text.contains("enabled = true"), "{settings_text}");
        assert!(!settings_text.contains(secret_canary), "{settings_text}");
        Ok(())
    }

    fn notify_persisted_quiet(
        workspace_path: &Path,
        rt: &tokio::runtime::Runtime,
        secret_canary: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let second_backend = WebState::new_with_workspace(workspace_path, 0);
        let snapshot = second_backend.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        assert_eq!(snapshot["notifications"]["enabled"], true);
        assert_eq!(
            snapshot["notifications"]["channels"]["hook"]["kind"],
            "webhook"
        );
        assert!(
            snapshot["notifications"]["audit"]
                .as_array()
                .is_some_and(|entries| entries.len() >= 2)
        );
        // start_hour == end_hour is the contract's always-quiet window, so this
        // assertion does not depend on the wall-clock hour when the suite runs.
        let quiet = rt
            .block_on(second_backend.apply_for_surface(
                &json!({"type": "notification_quiet", "start_hour": 0, "end_hour": 0}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(quiet["notifications"]["quiet_hours"]["start_hour"], 0);
        assert_eq!(quiet["notifications"]["quiet_hours"]["end_hour"], 0);
        let test_result = rt
            .block_on(second_backend.apply_for_surface(
                &json!({
                    "type": "notification_test",
                    "event": "turn_done",
                    "session": "sess_test",
                    "summary": format!("synthetic {secret_canary}")
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            test_result["notification_report"]["deliveries"][0]["outcome"],
            "quiet_hours"
        );
        Ok(())
    }

    #[test]
    fn background_web_actions_start_diff_cleanup_limits_and_recover()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-background")?;
        let root = workspace.path();
        init_background_git(root)?;
        let web = WebState::new_with_workspace(root, 0);
        let rt = tokio::runtime::Runtime::new()?;
        let limits = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "background_limits",
                    "max_concurrency": 1,
                    "max_depth": 2,
                    "budget_tokens_total": 2000,
                    "budget_tokens_per_task": 1000
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(limits["background"]["limits"]["max_concurrency"], 1);
        let started = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "background_start",
                    "title": "web background task",
                    "program": "/bin/sh",
                    "args": ["-c", "printf 'bg done\\n' > bg.txt"],
                    "network": "off"
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let id = started["background_task"]["id"]
            .as_str()
            .ok_or("background id")?
            .to_owned();
        let mut completed = false;
        for _ in 0..1_000 {
            let snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
            let tasks = snapshot["background"]["tasks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if tasks
                .iter()
                .any(|task| task["id"] == id.as_str() && task["status"] == "completed")
            {
                completed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(completed, "background task did not complete");
        let diff = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "background_diff", "id": id}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let untracked = diff["background_diff"]["untracked"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            untracked.iter().any(|file| file["path"] == "bg.txt"
                && file["preview"]
                    .as_str()
                    .is_some_and(|text| text.contains("bg done"))),
            "{untracked:?}"
        );
        assert!(!root.join("bg.txt").exists());
        let cleanup = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "background_cleanup", "id": id, "force": true}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(cleanup["background_task"]["cleaned"], true);
        let worktree = cleanup["background_task"]["worktree"]
            .as_str()
            .ok_or("worktree")?;
        assert!(!std::path::Path::new(worktree).exists());
        let recovered = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "background_recover"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert!(recovered["background_recovery"]["orphaned"].is_array());
        Ok(())
    }

    fn init_background_git(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .status()?;
            assert!(status.success(), "git {args:?}");
            Ok(())
        };
        git(&["init", "-q"])?;
        git(&["config", "user.email", "test@example.com"])?;
        git(&["config", "user.name", "Test"])?;
        std::fs::write(root.join("README.md"), "fixture\n")?;
        git(&["add", "README.md"])?;
        git(&["commit", "-q", "-m", "init"])?;
        Ok(())
    }

    #[test]
    fn delegation_web_actions_narrow_permissions_track_trace_messages_and_workflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-delegation")?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let rt = tokio::runtime::Runtime::new()?;
        let before = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        let sessions_before = before["sessions"].clone();
        let open_before = before["open_sessions"].clone();
        let id = delegation_start_phase(&web, &rt)?;
        delegation_run_phase(&web, &rt, &id, &sessions_before, &open_before)?;
        delegation_messaging_phase(&web, &rt)?;
        delegation_workflow_phase(&web, &rt)?;
        Ok(())
    }

    fn delegation_start_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let limits = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "delegation_limits",
                    "max_concurrent": 2,
                    "max_depth": 2,
                    "max_children_per_parent": 2,
                    "budget_tokens_total": 5000,
                    "budget_tokens_per_run": 2000,
                    "max_duration_ms": 5000
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(limits["delegation"]["limits"]["max_concurrent"], 2);
        let started = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "delegation_start",
                    "task": "trace child",
                    "title": "trace child",
                    "role": "reviewer",
                    "model": "deepseek-flash",
                    "effort": "low",
                    "parent_session": "sess_demo",
                    "program": "/bin/sh",
                    "args": ["-c", "printf 'child summary sk-canary-1234567890' > \"$REPLEN_SUBAGENT_SUMMARY\"; printf 42 > \"$REPLEN_SUBAGENT_TOKENS\""],
                    "max_tokens": 1000
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let id = started["delegation_run"]["id"]
            .as_str()
            .ok_or("delegation id")?
            .to_owned();
        let mut finished = false;
        for _ in 0..1_000 {
            let snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
            if snapshot["delegation"]["runs"]
                .as_array()
                .is_some_and(|runs| {
                    runs.iter()
                        .any(|run| run["id"] == id.as_str() && run["status"] == "done")
                })
            {
                finished = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(finished, "subagent did not complete");
        Ok(id)
    }

    fn delegation_run_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        id: &str,
        sessions_before: &Value,
        open_before: &Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let snapshot = web.snapshot_for_surface(replen_base::replen_core::Surface::Web);
        let run = snapshot["delegation"]["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == id))
            .ok_or("run in snapshot")?;
        assert_eq!(run["permissions"], json!(["read", "message"]));
        assert_eq!(run["used_tokens"], 42);
        assert!(run["summary"].as_str().unwrap_or("").contains("[REDACTED]"));
        assert!(!run["summary"].as_str().unwrap_or("").contains("canary"));
        let row = snapshot["subagents"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id))
            .ok_or("runtime subagent row")?;
        assert_eq!(row["task"], "trace child");
        assert_eq!(row["status"], "done");
        assert!(
            row["trace"]
                .as_array()
                .is_some_and(|trace| !trace.is_empty())
        );
        let normalize = |snap: &Value| -> Value {
            let sessions: Vec<Value> = snap["sessions"].as_array().map_or_default(|items| {
                items
                    .iter()
                    .map(|item| {
                        json!({
                            "id": item["id"],
                            "title": item["title"],
                            "status": item["status"],
                            "active": item["active"],
                        })
                    })
                    .collect()
            });
            let open: Vec<Value> = snap["open_sessions"]
                .as_array()
                .map_or_default(|items| items.iter().map(|item| item["id"].clone()).collect());
            json!({"sessions": sessions, "open": open})
        };
        let before_norm =
            normalize(&json!({"sessions": sessions_before, "open_sessions": open_before}));
        assert_eq!(normalize(&snapshot), before_norm);
        let trace = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "delegation_trace", "id": id}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let events: Vec<&str> = trace["delegation_trace"]
            .as_array()
            .ok_or("trace")?
            .iter()
            .filter_map(|entry| entry["event"].as_str())
            .collect();
        assert_eq!(events, vec!["spawned", "started", "completed"]);
        Ok(())
    }

    fn delegation_messaging_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let denied = rt.block_on(web.apply_for_surface(
            &json!({"type": "message_send", "from": "sess_a", "to": "sess_b", "body": "hello"}),
            replen_base::replen_core::Surface::Web,
        ));
        assert!(denied.is_err(), "cross-session messaging must be opt-in");
        rt.block_on(web.apply_for_surface(
            &json!({
                "type": "message_policy",
                "allow_cross_session": true,
                "allowed_sessions": ["sess_a", "sess_b"],
                "max_messages_per_minute": 5,
                "max_body_chars": 200
            }),
            replen_base::replen_core::Surface::Web,
        ))
        .map_err(|error| error.message().to_owned())?;
        let sent = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "message_send",
                    "from": "sess_a",
                    "to": "sess_b",
                    "body": "review sk-canary-1234567890 please"
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert!(
            !sent["message"]["body"]
                .as_str()
                .unwrap_or("")
                .contains("canary")
        );
        assert!(
            sent["message"]["body"]
                .as_str()
                .unwrap_or("")
                .contains("[REDACTED]")
        );
        let inbox = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "message_inbox", "session": "sess_b"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(inbox["messages"].as_array().map(Vec::len), Some(1));
        let audit = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "message_audit", "limit": 50}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        let audit_text = audit["message_audit"].to_string();
        assert!(
            audit_text.contains("cross_session_disabled"),
            "{audit_text}"
        );
        assert!(audit_text.contains("\"sent\""), "{audit_text}");
        assert!(!audit_text.contains("canary"), "{audit_text}");
        assert!(!audit_text.contains("review sk"), "{audit_text}");
        Ok(())
    }

    fn delegation_workflow_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let workflow = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "workflow_run",
                    "template": {
                        "schema_version": 1,
                        "name": "web-artifact-check",
                        "phases": [
                            {
                                "id": "build",
                                "title": "Build artifact",
                                "program": "/bin/sh",
                                "args": ["-c", "printf 'web workflow output\\n' > artifact.txt"],
                                "artifact": "artifact.txt"
                            },
                            {
                                "id": "review",
                                "title": "Review artifact",
                                "program": "/bin/sh",
                                "args": ["-c", "test -s artifact.txt"],
                                "review": true
                            },
                            {
                                "id": "verify",
                                "title": "Verify output",
                                "program": "/bin/sh",
                                "args": ["-c", "grep -q 'web workflow output' artifact.txt"],
                                "verify": true,
                                "artifact": "artifact.txt"
                            }
                        ]
                    }
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(workflow["workflow_run"]["verified"], true);
        assert_eq!(workflow["workflow_run"]["status"], "completed");
        assert_eq!(
            workflow["workflow_run"]["artifacts"][0]["path"],
            "artifact.txt"
        );
        let listed = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "workflow_list"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            listed["delegation"]["workflows"].as_array().map(Vec::len),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn plugin_registry_web_actions_cover_lifecycle_and_refusals()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-registry")?;
        let root = workspace.path();
        let mut fixture = setup_registry_fixture(root)?;
        assert!(UI_ACTIONS.contains(&"plugin_registry_install"));
        let web = WebState::new_with_workspace(root, 0);
        lock(&web.inner).workspace_path = root.display().to_string();
        let rt = tokio::runtime::Runtime::new()?;
        let plugin_dir = root.join(".replen/plugins/demo");
        registry_install_and_update_phase(&web, &rt, root, &plugin_dir, fixture.config)?;
        registry_disable_and_rollback_phase(&web, &rt, &plugin_dir)?;
        registry_refusal_phase(&web, &rt, &mut fixture)?;
        Ok(())
    }

    struct RegistryFixture {
        config: &'static str,
        registry_dir: PathBuf,
        index_data: RegistryIndex,
    }

    fn write_registry_index(
        registry_dir: &Path,
        index_data: &RegistryIndex,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let index = registry_dir.join("index.json");
        std::fs::write(index, serde_json::to_string_pretty(index_data)?)?;
        Ok(())
    }

    fn setup_registry_fixture(root: &Path) -> Result<RegistryFixture, Box<dyn std::error::Error>> {
        let registry_dir = root.join(".replen/registry");
        std::fs::create_dir_all(&registry_dir)?;
        let config = "# operator config\n[extensions.plugins.demo]\nenabled = true\n";
        std::fs::write(root.join(".replen/config.toml"), config)?;
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut artifacts = Vec::new();
        for version in ["0.1.0", "0.2.0"] {
            let dir = registry_dir.join(format!("artifacts/demo-{version}"));
            std::fs::create_dir_all(&dir)?;
            let manifest = PluginManifest {
                name: String::from("demo"),
                version: version.to_owned(),
                description: String::from("Web registry fixture"),
                entry: String::from("probe"),
                capabilities: Vec::new(),
                digest: None,
                targets: all_targets(),
                manifest_version: MANIFEST_VERSION,
                runtime: Some(RuntimePart {
                    capabilities: vec![String::from("tool:register")],
                }),
                ui: None,
                publisher: None,
                signature: None,
                env: Vec::new(),
                require_sandbox: false,
            };
            std::fs::write(dir.join("plugin.toml"), toml::to_string(&manifest)?)?;
            let probe = dir.join("probe");
            std::fs::write(&probe, format!("#!/bin/sh\necho demo {version}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755))?;
            }
            artifacts.push((
                version,
                dir,
                artifact_tree_digest(&registry_dir.join(format!("artifacts/demo-{version}")))?,
            ));
        }
        let mut package = RegistryPackage {
            name: String::from("acme/demo"),
            publisher: String::from("acme"),
            description: String::from("Web registry fixture"),
            docs: String::from("docs/demo.md"),
            screenshots: Vec::new(),
            capabilities: vec![String::from("tool:register")],
            compatibility: RegistryCompatibility {
                min_host_version: String::from("0.1.0"),
                max_host_version: Some(String::from("1.0.0")),
                manifest_versions: vec![2],
                schema_versions: vec![1],
            },
            versions: Vec::new(),
        };
        for (version, _dir, digest) in &artifacts {
            let mut entry = RegistryVersion {
                version: (*version).to_owned(),
                digest: digest.clone(),
                signature: "00".repeat(64),
                artifact: Some(format!("artifacts/demo-{version}")),
                manifest_version: 2,
                schema_version: 1,
                yanked: false,
                revoked: None,
            };
            let payload = version_signing_payload(&package, &entry)?;
            entry.signature = hex_encode(pair.sign(&payload).as_ref());
            package.versions.push(entry);
        }
        let index_data = RegistryIndex {
            schema: REGISTRY_SCHEMA.to_owned(),
            packages: vec![package],
            revoked: RegistryRevocations::default(),
        };
        write_registry_index(&registry_dir, &index_data)?;
        std::fs::write(
            registry_dir.join("plugin-trust.toml"),
            format!(
                "version = 1\nrequire_signed = true\n[keys]\nacme = \"{}\"\n",
                hex_encode(pair.public_key().as_ref())
            ),
        )?;
        Ok(RegistryFixture {
            config,
            registry_dir,
            index_data,
        })
    }

    fn registry_install_and_update_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        root: &Path,
        plugin_dir: &Path,
        config: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let preview = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "plugin_registry_preview",
                    "package": "acme/demo",
                    "version": "0.1.0",
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(preview["plugin_registry_change"]["action"], "install");
        assert_eq!(preview["plugin_registry_change"]["preview"], true);
        assert!(!plugin_dir.exists());
        let installed = rt
            .block_on(web.apply_for_surface(
                &json!({
                    "type": "plugin_registry_install",
                    "package": "acme/demo",
                    "version": "0.1.0",
                }),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(installed["plugin_registry_change"]["to_version"], "0.1.0");
        assert_eq!(
            installed["plugin_registry"]["state"]["packages"]["acme/demo"]["version"],
            "0.1.0"
        );
        assert_eq!(
            installed["plugin_registry"]["packages"][0]["name"],
            "acme/demo"
        );
        assert!(PluginManifest::load(&plugin_dir.join("plugin.toml")).is_ok());
        let updated = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "plugin_registry_update", "package": "acme/demo"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(updated["plugin_registry_change"]["to_version"], "0.2.0");
        assert_eq!(
            PluginManifest::load(&plugin_dir.join("plugin.toml"))?.version,
            "0.2.0"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".replen/config.toml"))?,
            config
        );
        Ok(())
    }

    fn registry_disable_and_rollback_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        plugin_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let disabled = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "plugin_registry_disable", "package": "acme/demo"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            disabled["plugin_registry"]["state"]["packages"]["acme/demo"]["disabled"],
            true
        );
        assert!(!plugin_dir.exists());
        rt.block_on(web.apply_for_surface(
            &json!({"type": "plugin_registry_enable", "package": "acme/demo"}),
            replen_base::replen_core::Surface::Web,
        ))
        .map_err(|error| error.message().to_owned())?;
        assert!(plugin_dir.join("plugin.toml").is_file());
        let rolled = rt
            .block_on(web.apply_for_surface(
                &json!({"type": "plugin_registry_rollback", "package": "acme/demo"}),
                replen_base::replen_core::Surface::Web,
            ))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(rolled["plugin_registry_change"]["to_version"], "0.1.0");
        assert_eq!(
            PluginManifest::load(&plugin_dir.join("plugin.toml"))?.version,
            "0.1.0"
        );
        Ok(())
    }

    fn registry_refusal_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        fixture: &mut RegistryFixture,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let registry_dir = fixture.registry_dir.clone();
        let incompatible = rt.block_on(web.apply_for_surface(
            &json!({
                "type": "plugin_registry_update",
                "package": "acme/demo",
                "host_version": "0.0.1",
            }),
            replen_base::replen_core::Surface::Web,
        ));
        assert!(
            incompatible
                .err()
                .is_some_and(|error| error.message().contains("incompatible host version"))
        );
        let probe = registry_dir.join("artifacts/demo-0.2.0/probe");
        let original = std::fs::read(&probe)?;
        std::fs::write(&probe, b"#!/bin/sh\necho tampered\n")?;
        let tampered = rt.block_on(web.apply_for_surface(
            &json!({"type": "plugin_registry_update", "package": "acme/demo"}),
            replen_base::replen_core::Surface::Web,
        ));
        assert!(
            tampered
                .err()
                .is_some_and(|error| error.message().contains("digest"))
        );
        std::fs::write(&probe, original)?;
        fixture
            .index_data
            .revoked
            .publishers
            .insert(String::from("acme"), String::from("compromised"));
        write_registry_index(&fixture.registry_dir, &fixture.index_data)?;
        let revoked = rt.block_on(web.apply_for_surface(
            &json!({"type": "plugin_registry_update", "package": "acme/demo"}),
            replen_base::replen_core::Surface::Web,
        ));
        assert!(
            revoked
                .err()
                .is_some_and(|error| error.message().contains("revoked"))
        );
        Ok(())
    }

    #[test]
    fn admin_web_actions_enforce_mock_idp_scim_rbac_and_break_glass()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-admin")?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        lock(&web.inner).workspace_path = workspace.path().display().to_string();
        let rt = tokio::runtime::Runtime::new()?;
        admin_bootstrap_phase(&web, &rt)?;
        admin_sync_phase(&web, &rt)?;
        admin_member_and_token_phase(&web, &rt)?;
        admin_break_glass_phase(&web, &rt)?;
        Ok(())
    }

    fn admin_bootstrap_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        let bootstrapped = apply(json!({
            "type": "admin_bootstrap",
            "org_id": "org_1",
            "name": "Acme",
            "owner": "alice",
            "provider": {
                "issuer": "https://idp.example",
                "client_id": "replen",
                "allowed_email_domains": ["acme.example"]
            }
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(bootstrapped["admin"]["bootstrapped"], true);
        assert_eq!(
            bootstrapped["admin"]["state"]["organization"]["members"]["alice"]["role"],
            "owner"
        );
        let duplicate = apply(json!({
            "type": "admin_bootstrap",
            "org_id": "org_2",
            "name": "Other",
            "owner": "alice"
        }));
        assert!(
            duplicate
                .err()
                .is_some_and(|error| error.message().contains("already bootstrapped"))
        );
        apply(json!({
            "type": "admin_scim_group_set",
            "actor": "alice",
            "group": "eng",
            "display_name": "Engineering",
            "role": "member"
        }))
        .map_err(|error| error.message().to_owned())?;
        apply(json!({
            "type": "admin_scim_group_set",
            "actor": "alice",
            "group": "audit",
            "display_name": "Audit",
            "role": "auditor"
        }))
        .map_err(|error| error.message().to_owned())?;
        let logged_in = apply(json!({
            "type": "admin_oidc_login",
            "actor": "alice",
            "now_ms": 100,
            "claims": {
                "issuer": "https://idp.example",
                "client_id": "replen",
                "subject": "bob",
                "email": "bob@acme.example",
                "email_verified": true,
                "groups": ["eng"],
                "display_name": "Bob"
            }
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(logged_in["admin_login"]["id"], "bob");
        assert_eq!(
            logged_in["admin"]["state"]["organization"]["members"]["bob"]["role"],
            "member"
        );
        let allowed = apply(json!({
            "type": "admin_authorize",
            "actor": "bob",
            "permission": "write",
            "now_ms": 101
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(allowed["admin_authorization"]["allowed"], true);
        assert_eq!(allowed["admin_authorization"]["role"], "member");
        Ok(())
    }

    fn admin_sync_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        let bad_issuer = apply(json!({
            "type": "admin_oidc_login",
            "actor": "alice",
            "now_ms": 102,
            "claims": {
                "issuer": "https://evil.example",
                "client_id": "replen",
                "subject": "mallory",
                "email": "mallory@acme.example",
                "email_verified": true,
                "groups": ["audit"]
            }
        }));
        assert!(
            bad_issuer
                .err()
                .is_some_and(|error| error.message().contains("issuer"))
        );
        let synced = apply(json!({
            "type": "admin_scim_user_sync",
            "actor": "alice",
            "now_ms": 103,
            "user": {
                "id": "bob",
                "user_name": "bob@acme.example",
                "display_name": "Bob",
                "active": true,
                "groups": ["audit"]
            }
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            synced["admin"]["state"]["organization"]["members"]["bob"]["role"],
            "auditor"
        );
        let read_only = apply(json!({
            "type": "admin_authorize",
            "actor": "bob",
            "permission": "write",
            "now_ms": 104
        }));
        assert!(
            read_only
                .err()
                .is_some_and(|error| error.message().contains("not allowed"))
        );
        let audit_read = apply(json!({
            "type": "admin_authorize",
            "actor": "bob",
            "permission": "export_audit",
            "now_ms": 104
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(audit_read["admin_authorization"]["role"], "auditor");
        Ok(())
    }

    fn admin_member_and_token_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        apply(json!({
            "type": "admin_member_add",
            "actor": "alice",
            "user_id": "carol",
            "role": "admin",
            "now_ms": 105
        }))
        .map_err(|error| error.message().to_owned())?;
        let escalation = apply(json!({
            "type": "admin_member_role",
            "actor": "carol",
            "user_id": "bob",
            "role": "owner",
            "now_ms": 106
        }));
        assert!(
            escalation
                .err()
                .is_some_and(|error| error.message().contains("owner"))
        );
        let owner_protect = apply(json!({
            "type": "admin_member_remove",
            "actor": "carol",
            "user_id": "alice",
            "now_ms": 107
        }));
        assert!(owner_protect.is_err());
        apply(json!({
            "type": "admin_service_account_create",
            "actor": "alice",
            "account": "ci",
            "role": "admin",
            "expires_at_ms": 500,
            "now_ms": 110
        }))
        .map_err(|error| error.message().to_owned())?;
        let token_allowed = apply(json!({
            "type": "admin_authorize",
            "account": "ci",
            "permission": "manage_tokens",
            "now_ms": 200
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(token_allowed["admin_authorization"]["role"], "admin");
        let token_expired = apply(json!({
            "type": "admin_authorize",
            "account": "ci",
            "permission": "read",
            "now_ms": 501
        }));
        assert!(
            token_expired
                .err()
                .is_some_and(|error| error.message().contains("inactive or expired"))
        );
        Ok(())
    }

    fn admin_break_glass_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        apply(json!({
            "type": "admin_break_glass_issue",
            "actor": "alice",
            "grant_id": "g1",
            "user_id": "carol",
            "expires_at_ms": 900,
            "now_ms": 300
        }))
        .map_err(|error| error.message().to_owned())?;
        let deprovision = apply(json!({
            "type": "admin_scim_user_sync",
            "actor": "alice",
            "now_ms": 310,
            "user": {
                "id": "bob",
                "user_name": "bob@acme.example",
                "active": false,
                "groups": []
            }
        }))
        .map_err(|error| error.message().to_owned())?;
        assert!(
            deprovision["admin"]["state"]["organization"]["members"]
                .get("bob")
                .is_none()
        );
        let gone = apply(json!({
            "type": "admin_authorize",
            "actor": "bob",
            "permission": "read",
            "now_ms": 311
        }));
        assert!(gone.is_err());
        apply(json!({
            "type": "admin_break_glass_redeem",
            "grant_id": "g1",
            "user_id": "carol",
            "now_ms": 400
        }))
        .map_err(|error| error.message().to_owned())?;
        let owner_delete = apply(json!({
            "type": "admin_authorize",
            "actor": "carol",
            "permission": "delete_organization",
            "now_ms": 401
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(owner_delete["admin_authorization"]["role"], "owner");
        let replayed = apply(json!({
            "type": "admin_break_glass_redeem",
            "grant_id": "g1",
            "user_id": "carol",
            "now_ms": 402
        }));
        assert!(
            replayed
                .err()
                .is_some_and(|error| error.message().contains("break-glass"))
        );
        Ok(())
    }

    #[test]
    fn web_session_search_and_memory_actions_enforce_opt_in_and_scopes()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = replen_base::replen_testkit::TempDir::new("web-search-memory")?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        lock(&web.inner).workspace_path = workspace.path().display().to_string();
        let rt = tokio::runtime::Runtime::new()?;
        web_search_phase(&web, &rt, workspace.path())?;
        web_memory_phase(&web, &rt)?;
        web_memory_cleanup_phase(&web, &rt)?;
        Ok(())
    }

    fn web_search_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
        workspace_path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use replen_base::replen_session::search::{SearchDocument, SessionSearchIndex};

        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        let rebuilt = apply(json!({"type": "session_search_rebuild"}))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(rebuilt["session_search"]["documents"], 0);
        let mut index = SessionSearchIndex::new();
        index.upsert(SearchDocument {
            workspace: workspace_path.display().to_string(),
            session_id: String::from("s1"),
            seq: 2,
            timestamp_ms: 2_000,
            kind: String::from("prompt"),
            text: String::from("parser streaming bug"),
            tool: None,
            status: Some(String::from("complete")),
            archived: false,
            deleted: false,
            redacted: false,
        })?;
        SearchService::new(workspace_path).save_index(&index)?;
        let searched = apply(json!({
            "type": "session_search",
            "query": "parser",
            "session_id": "s1",
            "status": "complete"
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            searched["session_search_hits"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(searched["session_search_hits"][0]["seq"], 2);
        assert_eq!(searched["session_search"]["documents"], 1);
        let pruned = apply(json!({
            "type": "session_search",
            "query": "parser",
            "retention_days": 1,
            "now_ms": 100_000_000_u64
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            pruned["session_search_hits"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(pruned["session_search"]["documents"], 0);
        Ok(())
    }

    fn web_memory_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        let default_state =
            apply(json!({"type": "memory_state"})).map_err(|error| error.message().to_owned())?;
        assert_eq!(default_state["memory"]["policy"]["enabled"], false);
        let disabled = apply(json!({
            "type": "memory_remember",
            "id": "m0",
            "text": "should refuse",
            "scope": "workspace"
        }));
        assert!(
            disabled
                .err()
                .is_some_and(|error| error.message().contains("disabled"))
        );
        let configured = apply(json!({
            "type": "memory_configure",
            "enabled": true,
            "allowed_scopes": ["session", "workspace"]
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(configured["memory"]["policy"]["enabled"], true);
        let remembered = apply(json!({
            "type": "memory_remember",
            "id": "m1",
            "text": "release retry policy",
            "scope": "workspace",
            "tags": ["deploy"],
            "now_ms": 1_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(remembered["memory_changed"], true);
        let secret = apply(json!({
            "type": "memory_remember",
            "id": "m2",
            "text": "release token sk-canary-123456",
            "scope": "workspace",
            "now_ms": 1_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert!(!secret.to_string().contains("sk-canary"));
        assert!(secret.to_string().contains("[REDACTED]"));
        let session_entry = apply(json!({
            "type": "memory_remember",
            "id": "m3",
            "text": "release session only",
            "scope": "session",
            "session_id": "s1",
            "now_ms": 1_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(session_entry["memory_changed"], true);
        let hits = apply(json!({
            "type": "memory_retrieve",
            "query": "release retry",
            "session_id": "s1",
            "now_ms": 2_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert!(
            hits["memory_matches"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["entry"]["id"] == "m1"))
        );
        Ok(())
    }

    fn web_memory_cleanup_phase(
        web: &WebState,
        rt: &tokio::runtime::Runtime,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let apply = |action: serde_json::Value| {
            rt.block_on(web.apply_for_surface(&action, replen_base::replen_core::Surface::Web))
        };
        let global_disabled = apply(json!({
            "type": "memory_remember",
            "id": "m4",
            "text": "global memory",
            "scope": "global",
            "now_ms": 1_000
        }));
        assert!(
            global_disabled
                .err()
                .is_some_and(|error| error.message().contains("scope"))
        );
        let cleared = apply(json!({
            "type": "memory_clear",
            "scope": "workspace"
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(cleared["memory_removed"], 2);
        let remaining = apply(json!({
            "type": "memory_retrieve",
            "query": "release",
            "session_id": "s1",
            "now_ms": 2_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert!(
            remaining["memory_matches"]
                .as_array()
                .is_some_and(|items| items.iter().all(|item| item["entry"]["id"] != "m1"))
        );
        let deleted = apply(json!({"type": "memory_delete", "id": "m3"}))
            .map_err(|error| error.message().to_owned())?;
        assert_eq!(deleted["memory_removed"], true);
        apply(json!({"type": "memory_configure", "enabled": false}))
            .map_err(|error| error.message().to_owned())?;
        let disabled_hits = apply(json!({
            "type": "memory_retrieve",
            "query": "release",
            "session_id": "s1",
            "now_ms": 2_000
        }))
        .map_err(|error| error.message().to_owned())?;
        assert_eq!(
            disabled_hits["memory_matches"].as_array().map(Vec::len),
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn legacy_plugin_config_and_actions_resolve_to_canonical_names() -> TestResult {
        let workspace = replen_base::replen_testkit::TempDir::new("web-legacy-plugins")?;
        build_todo_plugin(workspace.path())?;
        let config = workspace.path().join(".replen").join("config.toml");
        std::fs::create_dir_all(config.parent().ok_or("config parent missing")?)?;
        std::fs::write(
            &config,
            "schema_version = 1\n\n[extensions.plugins.ui-panels]\ntargets = [\"tui\"]\n\n[extensions.plugins.todo]\ntargets = [\"web\"]\n\n[extensions.plugins.goal]\nenabled = false\n",
        )?;
        let web = WebState::new_with_workspace(workspace.path(), 0);
        let tui = web.snapshot_for_surface(replen_base::replen_core::Surface::Tui);
        let tui_bindings = tui["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("tui bindings missing")?;
        assert!(
            tui_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        assert!(
            !tui_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-todo.open")
        );
        let web_snapshot = web.snapshot();
        let web_bindings = web_snapshot["plugin_control"]["keybindings"]
            .as_array()
            .ok_or("web bindings missing")?;
        assert!(
            web_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-todo.open")
        );
        assert!(
            !web_bindings
                .iter()
                .any(|binding| binding["id"] == "replen-ui.cycle-theme")
        );
        let ui_action = web.apply_sync_for(
            &json!({"type": "plugin_action", "id": "ui-panels.cycle-theme"}),
            replen_base::replen_core::Surface::Tui,
        )?;
        assert!(
            ui_action["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects
                    .iter()
                    .any(|effect| effect["type"] == "apply_theme"))
        );
        let todo_action = web.apply_sync_for(
            &json!({"type": "plugin_action", "id": "todo.open"}),
            replen_base::replen_core::Surface::Web,
        )?;
        assert!(
            todo_action["plugin_effects"]
                .as_array()
                .is_some_and(|effects| effects.iter().any(|effect| effect["type"] == "open_pane"))
        );
        let command = web.apply_sync_for(
            &json!({"type": "plugin_command", "id": "ui-panels.status"}),
            replen_base::replen_core::Surface::Tui,
        )?;
        assert_eq!(command["plugin_command"]["plugin"], "replen-ui");
        Ok(())
    }

    #[test]
    fn tui_fixture_snapshot_is_lean_like_the_daemon_projection() -> TestResult {
        let web = WebState::new(0);
        let lean = web.snapshot_tui();
        let full = web.snapshot();
        assert!(lean.get("terminal_snapshot").is_none());
        assert!(lean.get("terminal_deltas").is_none());
        assert!(lean.get("hidden_transcript").is_none());
        assert!(lean["repl"].get("cells").is_none());
        assert!(full.get("terminal_snapshot").is_some());
        if let Some(round) = lean["context"]["rounds"].as_array().and_then(|r| r.first())
            && let Some(full_round) = full["context"]["rounds"].as_array().and_then(|r| r.first())
            && full_round.get("messages").is_some()
        {
            assert!(round.get("messages").is_none());
        }
        Ok(())
    }

    #[test]
    fn tui_transcript_page_slices_the_active_transcript() -> TestResult {
        let web = WebState::new(0);
        let full = web.snapshot()["transcript"]
            .as_array()
            .cloned()
            .ok_or("transcript missing")?;
        assert!(full.len() > 2);
        let page = web.transcript_page(None, None, 2);
        assert_eq!(page["total"], full.len());
        assert_eq!(page["start"], full.len() - 2);
        assert_eq!(page["blocks"].as_array().map_or(0, Vec::len), 2);
        let older = web.transcript_page(None, Some(full.len() - 2), 2);
        assert_eq!(older["start"], full.len() - 4);
        assert_eq!(older["end"], full.len() - 2);
        Ok(())
    }

    #[test]
    fn tui_change_feed_emits_a_compact_revision_signal() -> TestResult {
        let web = WebState::new(0);
        let mut signals = web.signals.subscribe();
        let _ = web.apply_sync(&json!({"type": "set_effort", "level": "high"}))?;
        let (epoch, revision) = web.epoch_revision();
        let mut saw_signal = false;
        while let Ok(signal) = signals.try_recv() {
            assert_eq!(
                signal.to_json(),
                json!({"epoch": epoch, "revision": signal.revision})
            );
            if signal.revision == revision {
                saw_signal = true;
            }
        }
        assert!(
            saw_signal,
            "the compact signal names the committed revision"
        );
        Ok(())
    }
}
