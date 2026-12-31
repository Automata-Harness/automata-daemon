// SPDX-License-Identifier: MIT OR Apache-2.0
//! Subagent orchestration contracts, cross-session messaging and workflow runs.
//!
//! Each delegated run has an isolated scratch/context directory, a role-based
//! permission set narrowed by its parent run, token/time/depth/child limits,
//! bounded redacted summary, and an append-only deterministic JSON trace.
//! Cancelling a parent propagates to children. Cross-session messages are
//! opt-in, allowlisted, rate-limited, redacted and audited without bodies.
//! Declarative workflow templates run ordered phases with review/verification
//! and emit verified artifact digests and a deterministic trace.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use automata_core::WORKSPACE_MARKER;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

use crate::output;

/// Default simultaneous subagent workers.
pub const DEFAULT_MAX_CONCURRENT: u32 = 2;
/// Default maximum delegation depth (root run is zero).
pub const DEFAULT_MAX_DEPTH: u32 = 2;
/// Default maximum children per parent run.
pub const DEFAULT_MAX_CHILDREN: u32 = 4;
/// Default total reserved token budget.
pub const DEFAULT_BUDGET_TOTAL: u64 = 20_000;
/// Default per-run reserved token budget.
pub const DEFAULT_BUDGET_RUN: u64 = 4_000;
/// Default per-run wall-clock cap in milliseconds.
pub const DEFAULT_MAX_DURATION_MS: u64 = 300_000;

/// Subagent limits persisted for one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationLimits {
    /// Maximum simultaneously active child runs (queued runs wait).
    pub max_concurrent: u32,
    /// Maximum delegation depth, root zero.
    pub max_depth: u32,
    /// Maximum direct children one parent run may have.
    pub max_children_per_parent: u32,
    /// Total reserved tokens across all active runs.
    pub budget_tokens_total: u64,
    /// Default per-run token cap.
    pub budget_tokens_per_run: u64,
    /// Default per-run wall-clock cap in milliseconds.
    pub max_duration_ms: u64,
}

impl Default for DelegationLimits {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            max_depth: DEFAULT_MAX_DEPTH,
            max_children_per_parent: DEFAULT_MAX_CHILDREN,
            budget_tokens_total: DEFAULT_BUDGET_TOTAL,
            budget_tokens_per_run: DEFAULT_BUDGET_RUN,
            max_duration_ms: DEFAULT_MAX_DURATION_MS,
        }
    }
}

impl DelegationLimits {
    /// Validate dimensions.
    ///
    /// # Errors
    ///
    /// Returns a message when a dimension is zero or inconsistent.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrent == 0 {
            return Err(String::from("max_concurrent must be greater than zero"));
        }
        if self.budget_tokens_per_run == 0 || self.budget_tokens_total < self.budget_tokens_per_run
        {
            return Err(String::from(
                "budget_tokens_total must be at least budget_tokens_per_run and both positive",
            ));
        }
        if self.max_duration_ms == 0 {
            return Err(String::from("max_duration_ms must be greater than zero"));
        }
        Ok(())
    }
}

/// Closed delegated role set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Parent orchestration role; may delegate and message.
    Coordinator,
    /// Implementation role; read/write and message.
    #[default]
    Implementer,
    /// Review role; read-only plus message.
    Reviewer,
    /// Research role; read plus optional network plus message.
    Researcher,
}

impl Role {
    /// All roles.
    pub const ALL: [Self; 4] = [
        Self::Coordinator,
        Self::Implementer,
        Self::Reviewer,
        Self::Researcher,
    ];

    /// Wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Implementer => "implementer",
            Self::Reviewer => "reviewer",
            Self::Researcher => "researcher",
        }
    }

    /// Lawful default permissions for this role.
    #[must_use]
    pub fn default_permissions(self) -> BTreeSet<Permission> {
        let mut set = BTreeSet::new();
        match self {
            Self::Coordinator => {
                set.insert(Permission::Read);
                set.insert(Permission::Write);
                set.insert(Permission::Network);
                set.insert(Permission::Delegate);
                set.insert(Permission::Message);
            }
            Self::Implementer => {
                set.insert(Permission::Read);
                set.insert(Permission::Write);
                set.insert(Permission::Message);
            }
            Self::Reviewer => {
                set.insert(Permission::Read);
                set.insert(Permission::Message);
            }
            Self::Researcher => {
                set.insert(Permission::Read);
                set.insert(Permission::Network);
                set.insert(Permission::Message);
            }
        }
        set
    }
}

/// Closed capability vocabulary carried by a subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Read task context.
    Read,
    /// Write task files.
    Write,
    /// Network access.
    Network,
    /// Spend tokens/cost.
    Spend,
    /// Remote operations.
    Remote,
    /// Spawn children.
    Delegate,
    /// Send cross-session messages.
    Message,
}

impl Permission {
    /// Wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Network => "network",
            Self::Spend => "spend",
            Self::Remote => "remote",
            Self::Delegate => "delegate",
            Self::Message => "message",
        }
    }
}

/// Run lifecycle closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Waiting for concurrency slot.
    Queued,
    /// Process running.
    Running,
    /// Process stopped with SIGSTOP.
    Paused,
    /// Exited successfully.
    Done,
    /// Exited non-zero or violated a cap.
    Failed,
    /// Cancelled by operator or parent cancellation.
    Cancelled,
}

impl RunStatus {
    /// Whether the run still occupies a queue/lane slot.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }

    /// Wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Legacy subagent display state string.
    #[must_use]
    pub const fn display_state(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "acting",
            Self::Paused => "waiting",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Input for one subagent run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentSpec {
    /// Task title or short task prompt.
    #[serde(default)]
    pub task: Option<String>,
    /// Human title.
    #[serde(default)]
    pub title: Option<String>,
    /// Role (default implementer).
    #[serde(default = "default_role")]
    pub role: Role,
    /// Model name.
    #[serde(default = "default_model")]
    pub model: String,
    /// Effort level.
    #[serde(default = "default_effort")]
    pub effort: String,
    /// Parent session reference (not modified).
    #[serde(default)]
    pub parent_session: String,
    /// Parent run for depth/permission narrowing/cancellation.
    #[serde(default)]
    pub parent_run: Option<String>,
    /// Explicitly requested permissions; must be a subset of role and parent.
    #[serde(default)]
    pub permissions: Option<Vec<Permission>>,
    /// Worker program.
    #[serde(default)]
    pub program: String,
    /// Program arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Brief text.
    #[serde(default)]
    pub brief: String,
    /// Explicit safe env additions.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Token reservation/cap override.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Duration cap override in ms.
    #[serde(default)]
    pub max_duration_ms: Option<u64>,
}

const fn default_role() -> Role {
    Role::Implementer
}

fn default_model() -> String {
    String::from("deepseek-flash")
}

fn default_effort() -> String {
    String::from("low")
}

/// Persisted subagent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRun {
    /// Run id.
    pub id: String,
    /// Synthetic child session id, never added to parent session order.
    pub session: String,
    /// Parent session reference.
    pub parent_session: String,
    /// Parent run id.
    pub parent_run: Option<String>,
    /// Delegation depth.
    pub depth: u32,
    /// Role.
    pub role: Role,
    /// Model name.
    pub model: String,
    /// Effort.
    pub effort: String,
    /// Task title.
    pub title: String,
    /// Task brief/body (redacted and bounded at spawn).
    pub task: String,
    /// Worker program.
    pub program: String,
    /// Worker arguments.
    pub args: Vec<String>,
    /// Explicit safe environment additions.
    pub env: BTreeMap<String, String>,
    /// Status.
    pub status: RunStatus,
    /// Stable reason.
    pub reason: String,
    /// Effective narrowed permissions.
    pub permissions: Vec<Permission>,
    /// Reserved token budget.
    pub max_tokens: u64,
    /// Tokens read from the worker token file.
    pub used_tokens: u64,
    /// Wall-clock cap.
    pub max_duration_ms: u64,
    /// Created timestamp.
    pub created_at_ms: i64,
    /// Started timestamp.
    pub started_at_ms: Option<i64>,
    /// Finished timestamp.
    pub finished_at_ms: Option<i64>,
    /// Updated timestamp.
    pub updated_at_ms: i64,
    /// Process id while active.
    pub pid: Option<u32>,
    /// Exit code.
    pub exit_code: Option<i32>,
    /// Isolated scratch directory.
    pub scratch_dir: String,
    /// Isolated context directory (cwd for worker).
    pub context_dir: String,
    /// Brief path.
    pub brief_path: String,
    /// Summary output path.
    pub summary_path: String,
    /// Token output path.
    pub tokens_path: String,
    /// Exit marker path.
    pub exit_path: String,
    /// Stdout log.
    pub stdout_log: String,
    /// Stderr log.
    pub stderr_log: String,
    /// JSONL trace path.
    pub trace_path: String,
    /// Bounded redacted summary.
    pub summary: String,
    /// Trace sequence counter.
    pub trace_seq: u32,
    /// Steer count.
    pub steer_count: u32,
}

/// Orchestration manager state.
#[derive(Debug, Clone)]
pub struct DelegationManager {
    root: PathBuf,
    state_dir: PathBuf,
    limits: DelegationLimits,
    runs: BTreeMap<String, SubagentRun>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("cannot serialize {}: {error}", path.display()))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let stamp = now_ms();
    let temporary = path.with_extension(format!("tmp-{stamp}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
        file.write_all(&text)
            .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    }
    #[cfg(not(unix))]
    fs::write(&temporary, &text)
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!("cannot install {}: {error}", path.display())
    })
}

fn private_log(path: &str) -> Result<fs::File, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("cannot open log {path}: {error}"))
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("cannot open log {path}: {error}"))
    }
}

fn sanitize_text(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\t' || ch == '\r' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let bounded: String = cleaned.chars().take(max_chars).collect();
    automata_secrets::redact(&bounded)
}

fn validate_env(env: &BTreeMap<String, String>) -> Result<(), String> {
    for (key, value) in env {
        if key.is_empty()
            || key.len() > 128
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(format!("invalid environment name '{key}'"));
        }
        let upper = key.to_ascii_uppercase();
        if [
            "KEY",
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "CREDENTIAL",
            "AUTH",
            "COOKIE",
        ]
        .iter()
        .any(|needle| upper.contains(needle))
        {
            return Err(format!(
                "environment '{key}' looks like a credential; subagents never inherit credentials"
            ));
        }
        if value.len() > 4096 || value.contains('\0') {
            return Err(format!("environment '{key}' value is malformed"));
        }
    }
    Ok(())
}

fn validate_spec(spec: &SubagentSpec) -> Result<(String, String), String> {
    let title = spec
        .title
        .clone()
        .or_else(|| spec.task.clone())
        .unwrap_or_default();
    let title = title.trim().to_owned();
    if title.is_empty() || title.chars().count() > 160 {
        return Err(String::from(
            "subagent task/title must be non-empty and at most 160 characters",
        ));
    }
    let task = spec.task.clone().unwrap_or_else(|| title.clone());
    if task.len() > 65_536 || task.contains('\0') {
        return Err(String::from("subagent task exceeds 64 KiB or contains NUL"));
    }
    if spec.program.trim().is_empty() || spec.program.len() > 512 {
        return Err(String::from(
            "subagent program must be non-empty and at most 512 bytes",
        ));
    }
    if spec.args.len() > 128
        || spec
            .args
            .iter()
            .any(|arg| arg.len() > 4096 || arg.contains('\0'))
    {
        return Err(String::from("subagent args exceed bounds"));
    }
    if spec.model.trim().is_empty() || spec.model.len() > 128 {
        return Err(String::from(
            "subagent model must be non-empty and at most 128 bytes",
        ));
    }
    if !matches!(spec.effort.as_str(), "low" | "medium" | "high") {
        return Err(String::from("subagent effort must be low, medium or high"));
    }
    if spec.brief.len() > 65_536 || spec.brief.contains('\0') {
        return Err(String::from(
            "subagent brief exceeds 64 KiB or contains NUL",
        ));
    }
    validate_env(&spec.env)?;
    Ok((title, sanitize_text(&task, 2_000)))
}

fn read_tokens(path: &str) -> Option<u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
}

fn read_outcome(path: &str) -> Option<i32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
}

fn process_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    kill(Pid::from_raw(raw), None).is_ok()
}

fn signal_group(pid: u32, signal: Signal) -> Result<(), String> {
    let Ok(raw) = i32::try_from(pid) else {
        return Err(String::from("pid is out of range"));
    };
    let group = Pid::from_raw(-raw);
    kill(group, signal)
        .or_else(|_| kill(Pid::from_raw(raw), signal))
        .map_err(|error| format!("cannot signal subagent process group {pid}: {error}"))
}

impl DelegationManager {
    /// Open or initialize delegation state for a workspace root.
    ///
    /// # Errors
    ///
    /// Returns an I/O or parse error for corrupt state.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        let state_dir = root.join(WORKSPACE_MARKER).join("state").join("delegation");
        fs::create_dir_all(state_dir.join("runs"))
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700));
        }
        let limits_path = state_dir.join("limits.json");
        let limits = match fs::read_to_string(&limits_path) {
            Ok(text) => serde_json::from_str::<DelegationLimits>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", limits_path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                DelegationLimits::default()
            }
            Err(error) => return Err(format!("cannot read {}: {error}", limits_path.display())),
        };
        limits.validate()?;
        let runs_path = state_dir.join("runs.json");
        let runs = match fs::read_to_string(&runs_path) {
            Ok(text) => serde_json::from_str::<BTreeMap<String, SubagentRun>>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", runs_path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(format!("cannot read {}: {error}", runs_path.display())),
        };
        Ok(Self {
            root,
            state_dir,
            limits,
            runs,
        })
    }

    /// Workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// State directory.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Current limits.
    #[must_use]
    pub const fn limits(&self) -> &DelegationLimits {
        &self.limits
    }

    /// Replace and persist limits.
    ///
    /// # Errors
    ///
    /// Returns validation or write errors.
    pub fn set_limits(&mut self, limits: DelegationLimits) -> Result<(), String> {
        limits.validate()?;
        write_private_json(&self.state_dir.join("limits.json"), &limits)?;
        self.limits = limits;
        Ok(())
    }

    fn save_runs(&self) -> Result<(), String> {
        write_private_json(&self.state_dir.join("runs.json"), &self.runs)
    }

    fn next_id(&self) -> String {
        let stamp = now_ms();
        let mut counter = self.runs.len() + 1;
        loop {
            let id = format!("sub-{stamp}-{counter}");
            if !self.runs.contains_key(&id) {
                return id;
            }
            counter = counter.saturating_add(1);
        }
    }

    fn append_trace(&mut self, id: &str, event: &str, detail: &str) -> Result<(), String> {
        let Some(run) = self.runs.get_mut(id) else {
            return Ok(());
        };
        run.trace_seq = run.trace_seq.saturating_add(1);
        let seq = run.trace_seq;
        let path = run.trace_path.clone();
        let line = serde_json::json!({
            "seq": seq,
            "ts_ms": now_ms(),
            "event": event,
            "detail": sanitize_text(detail, 400),
        });
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("cannot open trace {path}: {error}"))?;
        writeln!(file, "{line}").map_err(|error| format!("cannot write trace: {error}"))
    }

    /// Start a subagent run under role/parent narrowing and limits.
    ///
    /// # Errors
    ///
    /// Returns validation, permission escalation, budget or state errors.
    pub fn start(&mut self, spec: SubagentSpec) -> Result<SubagentRun, String> {
        self.refresh()?;
        let (title, task) = validate_spec(&spec)?;
        let (parent, depth) = self.admit_parent(&spec)?;
        let (allowed, max_tokens, max_duration_ms) = self.admit_grants(&spec, parent.as_ref())?;
        let role_label = spec.role.as_str();
        let SubagentSpec {
            task: _,
            title: _,
            role,
            model,
            effort,
            parent_session,
            parent_run,
            permissions: _,
            program,
            args,
            brief,
            env,
            max_tokens: _,
            max_duration_ms: _,
        } = spec;
        let id = self.next_id();
        let scratch = self.state_dir.join("runs").join(&id);
        let context_dir = scratch.join("context");
        fs::create_dir_all(&context_dir)
            .map_err(|error| format!("cannot create {}: {error}", context_dir.display()))?;
        let brief_path = scratch.join("brief.txt");
        let summary_path = scratch.join("summary.txt");
        let tokens_path = scratch.join("tokens");
        let exit_path = scratch.join("exit");
        let stdout_log = scratch.join("stdout.log");
        let stderr_log = scratch.join("stderr.log");
        let trace_path = scratch.join("trace.jsonl");
        let brief_text = if brief.trim().is_empty() {
            task.clone()
        } else {
            brief
        };
        fs::write(&brief_path, sanitize_text(&brief_text, 16_000))
            .map_err(|error| format!("cannot write brief: {error}"))?;
        fs::write(&trace_path, b"").map_err(|error| format!("cannot create trace: {error}"))?;
        let created = now_ms();
        let run = SubagentRun {
            id: id.clone(),
            session: format!("child-{id}"),
            parent_session: sanitize_text(&parent_session, 200),
            parent_run,
            depth,
            role,
            model,
            effort,
            title,
            task,
            program,
            args,
            env,
            status: RunStatus::Queued,
            reason: String::from("queued"),
            permissions: allowed.into_iter().collect(),
            max_tokens,
            used_tokens: 0,
            max_duration_ms,
            created_at_ms: created,
            started_at_ms: None,
            finished_at_ms: None,
            updated_at_ms: created,
            pid: None,
            exit_code: None,
            scratch_dir: scratch.display().to_string(),
            context_dir: context_dir.display().to_string(),
            brief_path: brief_path.display().to_string(),
            summary_path: summary_path.display().to_string(),
            tokens_path: tokens_path.display().to_string(),
            exit_path: exit_path.display().to_string(),
            stdout_log: stdout_log.display().to_string(),
            stderr_log: stderr_log.display().to_string(),
            trace_path: trace_path.display().to_string(),
            summary: String::new(),
            trace_seq: 0,
            steer_count: 0,
        };
        self.runs.insert(id.clone(), run);
        self.save_runs()?;
        self.append_trace(&id, "spawned", &format!("role={role_label} depth={depth}"))?;
        self.schedule()?;
        self.runs
            .get(&id)
            .cloned()
            .ok_or_else(|| String::from("started subagent disappeared"))
    }

    /// Resolve the parent run and enforce the delegation depth and child limits.
    fn admit_parent(&self, spec: &SubagentSpec) -> Result<(Option<SubagentRun>, u32), String> {
        let parent = if let Some(parent_id) = &spec.parent_run {
            let parent = self
                .runs
                .get(parent_id)
                .cloned()
                .ok_or_else(|| format!("unknown parent run {parent_id}"))?;
            if matches!(parent.status, RunStatus::Cancelled | RunStatus::Failed) {
                return Err(format!(
                    "parent run {parent_id} is {} and cannot spawn children",
                    parent.status.as_str()
                ));
            }
            if !parent.permissions.contains(&Permission::Delegate) {
                return Err(String::from(
                    "permission.escalation: parent run does not hold delegate",
                ));
            }
            Some(parent)
        } else {
            None
        };
        let depth = parent.as_ref().map_or(0, |run| run.depth.saturating_add(1));
        if depth > self.limits.max_depth {
            return Err(format!(
                "delegation depth {depth} exceeds max_depth {}",
                self.limits.max_depth
            ));
        }
        if let Some(parent) = &parent {
            let children = u32::try_from(
                self.runs
                    .values()
                    .filter(|run| {
                        run.parent_run.as_deref() == Some(parent.id.as_str())
                            && run.status.is_active()
                    })
                    .count(),
            )
            .unwrap_or(u32::MAX);
            if children >= self.limits.max_children_per_parent {
                return Err(format!(
                    "parent {} already has {} children (max {})",
                    parent.id, children, self.limits.max_children_per_parent
                ));
            }
        }
        Ok((parent, depth))
    }

    /// Narrow the role grants by the parent grant, and enforce the run budget.
    fn admit_grants(
        &self,
        spec: &SubagentSpec,
        parent: Option<&SubagentRun>,
    ) -> Result<(BTreeSet<Permission>, u64, u64), String> {
        let role_defaults = spec.role.default_permissions();
        let mut allowed = role_defaults.clone();
        if let Some(parent) = &parent {
            let parent_set: BTreeSet<Permission> = parent.permissions.iter().copied().collect();
            allowed = allowed.intersection(&parent_set).copied().collect();
        }
        if let Some(requested) = &spec.permissions {
            let requested: BTreeSet<Permission> = requested.iter().copied().collect();
            if !requested.is_subset(&role_defaults) {
                return Err(String::from(
                    "permission.escalation: requested permission is outside role defaults",
                ));
            }
            if !requested.is_subset(&allowed) {
                return Err(String::from(
                    "permission.escalation: requested permission is outside parent grant",
                ));
            }
            allowed = requested;
        }
        let max_tokens = spec.max_tokens.unwrap_or(self.limits.budget_tokens_per_run);
        if max_tokens == 0
            || max_tokens > self.limits.budget_tokens_per_run
            || max_tokens > self.limits.budget_tokens_total
        {
            return Err(format!(
                "subagent budget {max_tokens} must be within 1..={}",
                self.limits.budget_tokens_per_run
            ));
        }
        let active_budget: u64 = self
            .runs
            .values()
            .filter(|run| run.status.is_active())
            .map(|run| run.max_tokens)
            .fold(0u64, u64::saturating_add);
        if active_budget.saturating_add(max_tokens) > self.limits.budget_tokens_total {
            return Err(format!(
                "budget_exceeded: active reservations {active_budget} + {max_tokens} exceed {}",
                self.limits.budget_tokens_total
            ));
        }
        let max_duration_ms = spec.max_duration_ms.unwrap_or(self.limits.max_duration_ms);
        if max_duration_ms == 0 {
            return Err(String::from("max_duration_ms must be greater than zero"));
        }
        Ok((allowed, max_tokens, max_duration_ms))
    }
}

impl DelegationManager {
    fn spawn_run(&mut self, id: &str) -> Result<(), String> {
        let run = self
            .runs
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown subagent {id}"))?;
        let context = PathBuf::from(&run.context_dir);
        for sub in ["home", "tmp", "cache", "state"] {
            fs::create_dir_all(context.join(sub))
                .map_err(|error| format!("cannot create context dir: {error}"))?;
        }
        let stdout = private_log(&run.stdout_log)?;
        let stderr = private_log(&run.stderr_log)?;
        let script = "set +e; \"$@\"; code=$?; printf '%s' \"$code\" > \"$AUTOMATA_SUBAGENT_EXIT\"; exit \"$code\"";
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .arg("automata-subagent")
            .arg(&run.program)
            .args(&run.args)
            .current_dir(&context)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.env_clear();
        command.env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin")),
        );
        command.env("LANG", "C.UTF-8");
        command.env("HOME", context.join("home"));
        command.env("TMPDIR", context.join("tmp"));
        command.env("XDG_CACHE_HOME", context.join("cache"));
        command.env("AUTOMATA_HOME", context.join("home").join(".automata"));
        command.env("AUTOMATA_STATE_DIR", context.join("state"));
        command.env("AUTOMATA_SUBAGENT_ID", &run.id);
        command.env("AUTOMATA_SUBAGENT_ROLE", run.role.as_str());
        command.env("AUTOMATA_SUBAGENT_MODEL", &run.model);
        command.env("AUTOMATA_SUBAGENT_EFFORT", &run.effort);
        command.env("AUTOMATA_PARENT_SESSION", &run.parent_session);
        command.env("AUTOMATA_SUBAGENT_SESSION", &run.session);
        command.env(
            "AUTOMATA_SUBAGENT_PERMISSIONS",
            run.permissions
                .iter()
                .map(|permission| permission.as_str())
                .collect::<Vec<_>>()
                .join(","),
        );
        command.env("AUTOMATA_SUBAGENT_BUDGET", run.max_tokens.to_string());
        command.env(
            "AUTOMATA_SUBAGENT_DURATION_MS",
            run.max_duration_ms.to_string(),
        );
        command.env("AUTOMATA_SUBAGENT_BRIEF", &run.brief_path);
        command.env("AUTOMATA_SUBAGENT_SUMMARY", &run.summary_path);
        command.env("AUTOMATA_SUBAGENT_TOKENS", &run.tokens_path);
        command.env("AUTOMATA_SUBAGENT_EXIT", &run.exit_path);
        command.env("AUTOMATA_SUBAGENT_CONTEXT", &run.context_dir);
        for (key, value) in &run.env {
            command.env(key, value);
        }
        command.process_group(0);
        let now = now_ms();
        match command.spawn() {
            Ok(child) => {
                if let Some(record) = self.runs.get_mut(id) {
                    record.pid = Some(child.id());
                    record.status = RunStatus::Running;
                    record.reason = String::from("running");
                    record.started_at_ms = Some(now);
                    record.updated_at_ms = now;
                }
                self.append_trace(id, "started", &format!("pid={}", child.id()))?;
            }
            Err(error) => {
                if let Some(record) = self.runs.get_mut(id) {
                    record.status = RunStatus::Failed;
                    record.reason = format!("spawn_failed:{}", error.kind());
                    record.finished_at_ms = Some(now);
                    record.updated_at_ms = now;
                }
                self.append_trace(id, "failed", "spawn_failed")?;
            }
        }
        self.save_runs()
    }

    fn schedule(&mut self) -> Result<(), String> {
        loop {
            let active = u32::try_from(
                self.runs
                    .values()
                    .filter(|run| matches!(run.status, RunStatus::Running | RunStatus::Paused))
                    .count(),
            )
            .unwrap_or(u32::MAX);
            if active >= self.limits.max_concurrent {
                break;
            }
            let mut queued: Vec<(i64, String)> = self
                .runs
                .values()
                .filter(|run| run.status == RunStatus::Queued)
                .map(|run| (run.created_at_ms, run.id.clone()))
                .collect();
            queued.sort();
            let Some((_, id)) = queued.first().cloned() else {
                break;
            };
            if let Some(run) = self.runs.get_mut(&id) {
                run.reason = String::from("starting");
                run.updated_at_ms = now_ms();
            }
            self.spawn_run(&id)?;
        }
        self.save_runs()
    }

    /// Reap finished runs, enforce token/time caps and start queued runs.
    ///
    /// # Errors
    ///
    /// Returns state or persistence errors.
    pub fn refresh(&mut self) -> Result<(), String> {
        let ids: Vec<String> = self.runs.keys().cloned().collect();
        let now = now_ms();
        let mut changed = false;
        for id in ids {
            if self.refresh_run(&id, now)? {
                changed = true;
            }
        }
        if changed {
            self.save_runs()?;
        }
        self.schedule()
    }

    /// Reap one run: enforce the token and time caps, and record a finished
    /// process before the scheduler starts the next queued run.
    fn refresh_run(&mut self, id: &str, now: i64) -> Result<bool, String> {
        let Some(run) = self.runs.get(id).cloned() else {
            return Ok(false);
        };
        if !matches!(run.status, RunStatus::Running | RunStatus::Paused) {
            return Ok(false);
        }
        let tokens = read_tokens(&run.tokens_path).unwrap_or(run.used_tokens);
        if tokens > run.max_tokens {
            if let Some(pid) = run.pid {
                let _ = signal_group(pid, Signal::SIGKILL);
            }
            if let Some(record) = self.runs.get_mut(id) {
                record.used_tokens = tokens;
                record.status = RunStatus::Failed;
                record.reason = String::from("budget_exceeded");
                record.finished_at_ms = Some(now);
                record.updated_at_ms = now;
                record.pid = None;
            }
            self.append_trace(id, "failed", "budget_exceeded")?;
            return Ok(true);
        }
        if let Some(started) = run.started_at_ms
            && now.saturating_sub(started) > i64::try_from(run.max_duration_ms).unwrap_or(i64::MAX)
        {
            if let Some(pid) = run.pid {
                let _ = signal_group(pid, Signal::SIGKILL);
            }
            if let Some(record) = self.runs.get_mut(id) {
                record.used_tokens = tokens;
                record.status = RunStatus::Failed;
                record.reason = String::from("time_cap_exceeded");
                record.finished_at_ms = Some(now);
                record.updated_at_ms = now;
                record.pid = None;
            }
            self.append_trace(id, "failed", "time_cap_exceeded")?;
            return Ok(true);
        }
        if let Some(code) = read_outcome(&run.exit_path) {
            let summary = fs::read_to_string(&run.summary_path)
                .ok()
                .map(|text| sanitize_text(&text, 4000))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| {
                    if code == 0 {
                        String::from("completed")
                    } else {
                        format!("failed with exit {code}")
                    }
                });
            if let Some(record) = self.runs.get_mut(id) {
                record.used_tokens = tokens;
                record.exit_code = Some(code);
                record.summary = summary;
                record.status = if code == 0 {
                    RunStatus::Done
                } else {
                    RunStatus::Failed
                };
                record.reason = if code == 0 {
                    String::from("exit_0")
                } else {
                    format!("exit_{code}")
                };
                record.finished_at_ms = Some(now);
                record.updated_at_ms = now;
                record.pid = None;
            }
            self.append_trace(
                id,
                if code == 0 { "completed" } else { "failed" },
                &format!("exit={code}"),
            )?;
            return Ok(true);
        }
        if let Some(pid) = run.pid
            && !process_alive(pid)
        {
            if let Some(record) = self.runs.get_mut(id) {
                record.used_tokens = tokens;
                record.status = RunStatus::Failed;
                record.reason = String::from("process_missing");
                record.finished_at_ms = Some(now);
                record.updated_at_ms = now;
                record.pid = None;
            }
            self.append_trace(id, "failed", "process_missing")?;
            return Ok(true);
        }
        Ok(false)
    }

    /// List runs after refreshing state.
    ///
    /// # Errors
    ///
    /// Returns state errors.
    pub fn list(&mut self) -> Result<Vec<SubagentRun>, String> {
        self.refresh()?;
        Ok(self.runs.values().cloned().collect())
    }

    /// Read one run after refreshing state.
    ///
    /// # Errors
    ///
    /// Returns unknown-run or state errors.
    pub fn task(&mut self, id: &str) -> Result<SubagentRun, String> {
        self.refresh()?;
        self.runs
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown subagent {id}"))
    }

    /// Read parsed trace entries for one run.
    ///
    /// # Errors
    ///
    /// Returns unknown-run or state errors.
    pub fn trace(&mut self, id: &str) -> Result<Vec<serde_json::Value>, String> {
        let run = self.task(id)?;
        let text = fs::read_to_string(&run.trace_path)
            .map_err(|error| format!("cannot read trace {}: {error}", run.trace_path))?;
        let mut entries = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let value: serde_json::Value = serde_json::from_str(line)
                .map_err(|error| format!("malformed trace line: {error}"))?;
            entries.push(value);
        }
        Ok(entries)
    }

    fn cancel_one(&mut self, id: &str, reason: &str) -> Result<bool, String> {
        let Some(run) = self.runs.get(id).cloned() else {
            return Ok(false);
        };
        if !run.status.is_active() {
            return Ok(false);
        }
        if let Some(pid) = run.pid {
            let _ = signal_group(pid, Signal::SIGKILL);
        }
        let now = now_ms();
        if let Some(record) = self.runs.get_mut(id) {
            record.status = RunStatus::Cancelled;
            record.reason = String::from(reason);
            record.finished_at_ms = Some(now);
            record.updated_at_ms = now;
            record.pid = None;
        }
        self.append_trace(id, "cancelled", reason)?;
        Ok(true)
    }

    /// Cancel one run and all active descendants.
    ///
    /// # Errors
    ///
    /// Returns state or signal errors.
    pub fn cancel(&mut self, id: &str) -> Result<SubagentRun, String> {
        self.refresh()?;
        if !self.runs.contains_key(id) {
            return Err(format!("unknown subagent {id}"));
        }
        let mut stack = vec![(id.to_owned(), String::from("cancelled_by_operator"))];
        while let Some((current, reason)) = stack.pop() {
            let children: Vec<String> = self
                .runs
                .values()
                .filter(|run| {
                    run.parent_run.as_deref() == Some(current.as_str()) && run.status.is_active()
                })
                .map(|run| run.id.clone())
                .collect();
            for child in children {
                stack.push((child, String::from("parent_cancelled")));
            }
            let _ = self.cancel_one(&current, &reason)?;
        }
        self.save_runs()?;
        self.schedule()?;
        self.task(id)
    }

    /// Project one run into the shared subagent UI snapshot row.
    #[must_use]
    pub fn snapshot_row(run: &SubagentRun) -> serde_json::Value {
        let trace_lines: Vec<String> = fs::read_to_string(&run.trace_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|entry| {
                format!(
                    "{} {} {}",
                    entry
                        .get("seq")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    entry
                        .get("event")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                    entry
                        .get("detail")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                )
            })
            .collect();
        let elapsed = run
            .finished_at_ms
            .unwrap_or_else(now_ms)
            .saturating_sub(run.started_at_ms.unwrap_or(run.created_at_ms))
            .max(0);
        serde_json::json!({
            "id": run.id,
            "session": run.session,
            "parent_session": run.parent_session,
            "parent_run": run.parent_run,
            "role": run.role.as_str(),
            "kind": "delegate",
            "name": run.title,
            "task": run.title,
            "model": run.model,
            "effort": run.effort,
            "tokens": run.used_tokens,
            "budget_tokens": run.max_tokens,
            "tools": run.permissions.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
            "read_only": !run.permissions.contains(&Permission::Write),
            "status": run.status.as_str(),
            "state": run.status.display_state(),
            "deprecated_state": run.status.display_state(),
            "finding": run.summary,
            "summary": run.summary,
            "reason": run.reason,
            "elapsed": format!("{}ms", elapsed),
            "depth": run.depth,
            "trace": trace_lines,
            "trace_path": run.trace_path,
            "scratch_dir": run.scratch_dir,
        })
    }

    /// Snapshot summary for web/TUI/GUI projection.
    ///
    /// # Errors
    ///
    /// Returns state errors.
    pub fn snapshot(&mut self) -> Result<serde_json::Value, String> {
        let runs = self.list()?;
        let rows: Vec<serde_json::Value> = runs.iter().map(Self::snapshot_row).collect();
        Ok(serde_json::json!({
            "limits": self.limits,
            "runs": runs,
            "subagents": rows,
        }))
    }
}

/// Cross-session messaging policy (opt-in by default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagePolicy {
    /// Whether messages may cross session boundaries at all.
    pub allow_cross_session: bool,
    /// Optional allowlist of session ids permitted to send or receive.
    pub allowed_sessions: Vec<String>,
    /// Maximum messages per sender per rolling minute.
    pub max_messages_per_minute: u32,
    /// Maximum body characters accepted.
    pub max_body_chars: u32,
}

impl Default for MessagePolicy {
    fn default() -> Self {
        Self {
            allow_cross_session: false,
            allowed_sessions: Vec::new(),
            max_messages_per_minute: 10,
            max_body_chars: 2_000,
        }
    }
}

impl MessagePolicy {
    /// Validate policy bounds.
    ///
    /// # Errors
    ///
    /// Returns a message for zero rate/body bounds or malformed session ids.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_messages_per_minute == 0 {
            return Err(String::from("max_messages_per_minute must be positive"));
        }
        if self.max_body_chars == 0 || self.max_body_chars > 16_000 {
            return Err(String::from("max_body_chars must be within 1..=16000"));
        }
        if self
            .allowed_sessions
            .iter()
            .any(|session| session.is_empty() || session.len() > 160)
        {
            return Err(String::from(
                "allowed_sessions entries must be 1..=160 bytes",
            ));
        }
        Ok(())
    }
}

/// One bounded, redacted cross-session message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessage {
    /// Message id.
    pub id: String,
    /// Sender session identity.
    pub from_session: String,
    /// Recipient session identity.
    pub to_session: String,
    /// Bounded redacted body.
    pub body: String,
    /// Created timestamp.
    pub created_at_ms: i64,
    /// Delivery status.
    pub status: String,
}

/// Message audit entry (never contains body text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAudit {
    /// Timestamp.
    pub ts_ms: i64,
    /// Action (`send`, `inbox`, `policy`).
    pub action: String,
    /// Sender or session.
    pub from: String,
    /// Recipient or session.
    pub to: String,
    /// Outcome (`sent`, `ok`, `refused`).
    pub outcome: String,
    /// Stable reason.
    pub reason: String,
}

impl DelegationManager {
    fn message_policy_path(&self) -> PathBuf {
        self.state_dir.join("message-policy.json")
    }

    fn messages_path(&self) -> PathBuf {
        self.state_dir.join("messages.json")
    }

    fn message_audit_path(&self) -> PathBuf {
        self.state_dir.join("message-audit.log")
    }

    fn append_message_audit(&self, entry: &MessageAudit) -> Result<(), String> {
        let path = self.message_audit_path();
        let line = serde_json::to_string(entry).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
                .map_err(|error| format!("cannot open message audit: {error}"))?;
            writeln!(file, "{line}").map_err(|error| format!("cannot write message audit: {error}"))
        }
        #[cfg(not(unix))]
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| format!("cannot open message audit: {error}"))?;
            writeln!(file, "{line}").map_err(|error| format!("cannot write message audit: {error}"))
        }
    }

    /// Load the persisted message policy.
    ///
    /// # Errors
    ///
    /// Returns parse or validation errors.
    pub fn message_policy(&self) -> Result<MessagePolicy, String> {
        let path = self.message_policy_path();
        let policy = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<MessagePolicy>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => MessagePolicy::default(),
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };
        if let Err(reason) = policy.validate() {
            let _ = self.append_message_audit(&MessageAudit {
                ts_ms: now_ms(),
                action: String::from("policy"),
                from: String::from("-"),
                to: String::from("-"),
                outcome: String::from("refused"),
                reason: format!("invalid_policy:{reason}"),
            });
            return Err(format!("invalid message policy: {reason}"));
        }
        Ok(policy)
    }

    /// Replace and persist the messaging policy.
    ///
    /// # Errors
    ///
    /// Returns validation or write errors.
    pub fn set_message_policy(&mut self, policy: MessagePolicy) -> Result<MessagePolicy, String> {
        policy.validate()?;
        write_private_json(&self.message_policy_path(), &policy)?;
        self.append_message_audit(&MessageAudit {
            ts_ms: now_ms(),
            action: String::from("policy"),
            from: String::from("-"),
            to: String::from("-"),
            outcome: String::from("ok"),
            reason: format!(
                "cross_session={} allowed={}",
                policy.allow_cross_session,
                policy.allowed_sessions.len()
            ),
        })?;
        Ok(policy)
    }

    fn load_messages(&self) -> Result<Vec<SessionMessage>, String> {
        let path = self.messages_path();
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Vec<SessionMessage>>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    fn message_refusal(
        &self,
        from: &str,
        to: &str,
        reason: &str,
    ) -> Result<SessionMessage, String> {
        self.append_message_audit(&MessageAudit {
            ts_ms: now_ms(),
            action: String::from("send"),
            from: from.to_owned(),
            to: to.to_owned(),
            outcome: String::from("refused"),
            reason: reason.to_owned(),
        })?;
        Err(format!("message.refused: {reason}"))
    }

    fn recent_messages_from(&self, from: &str, now: i64) -> usize {
        let Ok(text) = fs::read_to_string(self.message_audit_path()) else {
            return 0;
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<MessageAudit>(line).ok())
            .filter(|entry| {
                entry.action == "send"
                    && entry.outcome == "sent"
                    && entry.from == from
                    && now.saturating_sub(entry.ts_ms) < 60_000
            })
            .count()
    }

    /// Send one bounded, redacted cross-session message with audit.
    ///
    /// # Errors
    ///
    /// Returns a refusal (also recorded in the audit log without the body).
    pub fn send_message(
        &mut self,
        from_session: &str,
        to_session: &str,
        body: &str,
    ) -> Result<SessionMessage, String> {
        let from = sanitize_text(from_session, 160).trim().to_owned();
        let to = sanitize_text(to_session, 160).trim().to_owned();
        if from.is_empty() || to.is_empty() {
            return self.message_refusal(&from, &to, "session_required");
        }
        let Ok(policy) = self.message_policy() else {
            return self.message_refusal(&from, &to, "invalid_policy");
        };
        if from != to {
            if !policy.allow_cross_session {
                return self.message_refusal(&from, &to, "cross_session_disabled");
            }
            if !policy.allowed_sessions.is_empty()
                && (!policy.allowed_sessions.contains(&from)
                    || !policy.allowed_sessions.contains(&to))
            {
                return self.message_refusal(&from, &to, "session_not_allowed");
            }
        }
        if body.trim().is_empty() {
            return self.message_refusal(&from, &to, "body_empty");
        }
        if body.chars().count() > policy.max_body_chars as usize {
            return self.message_refusal(&from, &to, "body_too_long");
        }
        let clean = sanitize_text(body.trim(), policy.max_body_chars as usize);
        if clean.trim().is_empty() {
            return self.message_refusal(&from, &to, "body_empty");
        }
        let now = now_ms();
        if self.recent_messages_from(&from, now) >= policy.max_messages_per_minute as usize {
            return self.message_refusal(&from, &to, "rate_limited");
        }
        let mut messages = self.load_messages()?;
        let id = format!("msg-{now}-{}", messages.len() + 1);
        let message = SessionMessage {
            id,
            from_session: from.clone(),
            to_session: to.clone(),
            body: clean,
            created_at_ms: now,
            status: String::from("queued"),
        };
        messages.push(message.clone());
        if messages.len() > 500 {
            let drop = messages.len() - 500;
            messages.drain(..drop);
        }
        write_private_json(&self.messages_path(), &messages)?;
        self.append_message_audit(&MessageAudit {
            ts_ms: now,
            action: String::from("send"),
            from,
            to,
            outcome: String::from("sent"),
            reason: String::from("queued"),
        })?;
        Ok(message)
    }

    /// Read queued messages addressed to one session.
    ///
    /// # Errors
    ///
    /// Returns state errors.
    pub fn inbox(&mut self, session: &str) -> Result<Vec<SessionMessage>, String> {
        let session = sanitize_text(session, 160).trim().to_owned();
        if session.is_empty() {
            return Err(String::from("session is required"));
        }
        let messages: Vec<SessionMessage> = self
            .load_messages()?
            .into_iter()
            .filter(|message| message.to_session == session)
            .collect();
        self.append_message_audit(&MessageAudit {
            ts_ms: now_ms(),
            action: String::from("inbox"),
            from: session.clone(),
            to: session,
            outcome: String::from("ok"),
            reason: format!("messages={}", messages.len()),
        })?;
        Ok(messages)
    }

    /// Read bounded message audit entries (no bodies).
    ///
    /// # Errors
    ///
    /// Returns I/O or parse errors.
    pub fn message_audit(&self, limit: usize) -> Result<Vec<MessageAudit>, String> {
        let Ok(text) = fs::read_to_string(self.message_audit_path()) else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            entries.push(
                serde_json::from_str::<MessageAudit>(line)
                    .map_err(|error| format!("malformed message audit: {error}"))?,
            );
        }
        if entries.len() > limit {
            entries.drain(..entries.len() - limit);
        }
        Ok(entries)
    }
}

/// One declarative workflow phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowPhase {
    /// Stable phase id.
    pub id: String,
    /// Human title.
    #[serde(default)]
    pub title: String,
    /// Program to execute.
    pub program: String,
    /// Program arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Whether this phase is a review gate.
    #[serde(default)]
    pub review: bool,
    /// Whether this phase is a verification gate.
    #[serde(default)]
    pub verify: bool,
    /// Optional artifact path that must exist and be non-empty after the phase.
    #[serde(default)]
    pub artifact: Option<String>,
}

/// Declarative workflow template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowTemplate {
    /// Schema version (1).
    #[serde(default = "workflow_schema")]
    pub schema_version: u32,
    /// Template name.
    pub name: String,
    /// Optional description.
    #[serde(default)]
    pub description: String,
    /// Ordered phases.
    pub phases: Vec<WorkflowPhase>,
}

const fn workflow_schema() -> u32 {
    1
}

impl WorkflowTemplate {
    /// Validate schema, phases and required review/verification gates.
    ///
    /// # Errors
    ///
    /// Returns a message naming the invalid field.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "unsupported workflow schema version {}",
                self.schema_version
            ));
        }
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err(String::from("workflow name must be 1..=128 bytes"));
        }
        if self.phases.is_empty() || self.phases.len() > 32 {
            return Err(String::from("workflow needs 1..=32 phases"));
        }
        let mut ids = BTreeSet::new();
        let mut reviews = 0;
        let mut verifies = 0;
        for phase in &self.phases {
            if phase.id.trim().is_empty()
                || phase.id.len() > 64
                || !phase
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(format!("invalid workflow phase id '{}'", phase.id));
            }
            if !ids.insert(phase.id.as_str()) {
                return Err(format!("duplicate workflow phase id '{}'", phase.id));
            }
            if phase.program.trim().is_empty() || phase.program.len() > 512 {
                return Err(format!("phase '{}': program is required", phase.id));
            }
            if phase.args.len() > 64 || phase.args.iter().any(|arg| arg.len() > 8192) {
                return Err(format!("phase '{}': args exceed bounds", phase.id));
            }
            if phase.review {
                reviews += 1;
            }
            if phase.verify {
                verifies += 1;
            }
        }
        if reviews == 0 {
            return Err(String::from("workflow needs at least one review phase"));
        }
        if verifies == 0 {
            return Err(String::from(
                "workflow needs at least one verification phase",
            ));
        }
        Ok(())
    }

    /// Parse and validate a TOML template.
    ///
    /// # Errors
    ///
    /// Returns parse or validation errors.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let template: Self =
            toml::from_str(text).map_err(|error| format!("workflow TOML: {error}"))?;
        template.validate()?;
        Ok(template)
    }
}

/// One phase execution result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPhaseRun {
    /// Phase id.
    pub id: String,
    /// Phase title.
    pub title: String,
    /// `passed`, `failed` or `skipped`.
    pub status: String,
    /// Stable reason.
    pub reason: String,
    /// Exit code.
    pub exit_code: Option<i32>,
    /// Whether this was a review phase.
    pub review: bool,
    /// Whether this was a verification phase.
    pub verify: bool,
    /// Bounded redacted stdout tail.
    pub stdout: String,
    /// Bounded redacted stderr tail.
    pub stderr: String,
    /// Artifact path declared by the phase.
    pub artifact: Option<String>,
}

/// One verified workflow artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowArtifact {
    /// Path relative to the workflow work directory.
    pub path: String,
    /// Size in bytes.
    pub bytes: u64,
    /// BLAKE3 digest hex.
    pub digest: String,
}

/// Persisted workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    /// Run id.
    pub id: String,
    /// Template name.
    pub template: String,
    /// `completed` or `failed`.
    pub status: String,
    /// Stable reason.
    pub reason: String,
    /// Phase results in order.
    pub phases: Vec<WorkflowPhaseRun>,
    /// Verified artifacts with digests.
    pub artifacts: Vec<WorkflowArtifact>,
    /// Whether all verification/review gates and artifacts passed.
    pub verified: bool,
    /// Work directory path.
    pub work_dir: String,
    /// Trace JSONL path.
    pub trace_path: String,
    /// Started timestamp.
    pub started_at_ms: i64,
    /// Finished timestamp.
    pub finished_at_ms: i64,
}

impl DelegationManager {
    fn workflow_runs_path(&self) -> PathBuf {
        self.state_dir.join("workflow-runs.json")
    }

    fn load_workflow_runs(&self) -> Result<Vec<WorkflowRun>, String> {
        let path = self.workflow_runs_path();
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Vec<WorkflowRun>>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    /// List persisted workflow runs.
    ///
    /// # Errors
    ///
    /// Returns state errors.
    pub fn workflow_runs(&self) -> Result<Vec<WorkflowRun>, String> {
        self.load_workflow_runs()
    }

    /// Read one persisted workflow run.
    ///
    /// # Errors
    ///
    /// Returns unknown-run or state errors.
    pub fn workflow_run(&self, id: &str) -> Result<WorkflowRun, String> {
        self.load_workflow_runs()?
            .into_iter()
            .find(|run| run.id == id)
            .ok_or_else(|| format!("unknown workflow run {id}"))
    }

    fn workflow_trace(
        file: &mut fs::File,
        seq: &mut u32,
        event: &str,
        phase: Option<&str>,
        status: &str,
        detail: &str,
    ) -> Result<(), String> {
        *seq = seq.saturating_add(1);
        let line = serde_json::json!({
            "seq": *seq,
            "event": event,
            "phase": phase,
            "status": status,
            "detail": sanitize_text(detail, 400),
        });
        writeln!(file, "{line}").map_err(|error| format!("cannot write workflow trace: {error}"))
    }

    /// Execute a declarative workflow template end to end.
    ///
    /// # Errors
    ///
    /// Returns validation, process or state errors.
    pub fn run_workflow(&mut self, template: WorkflowTemplate) -> Result<WorkflowRun, String> {
        template.validate()?;
        let started = now_ms();
        let id = format!("wf-{started}-{}", self.load_workflow_runs()?.len() + 1);
        let scratch = self.state_dir.join("workflows").join(&id);
        let work_dir = scratch.join("work");
        fs::create_dir_all(&work_dir)
            .map_err(|error| format!("cannot create workflow work dir: {error}"))?;
        for sub in ["home", "tmp", "cache"] {
            fs::create_dir_all(scratch.join(sub))
                .map_err(|error| format!("cannot create workflow scratch: {error}"))?;
        }
        let trace_path = scratch.join("trace.jsonl");
        let mut trace = fs::File::create(&trace_path)
            .map_err(|error| format!("cannot create workflow trace: {error}"))?;
        let mut seq = 0u32;
        Self::workflow_trace(
            &mut trace,
            &mut seq,
            "workflow_started",
            None,
            "running",
            &format!(
                "template={} phases={}",
                template.name,
                template.phases.len()
            ),
        )?;
        let limit = i64::try_from(self.limits.max_duration_ms).unwrap_or(i64::MAX);
        let context = WorkflowPhaseContext {
            template: &template,
            scratch: &scratch,
            work_dir: &work_dir,
            id: &id,
            started,
            limit,
        };
        let (phases, failed, reviewed, verified_gate, failure_reason) =
            Self::run_phases(&context, &mut trace, &mut seq)?;
        let mut failed = failed;
        let mut failure_reason = failure_reason;
        let mut artifacts = Vec::new();
        if !failed {
            collect_artifacts(&work_dir, &work_dir, &mut artifacts)?;
            artifacts.sort_by(|left, right| left.path.cmp(&right.path));
            if artifacts.is_empty() {
                failed = true;
                failure_reason = String::from("no artifacts produced");
            }
        }
        let verified = !failed && reviewed && verified_gate && !artifacts.is_empty();
        let status = if verified { "completed" } else { "failed" };
        let reason = if verified {
            String::from("verified")
        } else if failure_reason.is_empty() {
            String::from("verification_gate_failed")
        } else {
            failure_reason
        };
        let finished = now_ms();
        Self::workflow_trace(
            &mut trace,
            &mut seq,
            if verified {
                "workflow_completed"
            } else {
                "workflow_failed"
            },
            None,
            status,
            &reason,
        )?;
        for artifact in &artifacts {
            Self::workflow_trace(
                &mut trace,
                &mut seq,
                "artifact_recorded",
                None,
                "ok",
                &format!("{} {} {}", artifact.path, artifact.bytes, artifact.digest),
            )?;
        }
        let run = WorkflowRun {
            id,
            template: template.name,
            status: status.to_owned(),
            reason,
            phases,
            artifacts,
            verified,
            work_dir: work_dir.display().to_string(),
            trace_path: trace_path.display().to_string(),
            started_at_ms: started,
            finished_at_ms: finished,
        };
        self.persist_workflow_run(&run)?;
        Ok(run)
    }

    fn persist_workflow_run(&self, run: &WorkflowRun) -> Result<(), String> {
        let mut runs = self.load_workflow_runs()?;
        runs.push(run.clone());
        if runs.len() > 100 {
            let drop = runs.len() - 100;
            runs.drain(..drop);
        }
        write_private_json(&self.workflow_runs_path(), &runs)
    }

    fn run_phases(
        context: &WorkflowPhaseContext<'_>,
        trace: &mut fs::File,
        seq: &mut u32,
    ) -> Result<(Vec<WorkflowPhaseRun>, bool, bool, bool, String), String> {
        let template = context.template;
        let mut phases = Vec::new();
        let mut failed = false;
        let mut reviewed = false;
        let mut verified_gate = false;
        let mut failure_reason = String::new();
        for phase in &template.phases {
            if failed {
                phases.push(skipped_phase(phase));
                continue;
            }
            Self::workflow_trace(
                trace,
                seq,
                "phase_started",
                Some(&phase.id),
                "running",
                &phase.title,
            )?;
            let outcome = Self::execute_phase(context, phase)?;
            if phase.verify {
                verified_gate = outcome.passed;
            }
            if phase.review && outcome.passed {
                reviewed = true;
            }
            Self::workflow_trace(
                trace,
                seq,
                if outcome.passed {
                    "phase_passed"
                } else {
                    "phase_failed"
                },
                Some(&phase.id),
                if outcome.passed { "passed" } else { "failed" },
                &outcome.reason,
            )?;
            phases.push(phase_run(phase, &outcome));
            if !outcome.passed {
                failed = true;
                failure_reason = format!("phase '{}': {}", phase.id, outcome.reason);
            }
        }
        Ok((phases, failed, reviewed, verified_gate, failure_reason))
    }

    fn execute_phase(
        context: &WorkflowPhaseContext<'_>,
        phase: &WorkflowPhase,
    ) -> Result<PhaseOutcome, String> {
        let scratch = context.scratch;
        let work_dir = context.work_dir;
        let template_name = &context.template.name;
        let workflow_id = context.id;
        let limit = context.limit;
        let started = context.started;
        let stdout_path = scratch.join(format!("{}.stdout.log", phase.id));
        let stderr_path = scratch.join(format!("{}.stderr.log", phase.id));
        let stdout_file = private_log(&stdout_path.display().to_string())?;
        let stderr_file = private_log(&stderr_path.display().to_string())?;
        let mut command = Command::new(&phase.program);
        command
            .args(&phase.args)
            .current_dir(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin")),
            )
            .env("LANG", "C.UTF-8")
            .env("HOME", scratch.join("home"))
            .env("TMPDIR", scratch.join("tmp"))
            .env("XDG_CACHE_HOME", scratch.join("cache"))
            .env("AUTOMATA_WORKFLOW_ID", workflow_id)
            .env("AUTOMATA_WORKFLOW_TEMPLATE", template_name)
            .env("AUTOMATA_WORKFLOW_PHASE", &phase.id)
            .env("AUTOMATA_WORKFLOW_WORKDIR", work_dir);
        let mut child = command
            .spawn()
            .map_err(|error| format!("cannot start workflow phase '{}': {error}", phase.id))?;
        let (code, mut reason) = wait_for_phase(&mut child, limit, started);
        let stdout = sanitize_text(&read_tail(&stdout_path.display().to_string(), 4000), 4000);
        let stderr = sanitize_text(&read_tail(&stderr_path.display().to_string(), 4000), 4000);
        let mut passed = reason == "completed";
        if passed && let Some(artifact) = &phase.artifact {
            let path = work_dir.join(artifact);
            let valid = fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
            if !valid {
                passed = false;
                reason = format!("artifact_missing:{artifact}");
            }
        }
        Ok(PhaseOutcome {
            passed,
            reason,
            exit_code: code,
            stdout,
            stderr,
        })
    }
}

struct WorkflowPhaseContext<'a> {
    template: &'a WorkflowTemplate,
    scratch: &'a Path,
    work_dir: &'a Path,
    id: &'a str,
    started: i64,
    limit: i64,
}

struct PhaseOutcome {
    passed: bool,
    reason: String,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn skipped_phase(phase: &WorkflowPhase) -> WorkflowPhaseRun {
    WorkflowPhaseRun {
        id: phase.id.clone(),
        title: phase.title.clone(),
        status: String::from("skipped"),
        reason: String::from("previous_phase_failed"),
        exit_code: None,
        review: phase.review,
        verify: phase.verify,
        stdout: String::new(),
        stderr: String::new(),
        artifact: phase.artifact.clone(),
    }
}

fn phase_run(phase: &WorkflowPhase, outcome: &PhaseOutcome) -> WorkflowPhaseRun {
    WorkflowPhaseRun {
        id: phase.id.clone(),
        title: phase.title.clone(),
        status: if outcome.passed {
            String::from("passed")
        } else {
            String::from("failed")
        },
        reason: outcome.reason.clone(),
        exit_code: outcome.exit_code,
        review: phase.review,
        verify: phase.verify,
        stdout: outcome.stdout.clone(),
        stderr: outcome.stderr.clone(),
        artifact: phase.artifact.clone(),
    }
}

fn wait_for_phase(
    child: &mut std::process::Child,
    limit: i64,
    started: i64,
) -> (Option<i32>, String) {
    let mut code = None;
    let mut reason = String::from("completed");
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                code = status.code();
                if !status.success() {
                    reason = format!(
                        "exit_{}",
                        code.map_or_else(|| String::from("signal"), |n| n.to_string())
                    );
                }
                break;
            }
            Ok(None) => {
                if now_ms().saturating_sub(started) > limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    reason = String::from("time_cap_exceeded");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(error) => {
                reason = format!("wait_failed:{error}");
                break;
            }
        }
    }
    (code, reason)
}

fn read_tail(path: &str, max_chars: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let count = text.chars().count();
    if count <= max_chars {
        text
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

fn collect_artifacts(
    root: &Path,
    current: &Path,
    out: &mut Vec<WorkflowArtifact>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|error| format!("cannot read {}: {error}", current.display()))?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    for path in paths {
        if out.len() >= 64 {
            break;
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_artifacts(root, &path, out)?;
        } else if meta.is_file() {
            let bytes = fs::read(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let digest = blake3::hash(&bytes).to_hex().to_string();
            out.push(WorkflowArtifact {
                path: relative,
                bytes: bytes.len() as u64,
                digest,
            });
        }
    }
    Ok(())
}

/// Usage text for `automata delegate`.
pub const USAGE: &str = "\
usage: automata delegate <verb> [options]

Delegate child runs with isolated contexts and narrowed permissions, manage
cross-session messages and run deterministic review/verify workflows.

verbs:
  start --task <text> --role <role> -- <program> [args...]
  list
  status --id <run-id>
  trace --id <run-id>
  cancel --id <run-id>
  limits [options]
  message-send --from <session> --to <session> --body <text>
  message-inbox --session <session>
  message-policy [options]
  message-audit [--limit <n>]
  workflow-run --file <template.toml>
  workflow-validate --file <template.toml>
  workflow-list
  workflow-status --id <workflow-run-id>

common options:
  --root <dir>                    workspace root (default current directory)
  --id <id>                       run or workflow-run id
  --task <text>                   subagent task/title
  --role <role>                   coordinator, implementer, reviewer or researcher
  --model <name>                  model label
  --effort <low|medium|high>      effort label
  --parent-session <id>           parent session reference
  --parent-run <id>               parent subagent for narrowing/depth/cancel
  --permissions <list>            comma-separated requested permissions
  --brief <text>                  extra brief
  --env KEY=VALUE                 explicit safe environment (credentials refused)
  --max-tokens <n>                per-run token cap
  --max-duration-ms <n>           per-run time cap
  --max-concurrent <n>            simultaneous workers
  --max-depth <n>                 maximum delegation depth
  --max-children <n>              maximum children per parent
  --budget-total <n>              total active token reservation
  --budget-run <n>                default per-run token reservation
  --duration-ms <n>               default run time cap
  --from <session> / --to <session> / --session <session>
  --body <text>                   bounded redacted message body
  --allow-cross-session <bool>    opt-in cross-session messaging
  --allowed-sessions <a,b>        optional session allowlist
  --max-messages <n>              messages per sender per minute
  --max-body <n>                  maximum message body characters
  --file <path>                   workflow TOML template
  --limit <n>                     audit entries
  -h, --help                      this text
";

#[derive(Debug, Default)]
struct DelegateOptions {
    root: Option<PathBuf>,
    id: Option<String>,
    task: Option<String>,
    role: Option<Role>,
    model: Option<String>,
    effort: Option<String>,
    parent_session: Option<String>,
    parent_run: Option<String>,
    permissions: Option<Vec<Permission>>,
    brief: Option<String>,
    env: BTreeMap<String, String>,
    max_tokens: Option<u64>,
    max_duration_ms: Option<u64>,
    max_concurrent: Option<u32>,
    max_depth: Option<u32>,
    max_children: Option<u32>,
    budget_total: Option<u64>,
    budget_run: Option<u64>,
    duration_ms: Option<u64>,
    from: Option<String>,
    to: Option<String>,
    session: Option<String>,
    body: Option<String>,
    allow_cross_session: Option<bool>,
    allowed_sessions: Option<Vec<String>>,
    max_messages: Option<u32>,
    max_body: Option<u32>,
    file: Option<PathBuf>,
    limit: Option<usize>,
    command: Vec<String>,
}

fn next_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_num<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, String> {
    value
        .parse::<T>()
        .map_err(|_| format!("{flag} expects a non-negative integer, not '{value}'"))
}

fn parse_bool(value: &str, flag: &str) -> Result<bool, String> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(format!("{flag} expects true or false, not {other}")),
    }
}

fn parse_permissions(value: &str) -> Result<Vec<Permission>, String> {
    let mut out = Vec::new();
    for item in value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let permission = serde_json::from_value::<Permission>(serde_json::json!(item))
            .map_err(|_| format!("unknown permission '{item}'"))?;
        if !out.contains(&permission) {
            out.push(permission);
        }
    }
    if out.is_empty() {
        return Err(String::from("--permissions cannot be empty"));
    }
    Ok(out)
}

fn parse_delegate_options(args: &[String]) -> Result<DelegateOptions, String> {
    let mut options = DelegateOptions::default();
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if flag == "--" {
            options.command = args[index + 1..].to_vec();
            break;
        }
        match flag {
            "-h" | "--help" => return Err(String::from("__help__")),
            "--root" => options.root = Some(PathBuf::from(next_value(args, &mut index, flag)?)),
            "--id" => options.id = Some(next_value(args, &mut index, flag)?),
            "--task" => options.task = Some(next_value(args, &mut index, flag)?),
            "--role" => {
                let value = next_value(args, &mut index, flag)?;
                options.role = Some(
                    serde_json::from_value::<Role>(serde_json::json!(value))
                        .map_err(|_| format!("unknown role '{value}'"))?,
                );
            }
            "--model" => options.model = Some(next_value(args, &mut index, flag)?),
            "--effort" => options.effort = Some(next_value(args, &mut index, flag)?),
            "--parent-session" => {
                options.parent_session = Some(next_value(args, &mut index, flag)?);
            }
            "--parent-run" => options.parent_run = Some(next_value(args, &mut index, flag)?),
            "--permissions" => {
                options.permissions =
                    Some(parse_permissions(&next_value(args, &mut index, flag)?)?);
            }
            "--brief" => options.brief = Some(next_value(args, &mut index, flag)?),
            "--env" => {
                let pair = next_value(args, &mut index, flag)?;
                let (key, value) = pair
                    .split_once('=')
                    .ok_or_else(|| String::from("--env expects KEY=VALUE"))?;
                options.env.insert(key.to_owned(), value.to_owned());
            }
            "--max-tokens" => {
                options.max_tokens = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-duration-ms" => {
                options.max_duration_ms =
                    Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-concurrent" => {
                options.max_concurrent =
                    Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-depth" => {
                options.max_depth = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-children" => {
                options.max_children = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--budget-total" => {
                options.budget_total = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--budget-run" => {
                options.budget_run = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--duration-ms" => {
                options.duration_ms = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--from" => options.from = Some(next_value(args, &mut index, flag)?),
            "--to" => options.to = Some(next_value(args, &mut index, flag)?),
            "--session" => options.session = Some(next_value(args, &mut index, flag)?),
            "--body" => options.body = Some(next_value(args, &mut index, flag)?),
            "--allow-cross-session" => {
                options.allow_cross_session =
                    Some(parse_bool(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--allowed-sessions" => {
                options.allowed_sessions = Some(
                    next_value(args, &mut index, flag)?
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
            "--max-messages" => {
                options.max_messages = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-body" => {
                options.max_body = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--file" => options.file = Some(PathBuf::from(next_value(args, &mut index, flag)?)),
            "--limit" => {
                options.limit = Some(parse_num(&next_value(args, &mut index, flag)?, flag)?);
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

fn required_id(options: &DelegateOptions, verb: &str) -> Result<String, String> {
    options
        .id
        .clone()
        .ok_or_else(|| format!("{verb} requires --id <id>"))
}

fn run_delegate_verb(verb: &str, args: &[String]) -> Result<serde_json::Value, String> {
    let options = parse_delegate_options(args)?;
    let root = options
        .root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let mut manager = DelegationManager::open(root)?;
    match verb {
        "start" => {
            let Some(program) = options.command.first() else {
                return Err(String::from("start requires -- <program> [args...]"));
            };
            let spec = SubagentSpec {
                task: options.task.clone(),
                title: options.task,
                role: options.role.unwrap_or_default(),
                model: options.model.unwrap_or_else(default_model),
                effort: options.effort.unwrap_or_else(default_effort),
                parent_session: options.parent_session.unwrap_or_default(),
                parent_run: options.parent_run,
                permissions: options.permissions,
                program: program.clone(),
                args: options.command[1..].to_vec(),
                brief: options.brief.unwrap_or_default(),
                env: options.env,
                max_tokens: options.max_tokens,
                max_duration_ms: options.max_duration_ms,
            };
            Ok(serde_json::to_value(manager.start(spec)?).map_err(|error| error.to_string())?)
        }
        "list" => Ok(serde_json::to_value(manager.list()?).map_err(|error| error.to_string())?),
        "status" => Ok(
            serde_json::to_value(manager.task(&required_id(&options, verb)?)?)
                .map_err(|error| error.to_string())?,
        ),
        "trace" => Ok(
            serde_json::to_value(manager.trace(&required_id(&options, verb)?)?)
                .map_err(|error| error.to_string())?,
        ),
        "cancel" => Ok(
            serde_json::to_value(manager.cancel(&required_id(&options, verb)?)?)
                .map_err(|error| error.to_string())?,
        ),
        "limits" => {
            apply_limits(&mut manager, &options)?;
            Ok(serde_json::to_value(manager.limits()).map_err(|error| error.to_string())?)
        }
        "message-send" => {
            let from = options.from.unwrap_or_default();
            let to = options.to.unwrap_or_default();
            let body = options.body.unwrap_or_default();
            Ok(
                serde_json::to_value(manager.send_message(&from, &to, &body)?)
                    .map_err(|error| error.to_string())?,
            )
        }
        "message-inbox" => {
            let session = options.session.unwrap_or_default();
            Ok(
                serde_json::to_value(manager.inbox(&session)?)
                    .map_err(|error| error.to_string())?,
            )
        }
        "message-policy" => {
            let policy = apply_message_policy(&mut manager, &options)?;
            Ok(serde_json::to_value(policy).map_err(|error| error.to_string())?)
        }
        "message-audit" => Ok(serde_json::to_value(
            manager.message_audit(options.limit.unwrap_or(50))?,
        )
        .map_err(|error| error.to_string())?),
        "workflow-run" | "workflow-validate" => {
            let file = options
                .file
                .as_deref()
                .ok_or_else(|| format!("{verb} requires --file <path>"))?;
            let text = fs::read_to_string(file)
                .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
            let template = WorkflowTemplate::from_toml(&text)?;
            if verb == "workflow-validate" {
                Ok(
                    serde_json::json!({"valid": true, "name": template.name, "phases": template.phases.len()}),
                )
            } else {
                Ok(serde_json::to_value(manager.run_workflow(template)?)
                    .map_err(|error| error.to_string())?)
            }
        }
        "workflow-list" => Ok(
            serde_json::to_value(manager.workflow_runs()?).map_err(|error| error.to_string())?
        ),
        "workflow-status" => Ok(serde_json::to_value(
            manager.workflow_run(&required_id(&options, verb)?)?,
        )
        .map_err(|error| error.to_string())?),
        other => Err(format!("unknown delegate verb {other}")),
    }
}

fn apply_limits(manager: &mut DelegationManager, options: &DelegateOptions) -> Result<(), String> {
    let mut limits = manager.limits().clone();
    let changed = options.max_concurrent.is_some()
        || options.max_depth.is_some()
        || options.max_children.is_some()
        || options.budget_total.is_some()
        || options.budget_run.is_some()
        || options.duration_ms.is_some();
    if let Some(value) = options.max_concurrent {
        limits.max_concurrent = value;
    }
    if let Some(value) = options.max_depth {
        limits.max_depth = value;
    }
    if let Some(value) = options.max_children {
        limits.max_children_per_parent = value;
    }
    if let Some(value) = options.budget_total {
        limits.budget_tokens_total = value;
    }
    if let Some(value) = options.budget_run {
        limits.budget_tokens_per_run = value;
    }
    if let Some(value) = options.duration_ms {
        limits.max_duration_ms = value;
    }
    if changed {
        manager.set_limits(limits)?;
    }
    Ok(())
}

fn apply_message_policy(
    manager: &mut DelegationManager,
    options: &DelegateOptions,
) -> Result<MessagePolicy, String> {
    let mut policy = manager.message_policy()?;
    let changed = options.allow_cross_session.is_some()
        || options.allowed_sessions.is_some()
        || options.max_messages.is_some()
        || options.max_body.is_some();
    if let Some(value) = options.allow_cross_session {
        policy.allow_cross_session = value;
    }
    if let Some(value) = &options.allowed_sessions {
        policy.allowed_sessions.clone_from(value);
    }
    if let Some(value) = options.max_messages {
        policy.max_messages_per_minute = value;
    }
    if let Some(value) = options.max_body {
        policy.max_body_chars = value;
    }
    if changed {
        policy = manager.set_message_policy(policy)?;
    }
    Ok(policy)
}
/// Run the delegation subcommand.
pub fn main<I, S>(args: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let words: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    let Some(verb) = words.first() else {
        output::err(&format!("automata delegate: a verb is required\n\n{USAGE}"));
        return std::process::ExitCode::from(2);
    };
    if verb == "-h" || verb == "--help" {
        output::out(USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    match run_delegate_verb(verb, &words[1..]) {
        Ok(value) => {
            match serde_json::to_string_pretty(&value) {
                Ok(text) => output::out(&text),
                Err(error) => {
                    output::err(&format!(
                        "automata delegate {verb}: cannot encode output: {error}"
                    ));
                    return std::process::ExitCode::from(2);
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) if error == "__help__" => {
            output::out(USAGE);
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata delegate {verb}: {error}\n\n{USAGE}"));
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn scratch(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "automata-delegate-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&root)?;
        Ok(root)
    }

    fn shell(script: &str) -> (String, Vec<String>) {
        (
            String::from("/bin/sh"),
            vec![String::from("-c"), String::from(script)],
        )
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        for _ in 0..2_000 {
            if ready() {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("condition was not reached");
    }

    fn start_parent_and_refusals(
        manager: &mut DelegationManager,
    ) -> Result<SubagentRun, Box<dyn std::error::Error>> {
        let (program, args) = shell("i=0; while [ ! -f stop.txt ]; do i=$((i+1)); done");
        let parent = manager.start(SubagentSpec {
            task: Some(String::from("parent coordinator")),
            role: Role::Coordinator,
            model: String::from("deepseek"),
            effort: String::from("low"),
            parent_session: String::from("parent-session"),
            permissions: Some(vec![
                Permission::Read,
                Permission::Write,
                Permission::Delegate,
                Permission::Message,
            ]),
            program,
            args,
            ..SubagentSpec::default()
        })?;
        assert_eq!(parent.depth, 0);
        assert!(!parent.permissions.contains(&Permission::Network));
        let mut escalation = SubagentSpec {
            task: Some(String::from("escalate")),
            role: Role::Implementer,
            parent_run: Some(parent.id.clone()),
            model: String::from("deepseek"),
            effort: String::from("low"),
            permissions: Some(vec![Permission::Delegate]),
            ..SubagentSpec::default()
        };
        let (program, args) = shell("printf child > writable.txt");
        escalation.program = program;
        escalation.args = args;
        let error = manager
            .start(escalation)
            .err()
            .ok_or("escalation must fail")?;
        assert!(error.contains("permission.escalation"), "{error}");

        let (program, args) = shell("printf child > child.txt");
        let reviewer = manager.start(SubagentSpec {
            task: Some(String::from("review")),
            role: Role::Reviewer,
            model: String::from("deepseek"),
            effort: String::from("low"),
            parent_run: Some(parent.id.clone()),
            program: program.clone(),
            args: args.clone(),
            max_tokens: Some(500),
            ..SubagentSpec::default()
        })?;
        let mut reviewer_write = SubagentSpec {
            task: Some(String::from("reviewer write")),
            role: Role::Reviewer,
            model: String::from("deepseek"),
            effort: String::from("low"),
            permissions: Some(vec![Permission::Write]),
            program,
            args,
            ..SubagentSpec::default()
        };
        reviewer_write.max_tokens = Some(100);
        let error = manager
            .start(reviewer_write)
            .err()
            .ok_or("reviewer write must fail")?;
        assert!(error.contains("permission.escalation"), "{error}");
        let mut reviewer_child = SubagentSpec {
            task: Some(String::from("grandchild")),
            role: Role::Implementer,
            parent_run: Some(reviewer.id),
            model: String::from("deepseek"),
            effort: String::from("low"),
            program: String::from("/bin/sh"),
            args: vec![String::from("-c"), String::from("true")],
            ..SubagentSpec::default()
        };
        reviewer_child.max_tokens = Some(100);
        let error = manager
            .start(reviewer_child)
            .err()
            .ok_or("child of reviewer must fail")?;
        assert!(error.contains("delegate"), "{error}");
        Ok(parent)
    }

    fn finish_child_and_check_redaction(
        manager: &mut DelegationManager,
        parent: &SubagentRun,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (program, args) = shell(
            "while [ ! -f go ]; do sleep 0.01; done; printf 'summary sk-canary-0123456789' > \"$AUTOMATA_SUBAGENT_SUMMARY\"; printf 120 > \"$AUTOMATA_SUBAGENT_TOKENS\"; env > env.txt; printf child > child.txt",
        );
        let child_spec = SubagentSpec {
            task: Some(String::from("review child")),
            role: Role::Reviewer,
            parent_run: Some(parent.id.clone()),
            parent_session: String::from("parent-session"),
            model: String::from("deepseek"),
            effort: String::from("low"),
            program,
            args,
            max_tokens: Some(1_500),
            ..SubagentSpec::default()
        };
        let child = manager.start(child_spec.clone())?;
        assert_eq!(child.depth, 1);
        assert_eq!(
            child.permissions,
            vec![Permission::Read, Permission::Message]
        );
        // Parent already has one child; a second is refused by limit/budget.
        let child_limit = manager
            .start(child_spec)
            .err()
            .ok_or("second child fails")?;
        assert!(
            child_limit.contains("children") || child_limit.contains("budget"),
            "{child_limit}"
        );
        fs::write(Path::new(&child.context_dir).join("go"), "1")?;
        wait_until(|| {
            manager
                .task(&child.id)
                .is_ok_and(|run| run.status == RunStatus::Done)
        });
        let finished = manager.task(&child.id)?;
        assert_eq!(finished.used_tokens, 120);
        assert!(
            finished.summary.contains("[REDACTED]"),
            "{}",
            finished.summary
        );
        assert!(!finished.summary.contains("canary"), "{}", finished.summary);
        let env_text = fs::read_to_string(Path::new(&finished.context_dir).join("env.txt"))?;
        assert!(!env_text.contains("OPENAI_API_KEY"), "{env_text}");
        assert!(
            env_text.contains("AUTOMATA_SUBAGENT_ROLE=reviewer"),
            "{env_text}"
        );
        assert!(fs::read_to_string(Path::new(&parent.context_dir).join("child.txt")).is_err());
        let trace = manager.trace(&child.id)?;
        let events: Vec<String> = trace
            .iter()
            .filter_map(|entry| entry.get("event").and_then(serde_json::Value::as_str))
            .map(str::to_owned)
            .collect();
        assert_eq!(events, vec!["spawned", "started", "completed"]);
        Ok(())
    }

    fn cancel_parent_stops_children(
        manager: &mut DelegationManager,
        parent: &SubagentRun,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (program, args) = shell("i=0; while [ ! -f stop.txt ]; do i=$((i+1)); done");
        let long_child = SubagentSpec {
            task: Some(String::from("long child")),
            role: Role::Implementer,
            parent_run: Some(parent.id.clone()),
            parent_session: String::from("parent-session"),
            model: String::from("deepseek"),
            effort: String::from("low"),
            program,
            args,
            max_tokens: Some(500),
            ..SubagentSpec::default()
        };
        let long = manager.start(long_child)?;
        assert!(long.status.is_active());
        let cancelled = manager.cancel(&parent.id)?;
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        let cancelled_child = manager.task(&long.id)?;
        assert_eq!(cancelled_child.status, RunStatus::Cancelled);
        assert_eq!(cancelled_child.reason, "parent_cancelled");
        let (program, args) = shell("true");
        let over = SubagentSpec {
            task: Some(String::from("over budget")),
            role: Role::Implementer,
            model: String::from("deepseek"),
            effort: String::from("low"),
            program,
            args,
            max_tokens: Some(4_000),
            ..SubagentSpec::default()
        };
        assert!(manager.start(over).is_err());
        Ok(())
    }

    #[test]
    fn permissions_budget_isolation_summary_redaction_and_cancel_propagate()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("contract")?;
        let mut manager = DelegationManager::open(&root)?;
        manager.set_limits(DelegationLimits {
            max_concurrent: 2,
            max_depth: 2,
            max_children_per_parent: 2,
            budget_tokens_total: 4_000,
            budget_tokens_per_run: 2_000,
            max_duration_ms: 10_000,
        })?;
        let parent = start_parent_and_refusals(&mut manager)?;
        finish_child_and_check_redaction(&mut manager, &parent)?;
        cancel_parent_stops_children(&mut manager, &parent)?;
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn cross_session_messages_are_opt_in_allowlisted_redacted_and_audited()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("messages")?;
        let mut manager = DelegationManager::open(&root)?;
        let error = manager
            .send_message("session-a", "session-b", "hello sk-canary-0123456789")
            .err()
            .ok_or("default cross-session must be refused")?;
        assert!(error.contains("cross_session_disabled"), "{error}");
        let policy = manager.set_message_policy(MessagePolicy {
            allow_cross_session: true,
            allowed_sessions: vec![String::from("session-a"), String::from("session-b")],
            max_messages_per_minute: 2,
            max_body_chars: 120,
        })?;
        assert!(policy.allow_cross_session);
        let sent = manager.send_message(
            "session-a",
            "session-b",
            "please inspect sk-canary-0123456789 now",
        )?;
        assert!(!sent.body.contains("canary"), "{}", sent.body);
        assert!(sent.body.contains("[REDACTED]"), "{}", sent.body);
        let inbox = manager.inbox("session-b")?;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].id, sent.id);
        manager.send_message("session-a", "session-b", "second")?;
        let limited = manager
            .send_message("session-a", "session-b", "third")
            .err()
            .ok_or("rate limit must refuse")?;
        assert!(limited.contains("rate_limited"), "{limited}");
        let not_allowed = manager
            .send_message("session-a", "session-c", "hello")
            .err()
            .ok_or("allowlist must refuse")?;
        assert!(not_allowed.contains("session_not_allowed"), "{not_allowed}");
        let too_long = manager
            .send_message("session-a", "session-b", &"x".repeat(200))
            .err()
            .ok_or("body bound must refuse")?;
        assert!(too_long.contains("body_too_long"), "{too_long}");
        let audit = manager.message_audit(100)?;
        assert!(audit.iter().any(|entry| entry.outcome == "sent"));
        assert!(
            audit
                .iter()
                .any(|entry| entry.reason == "cross_session_disabled")
        );
        assert!(audit.iter().any(|entry| entry.reason == "rate_limited"));
        let audit_text = fs::read_to_string(manager.message_audit_path())?;
        assert!(!audit_text.contains("canary"), "{audit_text}");
        assert!(!audit_text.contains("please inspect"), "{audit_text}");
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn workflow_runs_review_verification_artifact_and_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("workflow")?;
        let mut manager = DelegationManager::open(&root)?;
        let template = WorkflowTemplate {
            schema_version: 1,
            name: String::from("artifact-check"),
            description: String::from("build, review and verify"),
            phases: vec![
                WorkflowPhase {
                    id: String::from("build"),
                    title: String::from("Build artifact"),
                    program: String::from("/bin/sh"),
                    args: vec![
                        String::from("-c"),
                        String::from("printf 'verified output\\n' > artifact.txt"),
                    ],
                    review: false,
                    verify: false,
                    artifact: Some(String::from("artifact.txt")),
                },
                WorkflowPhase {
                    id: String::from("review"),
                    title: String::from("Review artifact"),
                    program: String::from("/bin/sh"),
                    args: vec![String::from("-c"), String::from("test -s artifact.txt")],
                    review: true,
                    verify: false,
                    artifact: None,
                },
                WorkflowPhase {
                    id: String::from("verify"),
                    title: String::from("Verify content"),
                    program: String::from("/bin/sh"),
                    args: vec![
                        String::from("-c"),
                        String::from("grep -q 'verified output' artifact.txt"),
                    ],
                    review: false,
                    verify: true,
                    artifact: Some(String::from("artifact.txt")),
                },
            ],
        };
        template.validate()?;
        let run = manager.run_workflow(template.clone())?;
        assert_eq!(run.status, "completed", "{run:?}");
        assert!(run.verified);
        assert_eq!(run.phases.len(), 3);
        assert!(run.phases.iter().all(|phase| phase.status == "passed"));
        assert_eq!(run.artifacts.len(), 1);
        assert_eq!(run.artifacts[0].path, "artifact.txt");
        let content = fs::read(Path::new(&run.work_dir).join("artifact.txt"))?;
        assert_eq!(
            run.artifacts[0].digest,
            blake3::hash(&content).to_hex().to_string()
        );
        let trace = fs::read_to_string(&run.trace_path)?;
        let first = trace.lines().next().unwrap_or_default();
        assert!(first.contains("workflow_started"), "{first}");
        assert!(trace.contains("artifact_recorded"), "{trace}");
        let persisted = manager.workflow_run(&run.id)?;
        assert_eq!(persisted.id, run.id);
        assert_eq!(manager.workflow_runs()?.len(), 1);

        let mut missing_gate = template.clone();
        missing_gate.phases.retain(|phase| !phase.verify);
        assert!(missing_gate.validate().is_err());
        let mut failing = template;
        failing.phases[2].args = vec![String::from("-c"), String::from("exit 7")];
        let failed = manager.run_workflow(failing)?;
        assert_eq!(failed.status, "failed");
        assert!(!failed.verified);
        let verify = failed
            .phases
            .iter()
            .find(|phase| phase.id == "verify")
            .ok_or("verify")?;
        assert_eq!(verify.status, "failed");
        assert_eq!(verify.exit_code, Some(7));
        let _ = fs::remove_dir_all(root);
        Ok(())
    }
}
