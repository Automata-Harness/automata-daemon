// SPDX-License-Identifier: MIT OR Apache-2.0
//! Multi-workspace daemon projection.
//!
//! One `MultiRuntime` owns one `DaemonRuntime` per workspace. It merges their
//! session lists, routes actions to the workspace that owns the session, and
//! publishes the merged state on the same broadcast channels the single
//! workspace runtime uses.
//!
//! The daemon supervisor implements [`WorkspaceControl`] so the web layer can
//! add a workspace at runtime without depending on the daemon crate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::web::ActionError;
use crate::web::ChangeSignal;
use crate::web::daemon::{DaemonRuntime, SnapshotProfile};

/// The socket and root of one workspace hosted by the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceEndpoint {
    /// Canonical workspace root.
    pub root: PathBuf,
    /// The private Unix socket of the workspace's protocol hub.
    pub socket: PathBuf,
}

/// A daemon-side control surface the web layer can call to add workspaces.
pub trait WorkspaceControl: Send + Sync {
    /// Ensure `root` has a running workspace runtime and return its endpoint.
    ///
    /// # Errors
    ///
    /// Returns a message when the workspace cannot be created or attached.
    fn ensure(&self, root: &Path) -> Result<WorkspaceEndpoint, String>;

    /// Every workspace currently hosted by the daemon.
    fn list(&self) -> Vec<WorkspaceEndpoint>;
}

/// One projection over every workspace hosted by the daemon.
pub struct MultiRuntime {
    control: Arc<dyn WorkspaceControl>,
    primary: PathBuf,
    workspaces: Mutex<BTreeMap<PathBuf, Arc<DaemonRuntime>>>,
    session_workspace: Mutex<BTreeMap<String, PathBuf>>,
    active: Mutex<Option<(PathBuf, String)>>,
    multi: bool,
    signals: broadcast::Sender<ChangeSignal>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for MultiRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MultiRuntime")
            .field("primary", &self.primary)
            .field(
                "workspaces",
                &self
                    .workspaces
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            )
            .finish_non_exhaustive()
    }
}

impl MultiRuntime {
    /// Attach to every endpoint and start merging their state.
    ///
    /// # Errors
    ///
    /// Returns a message when a workspace socket cannot be reached.
    pub(crate) fn attach(
        control: Arc<dyn WorkspaceControl>,
        endpoints: Vec<WorkspaceEndpoint>,
        signals: broadcast::Sender<ChangeSignal>,
    ) -> Result<Arc<Self>, String> {
        let primary = endpoints
            .first()
            .map(|endpoint| canonical(&endpoint.root))
            .ok_or_else(|| {
                String::from("a multi-workspace runtime needs at least one workspace")
            })?;
        let runtime = Arc::new(Self {
            control,
            primary,
            workspaces: Mutex::new(BTreeMap::new()),
            session_workspace: Mutex::new(BTreeMap::new()),
            active: Mutex::new(None),
            multi: true,
            signals,
            threads: Mutex::new(Vec::new()),
        });
        for endpoint in endpoints {
            runtime.install(endpoint)?;
        }
        runtime.refresh_active();
        Ok(runtime)
    }

    /// Ensure a workspace exists and attach its runtime.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon supervisor refuses the workspace or
    /// its socket cannot be reached.
    pub fn ensure_workspace(self: &Arc<Self>, root: &Path) -> Result<WorkspaceEndpoint, String> {
        let root = canonical(root);
        if self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&root)
        {
            let socket = self
                .workspaces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&root)
                .map(|runtime| runtime.socket().to_path_buf())
                .ok_or_else(|| format!("workspace {} disappeared", root.display()))?;
            return Ok(WorkspaceEndpoint { root, socket });
        }
        let endpoint = self.control.ensure(&root)?;
        let endpoint = WorkspaceEndpoint {
            root: canonical(&endpoint.root),
            socket: endpoint.socket,
        };
        self.install(endpoint.clone())?;
        Ok(endpoint)
    }

    fn install(self: &Arc<Self>, endpoint: WorkspaceEndpoint) -> Result<(), String> {
        let root = canonical(&endpoint.root);
        if self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&root)
        {
            return Ok(());
        }
        let (signals, mut receiver) = broadcast::channel(1024);
        let runtime = DaemonRuntime::attach(root.clone(), endpoint.socket, signals)?;
        self.workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root, Arc::clone(&runtime));
        let weak = Arc::downgrade(self);
        let handle = std::thread::Builder::new()
            .name(String::from("replen-multi-merge"))
            .spawn(move || {
                while let Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) =
                    receiver.blocking_recv()
                {
                    let Some(runtime) = weak.upgrade() else {
                        break;
                    };
                    runtime.publish();
                }
            })
            .map_err(|error| format!("cannot start the workspace merge thread: {error}"))?;
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
        Ok(())
    }

    /// Wake subscribers with the current merged revision without building or
    /// broadcasting a snapshot. Each subscriber reads the state it needs when
    /// it wakes up.
    fn publish(&self) {
        let (epoch, revision) = self.revision();
        let signal = ChangeSignal::from_parts(epoch, revision);
        let _ = self.signals.send(signal);
    }

    fn refresh_active(&self) {
        let pair = self.active_pair_raw();
        if pair.is_some() {
            return;
        }
        let runtimes = self.runtimes();
        for (root, runtime) in runtimes {
            let id = runtime.active_id();
            if !id.is_empty() {
                self.set_active(&root, &id);
                return;
            }
        }
    }

    fn active_pair_raw(&self) -> Option<(PathBuf, String)> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        if self.runtimes().iter().any(|(root, _)| root == &active.0) {
            Some(active)
        } else {
            None
        }
    }

    fn active_pair(&self) -> Option<(PathBuf, String)> {
        self.active_pair_raw().or_else(|| {
            self.refresh_active();
            self.active_pair_raw()
        })
    }

    fn set_active(&self, root: &Path, session: &str) {
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((canonical(root), session.to_owned()));
        self.session_workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session.to_owned(), canonical(root));
    }

    fn runtimes(&self) -> Vec<(PathBuf, Arc<DaemonRuntime>)> {
        self.workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(root, runtime)| (root.clone(), Arc::clone(runtime)))
            .collect()
    }

    fn runtime_for(&self, root: &Path) -> Option<Arc<DaemonRuntime>> {
        self.workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&canonical(root))
            .map(Arc::clone)
    }

    fn workspace_for_session(&self, session: &str) -> Option<PathBuf> {
        let known = self
            .session_workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session)
            .cloned();
        if let Some(root) = known {
            return Some(root);
        }
        for (root, runtime) in self.runtimes() {
            let snapshot = runtime.snapshot();
            self.index_sessions(&root, &snapshot);
            if self
                .session_workspace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(session)
            {
                return Some(canonical(&root));
            }
        }
        None
    }

    fn index_sessions(&self, root: &Path, snapshot: &Value) {
        let mut index = self
            .session_workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for row in snapshot
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                index.insert(id.to_owned(), canonical(root));
            }
        }
    }

    fn route(
        self: &Arc<Self>,
        action: &Value,
    ) -> Result<(PathBuf, Arc<DaemonRuntime>), ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "`type` is required"))?;
        if kind == "new_session" {
            let root = action
                .get("workspace")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| self.active_pair().map(|(root, _)| root))
                .unwrap_or_else(|| self.primary.clone());
            let endpoint = self
                .ensure_workspace(&root)
                .map_err(|message| ActionError::new("workspace", message))?;
            let runtime = self
                .runtime_for(&endpoint.root)
                .ok_or_else(|| ActionError::new("workspace", "workspace disappeared"))?;
            return Ok((canonical(&endpoint.root), runtime));
        }
        if let Some(session) = action.get("session").and_then(Value::as_str) {
            let root = self.workspace_for_session(session).ok_or_else(|| {
                ActionError::new("unknown_session", "no workspace owns this session")
            })?;
            let runtime = self
                .runtime_for(&root)
                .ok_or_else(|| ActionError::new("unknown_session", "workspace disappeared"))?;
            return Ok((root, runtime));
        }
        let root = self
            .active_pair()
            .map_or_else(|| self.primary.clone(), |(root, _)| root);
        let runtime = self
            .runtime_for(&root)
            .ok_or_else(|| ActionError::new("invalid_state", "no workspace is attached"))?;
        Ok((root, runtime))
    }

    fn after_apply(&self, root: &Path, result: &Value) {
        self.index_sessions(root, result);
        if let Some(id) = result
            .get("session")
            .and_then(|session| session.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.set_active(root, id);
        }
    }

    /// Apply a synchronous action, routing it to the owning workspace.
    ///
    /// # Errors
    ///
    /// Returns the workspace runtime's action refusal.
    pub fn apply_sync(self: &Arc<Self>, action: &Value) -> Result<Value, ActionError> {
        let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "workspace_ensure" {
            let root = action
                .get("workspace")
                .and_then(Value::as_str)
                .unwrap_or("");
            if root.is_empty() {
                return Err(ActionError::new("invalid_request", "workspace is required"));
            }
            self.ensure_workspace(Path::new(root))
                .map_err(|message| ActionError::new("workspace", message))?;
            return Ok(self.merged(SnapshotProfile::Full, None));
        }
        let (root, runtime) = self.route(action)?;
        let result = runtime.apply_sync(action)?;
        self.after_apply(&root, &result);
        let mut snapshot = self.merged(SnapshotProfile::Full, None);
        copy_missing(&mut snapshot, &result);
        Ok(snapshot)
    }

    /// Apply an asynchronous action, routing it to the owning workspace.
    ///
    /// # Errors
    ///
    /// Returns the workspace runtime's action refusal.
    pub fn apply(self: &Arc<Self>, action: &Value) -> Result<Value, ActionError> {
        if action.get("type").and_then(Value::as_str) == Some("workspace_ensure") {
            return self.apply_sync(action);
        }
        let (root, runtime) = self.route(action)?;
        let result = runtime.apply(action)?;
        self.after_apply(&root, &result);
        let mut snapshot = self.merged(SnapshotProfile::Full, None);
        copy_missing(&mut snapshot, &result);
        Ok(snapshot)
    }

    /// The raw rewind revision, without the merged snapshot `apply` returns.
    ///
    /// `open_rewind` reads `{"revision": ...}` from the response; the merged
    /// snapshot has no such member, so this one action is answered directly.
    /// # Errors
    ///
    /// Returns an invalid-state action error when no workspace is active.
    pub fn rewind_revision(&self) -> Result<Value, ActionError> {
        let runtime = self
            .active_runtime()
            .ok_or_else(|| ActionError::new("invalid_state", "no active workspace"))?;
        runtime.rewind_revision()
    }

    /// Current merged snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        self.merged(SnapshotProfile::Full, None)
    }

    /// Current merged TUI snapshot, optionally filtered to one workspace.
    #[must_use]
    pub fn snapshot_tui_focus(&self, focus: Option<&Path>) -> Value {
        self.merged(SnapshotProfile::Lean, focus)
    }

    /// Current merged TUI snapshot.
    #[must_use]
    pub fn snapshot_tui(&self) -> Value {
        self.merged(SnapshotProfile::Lean, None)
    }

    /// Every workspace known to the daemon.
    #[must_use]
    pub fn workspaces(&self) -> Vec<WorkspaceEndpoint> {
        self.runtimes()
            .into_iter()
            .map(|(root, runtime)| WorkspaceEndpoint {
                root,
                socket: runtime.socket().to_path_buf(),
            })
            .collect()
    }

    /// The workspace of the active session, or the primary workspace.
    #[must_use]
    pub fn workspace(&self) -> PathBuf {
        self.active_pair()
            .map_or_else(|| self.primary.clone(), |(root, _)| root)
    }

    /// The socket of the active workspace.
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        let root = self.workspace();
        self.runtime_for(&root)
            .map_or_default(|runtime| runtime.socket().to_path_buf())
    }

    /// Whether this projection owns a daemon child. The process owns it.
    #[must_use]
    pub const fn owns_child(&self) -> bool {
        false
    }

    /// Process id of the daemon. The web state falls back to its own pid.
    #[must_use]
    pub const fn pid(&self) -> Option<u32> {
        None
    }

    /// Whether this projection hosts the multi-workspace daemon.
    #[must_use]
    pub const fn is_multi(&self) -> bool {
        self.multi
    }

    /// Whether any workspace is busy.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.runtimes().iter().any(|(_, runtime)| runtime.busy())
    }

    /// Combined epoch and revision for polling clients.
    #[must_use]
    pub fn revision(&self) -> (u64, u64) {
        let mut epoch = 0;
        let mut revision: u64 = 0;
        for (_, runtime) in self.runtimes() {
            let (next_epoch, next_revision) = runtime.revision();
            epoch = epoch.max(next_epoch);
            revision = revision.saturating_add(next_revision);
        }
        (epoch, revision)
    }

    /// The active session's captured context rounds.
    #[must_use]
    pub fn context_rounds(&self) -> Vec<Value> {
        self.active_runtime()
            .map_or_default(|runtime| runtime.context_rounds())
    }

    /// One captured context round from the active session.
    #[must_use]
    pub fn context_round(&self, turn: u64, round: u64) -> Option<Value> {
        self.active_runtime()
            .and_then(|runtime| runtime.context_round(turn, round))
    }

    /// One lazy page of the active session transcript, from the focused
    /// workspace when one is supplied.
    #[must_use]
    pub fn transcript_page(
        &self,
        focus: Option<&Path>,
        before: Option<usize>,
        limit: usize,
    ) -> Value {
        let runtime = focus
            .map(canonical)
            .and_then(|root| self.runtime_for(&root))
            .or_else(|| self.active_runtime());
        runtime.map_or_else(
            || {
                json!({
                    "session": "",
                    "start": 0,
                    "end": 0,
                    "total": 0,
                    "blocks": [],
                })
            },
            |runtime| runtime.transcript_page(before, limit),
        )
    }

    fn active_runtime(&self) -> Option<Arc<DaemonRuntime>> {
        let root = self.workspace();
        self.runtime_for(&root)
    }

    fn merged(&self, profile: SnapshotProfile, focus: Option<&Path>) -> Value {
        let runtimes = self.runtimes();
        if runtimes.is_empty() {
            return json!({
                "epoch": 0,
                "revision": 0,
                "workspace": Value::Null,
                "workspaces": [],
                "sessions": [],
                "open_sessions": [],
            });
        }
        let focus = focus.map(canonical);
        let active = self.active_pair();
        let base_root =
            select_base_root(&runtimes, focus.as_deref(), active.as_ref(), &self.primary);
        let mut rows: Vec<Value> = Vec::new();
        let mut open_rows: Vec<Value> = Vec::new();
        let mut workspace_rows: Vec<Value> = Vec::new();
        let mut revision = 0u64;
        let mut epoch = 0u64;
        let mut snapshot = Value::Null;
        for (root, runtime) in &runtimes {
            let runtime_snapshot = if profile.is_lean() {
                runtime.snapshot_tui()
            } else {
                runtime.snapshot()
            };
            revision = revision.saturating_add(
                runtime_snapshot
                    .get("revision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            );
            epoch = epoch.max(
                runtime_snapshot
                    .get("epoch")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            );
            let mut sessions = runtime_snapshot
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut open = runtime_snapshot
                .get("open_sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            tag_rows(&mut sessions, root);
            tag_rows(&mut open, root);
            workspace_rows.push(json!({
                "path": root.display().to_string(),
                "name": workspace_name(root),
                "sessions": sessions.len(),
                "online": true,
                "primary": root == &self.primary,
            }));
            rows.extend(sessions);
            open_rows.extend(open);
            if root == &base_root {
                snapshot = runtime_snapshot;
            }
        }
        if let Some(focus) = &focus {
            rows.retain(|row| row_workspace(row) == Some(focus.as_path()));
            open_rows.retain(|row| row_workspace(row) == Some(focus.as_path()));
        }
        let active_id = snapshot
            .get("session")
            .and_then(|session| session.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        mark_active_rows(&mut rows, &mut open_rows, &active_id, &base_root);
        rows.sort_by(|left, right| {
            let left = left.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
            let right = right.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
            right.cmp(&left)
        });
        snapshot["sessions"] = Value::Array(rows);
        snapshot["open_sessions"] = Value::Array(open_rows);
        snapshot["workspaces"] = Value::Array(workspace_rows);
        snapshot["workspace"] = json!({
            "name": workspace_name(&base_root),
            "path": base_root.display().to_string(),
        });
        snapshot["revision"] = json!(revision);
        snapshot["epoch"] = json!(epoch);
        if let Some(session) = snapshot.get_mut("session").and_then(Value::as_object_mut) {
            session.insert(
                "workspace".to_owned(),
                json!(base_root.display().to_string()),
            );
        }
        snapshot
    }
}

fn mark_active_rows(
    rows: &mut [Value],
    open_rows: &mut [Value],
    active_id: &str,
    base_root: &Path,
) {
    for row in rows {
        let is_active = row.get("id").and_then(Value::as_str) == Some(active_id)
            && row_workspace(row) == Some(base_root);
        row["active"] = json!(is_active);
    }
    for row in open_rows {
        let is_active = row.get("id").and_then(Value::as_str) == Some(active_id)
            && row_workspace(row) == Some(base_root);
        row["active"] = json!(is_active);
    }
}

fn select_base_root(
    runtimes: &[(PathBuf, Arc<DaemonRuntime>)],
    focus: Option<&Path>,
    active: Option<&(PathBuf, String)>,
    primary: &Path,
) -> PathBuf {
    // Pick the workspace whose projection becomes the base snapshot once,
    // before the loop, so the other workspaces only contribute session rows
    // and no full snapshot is cloned from one candidate into another.
    focus
        .filter(|root| runtimes.iter().any(|(candidate, _)| candidate == *root))
        .map(Path::to_path_buf)
        .or_else(|| {
            active
                .map(|(root, _)| root.clone())
                .filter(|root| runtimes.iter().any(|(candidate, _)| candidate == root))
        })
        .or_else(|| {
            runtimes
                .iter()
                .any(|(candidate, _)| candidate == primary)
                .then(|| primary.to_path_buf())
        })
        .unwrap_or_else(|| runtimes[0].0.clone())
}

fn copy_missing(snapshot: &mut Value, result: &Value) {
    let (Some(destination), Some(source)) = (snapshot.as_object_mut(), result.as_object()) else {
        return;
    };
    for (key, value) in source {
        destination
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn workspace_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace")
        .to_owned()
}

fn tag_rows(rows: &mut [Value], root: &Path) {
    let path = root.display().to_string();
    let name = workspace_name(root);
    for row in rows {
        if row.get("workspace").is_none() {
            row["workspace"] = json!(path);
        }
        if row.get("workspace_name").is_none() {
            row["workspace_name"] = json!(name);
        }
    }
}

fn row_workspace(row: &Value) -> Option<&Path> {
    row.get("workspace").and_then(Value::as_str).map(Path::new)
}

/// A control surface for a single fixed workspace.
pub struct StaticControl {
    endpoint: WorkspaceEndpoint,
}

impl StaticControl {
    /// Build a control that only knows one endpoint.
    #[must_use]
    pub const fn new(endpoint: WorkspaceEndpoint) -> Self {
        Self { endpoint }
    }
}

impl WorkspaceControl for StaticControl {
    fn ensure(&self, root: &Path) -> Result<WorkspaceEndpoint, String> {
        if canonical(root) == self.endpoint.root {
            Ok(self.endpoint.clone())
        } else {
            Err(format!(
                "this backend only serves {}",
                self.endpoint.root.display()
            ))
        }
    }

    fn list(&self) -> Vec<WorkspaceEndpoint> {
        vec![self.endpoint.clone()]
    }
}

impl MultiRuntime {
    /// Wrap one already-created runtime whose updates already reach the caller.
    #[must_use]
    pub(crate) fn single(
        control: Arc<dyn WorkspaceControl>,
        runtime: Arc<DaemonRuntime>,
        signals: broadcast::Sender<ChangeSignal>,
    ) -> Arc<Self> {
        let root = canonical(runtime.workspace());
        let this = Arc::new(Self {
            control,
            primary: root.clone(),
            workspaces: Mutex::new(BTreeMap::from([(root, runtime)])),
            session_workspace: Mutex::new(BTreeMap::new()),
            active: Mutex::new(None),
            multi: false,
            signals,
            threads: Mutex::new(Vec::new()),
        });
        this.refresh_active();
        this
    }
}
