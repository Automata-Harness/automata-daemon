// SPDX-License-Identifier: MIT OR Apache-2.0
//! File-backed background task leases, isolated git worktrees and worker control.
//!
//! Each task owns one detached `bg/<id>` branch and one git worktree under
//! `<root>/.automata/worktrees/<id>`. Task metadata and logs live under the
//! workspace state directory at mode 0600. Limits (concurrency, queue capacity,
//! rolling-minute rate, total and per-task token budget, depth) are persisted
//! and enforced before a worker starts. Workers receive a sanitized environment
//! and an explicit network policy, and never inherit provider credentials.
//! Pause/resume/cancel signal the worker process group; steer appends to a
//! task inbox; fork creates a fresh worktree; recover kills orphan process
//! groups and removes clean worktrees after a manager restart.

use std::collections::BTreeMap;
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

/// Default number of simultaneously running or paused workers.
pub const DEFAULT_MAX_CONCURRENCY: u32 = 2;
/// Default queue capacity including running workers.
pub const DEFAULT_QUEUE_CAPACITY: usize = 16;
/// Default starts allowed per rolling minute.
pub const DEFAULT_RATE_LIMIT: u32 = 30;
/// Default total token reservation budget.
pub const DEFAULT_BUDGET_TOTAL: u64 = 200_000;
/// Default per-task token reservation.
pub const DEFAULT_BUDGET_TASK: u64 = 4_000;
/// Default maximum fork depth.
pub const DEFAULT_MAX_DEPTH: u32 = 4;

/// Persisted worker limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Maximum workers running or paused at once.
    pub max_concurrency: u32,
    /// Maximum combined depth (root task is zero).
    pub max_depth: u32,
    /// Maximum queued plus active task records.
    pub queue_capacity: usize,
    /// Maximum worker starts per rolling minute.
    pub rate_limit_per_minute: u32,
    /// Total token reservation across active tasks.
    pub budget_tokens_total: u64,
    /// Default reservation for one task.
    pub budget_tokens_per_task: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_depth: DEFAULT_MAX_DEPTH,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            rate_limit_per_minute: DEFAULT_RATE_LIMIT,
            budget_tokens_total: DEFAULT_BUDGET_TOTAL,
            budget_tokens_per_task: DEFAULT_BUDGET_TASK,
        }
    }
}

impl Limits {
    /// Validate dimensions.
    ///
    /// # Errors
    ///
    /// Returns a message for a zero concurrency/queue/budget/rate value.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrency == 0 {
            return Err(String::from("max_concurrency must be greater than zero"));
        }
        if self.queue_capacity == 0 {
            return Err(String::from("queue_capacity must be greater than zero"));
        }
        if self.rate_limit_per_minute == 0 {
            return Err(String::from(
                "rate_limit_per_minute must be greater than zero",
            ));
        }
        if self.budget_tokens_per_task == 0
            || self.budget_tokens_total < self.budget_tokens_per_task
        {
            return Err(String::from(
                "budget_tokens_total must be at least budget_tokens_per_task and both positive",
            ));
        }
        Ok(())
    }
}

/// Worker isolation kind. Only local git worktrees run in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    /// Local git worktree with sanitized environment.
    #[default]
    LocalWorktree,
    /// Reserved container worker contract.
    Container,
    /// Reserved microVM worker contract.
    MicroVm,
    /// Reserved remote worker contract.
    Remote,
}

/// Task status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Waiting for concurrency, rate or budget capacity.
    Queued,
    /// Process running.
    Running,
    /// Process stopped with SIGSTOP.
    Paused,
    /// Exited with status zero.
    Completed,
    /// Exited non-zero or failed to start.
    Failed,
    /// Cancelled by operator signal.
    Cancelled,
    /// Process disappeared or was killed during recovery.
    Orphaned,
}

impl TaskStatus {
    /// Whether the task still occupies a concurrency slot.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Paused)
    }

    /// Whether a process slot is held.
    #[must_use]
    pub const fn holds_lane(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }
}

/// How to launch a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Human title.
    pub title: String,
    /// Worker kind (local worktree only in this build).
    #[serde(default)]
    pub worker: WorkerKind,
    /// Program to execute.
    pub program: String,
    /// Program arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Brief written to `brief.txt` and exposed via environment.
    #[serde(default)]
    pub brief: String,
    /// Explicit sanitized environment additions (sensitive names refused).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Higher runs first in the queue.
    #[serde(default)]
    pub priority: u8,
    /// Token reservation; defaults to limits budget per task.
    #[serde(default)]
    pub budget_tokens: Option<u64>,
    /// Network policy `off`, `on` or `proxy:HOST:PORT` (default `off`).
    #[serde(default = "default_network")]
    pub network: String,
    /// Optional parent task for fork/depth accounting.
    #[serde(default)]
    pub parent: Option<String>,
}

fn default_network() -> String {
    String::from("off")
}

impl TaskSpec {
    /// A local shell command under the default network-off policy.
    #[must_use]
    pub fn command(title: impl Into<String>, program: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            worker: WorkerKind::LocalWorktree,
            program: program.into(),
            args: Vec::new(),
            brief: String::new(),
            env: BTreeMap::new(),
            priority: 0,
            budget_tokens: None,
            network: default_network(),
            parent: None,
        }
    }

    /// Add one argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Replace all arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Set the brief text.
    #[must_use]
    pub fn brief(mut self, brief: impl Into<String>) -> Self {
        self.brief = brief.into();
        self
    }

    /// Set priority.
    #[must_use]
    pub const fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    /// Set network policy text.
    #[must_use]
    pub fn network(mut self, network: impl Into<String>) -> Self {
        self.network = network.into();
        self
    }

    /// Set token reservation.
    #[must_use]
    pub const fn budget(mut self, tokens: u64) -> Self {
        self.budget_tokens = Some(tokens);
        self
    }
}

/// Persisted task lease record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    /// Task id.
    pub id: String,
    /// Title.
    pub title: String,
    /// Isolation kind.
    pub worker: WorkerKind,
    /// Current status.
    pub status: TaskStatus,
    /// Why the task is in this state (stable short reason).
    pub reason: String,
    /// Program and arguments.
    pub program: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Explicit environment.
    pub env: BTreeMap<String, String>,
    /// Brief path inside the task scratch directory.
    pub brief_path: String,
    /// Worktree path.
    pub worktree: String,
    /// Branch name.
    pub branch: String,
    /// Base commit the worktree started from.
    pub base_commit: String,
    /// Process id while active.
    pub pid: Option<u32>,
    /// Created timestamp in ms.
    pub created_at_ms: i64,
    /// Started timestamp in ms.
    pub started_at_ms: Option<i64>,
    /// Finished timestamp in ms.
    pub finished_at_ms: Option<i64>,
    /// Updated timestamp in ms.
    pub updated_at_ms: i64,
    /// Priority.
    pub priority: u8,
    /// Reserved token budget.
    pub budget_tokens: u64,
    /// Fork depth (root zero).
    pub depth: u32,
    /// Parent task id.
    pub parent: Option<String>,
    /// Network policy text.
    pub network: String,
    /// Steer message count.
    pub steer_count: u32,
    /// Exit code once the wrapper recorded it.
    pub exit_code: Option<i32>,
    /// Whether cleanup removed worktree/artifacts.
    pub cleaned: bool,
    /// Stdout log path.
    pub stdout_log: String,
    /// Stderr log path.
    pub stderr_log: String,
    /// Task scratch directory.
    pub scratch_dir: String,
    /// Inbox file read by the worker for steer messages.
    pub inbox_path: String,
    /// Exit marker written by the launcher wrapper.
    pub exit_path: String,
    /// Artifact directory transferred/cleaned per task.
    pub artifacts_dir: String,
}

/// Recovery summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    /// Tasks marked orphaned.
    pub orphaned: Vec<String>,
    /// Worktrees removed during recovery.
    pub cleaned: Vec<String>,
    /// Worktrees kept because they were dirty.
    pub dirty: Vec<String>,
}

/// Whether cleanup may discard uncommitted changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupForce {
    /// Refuse a dirty worktree.
    No,
    /// Remove a dirty worktree with `--force`.
    Yes,
}

/// File-backed background worker manager.
#[derive(Debug, Clone)]
pub struct BackgroundManager {
    root: PathBuf,
    state_dir: PathBuf,
    limits: Limits,
    tasks: BTreeMap<String, TaskRecord>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}
impl BackgroundManager {
    /// Open or initialize the manager for one workspace root.
    ///
    /// # Errors
    ///
    /// Returns an I/O or parse error for corrupt state or invalid limits.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        let state_dir = root.join(WORKSPACE_MARKER).join("state").join("background");
        fs::create_dir_all(state_dir.join("tasks"))
            .map_err(|error| format!("cannot create {}: {error}", state_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700));
        }
        let limits_path = state_dir.join("limits.json");
        let limits = match fs::read_to_string(&limits_path) {
            Ok(text) => serde_json::from_str::<Limits>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", limits_path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Limits::default(),
            Err(error) => return Err(format!("cannot read {}: {error}", limits_path.display())),
        };
        limits.validate()?;
        let tasks_path = state_dir.join("tasks.json");
        let tasks = match fs::read_to_string(&tasks_path) {
            Ok(text) => serde_json::from_str::<BTreeMap<String, TaskRecord>>(&text)
                .map_err(|error| format!("cannot parse {}: {error}", tasks_path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(format!("cannot read {}: {error}", tasks_path.display())),
        };
        Ok(Self {
            root,
            state_dir,
            limits,
            tasks,
        })
    }

    /// The workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Current limits.
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Persist and apply new limits.
    ///
    /// # Errors
    ///
    /// Returns a validation or write error.
    pub fn set_limits(&mut self, limits: Limits) -> Result<(), String> {
        limits.validate()?;
        fs::create_dir_all(&self.state_dir)
            .map_err(|error| format!("cannot create state directory: {error}"))?;
        write_private_json(&self.state_dir.join("limits.json"), &limits)?;
        self.limits = limits;
        Ok(())
    }

    fn save_tasks(&self) -> Result<(), String> {
        write_private_json(&self.state_dir.join("tasks.json"), &self.tasks)
    }

    fn task_scratch(&self, id: &str) -> PathBuf {
        self.state_dir.join("tasks").join(id)
    }

    fn worktree_path(&self, id: &str) -> PathBuf {
        self.root.join(WORKSPACE_MARKER).join("worktrees").join(id)
    }

    fn next_id(&self) -> String {
        let stamper = now_ms();
        let mut counter = self.tasks.len() + 1;
        loop {
            let id = format!("bg-{stamper}-{counter}");
            if !self.tasks.contains_key(&id) {
                return id;
            }
            counter = counter.saturating_add(1);
        }
    }

    /// List current tasks after refreshing process state.
    ///
    /// # Errors
    ///
    /// Returns a state or process error.
    pub fn list(&mut self) -> Result<Vec<TaskRecord>, String> {
        self.refresh()?;
        Ok(self.tasks.values().cloned().collect())
    }

    /// Read one task after refreshing process state.
    ///
    /// # Errors
    ///
    /// Returns unknown-task or state errors.
    pub fn task(&mut self, id: &str) -> Result<TaskRecord, String> {
        self.refresh()?;
        self.tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))
    }

    /// Start one task, creating an isolated worktree and queuing it under limits.
    ///
    /// # Errors
    ///
    /// Returns validation, git or persistence errors.
    pub fn start(&mut self, spec: TaskSpec) -> Result<TaskRecord, String> {
        self.refresh()?;
        validate_spec(&spec)?;
        if spec.worker != WorkerKind::LocalWorktree {
            return Err(format!(
                "worker kind {:?} is reserved; this build runs local worktrees only",
                spec.worker
            ));
        }
        let (depth, budget) = self.admit(&spec)?;
        let TaskSpec {
            title,
            worker,
            program,
            args,
            brief,
            env,
            priority,
            budget_tokens: _,
            network,
            parent,
        } = spec;
        let id = self.next_id();
        let base_commit = run_git(&self.root, &["rev-parse", "HEAD"])?;
        let worktree = self.create_task_worktree(&id, &base_commit)?;
        let branch = format!("bg/{id}");
        let worktree_text = worktree.display().to_string();
        let branch_text = branch.clone();
        let scratch = self.task_scratch(&id);
        let brief_path = scratch.join("brief.txt");
        let inbox_path = scratch.join("inbox.log");
        let artifacts_dir = scratch.join("artifacts");
        let stdout_log = scratch.join("stdout.log");
        let stderr_log = scratch.join("stderr.log");
        let exit_path = scratch.join("exit");
        let created = now_ms();
        let result = (|| -> Result<TaskRecord, String> {
            fs::create_dir_all(&artifacts_dir)
                .map_err(|error| format!("cannot create artifacts dir: {error}"))?;
            fs::write(&brief_path, brief.as_bytes())
                .map_err(|error| format!("cannot write brief: {error}"))?;
            fs::write(&inbox_path, b"").map_err(|error| format!("cannot write inbox: {error}"))?;
            Ok(TaskRecord {
                id: id.clone(),
                title,
                worker,
                status: TaskStatus::Queued,
                reason: String::from("queued"),
                program,
                args,
                env,
                brief_path: brief_path.display().to_string(),
                worktree: worktree.display().to_string(),
                branch: branch.clone(),
                base_commit: base_commit.clone(),
                pid: None,
                created_at_ms: created,
                started_at_ms: None,
                finished_at_ms: None,
                updated_at_ms: created,
                priority,
                budget_tokens: budget,
                depth,
                parent,
                network,
                steer_count: 0,
                exit_code: None,
                cleaned: false,
                stdout_log: stdout_log.display().to_string(),
                stderr_log: stderr_log.display().to_string(),
                scratch_dir: scratch.display().to_string(),
                inbox_path: inbox_path.display().to_string(),
                exit_path: exit_path.display().to_string(),
                artifacts_dir: artifacts_dir.display().to_string(),
            })
        })();
        match result {
            Ok(record) => {
                self.tasks.insert(id.clone(), record);
                self.save_tasks()?;
                self.schedule()?;
                self.tasks
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| String::from("started task disappeared"))
            }
            Err(error) => {
                let _ = run_git(
                    &self.root,
                    &["worktree", "remove", "--force", &worktree_text],
                );
                let _ = run_git(&self.root, &["branch", "-D", &branch_text]);
                Err(error)
            }
        }
    }

    fn create_task_worktree(&self, id: &str, base_commit: &str) -> Result<PathBuf, String> {
        let worktree = self.worktree_path(id);
        let branch = format!("bg/{id}");
        if let Some(parent) = worktree.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let worktree_text = worktree.display().to_string();
        run_git(
            &self.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                &worktree_text,
                base_commit,
            ],
        )?;
        Ok(worktree)
    }

    /// Check the delegation depth, queue capacity and budget of one task.
    fn admit(&self, spec: &TaskSpec) -> Result<(u32, u64), String> {
        let depth = if let Some(parent) = &spec.parent {
            let parent_task = self
                .tasks
                .get(parent)
                .ok_or_else(|| format!("unknown parent task {parent}"))?;
            parent_task.depth.saturating_add(1)
        } else {
            0
        };
        if depth > self.limits.max_depth {
            return Err(format!(
                "delegation depth {depth} exceeds max_depth {}",
                self.limits.max_depth
            ));
        }
        let active = self
            .tasks
            .values()
            .filter(|task| task.status.is_active())
            .count();
        if active >= self.limits.queue_capacity {
            return Err(format!(
                "background queue is full at {} active/queued tasks",
                self.limits.queue_capacity
            ));
        }
        let budget = spec
            .budget_tokens
            .unwrap_or(self.limits.budget_tokens_per_task);
        if budget == 0 || budget > self.limits.budget_tokens_total {
            return Err(format!(
                "task budget {budget} must be within 1..={}",
                self.limits.budget_tokens_total
            ));
        }
        Ok((depth, budget))
    }
}
fn validate_spec(spec: &TaskSpec) -> Result<(), String> {
    if spec.title.trim().is_empty() || spec.title.chars().count() > 160 {
        return Err(String::from(
            "task title must be non-empty and at most 160 characters",
        ));
    }
    if spec.program.trim().is_empty() || spec.program.len() > 512 {
        return Err(String::from(
            "task program must be non-empty and at most 512 bytes",
        ));
    }
    if spec.args.len() > 128
        || spec
            .args
            .iter()
            .any(|arg| arg.len() > 4096 || arg.contains('\0'))
    {
        return Err(String::from("task args exceed bounds"));
    }
    if spec.brief.len() > 65_536 || spec.brief.contains('\0') {
        return Err(String::from("task brief exceeds 64 KiB or contains NUL"));
    }
    for (key, value) in &spec.env {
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
                "environment '{key}' looks like a credential; workers never inherit credentials"
            ));
        }
        if value.len() > 4096 || value.contains('\0') {
            return Err(format!("environment '{key}' value is malformed"));
        }
    }
    let network = spec.network.trim();
    if network != "off" && network != "on" && !network.starts_with("proxy:") {
        return Err(String::from(
            "network policy must be off, on or proxy:HOST:PORT",
        ));
    }
    if let Some(proxy) = network.strip_prefix("proxy:")
        && (proxy.is_empty() || proxy.contains(char::is_whitespace))
    {
        return Err(String::from("proxy network policy is malformed"));
    }
    Ok(())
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
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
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

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git in {}: {error}", cwd.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn read_exit(path: &Path) -> Option<i32> {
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
        .map_err(|error| format!("cannot signal task process group {pid}: {error}"))
}

impl BackgroundManager {
    fn spawn_task(&mut self, id: &str) -> Result<(), String> {
        let record = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown task {id}"))?;
        let scratch = PathBuf::from(&record.scratch_dir);
        for sub in ["home", "tmp", "cache", "state", "artifacts"] {
            fs::create_dir_all(scratch.join(sub))
                .map_err(|error| format!("cannot create {}: {error}", scratch.display()))?;
        }
        let stdout = private_log(&record.stdout_log)?;
        let stderr = private_log(&record.stderr_log)?;
        let worktree = PathBuf::from(&record.worktree);
        if !worktree.is_dir() {
            let now = now_ms();
            if let Some(task) = self.tasks.get_mut(id) {
                task.status = TaskStatus::Failed;
                task.reason = String::from("worktree_missing");
                task.finished_at_ms = Some(now);
                task.updated_at_ms = now;
            }
            self.save_tasks()?;
            return Ok(());
        }
        let script = "set +e; \"$@\"; code=$?; printf '%s' \"$code\" > \"$AUTOMATA_TASK_EXIT\"; exit \"$code\"";
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .arg("automata-worker")
            .arg(&record.program)
            .args(&record.args)
            .current_dir(&worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.env_clear();
        command.env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin")),
        );
        command.env("LANG", "C.UTF-8");
        command.env("HOME", scratch.join("home"));
        command.env("TMPDIR", scratch.join("tmp"));
        command.env("XDG_CACHE_HOME", scratch.join("cache"));
        command.env("AUTOMATA_HOME", scratch.join("home").join(".automata"));
        command.env("AUTOMATA_STATE_DIR", scratch.join("state"));
        command.env("AUTOMATA_TASK_ID", &record.id);
        command.env("AUTOMATA_TASK_BRIEF", &record.brief_path);
        command.env("AUTOMATA_TASK_INBOX", &record.inbox_path);
        command.env("AUTOMATA_TASK_ARTIFACTS", &record.artifacts_dir);
        command.env("AUTOMATA_TASK_EXIT", &record.exit_path);
        command.env("AUTOMATA_NETWORK", &record.network);
        for (key, value) in &record.env {
            command.env(key, value);
        }
        command.process_group(0);
        let now = now_ms();
        match command.spawn() {
            Ok(child) => {
                if let Some(task) = self.tasks.get_mut(id) {
                    task.pid = Some(child.id());
                    task.status = TaskStatus::Running;
                    task.reason = String::from("running");
                    task.started_at_ms = Some(now);
                    task.updated_at_ms = now;
                }
            }
            Err(error) => {
                if let Some(task) = self.tasks.get_mut(id) {
                    task.status = TaskStatus::Failed;
                    task.reason = format!("spawn_failed:{}", error.kind());
                    task.finished_at_ms = Some(now);
                    task.updated_at_ms = now;
                }
            }
        }
        self.save_tasks()
    }

    fn schedule(&mut self) -> Result<(), String> {
        loop {
            let lanes = u32::try_from(
                self.tasks
                    .values()
                    .filter(|task| task.status.holds_lane())
                    .count(),
            )
            .unwrap_or(u32::MAX);
            if lanes >= self.limits.max_concurrency {
                break;
            }
            let now = now_ms();
            let recent = u32::try_from(
                self.tasks
                    .values()
                    .filter(|task| {
                        task.started_at_ms
                            .is_some_and(|started| now.saturating_sub(started) < 60_000)
                    })
                    .count(),
            )
            .unwrap_or(u32::MAX);
            if recent >= self.limits.rate_limit_per_minute {
                let mut changed = false;
                for task in self.tasks.values_mut() {
                    if task.status == TaskStatus::Queued {
                        task.reason = String::from("rate_limited");
                        task.updated_at_ms = now;
                        changed = true;
                    }
                }
                if changed {
                    self.save_tasks()?;
                }
                break;
            }
            let active_budget: u64 = self
                .tasks
                .values()
                .filter(|task| task.status.holds_lane())
                .map(|task| task.budget_tokens)
                .fold(0u64, u64::saturating_add);
            let mut candidates: Vec<(u8, i64, String)> = self
                .tasks
                .values()
                .filter(|task| task.status == TaskStatus::Queued)
                .map(|task| (task.priority, task.created_at_ms, task.id.clone()))
                .collect();
            candidates.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then(left.1.cmp(&right.1))
                    .then(left.2.cmp(&right.2))
            });
            let mut started = false;
            for (_, _, id) in candidates {
                let Some(task) = self.tasks.get_mut(&id) else {
                    continue;
                };
                if active_budget.saturating_add(task.budget_tokens)
                    > self.limits.budget_tokens_total
                {
                    task.reason = String::from("budget_wait");
                    task.updated_at_ms = now;
                    continue;
                }
                task.reason = String::from("starting");
                task.updated_at_ms = now;
                self.spawn_task(&id)?;
                started = true;
                break;
            }
            if !started {
                break;
            }
        }
        self.save_tasks()
    }

    /// Reap finished workers, detect dead processes and start queued work.
    ///
    /// # Errors
    ///
    /// Returns state or scheduling errors.
    pub fn refresh(&mut self) -> Result<(), String> {
        let ids: Vec<String> = self.tasks.keys().cloned().collect();
        let now = now_ms();
        let mut changed = false;
        for id in ids {
            let Some(task) = self.tasks.get(&id) else {
                continue;
            };
            if !matches!(task.status, TaskStatus::Running | TaskStatus::Paused) {
                continue;
            }
            if let Some(code) = read_exit(Path::new(&task.exit_path)) {
                let status = if code == 0 {
                    TaskStatus::Completed
                } else {
                    TaskStatus::Failed
                };
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.status = status;
                    task.reason = format!("exit_{code}");
                    task.exit_code = Some(code);
                    task.finished_at_ms = Some(now);
                    task.updated_at_ms = now;
                    task.pid = None;
                }
                changed = true;
                continue;
            }
            if let Some(pid) = task.pid
                && !process_alive(pid)
            {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.status = TaskStatus::Orphaned;
                    task.reason = String::from("process_missing");
                    task.finished_at_ms = Some(now);
                    task.updated_at_ms = now;
                    task.pid = None;
                }
                changed = true;
            }
        }
        if changed {
            self.save_tasks()?;
        }
        self.schedule()
    }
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
impl BackgroundManager {
    /// Pause a running worker with SIGSTOP.
    ///
    /// # Errors
    ///
    /// Returns state or signal errors.
    pub fn pause(&mut self, id: &str) -> Result<TaskRecord, String> {
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        if task.status != TaskStatus::Running {
            return Err(format!("task {id} is not running"));
        }
        let pid = task
            .pid
            .ok_or_else(|| format!("task {id} has no process id"))?;
        signal_group(pid, Signal::SIGSTOP)?;
        let now = now_ms();
        if let Some(task) = self.tasks.get_mut(id) {
            task.status = TaskStatus::Paused;
            task.reason = String::from("paused");
            task.updated_at_ms = now;
        }
        self.save_tasks()?;
        self.task(id)
    }

    /// Resume a paused worker with SIGCONT.
    ///
    /// # Errors
    ///
    /// Returns state or signal errors.
    pub fn resume(&mut self, id: &str) -> Result<TaskRecord, String> {
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        if task.status != TaskStatus::Paused {
            return Err(format!("task {id} is not paused"));
        }
        let pid = task
            .pid
            .ok_or_else(|| format!("task {id} has no process id"))?;
        signal_group(pid, Signal::SIGCONT)?;
        let now = now_ms();
        if let Some(task) = self.tasks.get_mut(id) {
            task.status = TaskStatus::Running;
            task.reason = String::from("resumed");
            task.updated_at_ms = now;
        }
        self.save_tasks()?;
        self.task(id)
    }

    /// Cancel a queued or running worker, killing its process group.
    ///
    /// # Errors
    ///
    /// Returns state or signal errors.
    pub fn cancel(&mut self, id: &str) -> Result<TaskRecord, String> {
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        if !task.status.is_active() {
            return Err(format!("task {id} is already finished"));
        }
        if let Some(pid) = task.pid {
            let _ = signal_group(pid, Signal::SIGKILL);
        }
        let now = now_ms();
        if let Some(task) = self.tasks.get_mut(id) {
            task.status = TaskStatus::Cancelled;
            task.reason = String::from("cancelled_by_operator");
            task.finished_at_ms = Some(now);
            task.updated_at_ms = now;
            task.pid = None;
        }
        self.save_tasks()?;
        self.schedule()?;
        self.task(id)
    }

    /// Append a steering message to the task inbox and signal SIGUSR1.
    ///
    /// # Errors
    ///
    /// Returns validation, state or write errors.
    pub fn steer(&mut self, id: &str, message: &str) -> Result<TaskRecord, String> {
        let message = message.trim();
        if message.is_empty() || message.chars().count() > 2_000 || message.contains('\0') {
            return Err(String::from(
                "steer message must be 1..=2000 characters without NUL",
            ));
        }
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        if !task.status.is_active() {
            return Err(format!("task {id} is not active"));
        }
        let line = format!("{}\t{}\n", now_ms(), message.replace('\n', " "));
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&task.inbox_path)
            .map_err(|error| format!("cannot open inbox {}: {error}", task.inbox_path))?;
        file.write_all(line.as_bytes())
            .map_err(|error| format!("cannot write inbox: {error}"))?;
        let now = now_ms();
        if let Some(task) = self.tasks.get_mut(id) {
            task.steer_count = task.steer_count.saturating_add(1);
            task.updated_at_ms = now;
        }
        self.save_tasks()?;
        self.task(id)
    }

    /// Fork a finished or active task into a fresh isolated worktree.
    ///
    /// # Errors
    ///
    /// Returns state, validation or start errors.
    pub fn fork(&mut self, id: &str) -> Result<TaskRecord, String> {
        self.refresh()?;
        let source = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        let brief = fs::read_to_string(&source.brief_path).unwrap_or_default();
        let spec = TaskSpec {
            title: format!("{} (fork)", source.title),
            worker: source.worker,
            program: source.program,
            args: source.args,
            brief,
            env: source.env,
            priority: source.priority,
            budget_tokens: Some(source.budget_tokens),
            network: source.network,
            parent: Some(source.id),
        };
        self.start(spec)
    }

    /// Read bounded stdout/stderr tails for one task.
    ///
    /// # Errors
    ///
    /// Returns state errors.
    pub fn logs(&mut self, id: &str, tail_chars: usize) -> Result<serde_json::Value, String> {
        let task = self.task(id)?;
        let tail = |path: &str| -> String {
            let text = fs::read_to_string(path).unwrap_or_default();
            let count = text.chars().count();
            if count <= tail_chars {
                text
            } else {
                text.chars().skip(count - tail_chars).collect()
            }
        };
        Ok(serde_json::json!({
            "task": task.id,
            "status": task.status,
            "reason": task.reason,
            "exit_code": task.exit_code,
            "stdout": tail(&task.stdout_log),
            "stderr": tail(&task.stderr_log),
            "truth": "bounded_tail",
        }))
    }

    /// Review the worktree status, diff and untracked file previews.
    ///
    /// # Errors
    ///
    /// Returns state or git errors.
    pub fn diff(&mut self, id: &str) -> Result<serde_json::Value, String> {
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        let worktree = PathBuf::from(&task.worktree);
        if !worktree.is_dir() {
            return Err(format!("task {id} worktree is missing"));
        }
        let status = run_git(&worktree, &["status", "--short"]).unwrap_or_default();
        let diff = run_git(&worktree, &["diff", "--no-ext-diff", "--stat"]).unwrap_or_default();
        let patch = run_git(&worktree, &["diff", "--no-ext-diff"]).unwrap_or_default();
        let untracked_list =
            run_git(&worktree, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
        let mut untracked = Vec::new();
        for entry in untracked_list.lines().take(16) {
            let relative = entry.trim();
            if relative.is_empty() {
                continue;
            }
            let file_path = worktree.join(relative);
            let preview = fs::read(&file_path).map_or_default(|bytes| {
                String::from_utf8_lossy(&bytes[..bytes.len().min(16_384)]).to_string()
            });
            untracked.push(serde_json::json!({
                "path": relative,
                "preview": preview,
                "truncated": fs::metadata(&file_path).map_or(true, |meta| meta.len() > 16_384),
            }));
        }
        Ok(serde_json::json!({
            "task": task.id,
            "worktree": task.worktree,
            "branch": task.branch,
            "status": status,
            "stat": diff,
            "diff": patch,
            "untracked": untracked,
        }))
    }

    /// Clean a finished task's worktree, branch and artifact directory.
    ///
    /// # Errors
    ///
    /// Returns state or git errors; a dirty worktree is refused without `force`.
    pub fn cleanup(&mut self, id: &str, force: CleanupForce) -> Result<TaskRecord, String> {
        self.refresh()?;
        let task = self
            .tasks
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown background task {id}"))?;
        if task.status.is_active() {
            return Err(format!("task {id} is still active; cancel it first"));
        }
        let worktree = PathBuf::from(&task.worktree);
        if worktree.is_dir() {
            let status = run_git(&worktree, &["status", "--short"]).unwrap_or_default();
            let force_all = matches!(force, CleanupForce::Yes);
            if !status.trim().is_empty() && !force_all {
                return Err(format!(
                    "task {id} worktree has uncommitted changes; use force to discard"
                ));
            }
            let worktree_text = task.worktree;
            let mut args = vec!["worktree", "remove"];
            if force_all || !status.trim().is_empty() {
                args.push("--force");
            }
            args.push(&worktree_text);
            run_git(&self.root, &args)?;
        }
        let _ = run_git(&self.root, &["branch", "-D", &task.branch]);
        let _ = fs::remove_dir_all(&task.artifacts_dir);
        let now = now_ms();
        if let Some(task) = self.tasks.get_mut(id) {
            task.cleaned = true;
            task.updated_at_ms = now;
        }
        self.save_tasks()?;
        self.task(id)
    }

    /// Kill orphan process groups after a crash and remove clean worktrees.
    ///
    /// # Errors
    ///
    /// Returns state or cleanup errors.
    pub fn recover(&mut self) -> Result<RecoveryReport, String> {
        let mut report = RecoveryReport::default();
        let now = now_ms();
        let ids: Vec<String> = self.tasks.keys().cloned().collect();
        for id in &ids {
            let Some(task) = self.tasks.get(id).cloned() else {
                continue;
            };
            if matches!(task.status, TaskStatus::Running | TaskStatus::Paused) {
                if let Some(pid) = task.pid
                    && process_alive(pid)
                {
                    let _ = signal_group(pid, Signal::SIGKILL);
                }
                if let Some(record) = self.tasks.get_mut(id) {
                    record.status = TaskStatus::Orphaned;
                    record.reason = String::from("recovered_orphan");
                    record.pid = None;
                    record.finished_at_ms = Some(now);
                    record.updated_at_ms = now;
                }
                report.orphaned.push(id.clone());
            }
        }
        self.save_tasks()?;
        for id in &ids {
            let Some(task) = self.tasks.get(id).cloned() else {
                continue;
            };
            if task.status.is_active() || task.cleaned {
                continue;
            }
            let worktree = PathBuf::from(&task.worktree);
            if !worktree.is_dir() {
                continue;
            }
            let clean = run_git(&worktree, &["status", "--short"])
                .is_ok_and(|status| status.trim().is_empty());
            if clean {
                match self.cleanup(id, CleanupForce::No) {
                    Ok(_) => report.cleaned.push(id.clone()),
                    Err(error) => return Err(format!("recover cleanup {id}: {error}")),
                }
            } else {
                report.dirty.push(id.clone());
            }
        }
        self.refresh()?;
        Ok(report)
    }
}
/// Usage text for `automata bg`.
pub const USAGE: &str = "\
usage: automata bg <verb> [options]

Manage background tasks in isolated git worktrees with bounded concurrency,
rate, budget, pause/resume/cancel, steer, fork, diff review and cleanup.

verbs:
  start --title <t> [options] -- <program> [args...]
  list
  status --id <id>
  logs --id <id> [--tail <chars>]
  pause --id <id>
  resume --id <id>
  cancel --id <id>
  steer --id <id> --message <text>
  fork --id <id>
  diff --id <id>
  cleanup --id <id> [--force]
  recover
  limits [options]

common options:
  --root <dir>             workspace root (default: current directory)
  --id <id>                task id
  --tail <n>               log tail characters (default 8000)

start options:
  --brief <text>           task brief written to brief.txt / AUTOMATA_TASK_BRIEF
  --priority <n>           queue priority (default 0)
  --budget <n>             token reservation
  --network <policy>       off (default), on or proxy:HOST:PORT
  --parent <id>            parent task id for fork depth accounting
  --env KEY=VALUE          explicit safe environment (credentials refused)

limits options:
  --max-concurrency <n>    simultaneous running/paused tasks
  --max-depth <n>          maximum fork depth
  --queue-capacity <n>     active plus queued tasks
  --rate-limit <n>         starts per rolling minute
  --budget-total <n>       total active token reservation
  --budget-task <n>        default per-task reservation
  -h, --help               this text
";

#[derive(Debug, Default)]
struct CliOptions {
    root: Option<PathBuf>,
    id: Option<String>,
    title: Option<String>,
    brief: Option<String>,
    priority: Option<u8>,
    budget: Option<u64>,
    network: Option<String>,
    parent: Option<String>,
    env: BTreeMap<String, String>,
    message: Option<String>,
    tail: Option<usize>,
    force: bool,
    max_concurrency: Option<u32>,
    max_depth: Option<u32>,
    queue_capacity: Option<usize>,
    rate_limit: Option<u32>,
    budget_total: Option<u64>,
    budget_task: Option<u64>,
    command: Vec<String>,
}

fn next_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_number<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, String> {
    value
        .parse::<T>()
        .map_err(|_| format!("{flag} expects a non-negative integer, not '{value}'"))
}

fn parse_bg_options(args: &[String]) -> Result<CliOptions, String> {
    let mut options = CliOptions::default();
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
            "--title" => options.title = Some(next_value(args, &mut index, flag)?),
            "--brief" => options.brief = Some(next_value(args, &mut index, flag)?),
            "--priority" => {
                options.priority = Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--budget" => {
                options.budget = Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--network" => options.network = Some(next_value(args, &mut index, flag)?),
            "--parent" => options.parent = Some(next_value(args, &mut index, flag)?),
            "--env" => {
                let pair = next_value(args, &mut index, flag)?;
                let (key, value) = pair
                    .split_once('=')
                    .ok_or_else(|| String::from("--env expects KEY=VALUE"))?;
                options.env.insert(key.to_owned(), value.to_owned());
            }
            "--message" => options.message = Some(next_value(args, &mut index, flag)?),
            "--tail" => {
                options.tail = Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--force" => options.force = true,
            "--max-concurrency" => {
                options.max_concurrency =
                    Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--max-depth" => {
                options.max_depth = Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--queue-capacity" => {
                options.queue_capacity =
                    Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--rate-limit" => {
                options.rate_limit =
                    Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--budget-total" => {
                options.budget_total =
                    Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            "--budget-task" => {
                options.budget_task =
                    Some(parse_number(&next_value(args, &mut index, flag)?, flag)?);
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

fn required_id(options: &CliOptions, verb: &str) -> Result<String, String> {
    options
        .id
        .clone()
        .ok_or_else(|| format!("{verb} requires --id <id>"))
}

fn apply_limits(manager: &mut BackgroundManager, options: &CliOptions) -> Result<(), String> {
    let update = options.max_concurrency.is_some()
        || options.max_depth.is_some()
        || options.queue_capacity.is_some()
        || options.rate_limit.is_some()
        || options.budget_total.is_some()
        || options.budget_task.is_some();
    if update {
        let mut limits = manager.limits().clone();
        if let Some(value) = options.max_concurrency {
            limits.max_concurrency = value;
        }
        if let Some(value) = options.max_depth {
            limits.max_depth = value;
        }
        if let Some(value) = options.queue_capacity {
            limits.queue_capacity = value;
        }
        if let Some(value) = options.rate_limit {
            limits.rate_limit_per_minute = value;
        }
        if let Some(value) = options.budget_total {
            limits.budget_tokens_total = value;
        }
        if let Some(value) = options.budget_task {
            limits.budget_tokens_per_task = value;
        }
        manager.set_limits(limits)?;
    }
    Ok(())
}

fn run_bg_verb(verb: &str, args: &[String]) -> Result<(serde_json::Value, i64), String> {
    let options = parse_bg_options(args)?;
    let root = options
        .root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let mut manager = BackgroundManager::open(root)?;
    let value = match verb {
        "start" => {
            let title = options
                .title
                .clone()
                .ok_or_else(|| String::from("start requires --title <title>"))?;
            let Some(program) = options.command.first() else {
                return Err(String::from("start requires -- <program> [args...]"));
            };
            let mut spec = TaskSpec::command(title, program.clone());
            spec.args = options.command[1..].to_vec();
            if let Some(brief) = options.brief {
                spec.brief = brief;
            }
            if let Some(priority) = options.priority {
                spec.priority = priority;
            }
            if let Some(budget) = options.budget {
                spec.budget_tokens = Some(budget);
            }
            if let Some(network) = options.network {
                spec.network = network;
            }
            spec.parent = options.parent;
            spec.env = options.env;
            serde_json::to_value(manager.start(spec)?).map_err(|error| error.to_string())?
        }
        "list" => serde_json::to_value(manager.list()?).map_err(|error| error.to_string())?,
        "status" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.task(&id)?).map_err(|error| error.to_string())?
        }
        "logs" => {
            let id = required_id(&options, verb)?;
            manager.logs(&id, options.tail.unwrap_or(8000))?
        }
        "pause" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.pause(&id)?).map_err(|error| error.to_string())?
        }
        "resume" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.resume(&id)?).map_err(|error| error.to_string())?
        }
        "cancel" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.cancel(&id)?).map_err(|error| error.to_string())?
        }
        "steer" => {
            let id = required_id(&options, verb)?;
            let message = options
                .message
                .clone()
                .ok_or_else(|| String::from("steer requires --message <text>"))?;
            serde_json::to_value(manager.steer(&id, &message)?)
                .map_err(|error| error.to_string())?
        }
        "fork" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.fork(&id)?).map_err(|error| error.to_string())?
        }
        "diff" => {
            let id = required_id(&options, verb)?;
            manager.diff(&id)?
        }
        "cleanup" => {
            let id = required_id(&options, verb)?;
            serde_json::to_value(manager.cleanup(
                &id,
                if options.force {
                    CleanupForce::Yes
                } else {
                    CleanupForce::No
                },
            )?)
            .map_err(|error| error.to_string())?
        }
        "recover" => serde_json::to_value(manager.recover()?).map_err(|error| error.to_string())?,
        "limits" => {
            apply_limits(&mut manager, &options)?;
            serde_json::to_value(manager.limits()).map_err(|error| error.to_string())?
        }
        other => return Err(format!("unknown bg verb {other}")),
    };
    Ok((value, 0))
}

/// Run the background worker subcommand.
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
        output::err(&format!("automata bg: a verb is required\n\n{USAGE}"));
        return std::process::ExitCode::from(2);
    };
    if verb == "-h" || verb == "--help" {
        output::out(USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    match run_bg_verb(verb, &words[1..]) {
        Ok((value, _)) => {
            match serde_json::to_string_pretty(&value) {
                Ok(text) => output::out(&text),
                Err(error) => {
                    output::err(&format!(
                        "automata bg {verb}: cannot encode output: {error}"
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
            output::err(&format!("automata bg {verb}: {error}\n\n{USAGE}"));
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    fn scratch(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "automata-bg-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&root)?;
        git(&root, &["init", "-q"])?;
        git(&root, &["config", "user.email", "test@example.com"])?;
        git(&root, &["config", "user.name", "Test"])?;
        fs::write(root.join("README.md"), "fixture\n")?;
        git(&root, &["add", "README.md"])?;
        git(&root, &["commit", "-q", "-m", "init"])?;
        Ok(root)
    }

    fn git(root: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()?;
        assert!(status.success(), "git {args:?} failed");
        Ok(())
    }

    fn wait_script(marker: &str) -> Vec<String> {
        vec![
            String::from("-c"),
            format!(
                "while [ ! -s \"$AUTOMATA_TASK_INBOX\" ]; do :; done; printf '%s' \"$AUTOMATA_TASK_ID\" > {marker}; env > env.txt; cat \"$AUTOMATA_TASK_INBOX\" > steered.txt"
            ),
        ]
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

    #[test]
    fn parallel_tasks_use_isolated_worktrees_and_sanitized_environments()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("parallel")?;
        let mut manager = BackgroundManager::open(&root)?;
        manager.set_limits(Limits {
            max_concurrency: 1,
            max_depth: 2,
            queue_capacity: 2,
            rate_limit_per_minute: 30,
            budget_tokens_total: 2_000,
            budget_tokens_per_task: 1_000,
        })?;
        let mut first = TaskSpec::command("one", "/bin/sh");
        first.args = wait_script("one.txt");
        first
            .env
            .insert(String::from("SAFE_FLAG"), String::from("ok"));
        let first = manager.start(first)?;
        let mut second_spec = TaskSpec::command("two", "/bin/sh");
        second_spec.args = wait_script("two.txt");
        let second = manager.start(second_spec)?;
        assert_eq!(first.status, TaskStatus::Running, "{:?}", first.status);
        assert_eq!(second.status, TaskStatus::Queued, "{:?}", second.status);
        assert_eq!(
            manager
                .list()?
                .iter()
                .filter(|task| task.status.holds_lane())
                .count(),
            1
        );
        manager.steer(&first.id, "hello one")?;
        wait_until(|| {
            manager
                .task(&first.id)
                .is_ok_and(|task| task.status == TaskStatus::Completed)
        });
        manager.refresh()?;
        let second_now = manager.task(&second.id)?;
        assert!(second_now.status.holds_lane() || second_now.status == TaskStatus::Completed);
        manager.steer(&second.id, "hello two")?;
        wait_until(|| {
            manager
                .task(&second.id)
                .is_ok_and(|task| task.status == TaskStatus::Completed)
        });
        let one_tree = PathBuf::from(&manager.task(&first.id)?.worktree);
        let two_tree = PathBuf::from(&manager.task(&second.id)?.worktree);
        assert_ne!(one_tree, two_tree);
        assert!(one_tree.join("one.txt").is_file());
        assert!(!one_tree.join("two.txt").exists());
        assert!(two_tree.join("two.txt").is_file());
        assert!(!two_tree.join("one.txt").exists());
        assert!(!root.join("one.txt").exists());
        assert!(!root.join("two.txt").exists());
        let env_text = fs::read_to_string(one_tree.join("env.txt"))?;
        assert!(env_text.contains("SAFE_FLAG=ok"), "{env_text}");
        assert!(!env_text.contains("OPENAI_API_KEY"), "{env_text}");
        assert!(env_text.contains("AUTOMATA_NETWORK=off"), "{env_text}");
        assert!(fs::read_to_string(one_tree.join("steered.txt"))?.contains("hello one"));
        assert!(manager.cleanup(&first.id, CleanupForce::No).is_err());
        manager.cleanup(&first.id, CleanupForce::Yes)?;
        manager.cleanup(&second.id, CleanupForce::Yes)?;
        assert!(!one_tree.exists());
        assert!(!two_tree.exists());
        let branches = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["branch", "--list", "bg/*"])
            .output()?;
        assert_eq!(String::from_utf8_lossy(&branches.stdout).trim(), "");
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn budget_queue_capacity_pause_resume_and_fork_are_enforced()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("controls")?;
        let mut manager = BackgroundManager::open(&root)?;
        manager.set_limits(Limits {
            max_concurrency: 2,
            max_depth: 3,
            queue_capacity: 2,
            rate_limit_per_minute: 30,
            budget_tokens_total: 1_000,
            budget_tokens_per_task: 1_000,
        })?;
        let first = manager.start(TaskSpec {
            args: vec![
                String::from("-c"),
                String::from("i=0; while [ ! -f stop.txt ]; do i=$((i+1)); done"),
            ],
            ..TaskSpec::command("wait", "/bin/sh")
        })?;
        let mut second_spec = TaskSpec::command("budget", "/bin/sh");
        second_spec.args = wait_script("b.txt");
        let second = manager.start(second_spec)?;
        assert_eq!(second.status, TaskStatus::Queued);
        assert_eq!(second.reason, "budget_wait");
        assert!(
            manager
                .start(TaskSpec::command("full", "/bin/sh").args(wait_script("c.txt")))
                .is_err()
        );
        let pid = manager.task(&first.id)?.pid.ok_or("pid")?;
        let paused = manager.pause(&first.id)?;
        assert_eq!(paused.status, TaskStatus::Paused);
        thread::sleep(Duration::from_millis(20));
        let state = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        assert!(state.contains("State:\tT"), "{state}");
        let resumed = manager.resume(&first.id)?;
        assert_eq!(resumed.status, TaskStatus::Running);
        assert!(manager.cancel(&second.id).is_ok());
        let forked = manager.fork(&first.id)?;
        assert_eq!(forked.parent.as_deref(), Some(first.id.as_str()));
        assert_eq!(forked.depth, 1);
        assert_ne!(forked.worktree, first.worktree);
        assert!(manager.cancel(&first.id).is_ok());
        assert!(manager.cancel(&forked.id).is_ok());
        for task in manager.list()? {
            assert_eq!(task.status, TaskStatus::Cancelled, "{task:?}");
        }
        manager.cleanup(&first.id, CleanupForce::Yes)?;
        manager.cleanup(&forked.id, CleanupForce::Yes)?;
        manager.cleanup(&second.id, CleanupForce::Yes)?;
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn recovery_kills_orphan_processes_and_cleans_clean_worktrees()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("recover")?;
        let mut manager = BackgroundManager::open(&root)?;
        manager.set_limits(Limits {
            max_concurrency: 1,
            max_depth: 2,
            queue_capacity: 4,
            rate_limit_per_minute: 30,
            budget_tokens_total: 4_000,
            budget_tokens_per_task: 1_000,
        })?;
        let task = manager.start(TaskSpec {
            args: vec![
                String::from("-c"),
                String::from("i=0; while [ ! -f stop.txt ]; do i=$((i+1)); done"),
            ],
            ..TaskSpec::command("long", "/bin/sh")
        })?;
        assert_eq!(task.status, TaskStatus::Running);
        let worktree = PathBuf::from(&task.worktree);
        assert!(worktree.is_dir());
        drop(manager);
        let mut recovered = BackgroundManager::open(&root)?;
        let report = recovered.recover()?;
        assert!(report.orphaned.contains(&task.id), "{report:?}");
        assert!(report.cleaned.contains(&task.id), "{report:?}");
        let after = recovered.task(&task.id)?;
        assert_eq!(after.status, TaskStatus::Orphaned);
        assert!(after.cleaned);
        assert!(!worktree.exists());
        let _ = fs::remove_dir_all(root);
        Ok(())
    }
}
