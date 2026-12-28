//! Durable per-session event logs for the daemon.
//!
//! Every session gets `<root>/.automata/sessions/<session>/events.sqlite` in the
//! same layout `automata run`, `automata replay` and `automata-session` use. The daemon writes
//! the payloads it knows how to project (`session.created`, prompts, tool
//! calls, permission questions/answers and recorded errors); `replay` reads
//! the log back and folds it twice through the shared store. A restarted
//! daemon scans these logs and recreates the session rows so `session.list`,
//! `session.resume` and `session.prompt` continue the same session ids.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use automata_agent::Clock;
use automata_core::{RunId, SessionId};
use automata_events::{Actor, EventDraft, Payload, Seq, Timestamp};
use automata_proto::error::Refusal;
use automata_proto::event::{EventEnvelope, PendingEvent};
use automata_proto::serde_json::{self, Value, json};
use automata_proto::server::{EventRecorder, Publisher};
use automata_provider::{Content, Conversation, Message, Part, Role, ToolCall};
use automata_store::Store;

struct OpenLog {
    store: Store,
    last: Option<Seq>,
    opened_runs: BTreeSet<RunId>,
}

/// One log per session, opened lazily from disk and shared by the daemon.
pub struct SessionEventLogs {
    root: PathBuf,
    logs: Mutex<BTreeMap<SessionId, OpenLog>>,
}

impl std::fmt::Debug for SessionEventLogs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionEventLogs")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl SessionEventLogs {
    /// Logs rooted at `root`; an empty root disables persistence.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            logs: Mutex::new(BTreeMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        !self.root.as_os_str().is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, OpenLog>> {
        self.logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn path(&self, session: SessionId) -> PathBuf {
        automata_cli::replay::log_path(&self.root, &session.to_string())
    }

    /// Path of the durable prompt queue beside a session's event log, when
    /// durable session storage is enabled.
    #[must_use]
    pub fn queue_path(&self, session: SessionId) -> Option<PathBuf> {
        if !self.enabled() {
            return None;
        }
        self.path(session)
            .parent()
            .map(|parent| parent.join("prompt-queue.json"))
    }

    /// Path of the durable rewind marker beside a session's event log.
    #[must_use]
    pub fn rewind_path(&self, session: SessionId) -> Option<PathBuf> {
        if !self.enabled() {
            return None;
        }
        self.path(session)
            .parent()
            .map(|parent| parent.join("rewind.json"))
    }

    fn open_store(&self, session: SessionId) -> Result<OpenLog, String> {
        let path = self.path(session);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let store = Store::open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        let last = store
            .head()
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        Ok(OpenLog {
            store,
            last,
            opened_runs: BTreeSet::new(),
        })
    }

    fn append(log: &mut OpenLog, ts_ms: i64, actor: Actor, payload: Payload) -> Result<(), String> {
        let mut draft = EventDraft::new(Timestamp::from_millis(ts_ms), actor, payload);
        if let Some(last) = log.last {
            draft = draft.caused_by(last);
        }
        match log.store.append(&draft) {
            Ok(receipt) => {
                log.last = Some(receipt.seq);
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Create a session's event log with its `session.created` root event.
    pub fn create_session(
        &self,
        session: SessionId,
        title: &str,
        ts_ms: i64,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        let mut logs = self.lock();
        if let Some(existing) = logs.get_mut(&session)
            && existing.last.is_some()
        {
            return Ok(());
        }
        let mut log = self.open_store(session)?;
        if log.last.is_none() {
            Self::append(
                &mut log,
                ts_ms,
                Actor::User,
                Payload::SessionCreated {
                    session,
                    title: if title.is_empty() {
                        "Untitled session"
                    } else {
                        title
                    }
                    .to_owned(),
                },
            )?;
        }
        logs.insert(session, log);
        Ok(())
    }

    fn ensure_run(
        log: &mut OpenLog,
        session: SessionId,
        run: RunId,
        ts_ms: i64,
    ) -> Result<(), String> {
        if log.opened_runs.contains(&run) {
            return Ok(());
        }
        Self::append(
            log,
            ts_ms,
            Actor::User,
            Payload::PromptSubmitted {
                session,
                run,
                text: String::from("(continued run)"),
            },
        )?;
        log.opened_runs.insert(run);
        Ok(())
    }

    /// Record one protocol event the event store has a payload for.
    pub fn record(
        &self,
        session: SessionId,
        fallback_run: RunId,
        kind: &str,
        data: &Value,
        ts_ms: i64,
    ) {
        if !self.enabled() {
            return;
        }
        let run = data
            .get("run")
            .and_then(Value::as_str)
            .and_then(|text| text.parse::<RunId>().ok())
            .unwrap_or(fallback_run);
        let mapped = match kind {
            "prompt.submitted" => Some((
                Actor::User,
                Payload::PromptSubmitted {
                    session,
                    run,
                    text: data
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                },
                true,
            )),
            "tool_call.started" => {
                let tool = data
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                Some((
                    Actor::Tool { tool: tool.clone() },
                    Payload::ToolCallStarted {
                        run,
                        tool,
                        arguments: data
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    },
                    false,
                ))
            }
            "tool_call.finished" => {
                let tool = data
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                Some((
                    Actor::Tool { tool: tool.clone() },
                    Payload::ToolCallFinished {
                        run,
                        tool,
                        ok: data.get("ok").and_then(Value::as_bool).unwrap_or(false),
                        summary: data
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    },
                    false,
                ))
            }
            "permission.asked" => {
                let tool = data
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("permission")
                    .to_owned();
                Some((
                    Actor::Daemon,
                    Payload::PermissionAsked {
                        session,
                        run,
                        tool,
                        reason: data
                            .get("resource")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    },
                    false,
                ))
            }
            "permission.answered" => Some((
                Actor::User,
                Payload::PermissionAnswered {
                    session,
                    run,
                    tool: data
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("permission")
                        .to_owned(),
                    allowed: data
                        .get("allowed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
                false,
            )),
            "error.recorded" => Some((
                Actor::Daemon,
                Payload::ErrorRecorded {
                    session,
                    run: Some(run),
                    code: data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("error.recorded")
                        .to_owned(),
                    message: data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                },
                false,
            )),
            _ => None,
        };
        let Some((actor, payload, opens_run)) = mapped else {
            return;
        };
        let mut logs = self.lock();
        if !logs.contains_key(&session) {
            match self.open_store(session) {
                Ok(log) => {
                    logs.insert(session, log);
                }
                Err(error) => {
                    eprintln!("automatad: event log for {session}: {error}");
                    return;
                }
            }
        }
        let Some(log) = logs.get_mut(&session) else {
            return;
        };
        if opens_run {
            log.opened_runs.insert(run);
        } else if let Err(error) = Self::ensure_run(log, session, run, ts_ms) {
            eprintln!("automatad: event log for {session}: {error}");
            return;
        }
        if let Err(error) = Self::append(log, ts_ms, actor, payload) {
            eprintln!("automatad: event log for {session}: {error}");
        }
    }

    /// Ensure an empty session log has its `session.created` root, then append
    /// one daemon fact with the given actor.
    fn append_fact(
        &self,
        session: SessionId,
        ts_ms: i64,
        title: &str,
        actor: Actor,
        payload: Payload,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        let mut logs = self.lock();
        if !logs.contains_key(&session) {
            let log = self.open_store(session)?;
            logs.insert(session, log);
        }
        let Some(log) = logs.get_mut(&session) else {
            return Err(String::from("the session log could not be opened"));
        };
        if log.last.is_none() {
            Self::append(
                log,
                ts_ms,
                Actor::User,
                Payload::SessionCreated {
                    session,
                    title: title.to_owned(),
                },
            )?;
        }
        Self::append(log, ts_ms, actor, payload)
    }

    /// Record one conversation snapshot after a turn.
    pub fn record_conversation(&self, session: SessionId, run: RunId, messages: &str, ts_ms: i64) {
        if !self.enabled() {
            return;
        }
        let result = (|| -> Result<(), String> {
            let mut logs = self.lock();
            if !logs.contains_key(&session) {
                let log = self.open_store(session)?;
                logs.insert(session, log);
            }
            let log = logs
                .get_mut(&session)
                .ok_or_else(|| String::from("the session log could not be opened"))?;
            if log.last.is_none() {
                Self::append(
                    log,
                    ts_ms,
                    Actor::User,
                    Payload::SessionCreated {
                        session,
                        title: String::from("Restored session"),
                    },
                )?;
            }
            Self::ensure_run(log, session, run, ts_ms)?;
            Self::append(
                log,
                ts_ms,
                Actor::System,
                Payload::ConversationSaved {
                    session,
                    run,
                    messages: messages.to_owned(),
                },
            )
        })();
        if let Err(error) = result {
            eprintln!("automatad: conversation log for {session}: {error}");
        }
    }

    /// Record a kernel namespace snapshot identity after a turn.
    pub fn record_kernel_snapshot(
        &self,
        session: SessionId,
        run: RunId,
        path: &str,
        identity: &str,
        ts_ms: i64,
    ) {
        if !self.enabled() {
            return;
        }
        let result = (|| -> Result<(), String> {
            let mut logs = self.lock();
            if !logs.contains_key(&session) {
                let log = self.open_store(session)?;
                logs.insert(session, log);
            }
            let log = logs
                .get_mut(&session)
                .ok_or_else(|| String::from("the session log could not be opened"))?;
            if log.last.is_none() {
                Self::append(
                    log,
                    ts_ms,
                    Actor::User,
                    Payload::SessionCreated {
                        session,
                        title: String::from("Restored session"),
                    },
                )?;
            }
            Self::ensure_run(log, session, run, ts_ms)?;
            Self::append(
                log,
                ts_ms,
                Actor::Daemon,
                Payload::KernelSnapshot {
                    session,
                    run,
                    path: path.to_owned(),
                    identity: identity.to_owned(),
                },
            )
        })();
        if let Err(error) = result {
            eprintln!("automatad: snapshot log for {session}: {error}");
        }
    }

    /// Record one exact protocol envelope for event-hub backlog reconstruction.
    ///
    /// The envelope's original hub cursor travels in the payload, so a new hub
    /// can seed its log with the same sequence numbers after a restart.
    pub fn record_protocol(&self, envelope: &EventEnvelope, ts_ms: i64) {
        if !self.enabled() {
            return;
        }
        let Some(session) = envelope.session else {
            return;
        };
        let data = serde_json::to_string(&envelope.data).unwrap_or_else(|_| String::from("null"));
        let title = envelope
            .data
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or("New session")
            .to_owned();
        let result = self.append_fact(
            session,
            ts_ms,
            &title,
            Actor::Daemon,
            Payload::ProtocolEvent {
                session,
                seq: envelope.seq,
                kind: envelope.kind.clone(),
                data,
            },
        );
        if let Err(error) = result {
            eprintln!("automatad: protocol log for {session}: {error}");
        }
    }

    /// Append an audit event recording a conversation rewind to `kept_seq`.
    /// The append-only log keeps every event; rewind facts make the cut
    /// explicit for replay and context rebuilding.
    #[allow(clippy::too_many_arguments)]
    pub fn record_rewind(
        &self,
        session: SessionId,
        kept_seq: u64,
        hidden: u64,
        kept_id: &str,
        expected_revision: &str,
        ts_ms: i64,
    ) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        self.append_fact(
            session,
            ts_ms,
            "rewind",
            Actor::Daemon,
            Payload::ProtocolEvent {
                session,
                seq: kept_seq,
                kind: String::from("session.rewound"),
                data: json!({
                    "kept_seq": kept_seq,
                    "hidden": hidden,
                    "kept_id": kept_id,
                    "expected_revision": expected_revision,
                })
                .to_string(),
            },
        )
    }

    /// Rebuild the conversation from the event log, dropping the recorded
    /// hidden message count from the latest saved conversation.
    #[must_use]
    pub fn conversation_after_rewinds(&self, session: SessionId) -> Option<Conversation> {
        if !self.enabled() {
            return None;
        }
        let store = Store::open(&self.path(session)).ok()?;
        let events = store.read_all().ok()?;
        let mut latest: Option<Conversation> = None;
        for event in events {
            match event.payload {
                Payload::ConversationSaved { messages, .. } => {
                    if let Ok(conversation) = conversation_from_json(&messages) {
                        latest = Some(conversation);
                    }
                }
                Payload::ProtocolEvent { kind, data, .. } if kind == "session.rewound" => {
                    // Apply the cut to the snapshot that existed at the rewind.
                    // A snapshot saved after the rewind already reflects the
                    // trimmed conversation and must not be trimmed again.
                    let value: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                    let hidden = value.get("hidden").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(conversation) = latest.take() {
                        let keep = conversation
                            .messages()
                            .len()
                            .saturating_sub(usize::try_from(hidden).unwrap_or(0));
                        latest = Some(conversation.rewind_boundary(keep));
                    }
                }
                _ => {}
            }
        }
        latest
    }

    /// Read the latest durable goal record for `session`, if any.
    ///
    /// Goal updates are protocol events under `goal.updated`; the latest one
    /// carries either a goal object or `null` after a clear. A clear returns
    /// `None` so a restarted daemon sees the same cleared state.
    #[must_use]
    pub fn latest_goal(&self, session: SessionId) -> Option<automata_proto::method::GoalView> {
        if !self.enabled() {
            return None;
        }
        let store = Store::open(&self.path(session)).ok()?;
        let events = store.read_all().ok()?;
        let mut latest = None;
        let mut saw_clear = false;
        for event in events {
            if let Payload::ProtocolEvent { kind, data, .. } = event.payload
                && kind == "goal.updated"
                && let Ok(value) = serde_json::from_str::<Value>(&data)
            {
                match value.get("goal") {
                    Some(goal) if !goal.is_null() => {
                        if let Ok(view) = serde_json::from_value(goal.clone()) {
                            latest = Some(view);
                            saw_clear = false;
                        }
                    }
                    _ => {
                        latest = None;
                        saw_clear = true;
                    }
                }
            }
        }
        if saw_clear { None } else { latest }
    }

    /// Read the latest saved conversation for `session`, if any.
    #[must_use]
    pub fn latest_conversation(&self, session: SessionId) -> Option<Conversation> {
        if !self.enabled() {
            return None;
        }
        let store = Store::open(&self.path(session)).ok()?;
        let events = store.read_all().ok()?;
        let mut latest = None;
        for event in events {
            if let Payload::ConversationSaved { messages, .. } = event.payload
                && let Ok(conversation) = conversation_from_json(&messages)
            {
                latest = Some(conversation);
            }
        }
        latest
    }

    /// Read the latest kernel snapshot record for `session`, if any.
    #[must_use]
    pub fn latest_kernel_snapshot(&self, session: SessionId) -> Option<KernelSnapshotRecord> {
        if !self.enabled() {
            return None;
        }
        let store = Store::open(&self.path(session)).ok()?;
        let events = store.read_all().ok()?;
        let mut latest = None;
        for event in events {
            if let Payload::KernelSnapshot { path, identity, .. } = event.payload {
                latest = Some(KernelSnapshotRecord { path, identity });
            }
        }
        latest
    }

    /// Rebuild the workspace hub history from every persisted session log.
    #[must_use]
    pub fn protocol_history(&self) -> Vec<EventEnvelope> {
        if !self.enabled() {
            return Vec::new();
        }
        let base = self.root.join(".automata").join("sessions");
        let Ok(entries) = fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        // Each session log numbers its own events from 1. The protocol hub
        // needs one dense global sequence, so collect the events in session
        // order (which preserves each session's own order) and renumber them.
        let mut ordered: Vec<EventEnvelope> = Vec::new();
        for dir in dirs {
            let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(session) = SessionId::parse(name) else {
                continue;
            };
            let path = self.path(session);
            if !path.exists() {
                continue;
            }
            let Ok(store) = Store::open(&path) else {
                continue;
            };
            let Ok(events) = store.read_all() else {
                continue;
            };
            for event in events {
                let envelope = match event.payload {
                    Payload::ProtocolEvent {
                        session,
                        seq,
                        kind,
                        data,
                    } => EventEnvelope {
                        seq,
                        session: Some(session),
                        kind,
                        data: serde_json::from_str(&data).unwrap_or(Value::Null),
                    },
                    Payload::SessionCreated { session, title } => EventEnvelope {
                        seq: 0,
                        session: Some(session),
                        kind: String::from("session.created"),
                        data: json!({"session": session.to_string(), "title": title}),
                    },
                    Payload::PromptSubmitted { session, run, text } => EventEnvelope {
                        seq: 0,
                        session: Some(session),
                        kind: String::from("prompt.submitted"),
                        data: json!({
                            "run": run.to_string(),
                            "text": text,
                            "origin": "user"
                        }),
                    },
                    Payload::ToolCallStarted {
                        run,
                        tool,
                        arguments,
                    } => EventEnvelope {
                        seq: 0,
                        session: Some(session),
                        kind: String::from("tool_call.started"),
                        data: json!({
                            "run": run.to_string(),
                            "tool": tool,
                            "arguments": arguments
                        }),
                    },
                    Payload::ToolCallFinished {
                        run,
                        tool,
                        ok,
                        summary,
                    } => EventEnvelope {
                        seq: 0,
                        session: Some(session),
                        kind: String::from("tool_call.finished"),
                        data: json!({
                            "run": run.to_string(),
                            "tool": tool,
                            "ok": ok,
                            "summary": summary
                        }),
                    },
                    _ => continue,
                };
                ordered.push(envelope);
            }
        }
        ordered
            .into_iter()
            .enumerate()
            .map(|(index, mut envelope)| {
                envelope.seq = index as u64 + 1;
                envelope
            })
            .collect()
    }

    /// Rebuild the hub history and close runs left active by a previous
    /// daemon with a durable `run.finished` interrupted event. The synthetic
    /// terminal event is recorded in the session log so later replays see it
    /// too, instead of resurrecting a phantom streaming status.
    #[must_use]
    pub fn swept_protocol_history(&self) -> Vec<EventEnvelope> {
        let mut history = self.protocol_history();
        let mut active: BTreeMap<SessionId, String> = BTreeMap::new();
        for envelope in &history {
            let Some(session) = envelope.session else {
                continue;
            };
            match envelope.kind.as_str() {
                "prompt.submitted" | "run.started" => {
                    let run = envelope
                        .data
                        .get("run")
                        .and_then(Value::as_str)
                        .unwrap_or("run_orphaned")
                        .to_owned();
                    active.insert(session, run);
                }
                "run.finished" => {
                    active.remove(&session);
                }
                _ => {}
            }
        }
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis()),
        )
        .unwrap_or(i64::MAX);
        for (session, run) in active {
            let envelope = EventEnvelope {
                seq: history.len() as u64 + 1,
                session: Some(session),
                kind: String::from("run.finished"),
                data: json!({
                    "run": run,
                    "stop": "interrupted",
                    "reason": "daemon_restart",
                    "turns": 0,
                    "tool_calls": 0,
                    "weighted": 0
                }),
            };
            self.record_protocol(&envelope, now_ms);
            history.push(envelope);
        }
        history
            .into_iter()
            .enumerate()
            .map(|(index, mut envelope)| {
                envelope.seq = index as u64 + 1;
                envelope
            })
            .collect()
    }

    /// Sessions whose logs exist under this workspace.
    pub fn persisted_sessions(&self) -> Vec<(SessionId, String)> {
        if !self.enabled() {
            return Vec::new();
        }
        let base = self.root.join(".automata").join("sessions");
        let Ok(entries) = fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        let mut found = Vec::new();
        for dir in dirs {
            let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(session) = SessionId::parse(name) else {
                continue;
            };
            let path = self.path(session);
            if !path.exists() {
                continue;
            }
            let Ok(store) = Store::open(&path) else {
                continue;
            };
            let Ok(events) = store.read_all() else {
                continue;
            };
            let mut title = String::from("Restored session");
            for event in events {
                match event.payload {
                    Payload::SessionCreated { title: given, .. } => title = given,
                    Payload::ProtocolEvent { kind, data, .. } if kind == "session.renamed" => {
                        if let Ok(value) = serde_json::from_str::<Value>(&data)
                            && let Some(given) = value.get("title").and_then(Value::as_str)
                            && !given.is_empty()
                        {
                            given.clone_into(&mut title);
                        }
                    }
                    _ => {}
                }
            }
            found.push((session, title));
        }
        found
    }
}

impl Default for SessionEventLogs {
    fn default() -> Self {
        Self::new(PathBuf::new())
    }
}

/// The latest kernel snapshot recorded for a restored session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelSnapshotRecord {
    /// The snapshot file path the runtime wrote.
    pub path: String,
    /// The file identity (`device:inode`) the runtime reported.
    pub identity: String,
}

/// Serialize a conversation's messages for the durable event log.
#[must_use]
pub fn conversation_to_json(messages: &[Message]) -> String {
    let entries: Vec<Value> = messages.iter().map(message_to_json).collect();
    json!({"version": 1, "messages": entries}).to_string()
}

/// One message as the restoration JSON shape.
fn message_to_json(message: &Message) -> Value {
    let content = match &message.content {
        Content::Text(text) => json!({"kind": "text", "text": text}),
        Content::Parts(parts) => json!({
            "kind": "parts",
            "parts": parts.iter().map(|part| match part {
                Part::Text(text) => json!({"kind": "text", "text": text}),
                Part::Image { url } => json!({"kind": "image", "url": url}),
            }).collect::<Vec<_>>(),
        }),
    };
    let tool_calls: Vec<Value> = message
        .tool_calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "name": call.name,
                "arguments": call.arguments,
            })
        })
        .collect();
    let reasoning: Vec<Value> = message
        .reasoning
        .iter()
        .map(|block| {
            json!({
                "kind": block.kind,
                "text": block.text,
                "signature": block.signature,
            })
        })
        .collect();
    json!({
        "role": message.role.label(),
        "content": content,
        "tool_calls": tool_calls,
        "tool_call_id": message.tool_call_id,
        "name": message.name,
        "reasoning": reasoning,
    })
}

/// Rebuild a conversation from the restoration JSON shape.
///
/// # Errors
///
/// Returns a message when the JSON is not the expected object shape.
/// Deterministic content revision of a conversation, used to reject stale
/// rewind confirmations across clients and daemon restarts.
#[must_use]
pub fn conversation_revision(conversation: &Conversation) -> String {
    let encoded = conversation_to_json(conversation.messages());
    blake3::hash(encoded.as_bytes()).to_hex().to_string()
}

pub fn conversation_from_json(text: &str) -> Result<Conversation, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| format!("the conversation JSON is malformed: {error}"))?;
    let entries = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| String::from("the conversation JSON has no `messages` array"))?;
    let mut messages = Vec::with_capacity(entries.len());
    for entry in entries {
        let role = match entry.get("role").and_then(Value::as_str) {
            Some("system") => Role::System,
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            Some("tool") => Role::Tool,
            other => return Err(format!("unknown conversation role {other:?}")),
        };
        let content_value = entry
            .get("content")
            .ok_or_else(|| String::from("a conversation message has no content"))?;
        let content = match content_value.get("kind").and_then(Value::as_str) {
            Some("text") => Content::Text(
                content_value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
            Some("parts") => {
                let parts = content_value
                    .get("parts")
                    .and_then(Value::as_array)
                    .ok_or_else(|| String::from("a parts content has no parts array"))?;
                let mut decoded = Vec::with_capacity(parts.len());
                for part in parts {
                    match part.get("kind").and_then(Value::as_str) {
                        Some("text") => decoded.push(Part::Text(
                            part.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        )),
                        Some("image") => decoded.push(Part::Image {
                            url: part
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        }),
                        other => return Err(format!("unknown conversation part {other:?}")),
                    }
                }
                Content::Parts(decoded)
            }
            other => return Err(format!("unknown conversation content {other:?}")),
        };
        let mut tool_calls = Vec::new();
        if let Some(calls) = entry.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                tool_calls.push(ToolCall::new(
                    call.get("id").and_then(Value::as_str).unwrap_or(""),
                    call.get("name").and_then(Value::as_str).unwrap_or(""),
                    call.get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}"),
                ));
            }
        }
        let tool_call_id = entry
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let name = entry.get("name").and_then(Value::as_str).map(str::to_owned);
        let mut reasoning = Vec::new();
        if let Some(blocks) = entry.get("reasoning").and_then(Value::as_array) {
            for block in blocks {
                let kind = block
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if kind.is_empty() {
                    continue;
                }
                reasoning.push(automata_provider::ReasoningBlock {
                    kind,
                    text: block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    signature: block
                        .get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                });
            }
        }
        messages.push(Message {
            role,
            content,
            tool_calls,
            tool_call_id,
            name,
            reasoning,
        });
    }
    Ok(Conversation::from_messages(messages))
}

/// The hub recorder that mirrors published protocol envelopes into session logs.
pub struct EventLogRecorder {
    logs: Arc<SessionEventLogs>,
    clock: Arc<dyn Clock + Send + Sync>,
}

impl EventLogRecorder {
    /// Record every published envelope under its session.
    #[must_use]
    pub fn new(logs: Arc<SessionEventLogs>, clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self { logs, clock }
    }
}

impl EventRecorder for EventLogRecorder {
    fn record(&self, envelope: &EventEnvelope) {
        let now = i64::try_from(self.clock.now().as_millis()).unwrap_or(i64::MAX);
        self.logs.record_protocol(envelope, now);
    }
}

/// A publisher wrapper that mirrors protocol events into the durable session log.
pub struct DurablePublisher {
    inner: Arc<dyn Publisher>,
    logs: Arc<SessionEventLogs>,
    fallback_run: RunId,
    clock: Arc<dyn Clock + Send + Sync>,
}

impl DurablePublisher {
    /// Wrap `inner`, recording each session event under its run.
    pub fn new(
        inner: Arc<dyn Publisher>,
        logs: Arc<SessionEventLogs>,
        fallback_run: RunId,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        Self {
            inner,
            logs,
            fallback_run,
            clock,
        }
    }
}

impl Publisher for DurablePublisher {
    fn publish(&self, event: PendingEvent) -> Result<u64, Refusal> {
        let session = event.session_id();
        let kind = event.kind().to_owned();
        let data = event.data().clone();
        let seq = self.inner.publish(event)?;
        if let Some(session) = session {
            let now = i64::try_from(self.clock.now().as_millis()).unwrap_or(i64::MAX);
            self.logs
                .record(session, self.fallback_run, &kind, &data, now);
        }
        Ok(seq)
    }

    fn head(&self) -> u64 {
        self.inner.head()
    }
}

#[cfg(test)]
mod conversation_reasoning_tests {
    use super::{conversation_from_json, conversation_to_json};
    use automata_provider::{Completion, Conversation, ReasoningBlock, Role};

    #[test]
    fn reasoning_blocks_survive_conversation_serialisation_and_restore() {
        let mut completion = Completion::empty();
        completion.text = String::from("answer");
        completion.reasoning = vec![ReasoningBlock {
            kind: String::from("thinking"),
            text: String::from("summary"),
            signature: String::from("sig-keep-me"),
        }];
        let mut conversation = Conversation::new();
        conversation.user("question").assistant(&completion);
        let encoded = conversation_to_json(conversation.messages());
        assert!(encoded.contains("sig-keep-me"));
        let restored = conversation_from_json(&encoded).expect("restore");
        let assistant = restored
            .messages()
            .iter()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant message");
        assert_eq!(assistant.reasoning.len(), 1);
        assert_eq!(assistant.reasoning[0].signature, "sig-keep-me");
        assert_eq!(assistant.reasoning[0].text, "summary");
    }

    #[test]
    fn rewind_fact_is_appended_and_trims_rebuilt_conversation() {
        use super::{SessionEventLogs, conversation_to_json};
        use automata_core::{RunId, SessionId};
        use std::fs;
        let dir = std::path::PathBuf::from("/tmp/opencode").join(format!(
            "automata-eventlog-rewind-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("temp");
        let logs = SessionEventLogs::new(dir.clone());
        let session = SessionId::generate();
        let mut conversation = automata_provider::Conversation::new();
        conversation.user("first").user("second").user("hidden");
        logs.record_conversation(
            session,
            RunId::generate(),
            &conversation_to_json(conversation.messages()),
            1,
        );
        logs.record_rewind(session, 2, 1, "second", "rev-before", 2)
            .expect("record rewind");
        let rebuilt = logs.conversation_after_rewinds(session).expect("rebuilt");
        let messages = rebuilt.messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content.text(), "first");
        assert_eq!(messages[1].content.text(), "second");
        // A snapshot written after the rewind is already trimmed and must not
        // be trimmed a second time.
        logs.record_conversation(
            session,
            RunId::generate(),
            &conversation_to_json(rebuilt.messages()),
            3,
        );
        let after = logs
            .conversation_after_rewinds(session)
            .expect("after snapshot");
        assert_eq!(after.messages().len(), 2);
        assert_eq!(after.messages()[1].content.text(), "second");
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn reasoning_block_kinds_and_signatures_survive_tool_loop_serialisation() {
        use automata_provider::ToolCall;
        let mut completion = Completion::empty();
        completion.text = String::from("calling tool");
        completion
            .tool_calls
            .push(ToolCall::new("call-1", "repl", r#"{"code":"1+1"}"#));
        completion.reasoning = vec![
            ReasoningBlock {
                kind: String::from("thinking"),
                text: String::from("weigh"),
                signature: String::from("sig-anthropic"),
            },
            ReasoningBlock {
                kind: String::from("redacted_thinking"),
                text: String::new(),
                signature: String::from("opaque-redacted"),
            },
            ReasoningBlock {
                kind: String::from("responses_reasoning"),
                text: String::new(),
                signature: String::from(r#"{"type":"reasoning","encrypted_content":"opaque"}"#),
            },
            ReasoningBlock {
                kind: String::from("reasoning_content"),
                text: String::from("chat reasoning"),
                signature: String::new(),
            },
        ];
        let mut conversation = Conversation::new();
        conversation.user("question").assistant(&completion);
        conversation
            .tool_result(automata_provider::ToolResult::for_call("call-1", "2"))
            .expect("tool result");
        let encoded = conversation_to_json(conversation.messages());
        let restored = conversation_from_json(&encoded).expect("restore");
        let assistant = restored
            .messages()
            .iter()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant");
        assert_eq!(assistant.reasoning, completion.reasoning);
        assert_eq!(assistant.tool_calls, completion.tool_calls);
        let tool = restored
            .messages()
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool");
        assert_eq!(tool.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(tool.content.text(), "2");
    }

    #[test]
    fn startup_sweep_closes_orphaned_runs_and_persists_the_terminal_event() {
        use super::{SessionEventLogs, json};
        use automata_core::SessionId;
        use automata_proto::event::EventEnvelope;
        let dir = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("automata-eventlog-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = SessionEventLogs::new(dir.clone());
        let session = SessionId::generate();
        logs.create_session(session, "sweep", 1).expect("create");
        logs.record_protocol(
            &EventEnvelope {
                seq: 1,
                session: Some(session),
                kind: String::from("prompt.submitted"),
                data: json!({"run": "run_1", "text": "hi"}),
            },
            2,
        );
        let swept = logs.swept_protocol_history();
        let last = swept.last().expect("terminal event");
        assert_eq!(last.kind, "run.finished");
        assert_eq!(last.data["stop"], json!("interrupted"));
        assert_eq!(last.data["reason"], json!("daemon_restart"));
        let again = logs.swept_protocol_history();
        let terminal_count = again
            .iter()
            .filter(|event| event.kind == "run.finished")
            .count();
        assert_eq!(terminal_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
