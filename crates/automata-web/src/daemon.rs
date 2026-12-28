//! Real `automatad` daemon adapter for the Rust web backend.
//!
//! Scenario mode remains the deterministic fixture. This module connects the
//! same snapshot/action contract to `automatad serve`: it launches or attaches to
//! the workspace daemon, creates/resumes sessions, subscribes to events,
//! projects them into UI blocks and forwards actions through the real protocol.

use automata_ui::ThemeCatalog;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use automata_core::{PROTOCOL, SessionId};
use automata_proto::client::{Client, ClientError};
use automata_proto::event::EventEnvelope;
use automata_proto::handshake::{ClientInfo, FeatureSet, Hello};
use automata_proto::method::{
    AgentCard, AgentCardView, AskAnswerParams, AskAnswerReply, BudgetGet, BudgetReport,
    CancelResult, CredentialSet, CredentialSetResult, KernelStatusGet, KernelStatusView, Method,
    PromptAccepted, Replay, ReplayResult, SessionAgent, SessionAgentView, SessionAttachment,
    SessionAttachmentView, SessionCancel, SessionCreate, SessionCreated, SessionEffort,
    SessionEffortView, SessionGoal, SessionGoalView, SessionList, SessionListResult, SessionModel,
    SessionModelView, SessionPause, SessionPauseView, SessionPrompt, SessionQueue,
    SessionQueueView, SessionRepl, SessionResume, SessionResumed, SessionRewind, SessionRewindView,
    Subscribe, Subscription, TurnSpend,
};
use automata_ui::projection::{
    QueueDispatchProjection, QueueItemProjection, apply_closing_display, apply_reasoning_block,
    apply_reasoning_delta, apply_reasoning_finished, fork_transcript, hide_rewound_suffix,
    invalidate_after_rewind, restore_rewound_suffix, stream_key,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::{ActionError, MAX_PROMPT_CHARS};

type SocketClient = Client<BufReader<UnixStream>, UnixStream>;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

const DEFAULT_NAMING_TEMPLATE: &str = "{workspace} - {topic}";

/// Number of trailing transcript blocks sent to the TUI in the polled state.
const TUI_TRANSCRIPT_WINDOW_BLOCKS: usize = 40;
/// Approximate JSON byte budget for the polled transcript window.
const TUI_TRANSCRIPT_WINDOW_BYTES: usize = 192 * 1024;
/// Maximum blocks returned by one lazy transcript page request.
const TUI_TRANSCRIPT_PAGE_MAX: usize = 200;

#[cfg(test)]
thread_local! {
    /// Counts snapshot builds on the current test thread so a test can prove
    /// that an event broadcast does not allocate one.
    static SNAPSHOT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Cheap approximate serialized size of one JSON value, without allocating.
fn approximate_json_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 4,
        Value::Number(number) => number.to_string().len(),
        Value::String(text) => text.len().saturating_add(2),
        Value::Array(items) => items
            .iter()
            .map(approximate_json_len)
            .fold(2usize, usize::saturating_add),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| {
                key.len()
                    .saturating_add(approximate_json_len(item))
                    .saturating_add(3)
            })
            .fold(2usize, usize::saturating_add),
    }
}

/// Tail window of the transcript sent in the lean TUI snapshot.
///
/// The window is bounded by block count and approximate bytes, while always
/// keeping at least the newest block so a single huge block still renders.
fn tui_transcript_window(blocks: &[Value]) -> (usize, &[Value]) {
    let total = blocks.len();
    let mut start = total;
    let mut bytes = 0usize;
    while start > 0 {
        let index = start - 1;
        let size = approximate_json_len(&blocks[index]);
        let count = total - start;
        if count > 0
            && (count >= TUI_TRANSCRIPT_WINDOW_BLOCKS
                || bytes.saturating_add(size) > TUI_TRANSCRIPT_WINDOW_BYTES)
        {
            break;
        }
        bytes = bytes.saturating_add(size);
        start = index;
    }
    (start, &blocks[start..])
}

/// One transcript page response for `/api/tui/transcript`.
fn transcript_page_value(
    session: &str,
    blocks: &[Value],
    before: Option<usize>,
    limit: usize,
) -> Value {
    let total = blocks.len();
    let end = before.map_or(total, |value| value.min(total));
    let limit = limit.clamp(1, TUI_TRANSCRIPT_PAGE_MAX);
    let start = end.saturating_sub(limit);
    json!({
        "session": session,
        "start": start,
        "end": end,
        "total": total,
        "blocks": blocks[start..end].to_vec(),
    })
}

fn generated_session_title_with_template(workspace: &str, topic: &str, template: &str) -> String {
    let name = std::path::Path::new(workspace)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let now = now_ms();
    let secs = now / 1000;
    let days = (secs / 86_400) as i64;
    let time_of_day = secs % 86_400;
    let hh = time_of_day / 3600;
    let mm = (time_of_day % 3600) / 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe as i64 + era * 400 + i64::from(m <= 2);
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
    let day_of_year = lengths.iter().take((m - 1) as usize).sum::<u64>() + d;
    let clean = if topic.trim().is_empty() {
        "New session"
    } else {
        topic.trim()
    };
    template
        .replace("{workspace}", name)
        .replace("{day}", &format!("{day_of_year:03}"))
        .replace("{time}", &format!("{hh:02}:{mm:02}"))
        .replace("{topic}", clean)
}

/// A backend connected to one `automatad` workspace daemon.
pub struct DaemonRuntime {
    workspace: PathBuf,
    socket: PathBuf,
    command: Mutex<SocketClient>,
    state: Arc<Mutex<DaemonUi>>,
    signals: broadcast::Sender<crate::ChangeSignal>,
    child: Mutex<Option<Child>>,
    pid: Option<u32>,
}

impl std::fmt::Debug for DaemonRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonRuntime")
            .field("workspace", &self.workspace)
            .field("socket", &self.socket)
            .finish_non_exhaustive()
    }
}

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

struct DaemonUi {
    epoch: u64,
    revision: u64,
    /// Highest event sequence applied to the projection, so a reconnect or a
    /// paged replay never applies one event twice.
    last_seq: u64,
    style: String,
    theme: String,
    active: String,
    /// Living sessions sidebar order (newest first), independent of tab order.
    order: Vec<String>,
    /// Session ids shown as workspace tabs, in tab order.
    open_sessions: Vec<String>,
    sessions: BTreeMap<String, DaemonSession>,
    effort: DaemonEffort,
    models: Vec<Value>,
    agents: Vec<Value>,
    error: Option<String>,
    /// Latest kernel status for the active session, polled from the daemon.
    kernel: Option<Value>,
    /// Models returned by the latest provider_connect discovery.
    provider_models: Vec<String>,
    provider_connected: Option<String>,
    workspace_path: String,
    pending_checkpoints: std::collections::VecDeque<crate::checkpoint::WorkspaceCheckpoint>,
}

struct DaemonSession {
    id: String,
    title: String,
    updated_at: u64,
    branch: String,
    model: String,
    agent: String,
    status: String,
    cells: usize,
    context: Value,
    /// Run id per captured context round, used to resolve its durable file.
    context_runs: BTreeMap<(u64, u64), String>,
    /// Latest budget report totals and money for the session.
    budget: Value,
    instructions: Vec<Value>,
    /// Child agent runs as the delegate display fact states them.
    subagents: Vec<Value>,
    /// Per-terminal symbol rows reported by REPL cells, keyed by terminal id.
    symbols: BTreeMap<String, Vec<Value>>,
    transcript: Vec<Value>,
    /// Transcript blocks hidden by conversation rewinds, kept for audit and
    /// Debug Raw inspection. They never participate in active context.
    hidden_transcript: Vec<Value>,
    call_to_cell: HashMap<String, usize>,
    run_events: Vec<Value>,
    current_run: Option<String>,
    /// Whether this attachment has observed a live run start and not its end.
    /// Replayed events never set this: a durable log without a terminal event
    /// is an interrupted run, not a live spinner.
    run_active: bool,
    /// Live phase of the active run: waiting_model, streaming, tool or permission.
    run_phase: String,
    /// Wall-clock milliseconds when the live run started and last made progress.
    run_started_ms: u64,
    last_activity_ms: u64,
    delta_block: Option<usize>,
    goal: Value,
    graph: Value,
    reasoning_run: Option<String>,
    thought_block: Option<usize>,
    /// Follow-up prompts waiting for this session, oldest first. A queued item
    /// stays here until it is actually dispatched, so it is never shown as an
    /// already-sent transcript message.
    queue: Vec<Value>,
    /// Why the queue stopped draining. `None` means it may dispatch after a
    /// successful run; a failure or cancellation pauses it until resumed.
    queue_paused: Option<String>,
    /// Whether the harness is paused by the operator (`/pause`).
    paused: bool,
    rewind_note_id: Option<String>,
    rewind_hidden_count: usize,
    /// Whether an activity section is open for the current run.
    section_open: bool,
    workspace_checkpoints: BTreeMap<String, crate::checkpoint::WorkspaceCheckpoint>,
}

struct DaemonEffort {
    level: String,
    model: String,
    offered: Vec<String>,
}

/// Open an implicit activity section before the first block of a run.
/// Append one collapsible system block for a harness-injected prompt.
fn push_injected_system_block(
    session: &mut DaemonSession,
    seq: u64,
    kind: &str,
    title: &str,
    text: &str,
) {
    let block = json!({
        "type": "system",
        "id": format!("system-{kind}-{seq}"),
        "system_kind": kind,
        "title": title,
        "summary": text.lines().next().unwrap_or("").chars().take(160).collect::<String>(),
        "text": text,
        "collapsed": true,
    });
    // An optimistic user echo may already sit at the end. The notice rides on
    // that prompt, so it goes directly above it rather than after it.
    if session.transcript.last().is_some_and(|last| {
        last.get("type") == Some(&json!("user")) && last.get("pending") == Some(&json!(true))
    }) {
        let at = session.transcript.len() - 1;
        session.transcript.insert(at, block);
    } else {
        session.transcript.push(block);
    }
}

fn ensure_section(session: &mut DaemonSession, seq: u64) {
    if !session.section_open {
        session.transcript.push(json!({
            "type": "section",
            "id": format!("section-implicit-{seq}"),
            "title": "Activity",
            "summary": "",
            "implicit": true,
        }));
        session.section_open = true;
    }
}

/// Summarise the work recorded since the last user or system prompt.
///
/// The summary is derived from transcript blocks rather than written by the
/// model: it costs no tokens and cannot claim work the harness did not record.
/// It closes the last activity section and is appended after the final text, so
/// every frontend can display it as a small, non-collapsible report.
fn push_run_recap(session: &mut DaemonSession, seq: u64, stop: &str) {
    let text = run_recap_text(&session.transcript, stop);
    session.section_open = false;
    session.transcript.push(json!({
        "type": "recap",
        "id": format!("recap-{seq}"),
        "text": text,
        "stop": stop,
    }));
}

/// Build the one-line recap from the current run's transcript blocks.
fn recap_text<'a>(block: &'a Value, key: &str) -> &'a str {
    block.get(key).and_then(Value::as_str).unwrap_or("")
}

fn run_recap_text(transcript: &[Value], stop: &str) -> String {
    let start = transcript
        .iter()
        .rposition(|block| matches!(recap_text(block, "type"), "user" | "system"))
        .map_or(0, |index| index + 1);
    let current = &transcript[start..];
    let cells = current
        .iter()
        .filter(|block| recap_text(block, "type") == "cell")
        .count();
    let failed = current
        .iter()
        .filter(|block| {
            recap_text(block, "type") == "cell" && recap_text(block, "state") == "error"
        })
        .count();
    let mut titles: Vec<String> = Vec::new();
    for block in current {
        if recap_text(block, "type") != "section" {
            continue;
        }
        let title = recap_text(block, "title");
        if title.is_empty() || title == "Activity" {
            continue;
        }
        let title: String = title.chars().take(60).collect();
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if !titles.is_empty() {
        let shown: Vec<&str> = titles.iter().take(3).map(String::as_str).collect();
        let mut steps = format!(
            "{} step{} ({})",
            titles.len(),
            if titles.len() == 1 { "" } else { "s" },
            shown.join("; ")
        );
        if titles.len() > shown.len() {
            let _ = write!(steps, "; +{}", titles.len() - shown.len());
        }
        parts.push(steps);
    }
    if cells == 0 {
        parts.push(String::from("no tool calls"));
    } else {
        let mut call_summary = format!("{cells} tool call{}", if cells == 1 { "" } else { "s" });
        if failed > 0 {
            let _ = write!(call_summary, ", {failed} failed");
        }
        parts.push(call_summary);
    }
    let outcome = match stop {
        "stop.answer" => "answered",
        "stop.cancelled" | "cancelled" => "cancelled",
        "stop.failed" | "failed" => "failed",
        "" => "finished",
        other => other,
    };
    format!("Session recap: {}; {outcome}.", parts.join("; "))
}

/// Apply one model-opened section event.
///
/// A model opens its section after its first thought: retitle the implicit
/// section when that thought is all it holds, so the label names the work it
/// starts instead of a second empty header appearing after it.
fn apply_section_event(session: &mut DaemonSession, seq: u64, title: &str, summary: &str) {
    if title.is_empty() {
        return;
    }
    let retitle = session
        .transcript
        .iter()
        .rposition(|block| block.get("type") == Some(&json!("section")))
        .filter(|&index| {
            session.transcript[index].get("implicit") == Some(&json!(true))
                && session.transcript[index + 1..]
                    .iter()
                    .all(|block| block.get("type") == Some(&json!("thought")))
        });
    if let Some(index) = retitle {
        session.transcript[index]["title"] = json!(title);
        session.transcript[index]["summary"] = json!(summary);
        if let Some(object) = session.transcript[index].as_object_mut() {
            object.remove("implicit");
        }
    } else {
        session.transcript.push(json!({
            "type": "section",
            "id": format!("section-{seq}"),
            "title": title,
            "summary": summary,
        }));
    }
    session.section_open = true;
}

fn unmeasured_context() -> Value {
    json!({"used": null, "window": 0, "percent": null, "measured": false, "sections": []})
}

/// Snapshot entry for one session tab or sidebar item. The tab strip reads the
/// same rich metadata as the hover card, so every surface renders the same
/// title, identity, branch, model, agent, status, cell count and context.
fn session_summary(session: &DaemonSession, active: bool, workspace: &str) -> Value {
    let context = &session.context;
    let window = context.get("window").cloned().unwrap_or(json!(0));
    let measured = context
        .get("measured")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            context.get("used").is_some_and(Value::is_number)
                && window.as_u64().is_some_and(|value| value > 0)
        });
    json!({
        "id": session.id,
        "title": session.title,
        "status": session.status,
        "cells": session.cells,
        "active": active,
        "updated_at": session.updated_at,
        "branch": session.branch,
        "model": session.model,
        "agent": session.agent,
        "workspace": workspace,
        "context": {
            "used": context.get("used").cloned().unwrap_or(Value::Null),
            "window": window,
            "percent": context.get("percent").cloned().unwrap_or(Value::Null),
            "measured": measured,
        },
    })
}

impl DaemonSession {
    fn new(id: String, title: String, model: &str) -> Self {
        Self {
            id,
            title,
            updated_at: now_ms(),
            branch: String::from("main"),
            model: model.to_owned(),
            agent: String::from("implementer"),
            status: String::from("idle"),
            cells: 0,
            context: unmeasured_context(),
            context_runs: BTreeMap::new(),
            budget: Value::Null,
            instructions: Vec::new(),
            subagents: Vec::new(),
            symbols: BTreeMap::new(),
            transcript: Vec::new(),
            hidden_transcript: Vec::new(),
            call_to_cell: HashMap::new(),
            run_events: Vec::new(),
            current_run: None,
            run_active: false,
            run_phase: String::new(),
            run_started_ms: 0,
            last_activity_ms: 0,
            delta_block: None,
            goal: Value::Null,
            graph: Value::Null,
            reasoning_run: None,
            thought_block: None,
            queue: Vec::new(),
            queue_paused: None,
            paused: false,
            rewind_note_id: None,
            rewind_hidden_count: 0,
            section_open: false,
            workspace_checkpoints: BTreeMap::new(),
        }
    }

    fn is_busy(&self) -> bool {
        self.status == "streaming" || self.status == "permission"
    }
}

impl DaemonUi {
    fn new() -> Self {
        Self {
            epoch: 1,
            revision: 0,
            last_seq: 0,
            style: String::from("pulse"),
            theme: String::from("signal"),
            active: String::new(),
            order: Vec::new(),
            open_sessions: Vec::new(),
            sessions: BTreeMap::new(),
            effort: DaemonEffort {
                level: String::new(),
                model: String::from("default"),
                offered: Vec::new(),
            },
            models: Vec::new(),
            agents: Vec::new(),
            error: None,
            kernel: None,
            provider_models: Vec::new(),
            provider_connected: None,
            workspace_path: String::new(),
            pending_checkpoints: std::collections::VecDeque::new(),
        }
    }

    fn ensure_session(&mut self, id: &str) -> &mut DaemonSession {
        if !self.sessions.contains_key(id) {
            self.order.push(id.to_owned());
            self.sessions.insert(
                id.to_owned(),
                DaemonSession::new(id.to_owned(), String::from("Session"), &self.effort.model),
            );
        }
        self.sessions.get_mut(id).expect("session inserted")
    }

    fn snapshot(&self) -> Value {
        self.snapshot_with(false)
    }

    fn snapshot_tui(&self) -> Value {
        self.snapshot_with(true)
    }

    fn snapshot_with(&self, lean: bool) -> Value {
        #[cfg(test)]
        SNAPSHOT_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
        let active = self.sessions.get(&self.active);
        let sessions: Vec<Value> = self
            .order
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .map(|session| {
                session_summary(session, session.id == self.active, &self.workspace_path)
            })
            .collect();
        let open_sessions: Vec<Value> = self
            .open_sessions
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .map(|session| {
                session_summary(session, session.id == self.active, &self.workspace_path)
            })
            .collect();
        let raw_status = active.map_or("idle", |session| session.status.as_str());
        let status = if let Some(session) = active {
            if session.run_active {
                if session.run_phase == "permission" {
                    "permission"
                } else {
                    // Keep the wire's busy status for clients; the truthful
                    // phase (waiting_model / streaming / tool) rides run_state.
                    "streaming"
                }
            } else if raw_status == "streaming" {
                // A replayed run with no live owner is interrupted, never a
                // spinner with nothing behind it.
                "interrupted"
            } else {
                raw_status
            }
        } else {
            raw_status
        };
        let run_state = active.map_or(Value::Null, |session| {
            json!({
                "active": session.run_active,
                "phase": session.run_phase,
                "started_ms": session.run_started_ms,
                "last_activity_ms": session.last_activity_ms,
            })
        });
        let title = active.map_or("New session", |session| session.title.as_str());
        let model = active.map_or(self.effort.model.as_str(), |session| session.model.as_str());
        let agent = active.map_or("implementer", |session| session.agent.as_str());
        let context =
            active.map_or_else(unmeasured_context, |session| lean_context(&session.context));
        let provider = self
            .models
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(model))
            .and_then(|item| item.get("provider").and_then(Value::as_str))
            .unwrap_or("configured");
        let run_events = if lean {
            Vec::new()
        } else {
            active.map_or_else(Vec::new, |session| session.run_events.clone())
        };
        let transcript_slice = active.map_or(&[][..], |session| session.transcript.as_slice());
        let transcript_total = transcript_slice.len();
        let (transcript_start, transcript_blocks) = if lean {
            tui_transcript_window(transcript_slice)
        } else {
            (0, transcript_slice)
        };
        // Annotations ride the loaded window in the lean snapshot: the TUI
        // renders annotations from cells inside that window, and scanning the
        // whole transcript on every poll made snapshot cost grow with session
        // length.
        let annotation_source: &[Value] = transcript_blocks;
        let mut annotations: Vec<Value> = annotation_source
            .iter()
            .filter(|block| block.get("type") == Some(&json!("cell")))
            .flat_map(|block| {
                block
                    .get("annotations")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .cloned()
            })
            .collect();
        let repl_cells: Vec<Value> = if lean {
            Vec::new()
        } else {
            transcript_slice
                .iter()
                .filter(|block| block.get("type") == Some(&json!("cell")))
                .cloned()
                .collect()
        };
        let mut repl = serde_json::Map::new();
        repl.insert(
            String::from("count"),
            json!(active.map_or(0, |session| session.cells)),
        );
        repl.insert(
            String::from("annotations"),
            Value::Array(std::mem::take(&mut annotations)),
        );
        if !lean {
            repl.insert(String::from("cells"), Value::Array(repl_cells));
        }
        let repl = Value::Object(repl);
        let instructions = active.map_or_else(Vec::new, |session| {
            if lean {
                lean_instructions(&session.instructions)
            } else {
                session.instructions.clone()
            }
        });
        let workspace_name = Path::new(&self.workspace_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace");
        let active_id = active.map_or("", |session| session.id.as_str());
        // Project terminals once from the live transcript slice. Building a
        // detached transcript clone first made every REPL/terminal snapshot pay
        // for two full history copies before serialisation. The lean snapshot
        // keeps only a bounded event tail and drops the redundant runs list.
        let (terminal_projection, terminal_deltas) = if lean {
            (
                crate::terminal::project_terminals_lean(
                    transcript_slice,
                    active_id,
                    false,
                    self.revision,
                ),
                Vec::new(),
            )
        } else {
            crate::terminal::project_terminals(transcript_slice, active_id, false, self.revision)
        };
        let symbols: Vec<Value> = active.map_or_else(Vec::new, |session| {
            session
                .symbols
                .values()
                .flat_map(|rows| rows.iter().cloned())
                .collect()
        });
        let subagents: Vec<Value> =
            active.map_or_else(Vec::new, |session| session.subagents.clone());
        let queue: Vec<Value> = active.map_or_else(Vec::new, |session| session.queue.clone());
        let hidden_transcript: Vec<Value> = if lean {
            Vec::new()
        } else {
            active.map_or_else(Vec::new, |session| session.hidden_transcript.clone())
        };
        let mut snapshot = json!({
            "epoch": self.epoch,
            "revision": self.revision,
            "status": status,
            "style": self.style,
            "theme": self.theme,
            "workspace": {"name": workspace_name, "path": self.workspace_path},
            "session": {
                "id": self.active, "title": title,
                "branch": active.map_or("main", |session| session.branch.as_str()),
                "model": model, "provider": provider, "agent": agent,
                "status": status, "effort": if self.effort.level.is_empty() { Value::Null } else { json!(self.effort.level) },
            },
            "run_state": run_state,
            "queue_paused": active.and_then(|session| session.queue_paused.as_deref()),
            "paused": active.is_some_and(|session| session.paused),
            "run": if lean {
                json!({"model": model, "turns": 0u64, "events": Vec::<Value>::new()})
            } else {
                json!({"model": model, "turns": 0u64, "events": Vec::<Value>::new()})
            },
            "effort": {"level": self.effort.level, "model": self.effort.model, "offered": self.effort.offered},
            "models": self.models,
            "agents": self.agents,
            "provider": {"name": provider, "auth": "unknown", "status": "configured"},
            "plugins": [
                {"name": "automata-web", "state": "active", "description": "Rust web backend connected to a real automatad daemon."},
                {"name": "automata-ui", "state": "active", "description": "Automata UI plugin scene available through automata-plugins."}
            ],
            "error": self.error,
            "kernel": self.kernel,
            "provider_models": self.provider_models,
            "provider_connected": self.provider_connected,
        });
        if let Some(object) = snapshot.as_object_mut() {
            object.insert(
                String::from("goal"),
                active.map_or(Value::Null, |session| session.goal.clone()),
            );
            object.insert(
                String::from("graph"),
                active.map_or(Value::Null, |session| session.graph.clone()),
            );
            object.insert(String::from("sessions"), Value::Array(sessions));
            object.insert(String::from("open_sessions"), Value::Array(open_sessions));
            object.insert(
                String::from("transcript"),
                Value::Array(transcript_blocks.to_vec()),
            );
            object.insert(String::from("queue"), Value::Array(queue));
            object.insert(String::from("context"), context);
            let mut active_budget = active.map_or(Value::Null, |session| session.budget.clone());
            let pending = active.is_some_and(|session| {
                session.run_active
                    && matches!(session.run_phase.as_str(), "waiting_model" | "streaming")
            });
            if let Some(budget) = active_budget.as_object_mut() {
                budget.insert(String::from("pending"), json!(pending));
            } else if pending {
                active_budget = json!({"pending": true});
            }
            object.insert(String::from("budget"), active_budget);
            object.insert(String::from("repl"), repl);
            object.insert(String::from("instructions"), Value::Array(instructions));
            object.insert(String::from("symbols"), Value::Array(symbols));
            object.insert(String::from("subagents"), Value::Array(subagents));
            if !lean {
                object.insert(
                    String::from("hidden_transcript"),
                    Value::Array(hidden_transcript),
                );
                if let Some(run) = object.get_mut("run").and_then(Value::as_object_mut) {
                    run.insert(String::from("events"), Value::Array(run_events));
                }
            }
        }
        if lean {
            // The TUI reads `terminals`, never the legacy web snapshot/delta
            // envelope. Omitting the duplicate envelope keeps a running REPL
            // cell's output from being serialised twice on every fetch.
            snapshot["terminals"] = json!(terminal_projection);
            snapshot["read_only"] = json!(false);
            snapshot["transcript_start"] = json!(transcript_start);
            snapshot["transcript_total"] = json!(transcript_total);
            snapshot["transcript_windowed"] = json!(true);
            if let Some(object) = snapshot.as_object_mut() {
                object.remove("hidden_transcript");
            }
        } else {
            crate::terminal::attach_terminal_values(
                &mut snapshot,
                terminal_projection,
                terminal_deltas,
                active_id,
                false,
                self.revision,
            );
        }
        snapshot
    }
}

/// Context metadata for snapshots: rounds keep their turn/round and token
/// counts but not their message bodies or outlines. Those are fetched lazily
/// from the durable round file when the Context tab needs them.
fn lean_context(context: &Value) -> Value {
    let Some(object) = context.as_object() else {
        return context.clone();
    };
    let mut out = serde_json::Map::with_capacity(object.len());
    for (key, value) in object {
        if key == "rounds" {
            let rounds: Vec<Value> = value
                .as_array()
                .map(|rounds| {
                    rounds
                        .iter()
                        .map(|round| {
                            let Some(fields) = round.as_object() else {
                                return round.clone();
                            };
                            let mut item = serde_json::Map::with_capacity(fields.len());
                            for (field, content) in fields {
                                if field != "messages" && field != "outline" {
                                    item.insert(field.clone(), content.clone());
                                }
                            }
                            Value::Object(item)
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.insert(key.clone(), Value::Array(rounds));
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// Instruction metadata for the lean TUI state: the tab renders the preview,
/// source, hash and token count, so the full prompt text is fetched only when
/// a raw-prompt action asks for it.
fn lean_instructions(instructions: &[Value]) -> Vec<Value> {
    instructions
        .iter()
        .map(|fragment| {
            let Some(fields) = fragment.as_object() else {
                return fragment.clone();
            };
            let mut item = serde_json::Map::new();
            for (field, value) in fields {
                if field != "text" {
                    item.insert(field.clone(), value.clone());
                }
            }
            Value::Object(item)
        })
        .collect()
}

/// Keep the live context meter moving while a run is still streaming.
///
/// The ledger's provider usage settles at the end of a turn, so the top-level
/// context fill otherwise stays at zero until `run.finished`. Each
/// `context.round` carries the compiled request's byte-based token estimates;
/// apply them against the provider-reported window so a long run shows its
/// growth as it happens. The settled provider count replaces this estimate
/// when the run finishes.
fn update_live_context(context: &mut Value, estimated: u64) {
    let window = context.get("window").and_then(Value::as_u64).unwrap_or(0);
    if window == 0 {
        return;
    }
    let percent =
        ((u128::from(estimated) * 100 + u128::from(window) / 2) / u128::from(window)).min(100);
    context["used"] = json!(estimated);
    context["percent"] = json!(percent);
    context["measured"] = json!(true);
    context["source"] = json!("estimate");
}

fn context_from_view(view: Option<automata_proto::method::ContextView>) -> Value {
    match view {
        Some(view) => {
            let percent = if view.window > 0 {
                ((u128::from(view.used) * 100 + u128::from(view.window) / 2)
                    / u128::from(view.window))
                .min(100) as u64
            } else {
                0
            };
            json!({
                "used": view.used,
                "window": view.window,
                "percent": percent,
                "model": view.model,
                "measured": true,
                "source": "provider",
                "sections": [],
            })
        }
        None => unmeasured_context(),
    }
}

/// The instructions tab's view of the role prompt the run compiles in.
fn instructions_from_card(card: &AgentCardView) -> Vec<Value> {
    let tokens = card.instructions.chars().count().div_ceil(4);
    let preview = card
        .instructions
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
    vec![json!({
        "n": 1,
        "name": card.role,
        "kind": "role",
        "source": card.prompt_file,
        "tokens": tokens,
        "active": true,
        "precedence": 1,
        "hash": card.prompt_hash,
        "injected": "every turn",
        "preview": preview,
        "text": card.instructions,
    })]
}

/// Keep the captured context rounds as one array and drop the oldest past the
/// cap, so a long session does not grow the snapshot without bound.
fn push_context_round(context: &mut Value, round: Value) -> Vec<(u64, u64)> {
    const MAX_ROUNDS: usize = 128;
    const MAX_METADATA_BYTES: usize = 256 * 1024;
    if !context.get("rounds").is_some_and(Value::is_array) {
        context["rounds"] = json!([]);
    }
    let mut evicted = Vec::new();
    if let Some(rounds) = context.get_mut("rounds").and_then(Value::as_array_mut) {
        rounds.push(round);
        let mut bytes: usize = rounds.iter().map(approximate_json_len).sum();
        while rounds.len() > MAX_ROUNDS || (bytes > MAX_METADATA_BYTES && rounds.len() > 1) {
            let old = rounds.remove(0);
            bytes = bytes.saturating_sub(approximate_json_len(&old));
            if let (Some(turn), Some(number)) = (
                old.get("turn").and_then(Value::as_u64),
                old.get("round").and_then(Value::as_u64),
            ) {
                evicted.push((turn, number));
            }
        }
    }
    evicted
}

/// Fill the provider-reported prompt and completion tokens on captured rounds.
///
/// The ledger keeps per-turn rows newest last. The web adapter only captures
/// rounds for the current attachment, so align the last N rounds with the last
/// N turns; an older session's earlier turns are not mistaken for new rounds.
fn apply_turn_usage(context: &mut Value, turns: &[TurnSpend]) {
    let Some(rounds) = context.get_mut("rounds").and_then(Value::as_array_mut) else {
        return;
    };
    let matched = turns.len().min(rounds.len());
    let turn_start = turns.len() - matched;
    let round_start = rounds.len() - matched;
    for (round, turn) in rounds[round_start..].iter_mut().zip(&turns[turn_start..]) {
        round["prompt_tokens"] = json!(turn.input);
        round["completion_tokens"] = json!(turn.output);
    }
}

fn model_options_json(view: &SessionModelView) -> Vec<Value> {
    view.offered
        .iter()
        .map(|option| {
            json!({
                "id": option.id,
                "label": option.id,
                "provider": option.provider,
                "context": option.context.unwrap_or(0),
                "context_source": option.context_source,
                "max_output": option.max_output,
                "efforts": option.efforts,
                "efforts_source": option.efforts_source,
                "default_effort": option.default_effort,
                "capabilities": option.capabilities,
                "conflicts": option.conflicts,
                "auth": "unknown",
                "current": option.id == view.model,
            })
        })
        .collect()
}

fn agent_options_json(view: &SessionAgentView) -> Vec<Value> {
    view.offered
        .iter()
        .map(|option| {
            json!({
                "id": option.id,
                "label": option.label,
                "description": option.description,
            })
        })
        .collect()
}

impl DaemonRuntime {
    /// Start or attach to `automatad serve` for `workspace`.
    ///
    /// # Errors
    ///
    /// Returns a message when the daemon cannot be started or bootstrapped.
    pub fn start(
        workspace: PathBuf,
        binary: Option<PathBuf>,
        trust_record: Option<PathBuf>,
        signals: broadcast::Sender<crate::ChangeSignal>,
    ) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&workspace)
            .map_err(|error| format!("cannot create workspace: {error}"))?;
        let socket = workspace.join("automata.sock");
        let (client, child) =
            attach_or_spawn(&workspace, &socket, binary, trust_record.as_deref())?;
        Self::bootstrap(workspace, socket, client, child, signals)
    }

    /// Attach to an already-listening daemon without launching or owning it.
    ///
    /// # Errors
    ///
    /// Returns a message when the socket cannot be reached or bootstrapped.
    pub fn attach(
        workspace: PathBuf,
        socket: PathBuf,
        signals: broadcast::Sender<crate::ChangeSignal>,
    ) -> Result<Arc<Self>, String> {
        let client = connect_socket(&socket, true)?;
        Self::bootstrap(workspace, socket, client, None, signals)
    }

    fn bootstrap(
        workspace: PathBuf,
        socket: PathBuf,
        mut client: SocketClient,
        child: Option<Child>,
        signals: broadcast::Sender<crate::ChangeSignal>,
    ) -> Result<Arc<Self>, String> {
        let listed: SessionListResult = client
            .call(Method::SessionList, &SessionList {})
            .map_err(|error| format!("session.list: {error}"))?;
        let mut ui = DaemonUi::new();
        ui.workspace_path = workspace.display().to_string();
        for summary in &listed.sessions {
            let id = summary.session.to_string();
            let title = summary
                .title
                .clone()
                .unwrap_or_else(|| String::from("Session"));
            ui.order.push(id.clone());
            ui.open_sessions.push(id.clone());
            ui.sessions
                .insert(id.clone(), DaemonSession::new(id, title, &ui.effort.model));
        }
        if let Some(first) = listed.sessions.first() {
            ui.active = first.session.to_string();
        } else {
            let initial_title = generated_session_title_with_template(
                &workspace.display().to_string(),
                "New session",
                DEFAULT_NAMING_TEMPLATE,
            );
            let created: SessionCreated = client
                .call(
                    Method::SessionCreate,
                    &SessionCreate {
                        title: Some(initial_title.clone()),
                        agent: None,
                    },
                )
                .map_err(|error| format!("session.create: {error}"))?;
            let id = created.session.to_string();
            ui.active = id.clone();
            ui.order.push(id.clone());
            ui.open_sessions.push(id.clone());
            ui.sessions.insert(
                id.clone(),
                DaemonSession::new(id, initial_title, &ui.effort.model),
            );
        }
        if let Ok(active) = SessionId::parse(&ui.active)
            && let Ok(view) = client.call::<_, SessionEffortView>(
                Method::Effort,
                &SessionEffort {
                    session: active,
                    level: None,
                },
            )
        {
            ui.effort.model = view.model;
            ui.effort.offered = view.offered;
            ui.effort.level = view.level.unwrap_or_default();
            if let Some(session) = ui.sessions.get_mut(&ui.active) {
                session.model = ui.effort.model.clone();
            }
            if let Ok(model_view) = client.call::<_, SessionModelView>(
                Method::SessionModel,
                &SessionModel {
                    session: active,
                    model: None,
                },
            ) {
                ui.models = model_options_json(&model_view);
                if let Some(session) = ui.sessions.get_mut(&ui.active) {
                    session.model = model_view.model.clone();
                }
            }
            if let Ok(agent_view) = client.call::<_, SessionAgentView>(
                Method::SessionAgent,
                &SessionAgent {
                    session: active,
                    agent: None,
                },
            ) {
                ui.agents = agent_options_json(&agent_view);
                if let Some(session) = ui.sessions.get_mut(&ui.active) {
                    session.agent = agent_view.agent.clone();
                }
            }
            if let Ok(card) = client.call::<_, AgentCardView>(
                Method::AgentCard,
                &AgentCard {
                    session: active,
                    role: None,
                },
            ) && let Some(session) = ui.sessions.get_mut(&ui.active)
            {
                session.instructions = instructions_from_card(&card);
            }
        }
        let pid = child.as_ref().map(Child::id);
        let runtime = Arc::new(Self {
            workspace: workspace.clone(),
            socket: socket.clone(),
            command: Mutex::new(client),
            state: Arc::new(Mutex::new(ui)),
            signals,
            child: Mutex::new(child),
            pid,
        });
        // Hydrate every listed session before the first snapshot: reopening
        // the TUI must show the persisted context fill and budget without
        // waiting for a new run or a session switch.
        runtime.refresh_known_sessions();
        runtime.spawn_subscriber()?;
        runtime.spawn_kernel_poller();
        Ok(runtime)
    }

    /// Poll the active session's kernel health so a start failure, crash or
    /// automatic restart reaches the TUI snapshot without another user action.
    fn spawn_kernel_poller(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name(String::from("automata-web-kernel-poller"))
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(350));
                    let Some(runtime) = weak.upgrade() else {
                        break;
                    };
                    let active = lock(&runtime.state).active.clone();
                    let Ok(session) = SessionId::parse(&active) else {
                        continue;
                    };
                    let Ok(view) = runtime.call::<KernelStatusView, _>(
                        Method::KernelStatus,
                        &KernelStatusGet { session },
                    ) else {
                        continue;
                    };
                    let value = json!({
                        "session": view.session.to_string(),
                        "state": view.state,
                        "pid": view.pid,
                        "error": view.error,
                        "restarts": view.restarts,
                        "crashed": view.crashed,
                        "generation": view.generation,
                    });
                    let changed = {
                        let mut ui = lock(&runtime.state);
                        if ui.kernel.as_ref() == Some(&value) {
                            false
                        } else {
                            ui.kernel = Some(value);
                            ui.revision = ui.revision.saturating_add(1);
                            true
                        }
                    };
                    if changed {
                        let signal = {
                            let ui = lock(&runtime.state);
                            crate::ChangeSignal::from_parts(ui.epoch, ui.revision)
                        };
                        let _ = runtime.signals.send(signal);
                    }
                    drop(runtime);
                }
            });
    }

    fn spawn_subscriber(self: &Arc<Self>) -> Result<(), String> {
        // Probe the subscription once before returning so a daemon that cannot
        // serve events is reported at startup rather than silently never
        // updating the UI.
        {
            let mut probe = connect_socket(&self.socket, false)?;
            let _: Subscription = probe
                .call(
                    Method::Subscribe,
                    &Subscribe {
                        from: Some(0),
                        sessions: None,
                    },
                )
                .map_err(|error| format!("subscribe: {error}"))?;
        }
        let runtime = Arc::clone(self);
        let _ = thread::Builder::new()
            .name(String::from("automata-web-daemon-events"))
            .spawn(move || {
                let mut cursor = 0_u64;
                loop {
                    let Ok(mut subscriber) = connect_socket(&runtime.socket, false) else {
                        thread::sleep(Duration::from_millis(150));
                        continue;
                    };
                    let Ok(subscription) = subscriber.call::<_, Subscription>(
                        Method::Subscribe,
                        &Subscribe {
                            from: Some(cursor),
                            sessions: None,
                        },
                    ) else {
                        thread::sleep(Duration::from_millis(150));
                        continue;
                    };
                    if cursor > 0 {
                        // Reconnect/resync: rehydrate context and budget from the
                        // durable daemon rather than trusting a stale snapshot.
                        runtime.refresh_known_sessions();
                    }
                    let page_end = subscription.cursor;
                    let more = subscription.more;
                    loop {
                        match subscriber.next_event() {
                            Ok(event) => {
                                if event.seq > cursor {
                                    cursor = event.seq;
                                }
                                let replay = event.seq <= page_end;
                                runtime.apply_event(event, replay);
                                if more && cursor >= page_end {
                                    break;
                                }
                            }
                            Err(ClientError::Timeout) => {
                                if more && cursor >= page_end {
                                    break;
                                }
                            }
                            Err(ClientError::Closed) => break,
                            Err(_) => break,
                        }
                    }
                    if more {
                        continue;
                    }
                    // The connection ended after a page or a live session; a
                    // short pause keeps a dead daemon from spinning.
                    thread::sleep(Duration::from_millis(120));
                }
            });
        Ok(())
    }

    fn commit(&self) -> Value {
        let (signal, snapshot) = {
            let mut ui = lock(&self.state);
            ui.revision = ui.revision.saturating_add(1);
            (
                crate::ChangeSignal::from_parts(ui.epoch, ui.revision),
                ui.snapshot(),
            )
        };
        let _ = self.signals.send(signal);
        snapshot
    }

    /// The active session id, without building a snapshot.
    #[must_use]
    pub fn active_id(&self) -> String {
        lock(&self.state).active.clone()
    }

    /// Current snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        lock(&self.state).snapshot()
    }

    /// Lean snapshot for the TUI: the heavy tab sections are fetched lazily.
    #[must_use]
    pub fn snapshot_tui(&self) -> Value {
        lock(&self.state).snapshot_tui()
    }

    /// One lazy page of the active session transcript.
    #[must_use]
    pub fn transcript_page(&self, before: Option<usize>, limit: usize) -> Value {
        let ui = lock(&self.state);
        let blocks = ui
            .sessions
            .get(&ui.active)
            .map_or(&[][..], |session| session.transcript.as_slice());
        transcript_page_value(&ui.active, blocks, before, limit)
    }

    /// Cheap epoch and revision pair for polling clients.
    #[must_use]
    pub fn revision(&self) -> (u64, u64) {
        let ui = lock(&self.state);
        (ui.epoch, ui.revision)
    }

    /// One captured context round expanded from its durable round file, with
    /// current token usage overlaid from the session metadata.
    fn expand_context_round(
        &self,
        session_id: &str,
        metadata: &Value,
        runs: &BTreeMap<(u64, u64), String>,
    ) -> Value {
        let turn = metadata.get("turn").and_then(Value::as_u64).unwrap_or(0);
        let number = metadata.get("round").and_then(Value::as_u64).unwrap_or(0);
        let path = runs.get(&(turn, number)).map(|run| {
            self.workspace
                .join(".automata")
                .join("sessions")
                .join(session_id)
                .join("context")
                .join(format!("{run}_{turn}_{number}.json"))
        });
        let mut round = path
            .and_then(|path| std::fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or_else(|| metadata.clone());
        if let Some(metadata) = metadata.as_object() {
            for field in ["prompt_tokens", "completion_tokens"] {
                if let Some(value) = metadata.get(field) {
                    round[field] = value.clone();
                }
            }
        }
        round
    }

    /// The active session's captured context rounds, with their messages.
    #[must_use]
    pub fn context_rounds(&self) -> Vec<Value> {
        let (session_id, metadata, runs) = {
            let ui = lock(&self.state);
            let Some(session) = ui.sessions.get(&ui.active) else {
                return Vec::new();
            };
            let metadata = session
                .context
                .get("rounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            (session.id.clone(), metadata, session.context_runs.clone())
        };
        metadata
            .iter()
            .map(|round| self.expand_context_round(&session_id, round, &runs))
            .collect()
    }

    /// One captured context round by its turn and round numbers.
    #[must_use]
    pub fn context_round(&self, turn: u64, round: u64) -> Option<Value> {
        let (session_id, metadata, runs) = {
            let ui = lock(&self.state);
            let session = ui.sessions.get(&ui.active)?;
            let metadata = session
                .context
                .get("rounds")
                .and_then(Value::as_array)?
                .iter()
                .find(|item| {
                    item.get("turn").and_then(Value::as_u64) == Some(turn)
                        && item.get("round").and_then(Value::as_u64) == Some(round)
                })?
                .clone();
            (session.id.clone(), metadata, session.context_runs.clone())
        };
        Some(self.expand_context_round(&session_id, &metadata, &runs))
    }

    fn refresh_context(&self, session_id: &str) {
        let Ok(session) = SessionId::parse(session_id) else {
            return;
        };
        let Ok(report) = self.call::<BudgetReport, _>(Method::BudgetGet, &BudgetGet { session })
        else {
            return;
        };
        let mut context = context_from_view(report.context);
        let presence: std::collections::BTreeMap<String, String> = report
            .providers
            .iter()
            .map(|provider| {
                let state = match &provider.key {
                    automata_proto::method::KeyPresence::Present { .. } => "present",
                    automata_proto::method::KeyPresence::Absent => "absent",
                    automata_proto::method::KeyPresence::Unknown { .. }
                    | automata_proto::method::KeyPresence::NotReported => "unknown",
                };
                (provider.name.clone(), state.to_owned())
            })
            .collect();
        let money = report.money.map(|money| {
            json!({
                "currency": money.currency,
                "micros": money.micros,
                "priced_turns": money.priced_turns,
                "unpriced_turns": money.unpriced_turns,
            })
        });
        let hidden: Vec<Value> = report
            .hidden
            .iter()
            .map(|item| {
                json!({
                    "kind": item.kind,
                    "totals": {
                        "turns": item.totals.turns,
                        "input": item.totals.input,
                        "cache_read": item.totals.cache_read,
                        "cache_write": item.totals.cache_write,
                        "output": item.totals.output,
                        "reasoning": item.totals.reasoning,
                        "weighted": item.totals.weighted,
                        "priced_turns": item.totals.priced_turns,
                        "unpriced_turns": item.totals.unpriced_turns,
                    },
                    "money": item.money.as_ref().map(|money| json!({
                        "currency": money.currency,
                        "micros": money.micros,
                        "priced_turns": money.priced_turns,
                        "unpriced_turns": money.unpriced_turns,
                    })),
                })
            })
            .collect();
        let pricing = serde_json::to_value(&report.pricing).unwrap_or_else(|_| json!([]));
        let children = serde_json::to_value(&report.children).unwrap_or_else(|_| json!([]));
        let budget = json!({
            "hidden": hidden,
            "pricing": pricing,
            "children": children,
            "totals": {
                "turns": report.totals.turns,
                "input": report.totals.input,
                "cache_read": report.totals.cache_read,
                "cache_write": report.totals.cache_write,
                "output": report.totals.output,
                "reasoning": report.totals.reasoning,
                "weighted": report.totals.weighted,
                "priced_turns": report.totals.priced_turns,
                "unpriced_turns": report.totals.unpriced_turns,
            },
            "money": money,
            "pool": {
                "credits": report.pool.credits,
                "credits_committed": report.pool.credits_committed,
                "credits_available": report.pool.credits_available,
                "tokens_per_credit": report.pool.tokens_per_credit,
                "capacity": report.pool.capacity,
                "spent": report.pool.spent,
                "reserved": report.pool.reserved,
                "available": report.pool.available,
                "deficit": report.pool.deficit,
                "live": report.pool.live,
            },
            "notes": report.notes,
        });
        let mut ui = lock(&self.state);
        if let Some(session) = ui.sessions.get_mut(session_id) {
            let rounds = session
                .context
                .get_mut("rounds")
                .map_or_else(|| json!([]), std::mem::take);
            context["rounds"] = rounds;
            apply_turn_usage(&mut context, &report.turns);
            session.context = context;
            session.budget = budget;
        }
        for model in &mut ui.models {
            if let Some(provider) = model.get("provider").and_then(Value::as_str)
                && let Some(state) = presence.get(provider)
            {
                model["auth"] = json!(state);
            }
        }
    }

    fn refresh_known_sessions(&self) {
        let known: Vec<String> = {
            let ui = lock(&self.state);
            ui.order.clone()
        };
        for id in known {
            self.refresh_context(&id);
        }
    }

    fn refresh_active(&self) -> Result<(), ActionError> {
        let (id, _) = self.active_session()?;
        let session = SessionId::parse(&id)
            .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
        let model_view: Option<SessionModelView> = self
            .call::<SessionModelView, _>(
                Method::SessionModel,
                &SessionModel {
                    session,
                    model: None,
                },
            )
            .ok();
        let agent_view: Option<SessionAgentView> = self
            .call::<SessionAgentView, _>(
                Method::SessionAgent,
                &SessionAgent {
                    session,
                    agent: None,
                },
            )
            .ok();
        let effort_view: Option<SessionEffortView> = self
            .call::<SessionEffortView, _>(
                Method::Effort,
                &SessionEffort {
                    session,
                    level: None,
                },
            )
            .ok();
        let card_view: Option<AgentCardView> = self
            .call::<AgentCardView, _>(
                Method::AgentCard,
                &AgentCard {
                    session,
                    role: None,
                },
            )
            .ok();
        self.refresh_context(&id);
        {
            let mut ui = lock(&self.state);
            if let Some(view) = model_view {
                ui.models = model_options_json(&view);
                ui.effort.model = view.model.clone();
                if let Some(active) = ui.sessions.get_mut(&id) {
                    active.model = view.model;
                }
            }
            if let Some(view) = agent_view {
                ui.agents = agent_options_json(&view);
                if let Some(active) = ui.sessions.get_mut(&id) {
                    active.agent = view.agent;
                }
            }
            if let Some(view) = effort_view {
                ui.effort.level = view.level.unwrap_or_default();
                ui.effort.model = view.model;
                ui.effort.offered = view.offered;
            }
            if let Some(card) = card_view
                && let Some(active) = ui.sessions.get_mut(&id)
            {
                active.instructions = instructions_from_card(&card);
            }
        }
        Ok(())
    }

    fn apply_event(&self, event: EventEnvelope, replay: bool) {
        {
            let mut ui = lock(&self.state);
            if event.seq <= ui.last_seq {
                return;
            }
            ui.last_seq = event.seq;
        }
        let Some(session_id) = event.session else {
            return;
        };
        let session_key = session_id.to_string();
        if event.kind == "run.finished" || event.kind == "turn.settled" {
            // Refresh before the status or mid-run cost is visible: a reader
            // that polls on `status == complete` must already see provider usage,
            // and a running session shows exact cost after each settled call.
            {
                let mut ui = lock(&self.state);
                ui.ensure_session(&session_key);
            }
            self.refresh_context(&session_key);
        }
        let mut dispatch_stop: Option<String> = None;
        {
            let mut ui = lock(&self.state);
            let pending_checkpoint = if event.kind == "prompt.submitted" {
                ui.pending_checkpoints.pop_front()
            } else {
                None
            };
            ui.revision = ui.revision.saturating_add(1);
            let session = ui.ensure_session(&session_key);
            session.updated_at = now_ms();
            let data = &event.data;
            match event.kind.as_str() {
                "prompt.submitted" => {
                    session.status = String::from("streaming");
                    session.run_active = !replay;
                    session.run_phase = if replay {
                        String::new()
                    } else {
                        String::from("waiting_model")
                    };
                    session.run_started_ms = now_ms();
                    session.last_activity_ms = session.run_started_ms;
                    session.section_open = false;
                    let message_id = format!("user-{}", event.seq);
                    let text = data.get("text").and_then(Value::as_str).unwrap_or("");
                    let origin = data.get("origin").and_then(Value::as_str).unwrap_or("user");
                    if origin == "user" {
                        if let Some(pending) = session.transcript.iter_mut().rev().find(|block| {
                            block.get("type") == Some(&json!("user"))
                                && block.get("pending") == Some(&json!(true))
                                && block.get("text").and_then(Value::as_str) == Some(text)
                        }) {
                            pending["id"] = json!(message_id);
                            pending["origin"] = json!(origin);
                            if let Some(object) = pending.as_object_mut() {
                                object.remove("pending");
                            }
                        } else {
                            session.transcript.push(json!({
                                "type": "user", "id": message_id,
                                "text": text, "origin": origin
                            }));
                        }
                    } else {
                        let kind = data
                            .get("system_kind")
                            .and_then(Value::as_str)
                            .filter(|kind| !kind.is_empty())
                            .unwrap_or(origin);
                        let summary = text
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(160)
                            .collect::<String>();
                        let title = match kind {
                            "goal" => "Goal continuation",
                            "wake" => "Harness wake",
                            "notification" => "Notification",
                            "wait" => "Wait signal",
                            other => other,
                        };
                        session.transcript.push(json!({
                            "type": "system",
                            "id": format!("system-{}", event.seq),
                            "system_kind": kind,
                            "title": title,
                            "summary": summary,
                            "text": text,
                            "collapsed": true,
                        }));
                    }
                    if let Some(checkpoint) = pending_checkpoint {
                        session.workspace_checkpoints.insert(message_id, checkpoint);
                    }
                    session.run_events.push(json!({"label": "Prompt submitted", "detail": format!("seq {}", event.seq)}));
                }
                "notify.raised" => {
                    let message = data.get("message").and_then(Value::as_str).unwrap_or("");
                    if !message.is_empty() {
                        let severity = data
                            .get("severity")
                            .and_then(Value::as_str)
                            .unwrap_or("info");
                        session.transcript.push(json!({
                            "type": "system",
                            "id": format!("system-notify-{}", event.seq),
                            "system_kind": "notification",
                            "title": severity,
                            "summary": message.lines().next().unwrap_or("").chars().take(160).collect::<String>(),
                            "text": message,
                            "severity": severity,
                            "collapsed": true,
                        }));
                    }
                }
                "prompt.injected" => {
                    session.status = String::from("streaming");
                    session.section_open = false;
                    let text = data.get("text").and_then(Value::as_str).unwrap_or("");
                    let origin = data
                        .get("origin")
                        .and_then(Value::as_str)
                        .unwrap_or("steer");
                    if !text.is_empty() {
                        if let Some(position) = session
                            .queue
                            .iter()
                            .position(|item| item.get("text").and_then(Value::as_str) == Some(text))
                        {
                            session.queue.remove(position);
                        }
                        let injected_kind = data
                            .get("system_kind")
                            .and_then(Value::as_str)
                            .filter(|kind| !kind.is_empty());
                        if origin == "harness" || injected_kind.is_some() {
                            if origin == "harness" {
                                ensure_section(session, event.seq);
                            }
                            let kind = injected_kind.unwrap_or("harness");
                            let title = data
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|title| !title.is_empty())
                                .unwrap_or(match kind {
                                    "agent_switch" => "Agent switch",
                                    "harness" => "Harness continuation",
                                    other => other,
                                });
                            push_injected_system_block(session, event.seq, kind, title, text);
                        } else {
                            session.transcript.push(json!({
                                "type": "user",
                                "id": format!("user-injected-{}", event.seq),
                                "text": text,
                                "origin": origin,
                            }));
                        }
                    }
                }
                "run.started" => {
                    session.status = String::from("streaming");
                    session.run_active = !replay;
                    session.run_phase = if replay {
                        String::new()
                    } else {
                        String::from("waiting_model")
                    };
                    session.run_started_ms = now_ms();
                    session.last_activity_ms = session.run_started_ms;
                    session.current_run =
                        data.get("run").and_then(Value::as_str).map(str::to_owned);
                    session.delta_block = None;
                    session.section_open = false;
                }
                "turn.delta" => {
                    let text = data.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        if !replay {
                            session.run_active = true;
                            session.run_phase = String::from("streaming");
                            session.last_activity_ms = now_ms();
                        }
                        ensure_section(session, event.seq);
                        let key = stream_key(data);
                        let contiguous = session
                            .delta_block
                            .is_some_and(|index| index + 1 == session.transcript.len());
                        if session.current_run.as_deref() != Some(key.as_str()) || !contiguous {
                            session.current_run = Some(key);
                            session.delta_block = None;
                        }
                        if let Some(index) = session.delta_block {
                            if let Some(block) = session.transcript.get_mut(index) {
                                let old = block.get("text").and_then(Value::as_str).unwrap_or("");
                                block["text"] = json!(format!("{old}{text}"));
                            }
                        } else {
                            let index = session.transcript.len();
                            session.transcript.push(json!({
                                "type": "say", "id": format!("delta-{}", event.seq),
                                "say_kind": "markdown", "title": "", "text": text
                            }));
                            session.delta_block = Some(index);
                        }
                    }
                }
                "reasoning.delta" => {
                    if !replay {
                        session.run_active = true;
                        session.run_phase = String::from("streaming");
                        session.last_activity_ms = now_ms();
                    }
                    ensure_section(session, event.seq);
                    apply_reasoning_delta(
                        &mut session.transcript,
                        &mut session.thought_block,
                        &mut session.reasoning_run,
                        &event.data,
                    );
                }
                "reasoning.block" => {
                    ensure_section(session, event.seq);
                    apply_reasoning_block(
                        &mut session.transcript,
                        &mut session.thought_block,
                        &mut session.reasoning_run,
                        &event.data,
                    );
                }
                "reasoning.finished" => {
                    apply_reasoning_finished(
                        &mut session.transcript,
                        &mut session.thought_block,
                        &mut session.reasoning_run,
                        &event.data,
                    );
                }
                "section" => {
                    let title = data.get("title").and_then(Value::as_str).unwrap_or("");
                    let summary = data.get("summary").and_then(Value::as_str).unwrap_or("");
                    apply_section_event(session, event.seq, title, summary);
                }
                "say" => {
                    ensure_section(session, event.seq);
                    let kind = data
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("markdown");
                    let text = data.get("text").and_then(Value::as_str).unwrap_or("");
                    let title = data.get("title").and_then(Value::as_str).unwrap_or("");
                    if kind == "diagram" {
                        session.transcript.push(json!({
                            "type": "say", "id": format!("say-{}", event.seq), "say_kind": "diagram",
                            "title": title, "text": text, "labels": [text]
                        }));
                    } else {
                        session.transcript.push(json!({
                            "type": "say", "id": format!("say-{}", event.seq), "say_kind": kind,
                            "title": title, "text": text
                        }));
                    }
                }
                "display" => {
                    let display_kind = data.get("kind").and_then(Value::as_str).unwrap_or("");
                    if display_kind == "closing"
                        && let Some(fact) = data.get("data").and_then(Value::as_object)
                    {
                        ensure_section(session, event.seq);
                        apply_closing_display(
                            &mut session.transcript,
                            &mut session.delta_block,
                            event.seq,
                            fact,
                        );
                    }
                    if display_kind == "graph_view" {
                        session.graph = data.get("data").cloned().unwrap_or(Value::Null);
                    }
                    if display_kind == "delegate" {
                        let agents = data
                            .get("data")
                            .and_then(|data| data.get("agents"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        session.subagents = agents
                            .into_iter()
                            .map(|agent| {
                                let role = agent
                                    .get("role")
                                    .and_then(Value::as_str)
                                    .unwrap_or("implementer");
                                let state = agent
                                    .get("state")
                                    .and_then(Value::as_str)
                                    .unwrap_or("queued");
                                let id = agent
                                    .get("id")
                                    .or_else(|| agent.get("transcript"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let summary =
                                    agent.get("summary").and_then(Value::as_str).unwrap_or("");
                                let error =
                                    agent.get("error").and_then(Value::as_str).unwrap_or("");
                                let elapsed = agent
                                    .get("elapsed")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .or_else(|| {
                                        agent
                                            .get("elapsed_ms")
                                            .and_then(Value::as_u64)
                                            .filter(|ms| *ms > 0)
                                            .map(|ms| {
                                                let tenths = ms.saturating_add(50) / 100;
                                                format!("{}.{}s", tenths / 10, tenths % 10)
                                            })
                                    })
                                    .unwrap_or_default();
                                let mut trace = Vec::new();
                                if !summary.is_empty() {
                                    trace.push(summary.to_owned());
                                }
                                if !error.is_empty() {
                                    trace.push(error.to_owned());
                                }
                                json!({
                                    "kind": "delegate",
                                    "id": id,
                                    "name": id,
                                    "role": role,
                                    "status": state,
                                    "state": state,
                                    "task": agent.get("task").cloned().unwrap_or(Value::Null),
                                    "model": agent.get("model").cloned().unwrap_or(Value::Null),
                                    "effort": "",
                                    "tokens": agent.get("tokens").cloned().unwrap_or(Value::Null),
                                    "elapsed": elapsed,
                                    "cost": agent.get("cost").cloned().unwrap_or(Value::Null),
                                    "lane": agent.get("lane").cloned().unwrap_or(Value::Null),
                                    "result": summary,
                                    "error": error,
                                    "finding": "",
                                    "last_event": if !error.is_empty() { error } else { summary },
                                    "trace": trace,
                                })
                            })
                            .collect();
                    }
                    if display_kind == "symbols"
                        && let Some(fact) = data.get("data").and_then(Value::as_object)
                    {
                        let terminal = fact
                            .get("terminal")
                            .and_then(Value::as_str)
                            .unwrap_or("main")
                            .to_owned();
                        let removed: Vec<String> = fact
                            .get("removed")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let incoming: Vec<Value> = fact
                            .get("symbols")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let current_cell = session.cells.saturating_sub(1) as u64;
                        let rows = session.symbols.entry(terminal.clone()).or_default();
                        rows.retain(|row| {
                            let name = row.get("name").and_then(Value::as_str).unwrap_or("");
                            !removed.iter().any(|gone| gone == name)
                                && !incoming.iter().any(|new| {
                                    new.get("name").and_then(Value::as_str) == Some(name)
                                })
                        });
                        for mut row in incoming {
                            if let Some(object) = row.as_object_mut() {
                                object.insert(
                                    String::from("terminal_id"),
                                    Value::String(terminal.clone()),
                                );
                                object
                                    .entry(String::from("cell_n"))
                                    .or_insert_with(|| json!(current_cell));
                            }
                            rows.push(row);
                        }
                        rows.sort_by(|left, right| {
                            left.get("name")
                                .and_then(Value::as_str)
                                .cmp(&right.get("name").and_then(Value::as_str))
                        });
                    }
                    if display_kind == "show"
                        && let Some(fact) = data.get("data").and_then(Value::as_object)
                    {
                        let targets = fact.get("targets").cloned().unwrap_or_else(|| json!([]));
                        let mut block = json!({
                            "type": "show",
                            "id": format!("show-{}", event.seq),
                            "show_kind": fact.get("kind").cloned().unwrap_or(Value::Null),
                            "value": fact.get("value").cloned().unwrap_or(Value::Null),
                            "fallback": fact.get("fallback").cloned().unwrap_or(Value::Null),
                            "targets": targets,
                        });
                        if let Some(context) = fact.get("context") {
                            block["context"] = context.clone();
                        }
                        session.transcript.push(block);
                    }
                }
                "context.round" => {
                    let call = data.get("call").and_then(Value::as_u64).unwrap_or(0);
                    let attempt = data.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                    let estimated = data
                        .get("estimated_tokens")
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            data.get("messages")
                                .and_then(Value::as_array)
                                .map(|messages| {
                                    messages
                                        .iter()
                                        .filter_map(|message| {
                                            message.get("tokens_est").and_then(Value::as_u64)
                                        })
                                        .sum()
                                })
                        })
                        .unwrap_or(0);
                    if estimated > 0 {
                        update_live_context(&mut session.context, estimated);
                    }
                    let evicted = push_context_round(
                        &mut session.context,
                        json!({
                            "turn": call,
                            "round": attempt,
                            "prompt_tokens": estimated,
                            "completion_tokens": 0,
                        }),
                    );
                    for key in evicted {
                        session.context_runs.remove(&key);
                    }
                    if let Some(run) = data.get("run").and_then(Value::as_str) {
                        session.context_runs.insert((call, attempt), run.to_owned());
                    }
                }
                "tool_call.started" => {
                    let tool = data.get("tool").and_then(Value::as_str).unwrap_or("");
                    if !replay {
                        session.run_active = true;
                        session.run_phase = String::from("tool");
                        session.last_activity_ms = now_ms();
                    }
                    session.delta_block = None;
                    if tool == "repl" || tool == "rerun" {
                        ensure_section(session, event.seq);
                        let n = session.cells;
                        let call = data
                            .get("call")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("replay-{}", event.seq));
                        // The durable log records a tool call as arguments,
                        // not code; the replay is lossy but keeps the cell
                        // and its summary visible after a daemon restart.
                        let code = data
                            .get("code")
                            .or_else(|| data.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let rerun_of = data.get("rerun_of").and_then(Value::as_u64);
                        if let Some(existing) = session.transcript.iter_mut().find(|block| {
                            block.get("type") == Some(&json!("cell"))
                                && block.get("n") == Some(&json!(n))
                        }) {
                            existing["code"] = json!(code);
                            existing["state"] = json!("running");
                            existing["call"] = json!(call);
                        } else {
                            let mut block = json!({
                                "type": "cell", "id": format!("cell-{n}"), "n": n, "code": code,
                                "state": "running", "stdout": "", "result": "", "annotations": []
                            });
                            if let Some(of) = rerun_of {
                                block["rerun_of"] = json!(of);
                            }
                            session.transcript.push(block);
                        }
                        if !call.is_empty() {
                            session.call_to_cell.insert(call, n);
                        }
                        session.cells = n + 1;
                        session.status = String::from("streaming");
                    }
                }
                "tool_call.finished" if replay => {
                    // The live event is reduced to a summary before it reaches
                    // the durable log. Apply it only while replaying history:
                    // the live path closes cells through cell.finished, which
                    // carries the full output.
                    let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    let summary = data.get("summary").and_then(Value::as_str).unwrap_or("");
                    let state = if ok { "ok" } else { "error" };
                    if let Some(block) = session.transcript.iter_mut().rev().find(|block| {
                        block.get("type") == Some(&json!("cell"))
                            && block.get("state") == Some(&json!("running"))
                    }) {
                        block["state"] = json!(state);
                        block["result"] = json!(summary);
                    }
                    session.status = String::from("complete");
                }
                "cell.finished" => {
                    let n = data
                        .get("call")
                        .and_then(Value::as_str)
                        .and_then(|call| session.call_to_cell.get(call).copied())
                        .or_else(|| {
                            data.get("index")
                                .and_then(Value::as_u64)
                                .map(|v| v as usize)
                        })
                        .unwrap_or(0);
                    let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    let raw_status = data.get("status").and_then(Value::as_str).unwrap_or("");
                    let output = data.get("output").and_then(Value::as_str).unwrap_or("");
                    let value = data.get("value").and_then(Value::as_str).unwrap_or("");
                    let state = if ok {
                        "ok"
                    } else if raw_status == "interrupted" || raw_status == "cancelled" {
                        "cancelled"
                    } else {
                        "error"
                    };
                    if let Some(block) = session.transcript.iter_mut().find(|block| {
                        block.get("type") == Some(&json!("cell"))
                            && block.get("n") == Some(&json!(n))
                    }) {
                        block["state"] = json!(state);
                        block["stdout"] = json!(output);
                        block["result"] = json!(value);
                        if state == "error" {
                            block["traceback"] = json!(output);
                        }
                    }
                }
                "ask.asked" => {
                    let question = data
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let prompt = data
                        .get("prompt")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let options = data
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    session.transcript.push(json!({
                        "type": "permission", "id": question, "action": "operator.ask", "resource": "operator",
                        "ask": prompt, "prompt": prompt, "options": options,
                        "state": "pending"
                    }));
                    session.status = String::from("permission");
                    if !replay {
                        session.run_phase = String::from("permission");
                        session.last_activity_ms = now_ms();
                    }
                }
                "ask.answered" => {
                    let question = data.get("question").and_then(Value::as_str).unwrap_or("");
                    let state = data
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("answered");
                    if let Some(block) = session.transcript.iter_mut().find(|block| {
                        block.get("type") == Some(&json!("permission"))
                            && block.get("id") == Some(&json!(question))
                    }) {
                        if block.get("action").and_then(Value::as_str) == Some("operator.ask") {
                            block["state"] = json!(state);
                            if let Some(answer) =
                                data.get("answer").filter(|value| !value.is_null())
                            {
                                block["answer"] = answer.clone();
                            }
                        } else {
                            block["state"] = json!(if state == "answered" {
                                "approved"
                            } else {
                                "denied"
                            });
                        }
                    }
                    if session.status == "permission" {
                        session.status = String::from("streaming");
                        if !replay {
                            session.run_phase = String::from("tool");
                            session.last_activity_ms = now_ms();
                        }
                    }
                }
                "goal.updated" => {
                    session.goal = data.get("goal").cloned().unwrap_or(Value::Null);
                    let detail = session
                        .goal
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("cleared");
                    session
                        .run_events
                        .push(json!({"label": "Goal updated", "detail": detail}));
                }
                "run.finished" => {
                    let stop = data
                        .get("stop")
                        .and_then(Value::as_str)
                        .unwrap_or("stop.answer");
                    session.run_active = false;
                    session.run_phase.clear();
                    session.last_activity_ms = now_ms();
                    session.status = match stop {
                        "stop.cancelled" | "cancelled" => String::from("stopped"),
                        "stop.failed" | "failed" => String::from("error"),
                        _ => String::from("complete"),
                    };
                    dispatch_stop = Some(stop.to_owned());
                    session
                        .run_events
                        .push(json!({"label": "Run finished", "detail": stop}));
                    push_run_recap(session, event.seq, stop);
                }
                "error.recorded" => {
                    let code = data.get("code").and_then(Value::as_str).unwrap_or("error");
                    let message = data.get("message").and_then(Value::as_str).unwrap_or("");
                    session
                        .run_events
                        .push(json!({"label": "Error", "detail": format!("{code}: {message}")}));
                    ui.error = Some(format!("{code}: {message}"));
                }
                "session.renamed" => {
                    if let Some(title) = data
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                    {
                        session.title = title.to_owned();
                    }
                }
                _ => {}
            }
        }
        if let Some(stop) = dispatch_stop {
            let _ =
                self.daemon_queue_action(&session_key, "dispatch", None, None, None, Some(stop));
        }
        // Signaling only keeps a long replay or a fast event burst from
        // building (and broadcasting) a snapshot per event: subscribers read
        // the current state when they wake up.
        let _ = replay;
        let signal = {
            let ui = lock(&self.state);
            crate::ChangeSignal::from_parts(ui.epoch, ui.revision)
        };
        let _ = self.signals.send(signal);
    }

    /// Route one queue operation to the daemon-owned durable queue and mirror
    /// the resulting state into the adapter snapshot.
    fn daemon_queue_action(
        &self,
        session_id: &str,
        action: &str,
        text: Option<String>,
        id: Option<String>,
        reason: Option<String>,
        finished: Option<String>,
    ) -> Result<SessionQueueView, ActionError> {
        self.daemon_queue_action_mode(session_id, action, text, id, reason, finished, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn daemon_queue_action_mode(
        &self,
        session_id: &str,
        action: &str,
        text: Option<String>,
        id: Option<String>,
        reason: Option<String>,
        finished: Option<String>,
        mode: Option<String>,
    ) -> Result<SessionQueueView, ActionError> {
        let session = SessionId::parse(session_id)
            .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
        let view = self.call::<SessionQueueView, _>(
            Method::SessionQueue,
            &SessionQueue {
                session,
                action: action.to_owned(),
                text,
                id,
                reason,
                finished,
                mode,
            },
        )?;
        let mut ui = lock(&self.state);
        if let Some(active) = ui.sessions.get_mut(session_id) {
            active.queue =
                view.items
                    .iter()
                    .map(|item| {
                        QueueItemProjection {
                            id: item.id.clone(),
                            text: item.text.clone(),
                            created_at_ms: item.created_at_ms,
                            mode: item.mode.clone(),
                            attachments: item.attachments.clone(),
                            claimed: item.claimed,
                            dispatch: item.dispatch.as_ref().map(|dispatch| {
                                QueueDispatchProjection {
                                    model: dispatch.model.clone(),
                                    effort: dispatch.effort.clone(),
                                    agent: dispatch.agent.clone(),
                                    permissions: dispatch.permissions.clone(),
                                }
                            }),
                        }
                        .to_json()
                    })
                    .collect();
            active.queue_paused = view.paused.clone();
            if view.items.iter().any(|item| item.claimed) {
                active.status = String::from("streaming");
                active.run_active = true;
                active.run_phase = String::from("waiting_model");
                active.run_started_ms = now_ms();
                active.last_activity_ms = active.run_started_ms;
            }
        }
        ui.revision = ui.revision.saturating_add(1);
        Ok(view)
    }

    fn call<T: serde::de::DeserializeOwned, P: serde::Serialize>(
        &self,
        method: Method,
        params: &P,
    ) -> Result<T, ActionError> {
        let mut client = lock(&self.command);
        client
            .call(method, params)
            .map_err(|error| ActionError::new("daemon_error", error.to_string()))
    }

    fn active_session(&self) -> Result<(String, String), ActionError> {
        let ui = lock(&self.state);
        let session = ui
            .sessions
            .get(&ui.active)
            .ok_or_else(|| ActionError::new("invalid_state", "there is no active session"))?;
        Ok((session.id.clone(), session.status.clone()))
    }

    /// Synchronous daemon-backed actions.
    pub fn apply_sync(&self, action: &Value) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "`type` is required"))?;
        match kind {
            "reset" => Err(ActionError::new(
                "unsupported_in_daemon_mode",
                "scenario reset is a fixture action and is not available against a live daemon",
            )),
            "set_style" => {
                let style = action.get("style").and_then(Value::as_str).unwrap_or("");
                if !valid_style_name(style) {
                    return Err(ActionError::new("invalid_style", "unknown style"));
                }
                {
                    let mut ui = lock(&self.state);
                    ui.style = style.to_owned();
                    if let Some(theme) = action.get("theme").and_then(Value::as_str)
                        && valid_theme_name(theme)
                    {
                        ui.theme = theme.to_owned();
                    } else if ThemeCatalog::bundled().get(&ui.theme).is_err() {
                        ui.theme = String::from("signal");
                    }
                }
                Ok(self.commit())
            }
            "set_theme" => {
                let theme = action.get("theme").and_then(Value::as_str).unwrap_or("");
                if !valid_theme_name(theme) {
                    return Err(ActionError::new("invalid_theme", "unknown theme"));
                }
                lock(&self.state).theme = theme.to_owned();
                Ok(self.commit())
            }
            "new_session" => {
                let workspace = action
                    .get("workspace")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.workspace.display().to_string());
                let topic = action
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or("New session");
                let title = action
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        let template = action
                            .get("naming_template")
                            .and_then(Value::as_str)
                            .unwrap_or(DEFAULT_NAMING_TEMPLATE);
                        generated_session_title_with_template(&workspace, topic, template)
                    });
                let created: SessionCreated = self.call(
                    Method::SessionCreate,
                    &SessionCreate {
                        title: Some(title.clone()),
                        agent: None,
                    },
                )?;
                let id = created.session.to_string();
                {
                    let mut ui = lock(&self.state);
                    let model = ui.effort.model.clone();
                    ui.order.retain(|existing| existing != &id);
                    ui.order.insert(0, id.clone());
                    ui.open_sessions.retain(|existing| existing != &id);
                    ui.open_sessions.push(id.clone());
                    ui.sessions
                        .insert(id.clone(), DaemonSession::new(id.clone(), title, &model));
                    ui.active = id;
                }
                self.refresh_active()?;
                Ok(self.commit())
            }
            "rename_session" => {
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
                {
                    let mut ui = lock(&self.state);
                    let key = target
                        .map(str::to_owned)
                        .unwrap_or_else(|| ui.active.clone());
                    let session = ui.sessions.get_mut(&key).ok_or_else(|| {
                        ActionError::new("unknown_session", "that session does not exist")
                    })?;
                    session.title = title;
                    session.updated_at = now_ms();
                }
                Ok(self.commit())
            }
            "delete_session" => {
                let target = action.get("session").and_then(Value::as_str);
                {
                    let mut ui = lock(&self.state);
                    if ui.sessions.len() <= 1 {
                        return Err(ActionError::new(
                            "invalid_state",
                            "cannot delete the last session",
                        ));
                    }
                    let key = target
                        .map(str::to_owned)
                        .unwrap_or_else(|| ui.active.clone());
                    if ui.sessions.remove(&key).is_none() {
                        return Err(ActionError::new(
                            "unknown_session",
                            "that session does not exist",
                        ));
                    }
                    let removed_position = ui.open_sessions.iter().position(|id| id == &key);
                    ui.open_sessions.retain(|existing| existing != &key);
                    ui.order.retain(|existing| existing != &key);
                    if ui.active == key {
                        let next_open = removed_position.and_then(|position| {
                            ui.open_sessions
                                .get(position)
                                .or_else(|| {
                                    position
                                        .checked_sub(1)
                                        .and_then(|previous| ui.open_sessions.get(previous))
                                })
                                .cloned()
                        });
                        ui.active = next_open
                            .or_else(|| ui.order.first().cloned())
                            .unwrap_or_default();
                    }
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.updated_at = now_ms();
                    }
                }
                let _ = self.refresh_active();
                Ok(self.commit())
            }
            "provider_connect" => {
                let provider = action
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let api_key = action
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if provider.is_empty() || api_key.is_empty() {
                    return Err(ActionError::new(
                        "invalid_request",
                        "provider and api_key are required",
                    ));
                }
                let credential =
                    json!({"type": "credential_set", "provider": provider, "value": api_key});
                let _ = self.apply_sync(&credential);
                let models: Vec<String> = action
                    .get("models")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                {
                    let mut ui = lock(&self.state);
                    ui.provider_connected = Some(provider);
                    ui.provider_models = models;
                }
                Ok(self.commit())
            }
            "select_session" => {
                let Some(session_id) = action.get("session").and_then(Value::as_str) else {
                    return Err(ActionError::new("invalid_request", "`session` is required"));
                };
                let parsed = SessionId::parse(session_id)
                    .map_err(|error| ActionError::new("invalid_session", error.to_string()))?;
                let resumed: SessionResumed =
                    self.call(Method::SessionResume, &SessionResume { session: parsed })?;
                let reopen_position = match action.get("position") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_u64().ok_or_else(|| {
                        ActionError::new(
                            "invalid_request",
                            "tab position must be a non-negative integer",
                        )
                    })? as usize),
                };
                let key = resumed.session.to_string();
                {
                    let mut ui = lock(&self.state);
                    if !ui.sessions.contains_key(&key) {
                        let model = ui.effort.model.clone();
                        ui.order.push(key.clone());
                        ui.sessions.insert(
                            key.clone(),
                            DaemonSession::new(
                                key.clone(),
                                resumed.title.unwrap_or_else(|| String::from("Session")),
                                &model,
                            ),
                        );
                    }
                    ui.active = key.clone();
                    if !ui.open_sessions.iter().any(|id| id == &key) {
                        let position = reopen_position
                            .unwrap_or(ui.open_sessions.len())
                            .min(ui.open_sessions.len());
                        ui.open_sessions.insert(position, key);
                    }
                }
                self.refresh_active()?;
                Ok(self.commit())
            }
            "close_session_tab" => {
                let target = action.get("session").and_then(Value::as_str);
                let (active_id, position, next_id) = {
                    let mut ui = lock(&self.state);
                    let active_id = ui.active.clone();
                    let closing = target
                        .map(str::to_owned)
                        .unwrap_or_else(|| active_id.clone());
                    let Some(position) = ui.open_sessions.iter().position(|id| id == &closing)
                    else {
                        return Err(ActionError::new(
                            "unknown_tab",
                            "that session is not open in a tab",
                        ));
                    };
                    ui.open_sessions.remove(position);
                    let next_id = if closing == active_id {
                        let next = ui
                            .open_sessions
                            .get(position)
                            .or_else(|| {
                                position
                                    .checked_sub(1)
                                    .and_then(|previous| ui.open_sessions.get(previous))
                            })
                            .cloned();
                        if let Some(next) = &next {
                            ui.active = next.clone();
                        }
                        next
                    } else {
                        None
                    };
                    (closing, position, next_id)
                };
                let _ = (active_id, position);
                if next_id.is_some() {
                    self.refresh_active()?;
                }
                Ok(self.commit())
            }
            "set_effort" => {
                let level = action.get("level").and_then(Value::as_str).unwrap_or("");
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionEffortView = self.call(
                    Method::Effort,
                    &SessionEffort {
                        session,
                        level: Some(level.to_owned()),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    ui.effort.model = view.model.clone();
                    ui.effort.offered = view.offered.clone();
                    ui.effort.level = view.level.unwrap_or_default();
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.model = view.model;
                    }
                }
                self.refresh_active()?;
                Ok(self.commit())
            }
            "set_model" => {
                let model = action.get("model").and_then(Value::as_str).unwrap_or("");
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionModelView = self.call::<SessionModelView, _>(
                    Method::SessionModel,
                    &SessionModel {
                        session,
                        model: Some(model.to_owned()),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    ui.models = model_options_json(&view);
                    ui.effort.model = view.model.clone();
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.model = view.model;
                    }
                }
                self.refresh_active()?;
                Ok(self.commit())
            }
            "set_agent" => {
                let agent = action.get("agent").and_then(Value::as_str).unwrap_or("");
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionAgentView = self.call::<SessionAgentView, _>(
                    Method::SessionAgent,
                    &SessionAgent {
                        session,
                        agent: Some(agent.to_owned()),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    ui.agents = agent_options_json(&view);
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.agent = view.agent;
                    }
                }
                Ok(self.commit())
            }
            "credential_set" => {
                let provider = action.get("provider").and_then(Value::as_str).unwrap_or("");
                let value = action.get("value").and_then(Value::as_str).unwrap_or("");
                if provider.trim().is_empty() || value.is_empty() {
                    return Err(ActionError::new(
                        "invalid_request",
                        "credential_set requires provider and value",
                    ));
                }
                let _: CredentialSetResult = self.call::<CredentialSetResult, _>(
                    Method::CredentialSet,
                    &CredentialSet {
                        provider: provider.to_owned(),
                        value: value.to_owned(),
                    },
                )?;
                self.refresh_active()?;
                Ok(self.commit())
            }
            "refresh" => {
                self.refresh_active()?;
                Ok(self.commit())
            }
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown action `{kind}`"),
            )),
        }
    }

    /// The raw conversation revision the rewind confirmation is based on.
    ///
    /// `open_rewind` reads `{"revision": ...}`; the generic `apply` returns a
    /// projected snapshot for the UI's other actions, so this action is asked
    /// directly and the result reaches the client unchanged.
    pub fn rewind_revision(&self) -> Result<Value, ActionError> {
        let (id, _) = self.active_session()?;
        let session = SessionId::parse(&id)
            .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
        let view: SessionRewindView = self.call(
            Method::SessionRewind,
            &SessionRewind {
                session,
                action: String::from("get"),
                kept_id: None,
                hidden: None,
                expected_revision: None,
            },
        )?;
        Ok(json!({"revision": view.revision}))
    }

    /// Forward one action to the daemon and update the projected snapshot.
    pub fn apply(&self, action: &Value) -> Result<Value, ActionError> {
        let kind = action
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ActionError::new("invalid_request", "`type` is required"))?;
        match kind {
            "repl" => {
                let code = action.get("code").and_then(Value::as_str).unwrap_or("");
                if code.trim().is_empty() {
                    return Err(ActionError::new(
                        "invalid_request",
                        "`code` must not be empty",
                    ));
                }
                let (id, status) = self.active_session()?;
                if status == "streaming" || status == "permission" {
                    return Err(ActionError::new(
                        "busy",
                        "a run is already in flight for this session",
                    ));
                }
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let _: PromptAccepted = self.call(
                    Method::SessionRepl,
                    &SessionRepl {
                        session,
                        code: code.to_owned(),
                        rerun_of: None,
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.status = String::from("streaming");
                        active.run_active = true;
                        active.run_phase = String::from("waiting_model");
                        active.run_started_ms = now_ms();
                        active.last_activity_ms = active.run_started_ms;
                    }
                }
                Ok(self.commit())
            }
            "replay" => {
                let (id, _) = self.active_session()?;
                let result: ReplayResult = self.call(Method::Replay, &Replay { session: id })?;
                Ok(json!({"replay": result}))
            }
            "submit" => {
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
                        format!(
                            "prompt exceeds {MAX_PROMPT_CHARS} characters; shorten it and try again"
                        ),
                    ));
                }
                let (id, status) = self.active_session()?;
                if let Ok(checkpoint) = crate::checkpoint::capture(&self.workspace) {
                    lock(&self.state).pending_checkpoints.push_back(checkpoint);
                }
                let paused = lock(&self.state)
                    .sessions
                    .get(&id)
                    .is_some_and(|session| session.paused);
                if status == "streaming" || status == "permission" || paused {
                    // A busy or paused session queues the prompt in the
                    // daemon-owned durable queue instead of refusing it.
                    let mode = action
                        .get("mode")
                        .and_then(Value::as_str)
                        .filter(|mode| matches!(*mode, "queue" | "next_round"))
                        .map(str::to_owned);
                    self.daemon_queue_action_mode(
                        &id,
                        "enqueue",
                        Some(trimmed.to_owned()),
                        None,
                        None,
                        None,
                        mode,
                    )?;
                    return Ok(self.commit());
                }
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let _: PromptAccepted = self.call(
                    Method::SessionPrompt,
                    &SessionPrompt {
                        session,
                        text: trimmed.to_owned(),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    let active_key = ui.active.clone();
                    let revision = ui.revision.saturating_add(1);
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.status = String::from("streaming");
                        active.run_active = true;
                        active.run_phase = String::from("waiting_model");
                        active.run_started_ms = now_ms();
                        active.last_activity_ms = active.run_started_ms;
                        active.updated_at = now_ms();
                        // Optimistic echo: the user's message appears at once,
                        // and prompt.submitted replaces this pending block by
                        // matching text instead of adding a second one. If the
                        // event won the race and already appended the block,
                        // do not echo a duplicate.
                        let already = active.transcript.iter().rev().any(|block| {
                            block.get("type") == Some(&json!("user"))
                                && block.get("text").and_then(Value::as_str) == Some(trimmed)
                                && block.get("pending") != Some(&json!(true))
                        });
                        if !already {
                            active.transcript.push(json!({
                                "type": "user",
                                "id": format!("user-pending-{revision}"),
                                "text": trimmed,
                                "pending": true,
                            }));
                        }
                    }
                }
                Ok(self.commit())
            }
            "queue_cancel" => {
                let (id, _) = self.active_session()?;
                let wanted = action.get("id").and_then(Value::as_str).map(str::to_owned);
                self.daemon_queue_action(&id, "cancel", None, wanted, None, None)?;
                Ok(self.commit())
            }
            "queue_update" => {
                let (id, _) = self.active_session()?;
                let wanted = action.get("id").and_then(Value::as_str).map(str::to_owned);
                let text = action
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mode = action
                    .get("mode")
                    .and_then(Value::as_str)
                    .filter(|mode| matches!(*mode, "queue" | "next_round"))
                    .map(str::to_owned);
                self.daemon_queue_action_mode(&id, "update", text, wanted, None, None, mode)?;
                Ok(self.commit())
            }
            "harness_pause" | "harness_resume" | "pause_harness" | "resume_harness" => {
                let paused = matches!(kind, "harness_pause" | "pause_harness");
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionPauseView = self.call(
                    Method::SessionPause,
                    &SessionPause {
                        session,
                        paused: Some(paused),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.paused = view.paused;
                    }
                }
                if !view.paused {
                    let _ = self.daemon_queue_action(
                        &id,
                        "dispatch",
                        None,
                        None,
                        None,
                        Some(String::from("stop.answer")),
                    );
                }
                Ok(self.commit())
            }
            "queue_take" => {
                let (id, _) = self.active_session()?;
                let wanted = action.get("id").and_then(Value::as_str).map(str::to_owned);
                let view = self
                    .daemon_queue_action(&id, "take", None, wanted, None, None)
                    .map_err(|error| {
                        if error.message().contains("no queued prompt") {
                            ActionError::new("queue_empty", "no queued prompt to take")
                        } else {
                            error
                        }
                    })?;
                let mut snapshot = self.commit();
                if let Some(item) = view.taken {
                    snapshot["taken"] = json!({
                        "id": item.id,
                        "text": item.text,
                        "created_at": item.created_at_ms,
                    });
                }
                Ok(snapshot)
            }
            "queue_clear" => {
                let (id, _) = self.active_session()?;
                self.daemon_queue_action(&id, "clear", None, None, None, None)?;
                Ok(self.commit())
            }
            "queue_resume" => {
                let (id, _) = self.active_session()?;
                self.daemon_queue_action(&id, "resume", None, None, None, None)?;
                self.daemon_queue_action(
                    &id,
                    "dispatch",
                    None,
                    None,
                    None,
                    Some(String::from("stop.answer")),
                )?;
                Ok(self.commit())
            }
            "rewind_revision" => self.rewind_revision(),
            "rewind_undo" => {
                let (id, status) = self.active_session()?;
                if status == "streaming" || status == "permission" {
                    return Err(ActionError::new(
                        "busy",
                        "stop the active run before undoing a rewind",
                    ));
                }
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let _: SessionRewindView = self.call(
                    Method::SessionRewind,
                    &SessionRewind {
                        session,
                        action: String::from("undo"),
                        kept_id: None,
                        hidden: None,
                        expected_revision: None,
                    },
                )?;
                let mut ui = lock(&self.state);
                let Some(session) = ui.sessions.get_mut(&id) else {
                    return Err(ActionError::new("invalid_state", "no active session"));
                };
                restore_rewound_suffix(
                    &mut session.transcript,
                    &mut session.hidden_transcript,
                    &mut session.rewind_note_id,
                    &mut session.rewind_hidden_count,
                );
                invalidate_after_rewind(
                    &mut session.delta_block,
                    &mut session.thought_block,
                    &mut session.reasoning_run,
                    &mut session.current_run,
                    &mut session.context,
                );
                session.context_runs.clear();
                ui.revision = ui.revision.saturating_add(1);
                drop(ui);
                Ok(self.commit())
            }
            "rewind_fork" => {
                let expected_revision = action
                    .get("expected_revision")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        ActionError::new(
                            "invalid_request",
                            "fork needs the conversation revision the confirmation was based on",
                        )
                    })?;
                let index = action
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| ActionError::new("invalid_request", "index is required"))?;
                let (id, status) = self.active_session()?;
                if status == "streaming" || status == "permission" {
                    return Err(ActionError::new(
                        "busy",
                        "stop the active run before forking the conversation",
                    ));
                }
                let (kept_id, hidden) = {
                    let ui = lock(&self.state);
                    let session = ui
                        .sessions
                        .get(&id)
                        .ok_or_else(|| ActionError::new("invalid_state", "no active session"))?;
                    let target = session.transcript.get(index).ok_or_else(|| {
                        ActionError::new("invalid_request", "message no longer exists")
                    })?;
                    let kind = target.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(kind, "user" | "system" | "say" | "closing" | "thought") {
                        return Err(ActionError::new(
                            "unsafe_boundary",
                            "fork only at a completed message boundary",
                        ));
                    }
                    let kept_id = target
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            ActionError::new("invalid_request", "a fork target needs an id")
                        })?;
                    let hidden = session.transcript.len().saturating_sub(index + 1);
                    (kept_id, hidden)
                };
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionRewindView = self.call(
                    Method::SessionRewind,
                    &SessionRewind {
                        session,
                        action: String::from("fork"),
                        kept_id: Some(kept_id),
                        hidden: Some(hidden as u64),
                        expected_revision: Some(expected_revision),
                    },
                )?;
                let forked = view
                    .forked
                    .ok_or_else(|| ActionError::new("invalid_state", "daemon returned no fork"))?
                    .to_string();
                {
                    let mut ui = lock(&self.state);
                    let Some(source) = ui.sessions.get(&id) else {
                        return Err(ActionError::new("invalid_state", "no active session"));
                    };
                    let branch = fork_session_projection(source, forked.clone(), index);
                    ui.order.retain(|existing| existing != &forked);
                    ui.order.push(forked.clone());
                    ui.open_sessions.retain(|existing| existing != &forked);
                    ui.open_sessions.push(forked.clone());
                    ui.sessions.insert(forked.clone(), branch);
                    ui.active = forked;
                }
                self.refresh_active()?;
                Ok(self.commit())
            }
            "rewind" => {
                let expected_revision = action
                    .get("expected_revision")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        ActionError::new(
                            "invalid_request",
                            "rewind needs the conversation revision the confirmation was based on",
                        )
                    })?;
                let index = action
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| ActionError::new("invalid_request", "`index` is required"))?;
                let (id, status) = self.active_session()?;
                if status == "streaming" || status == "permission" {
                    return Err(ActionError::new(
                        "busy",
                        "stop the active run before rewinding the conversation",
                    ));
                }
                let mut ui = lock(&self.state);
                let note_id = format!("rewind-{}", ui.revision.saturating_add(1));
                let Some(session) = ui.sessions.get_mut(&id) else {
                    return Err(ActionError::new("invalid_state", "no active session"));
                };
                let Some((kind, kept_id)) = session.transcript.get(index).and_then(|target| {
                    target.get("type").and_then(Value::as_str).map(|kind| {
                        (
                            kind.to_owned(),
                            target.get("id").and_then(Value::as_str).map(str::to_owned),
                        )
                    })
                }) else {
                    return Err(ActionError::new(
                        "invalid_request",
                        "message no longer exists",
                    ));
                };
                if !matches!(kind.as_str(), "user" | "say" | "closing" | "thought") {
                    return Err(ActionError::new(
                        "unsafe_boundary",
                        "rewind only at a completed message boundary",
                    ));
                }
                let Some(kept_id) = kept_id else {
                    return Err(ActionError::new(
                        "invalid_request",
                        "a rewind target needs an id",
                    ));
                };
                let hidden = session.transcript.len().saturating_sub(index + 1);
                let restore_workspace = action
                    .get("restore_workspace")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let restore_checkpoint = if restore_workspace {
                    let checkpoint = session
                        .workspace_checkpoints
                        .get(&kept_id)
                        .cloned()
                        .ok_or_else(|| {
                            ActionError::new(
                                "workspace_checkpoint_missing",
                                "no Git workspace checkpoint was recorded for this message; workspace was not restored",
                            )
                        })?;
                    Some(checkpoint)
                } else {
                    None
                };
                drop(ui);
                let session_id = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let _: SessionRewindView = self.call(
                    Method::SessionRewind,
                    &SessionRewind {
                        session: session_id,
                        action: String::from("to"),
                        kept_id: Some(kept_id),
                        hidden: Some(hidden as u64),
                        expected_revision: Some(expected_revision),
                    },
                )?;
                if let Some(checkpoint) = &restore_checkpoint {
                    crate::checkpoint::restore(&self.workspace, checkpoint)
                        .map_err(|error| ActionError::new("workspace_restore_failed", error))?;
                }
                // The daemon paused the queue marker; mirror its state.
                let _ = self.daemon_queue_action(&id, "list", None, None, None, None)?;
                let mut ui = lock(&self.state);
                let Some(session) = ui.sessions.get_mut(&id) else {
                    return Err(ActionError::new("invalid_state", "no active session"));
                };
                let archived = session.transcript.len().saturating_sub(index + 1);
                hide_rewound_suffix(
                    &mut session.transcript,
                    &mut session.hidden_transcript,
                    index + 1,
                );
                session.rewind_hidden_count = archived;
                session.rewind_note_id = Some(note_id.clone());
                let restore_note = if restore_checkpoint.is_some() {
                    format!(
                        " Workspace restored from its Git checkpoint ({} tracked, {} untracked files captured). {} Kernel state is unchanged; the audit log keeps the hidden events.",
                        restore_checkpoint
                            .as_ref()
                            .map_or(0, |checkpoint| checkpoint.tracked),
                        restore_checkpoint
                            .as_ref()
                            .map_or(0, |checkpoint| checkpoint.untracked),
                        crate::checkpoint::LIMITATIONS,
                    )
                } else {
                    String::from(
                        " Files and kernel state are unchanged; the audit log keeps the hidden events.",
                    )
                };
                session.transcript.push(json!({
                    "type": "note",
                    "id": note_id,
                    "text": format!(
                        "Conversation rewound to message {index}. {hidden} later message(s) hidden from this conversation.{restore_note}"
                    ),
                }));
                invalidate_after_rewind(
                    &mut session.delta_block,
                    &mut session.thought_block,
                    &mut session.reasoning_run,
                    &mut session.current_run,
                    &mut session.context,
                );
                session.context_runs.clear();
                ui.revision = ui.revision.saturating_add(1);
                drop(ui);
                Ok(self.commit())
            }
            "attachment_put" | "attachment_get" | "attachment_list" | "attachment_gc" => {
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let keep = action
                    .get("keep")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let (protocol_action, name, data, attachment_id) = match kind {
                    "attachment_put" => (
                        "put",
                        action
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        action
                            .get("data")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        None,
                    ),
                    "attachment_get" => (
                        "get",
                        None,
                        None,
                        action.get("id").and_then(Value::as_str).map(str::to_owned),
                    ),
                    "attachment_gc" => ("gc", None, None, None),
                    _ => ("list", None, None, None),
                };
                let view: SessionAttachmentView = self.call(
                    Method::SessionAttachment,
                    &SessionAttachment {
                        session,
                        action: protocol_action.to_owned(),
                        name,
                        data,
                        id: attachment_id,
                        upload_id: None,
                        offset: None,
                        expected_id: None,
                        keep,
                    },
                )?;
                Ok(json!({
                    "items": view.items,
                    "attachment": view.attachment,
                    "data": view.data,
                }))
            }
            "cancel" => {
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let result: CancelResult = self.call(
                    Method::SessionCancel,
                    &SessionCancel {
                        session,
                        run: None,
                        job: None,
                    },
                )?;
                if !result.cancelled {
                    return Err(ActionError::new("not_running", "there is no run to stop"));
                }
                Ok(self.commit())
            }
            "rerun" => {
                let target = action.get("cell").and_then(Value::as_u64).unwrap_or(0) as usize;
                let (id, status) = self.active_session()?;
                if status == "streaming" || status == "permission" {
                    return Err(ActionError::new(
                        "busy",
                        "a run is already in flight for this session",
                    ));
                }
                let code = {
                    let ui = lock(&self.state);
                    let session = ui.sessions.get(&ui.active).ok_or_else(|| {
                        ActionError::new("invalid_state", "there is no active session")
                    })?;
                    let block = session
                        .transcript
                        .iter()
                        .find(|block| {
                            block.get("type") == Some(&json!("cell"))
                                && block.get("n") == Some(&json!(target))
                        })
                        .ok_or_else(|| {
                            ActionError::new("unknown_cell", "that cell does not exist")
                        })?;
                    block
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let _: PromptAccepted = self.call(
                    Method::SessionRepl,
                    &SessionRepl {
                        session,
                        code,
                        rerun_of: Some(target),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.status = String::from("streaming");
                        active.run_active = true;
                        active.run_phase = String::from("waiting_model");
                        active.run_started_ms = now_ms();
                        active.last_activity_ms = active.run_started_ms;
                    }
                }
                Ok(self.commit())
            }
            "goal_action" => {
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let view: SessionGoalView = self.call(
                    Method::SessionGoal,
                    &SessionGoal {
                        session,
                        action: action
                            .get("action")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        objective: action
                            .get("objective")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        tokens: action.get("tokens").and_then(Value::as_u64),
                        turns: action
                            .get("turns")
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok()),
                        evidence: action
                            .get("evidence")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    },
                )?;
                {
                    let mut ui = lock(&self.state);
                    let active_key = ui.active.clone();
                    if let Some(active) = ui.sessions.get_mut(&active_key) {
                        active.goal = view
                            .goal
                            .map(|goal| serde_json::to_value(goal).unwrap_or(Value::Null))
                            .unwrap_or(Value::Null);
                    }
                }
                Ok(self.commit())
            }
            "ask_answer" => {
                let question = action
                    .get("question")
                    .or_else(|| action.get("permission"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if question.is_empty() {
                    return Err(ActionError::new("invalid_request", "question is required"));
                }
                let (id, _) = self.active_session()?;
                let session = SessionId::parse(&id)
                    .map_err(|error| ActionError::new("invalid_state", error.to_string()))?;
                let reply = ask_reply_from_action(action)?;
                let _: automata_proto::method::AskAnswerResult = self.call(
                    Method::AskAnswer,
                    &AskAnswerParams {
                        session,
                        question: question.to_owned(),
                        answer: reply,
                    },
                )?;
                Ok(self.commit())
            }
            "reset" | "set_style" | "set_theme" | "new_session" | "select_session"
            | "close_session_tab" | "set_effort" | "set_model" | "set_agent" | "credential_set"
            | "refresh" | "rename_session" | "delete_session" | "provider_connect" => {
                self.apply_sync(action)
            }
            _ => Err(ActionError::new(
                "unknown_action",
                format!("unknown action `{kind}`"),
            )),
        }
    }

    /// Workspace directory this adapter serves.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Daemon Unix socket path.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether this adapter launched the daemon child.
    #[must_use]
    pub fn owns_child(&self) -> bool {
        lock(&self.child).is_some()
    }

    /// PID of the daemon child, when this adapter launched it.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Whether any session has an active streaming or permission turn.
    #[must_use]
    pub fn busy(&self) -> bool {
        lock(&self.state)
            .sessions
            .values()
            .any(DaemonSession::is_busy)
    }
}

impl Drop for DaemonRuntime {
    fn drop(&mut self) {
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn connect_socket(socket: &Path, timeout: bool) -> Result<SocketClient, String> {
    let stream = UnixStream::connect(socket)
        .map_err(|error| format!("cannot connect to {}: {error}", socket.display()))?;
    if timeout {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));
    }
    let writer = stream
        .try_clone()
        .map_err(|error| format!("cannot clone socket: {error}"))?;
    let mut client = Client::new(BufReader::new(stream), writer);
    let hello = Hello::new(
        PROTOCOL,
        ClientInfo::new("automata-web", Some(env!("CARGO_PKG_VERSION").to_owned()))
            .with_surface(automata_core::Surface::Web),
        FeatureSet::server(),
    );
    client
        .handshake(hello)
        .map_err(|error| format!("daemon handshake: {error}"))?;
    Ok(client)
}

fn daemon_binary(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("daemon binary {} does not exist", path.display()));
    }
    if let Some(path) = std::env::var_os("AUTOMATA_DAEMON") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("automatad");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    let cwd_sibling = std::env::current_dir()
        .unwrap_or_default()
        .join("target/debug/automatad");
    if cwd_sibling.is_file() {
        return Ok(cwd_sibling);
    }
    Err(String::from(
        "automatad binary not found beside automata-web; build `cargo build -p automata-daemon --bin automatad` or set AUTOMATA_DAEMON",
    ))
}

/// Build one `ask.answer` reply from a client action.
///
/// The action carries exactly one of `index` (a closed-set option),
/// `text` (a free-text answer), or `decline: true`.
fn ask_reply_from_action(action: &Value) -> Result<AskAnswerReply, ActionError> {
    let index = action.get("index").and_then(Value::as_u64);
    let text = action.get("text").and_then(Value::as_str);
    let decline = action
        .get("decline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match (index, text, decline) {
        (Some(index), None, false) => {
            let index = usize::try_from(index)
                .map_err(|_| ActionError::new("invalid_request", "index is too large"))?;
            Ok(AskAnswerReply {
                index: Some(index),
                decline: false,
                text: None,
            })
        }
        (None, Some(text), false) if !text.trim().is_empty() => Ok(AskAnswerReply {
            index: None,
            decline: false,
            text: Some(text.to_owned()),
        }),
        (None, None, true) => Ok(AskAnswerReply {
            index: None,
            decline: true,
            text: None,
        }),
        _ => Err(ActionError::new(
            "invalid_request",
            "ask_answer needs exactly one of index, non-empty text, or decline: true",
        )),
    }
}

/// Replace the streamed raw closing with the structured transcript block.
///
/// The implementer's closing is streamed as ordinary text, so the last open
/// `say` block holds the JSON object. A valid `closing` display fact turns that
/// block into the rendered closing; a client that sees the fact after a tool
/// call, or after the delta block closed, appends the block instead.
fn fork_session_projection(source: &DaemonSession, id: String, index: usize) -> DaemonSession {
    let title = format!("{} (fork)", source.title);
    let mut branch = DaemonSession::new(id, title, &source.model);
    branch.agent = source.agent.clone();
    branch.transcript = fork_transcript(&source.transcript, index);
    branch
}

fn attach_or_spawn(
    workspace: &Path,
    socket: &Path,
    explicit_binary: Option<PathBuf>,
    trust_record: Option<&Path>,
) -> Result<(SocketClient, Option<Child>), String> {
    if socket.exists()
        && let Ok(client) = connect_socket(socket, true)
    {
        return Ok((client, None));
    }
    let binary = daemon_binary(explicit_binary)?;
    let log_path = workspace.join("daemon-web.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| format!("cannot open {}: {error}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("cannot clone log handle: {error}"))?;
    let python_path = std::env::var_os("AUTOMATA_PYTHON_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if let Some(explicit) = std::env::var_os("AUTOMATA_TEST_PYTHON_PATH") {
                let path = PathBuf::from(explicit);
                if path.join("automata_runtime/__init__.py").is_file() {
                    return path;
                }
            }
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
            for ancestor in manifest.ancestors() {
                for candidate in [
                    ancestor.join("python"),
                    ancestor.join("base/python"),
                    ancestor.join("automata-base/python"),
                    ancestor.join("components/base/python"),
                ] {
                    if candidate.join("automata_runtime/__init__.py").is_file() {
                        return candidate;
                    }
                }
            }
            panic!(
                "cannot find the Base python runtime; set AUTOMATA_PYTHON_PATH or AUTOMATA_TEST_PYTHON_PATH"
            );
        });
    let mut command = Command::new(&binary);
    command
        .args(["serve", "--root"])
        .arg(workspace)
        .arg("--socket")
        .arg(socket);
    if let Some(record) = trust_record {
        command.arg("--trust-record").arg(record);
    }
    let child = command
        .current_dir(workspace)
        .env("AUTOMATA_PYTHON_PATH", &python_path)
        .env("AUTOMATA_WEB_MANAGED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(client) = connect_socket(socket, true) {
            return Ok((client, Some(child)));
        }
        thread::sleep(Duration::from_millis(30));
    }
    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    Err(format!(
        "daemon did not accept the socket {} within 15s: {}",
        socket.display(),
        log_text
            .lines()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .join(" | ")
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        DaemonRuntime, DaemonSession, DaemonUi, SNAPSHOT_BUILDS, TUI_TRANSCRIPT_WINDOW_BLOCKS,
        TUI_TRANSCRIPT_WINDOW_BYTES, apply_closing_display, apply_reasoning_block,
        apply_reasoning_delta, apply_reasoning_finished, apply_section_event,
        ask_reply_from_action, context_from_view, ensure_section, fork_session_projection,
        hide_rewound_suffix, invalidate_after_rewind, push_injected_system_block, push_run_recap,
        restore_rewound_suffix, run_recap_text, transcript_page_value, tui_transcript_window,
    };
    use crate::ChangeSignal;
    use automata_core::SessionId;
    use automata_proto::client::Client;
    use automata_proto::event::EventEnvelope;
    use automata_proto::method::ContextView;
    use serde_json::{Value, json};
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::sync::broadcast;

    fn runtime_for_test(ui: DaemonUi) -> (Arc<DaemonRuntime>, broadcast::Receiver<ChangeSignal>) {
        let (stream, _peer) = UnixStream::pair().expect("socket pair");
        let reader = BufReader::new(stream.try_clone().expect("dup stream"));
        let client = Client::new(reader, stream);
        let (signals, receiver) = broadcast::channel(8);
        let runtime = Arc::new(DaemonRuntime {
            workspace: PathBuf::from("/tmp/automata-web-test"),
            socket: PathBuf::from("/tmp/automata-web-test.sock"),
            command: Mutex::new(client),
            state: Arc::new(Mutex::new(ui)),
            signals,
            child: Mutex::new(None),
            pid: None,
        });
        (runtime, receiver)
    }

    #[test]
    fn replayed_run_without_terminal_event_is_interrupted_not_streaming() {
        let mut ui = DaemonUi::new();
        let session = SessionId::generate().to_string();
        ui.active = session.clone();
        ui.ensure_session(&session);
        let (runtime, _receiver) = runtime_for_test(ui);
        runtime.apply_event(
            EventEnvelope {
                seq: 1,
                session: Some(SessionId::parse(&session).expect("session id")),
                kind: String::from("prompt.submitted"),
                data: json!({"text": "hi", "origin": "user"}),
            },
            true,
        );
        let snapshot = runtime.snapshot_tui();
        assert_eq!(snapshot["status"], json!("interrupted"));
        assert_eq!(snapshot["run_state"]["active"], json!(false));
    }

    #[test]
    fn a_delta_event_signals_without_building_a_snapshot() {
        let mut ui = DaemonUi::new();
        let session = SessionId::generate().to_string();
        ui.active = session.clone();
        ui.ensure_session(&session);
        let (runtime, mut receiver) = runtime_for_test(ui);
        let before = SNAPSHOT_BUILDS.with(std::cell::Cell::get);
        let revision_before = super::lock(&runtime.state).revision;
        runtime.apply_event(
            EventEnvelope {
                seq: 1,
                session: Some(SessionId::parse(&session).expect("session id")),
                kind: String::from("turn.delta"),
                data: json!({"run": "run_1", "call": 1, "attempt": 1, "text": "hi"}),
            },
            false,
        );
        let after = SNAPSHOT_BUILDS.with(std::cell::Cell::get);
        assert_eq!(after, before, "a delta broadcast must not build a snapshot");
        let signal = receiver.try_recv().expect("revision signal");
        assert!(
            signal.revision > revision_before,
            "the signal names the advanced revision"
        );
    }

    #[test]
    fn an_injected_agent_switch_is_a_collapsed_system_block() {
        let mut ui = DaemonUi::new();
        let session = ui.ensure_session("sess_switch");
        session.transcript.push(json!({
            "type": "user", "id": "user-pending-1", "text": "two", "pending": true
        }));
        push_injected_system_block(
            session,
            9,
            "agent_switch",
            "Switch to Plan",
            "[agent switch] line one\nline two",
        );
        assert_eq!(session.transcript.len(), 2);
        let block = &session.transcript[0];
        assert_eq!(block["type"], "system");
        assert_eq!(block["id"], "system-agent_switch-9");
        assert_eq!(block["system_kind"], "agent_switch");
        assert_eq!(block["title"], "Switch to Plan");
        assert_eq!(block["summary"], "[agent switch] line one");
        assert_eq!(block["text"], "[agent switch] line one\nline two");
        assert_eq!(block["collapsed"], true);
        assert_eq!(session.transcript[1]["id"], "user-pending-1");
    }

    #[test]
    fn recap_names_steps_calls_and_outcome_since_the_latest_prompt() {
        let transcript = vec![
            json!({"type": "user", "id": "u0", "text": "old task"}),
            json!({"type": "section", "title": "Old work"}),
            json!({"type": "cell", "state": "ok"}),
            json!({"type": "user", "id": "u1", "text": "new task"}),
            json!({"type": "section", "title": "Fix parser tests"}),
            json!({"type": "cell", "state": "error"}),
            json!({"type": "cell", "state": "ok"}),
            json!({"type": "section", "title": "Run checks"}),
        ];
        let text = run_recap_text(&transcript, "stop.answer");
        assert_eq!(
            text,
            "Session recap: 2 steps (Fix parser tests; Run checks); 2 tool calls, 1 failed; answered."
        );
        assert!(!text.contains("Old work"), "{text}");
    }

    #[test]
    fn recap_is_appended_after_the_answer_outside_the_activity_section() {
        let mut ui = DaemonUi::new();
        let session = ui.ensure_session("sess_recap");
        session
            .transcript
            .push(json!({"type": "user", "id": "u1", "text": "task"}));
        session
            .transcript
            .push(json!({"type": "cell", "state": "ok"}));
        session.section_open = true;
        push_run_recap(session, 7, "stop.cancelled");
        assert!(!session.section_open);
        let last = session.transcript.last().expect("a recap block");
        assert_eq!(last["type"], "recap");
        assert_eq!(last["id"], "recap-7");
        assert_eq!(last["text"], "Session recap: 1 tool call; cancelled.");
    }

    #[test]
    fn context_projection_uses_provider_measurement_and_unknown_before_first_call() {
        let unknown = context_from_view(None);
        assert!(unknown["used"].is_null());
        assert!(unknown["percent"].is_null());
        assert_eq!(unknown["measured"], false);
        let measured = context_from_view(Some(ContextView {
            used: 53_760,
            window: 128_000,
            model: String::from("deepseek-flash"),
        }));
        assert_eq!(measured["used"], 53_760);
        assert_eq!(measured["window"], 128_000);
        assert_eq!(measured["percent"], 42);
        assert_eq!(measured["measured"], true);
        assert_eq!(measured["source"], "provider");
        assert_eq!(measured["model"], "deepseek-flash");
        let capped = context_from_view(Some(ContextView {
            used: 200_000,
            window: 128_000,
            model: String::from("shrunk"),
        }));
        assert_eq!(capped["percent"], 100, "window meter stays bounded");
        assert_eq!(capped["used"], 200_000);
    }

    #[test]
    fn lean_snapshot_omits_heavy_tab_payloads() {
        let mut ui = DaemonUi::new();
        ui.active = String::from("sess_test");
        let session = ui.ensure_session("sess_test");
        session.cells = 1;
        session.transcript.push(json!({
            "type": "cell", "id": "cell-0", "n": 0, "code": "value = 1",
            "state": "ok", "stdout": "", "result": "1", "annotations": []
        }));
        session.context = json!({
            "used": 1, "window": 10, "percent": 10,
            "rounds": [{
                "turn": 1, "round": 1, "prompt_tokens": 1, "completion_tokens": 2,
                "messages": [{"role": "user", "n": 1, "tokens_est": 10, "text": "x".repeat(4096)}],
                "outline": [{"id": "b1", "label": "big", "preview": "x".repeat(1024)}]
            }]
        });
        session.instructions.push(json!({
            "n": 1, "name": "prompt", "preview": "preview", "text": "y".repeat(4096)
        }));
        let full = ui.snapshot();
        let lean = ui.snapshot_tui();
        assert!(lean["context"]["rounds"][0].get("messages").is_none());
        assert!(lean["context"]["rounds"][0].get("outline").is_none());
        assert!(
            full["context"]["rounds"][0].get("messages").is_none(),
            "every snapshot omits context message bodies; the Context tab fetches them lazily"
        );
        assert!(
            full["context"]["rounds"][0].get("outline").is_none(),
            "every snapshot omits the context outline too"
        );
        assert!(lean["repl"].get("cells").is_none());
        assert!(lean["instructions"][0].get("text").is_none());
        assert!(lean.get("terminal_snapshot").is_none());
        assert!(lean.get("terminal_deltas").is_none());
        assert!(lean.get("hidden_transcript").is_none());
        assert_eq!(lean["context"]["rounds"][0]["turn"], 1);
        let full_bytes = serde_json::to_string(&full).expect("full snapshot").len();
        let lean_bytes = serde_json::to_string(&lean).expect("lean snapshot").len();
        assert!(
            lean_bytes < full_bytes / 2,
            "lean snapshot {lean_bytes} bytes should be far smaller than {full_bytes}"
        );
    }

    #[test]
    fn lean_snapshot_windows_the_transcript_and_serves_older_pages() {
        let mut ui = DaemonUi::new();
        ui.active = String::from("sess_window");
        let blocks: Vec<Value> = (0..100)
            .map(|index| {
                json!({
                    "type": "say",
                    "id": format!("say-{index}"),
                    "say_kind": "text",
                    "text": format!("block {index}"),
                })
            })
            .collect();
        let session = ui.ensure_session("sess_window");
        session.transcript = blocks.clone();
        let full = ui.snapshot();
        assert_eq!(full["transcript"].as_array().map_or(0, Vec::len), 100);
        let lean = ui.snapshot_tui();
        let window = lean["transcript"].as_array().expect("window");
        assert!(window.len() <= TUI_TRANSCRIPT_WINDOW_BLOCKS);
        assert!(!window.is_empty());
        let start =
            usize::try_from(lean["transcript_start"].as_u64().expect("start")).expect("usize");
        assert_eq!(lean["transcript_total"], 100);
        assert_eq!(lean["transcript_windowed"], true);
        assert_eq!(start + window.len(), 100);
        assert!(
            lean.get("rewind_targets").is_none(),
            "the lean snapshot must not carry a full-history rewind list"
        );
        let page = transcript_page_value("sess_window", &blocks, Some(start), 10);
        assert_eq!(page["start"], start - 10);
        assert_eq!(page["end"], start);
        assert_eq!(page["total"], 100);
        assert_eq!(page["blocks"].as_array().map_or(0, Vec::len), 10);
        assert_eq!(page["blocks"][9]["id"], format!("say-{}", start - 1));
        assert_eq!(window[0]["id"], format!("say-{start}"));
        let tail = transcript_page_value("sess_window", &blocks, None, 5);
        assert_eq!(tail["start"], 95);
        assert_eq!(tail["blocks"][4]["id"], "say-99");
    }

    #[test]
    fn lean_terminal_projection_matches_the_trimmed_full_projection() {
        let mut transcript = vec![json!({"type": "user", "id": "u0", "text": "start"})];
        for n in 0..200 {
            let state = if n % 7 == 0 { "error" } else { "ok" };
            let mut block = json!({
                "type": "cell",
                "id": format!("cell-{n}"),
                "n": n,
                "code": format!("print({n})\nvalue = {n}"),
                "state": state,
                "stdout": format!("stdout {n}\n"),
                "result": n.to_string(),
                "annotations": [],
                "tools_executed": if n % 3 == 0 { json!(["automata.terminal.run"]) } else { json!([]) },
            });
            if n == 5 {
                block["terminal_id"] = json!("worker");
            }
            transcript.push(block);
        }
        let full = crate::terminal::trim_terminals_for_lean(
            crate::terminal::project_terminals_light(&transcript, "sess", false, 1),
        );
        let lean = crate::terminal::project_terminals_lean(&transcript, "sess", false, 1);
        assert_eq!(
            lean, full,
            "lean projection must match trimmed full projection"
        );
    }

    #[test]
    fn lean_snapshot_bounds_terminal_history() {
        let mut ui = DaemonUi::new();
        ui.active = String::from("sess_long");
        let session = ui.ensure_session("sess_long");
        for n in 0..220 {
            session.transcript.push(json!({
                "type": "cell",
                "id": format!("cell-{n}"),
                "n": n,
                "code": format!("print({n})\n{}", "x = 1\n".repeat(8)),
                "state": "ok",
                "stdout": "output line with several words\n".repeat(6),
                "result": n.to_string(),
                "annotations": []
            }));
        }
        session.cells = 220;
        let lean = ui.snapshot_tui();
        let terminals = lean["terminals"].as_array().expect("terminals");
        assert!(!terminals.is_empty());
        for terminal in terminals {
            let events = terminal["events"].as_array().expect("events");
            assert!(
                events.len() <= crate::terminal::LEAN_TERMINAL_EVENT_LIMIT,
                "lean terminal events {} exceed the cap {}",
                events.len(),
                crate::terminal::LEAN_TERMINAL_EVENT_LIMIT
            );
            assert!(
                terminal["runs"].as_array().is_some_and(Vec::is_empty),
                "the redundant runs list must be dropped in the lean snapshot"
            );
        }
        let annotations = lean["repl"]["annotations"].as_array().expect("annotations");
        assert_eq!(
            annotations.len(),
            0,
            "all cell annotations in the fixture are empty"
        );
        let window = lean["transcript"].as_array().expect("window");
        assert!(window.len() <= TUI_TRANSCRIPT_WINDOW_BLOCKS);
        assert!(
            lean["run"]["events"].as_array().is_some_and(Vec::is_empty),
            "the lean snapshot must not carry the per-turn run event log"
        );
        let bytes = serde_json::to_string(&lean).expect("lean snapshot").len();
        assert!(
            bytes < 160 * 1024,
            "lean snapshot for 220 cells grew to {bytes} bytes"
        );
    }

    #[test]
    fn transcript_window_keeps_the_newest_block_past_the_byte_budget() {
        let blocks = vec![json!({
            "type": "say",
            "id": "big",
            "text": "x".repeat(TUI_TRANSCRIPT_WINDOW_BYTES.saturating_mul(2)),
        })];
        let (start, window) = tui_transcript_window(&blocks);
        assert_eq!(start, 0);
        assert_eq!(window.len(), 1);
    }

    #[test]
    fn a_closing_display_replaces_the_raw_json_say_block() {
        let mut session = DaemonSession::new(
            String::from("sess_test"),
            String::from("Fix the parser"),
            "fixture-model",
        );
        session.transcript.push(json!({
            "type": "say",
            "id": "delta-1",
            "say_kind": "markdown",
            "title": "",
            "text": "{\"summary\":\"fixed\",\"suggestions\":[\"none\"],\"questions\":[]}",
        }));
        session.delta_block = Some(0);
        let fact = json!({
            "summary": "fixed the parser",
            "suggestions": ["none"],
            "questions": [],
            "prose": "Yes, finished.",
        });
        let object = fact.as_object().expect("the fact is an object");
        apply_closing_display(
            &mut session.transcript,
            &mut session.delta_block,
            42,
            object,
        );
        assert_eq!(session.transcript.len(), 1, "the raw block was replaced");
        assert_eq!(session.transcript[0]["type"], "closing");
        assert_eq!(session.transcript[0]["summary"], "fixed the parser");
        assert_eq!(session.transcript[0]["prose"], "Yes, finished.");
        assert_eq!(session.transcript[0]["id"], "closing-42");
        assert!(session.delta_block.is_none());
    }

    #[test]
    fn an_ask_answer_action_builds_each_reply_shape() {
        let by_index = ask_reply_from_action(&json!({"index": 1})).expect("index reply");
        assert_eq!(by_index.index, Some(1));
        assert!(!by_index.decline);
        assert!(by_index.text.is_none());

        let by_text =
            ask_reply_from_action(&json!({"text": "the second board"})).expect("text reply");
        assert_eq!(by_text.text.as_deref(), Some("the second board"));
        assert!(by_text.index.is_none());

        let declined = ask_reply_from_action(&json!({"decline": true})).expect("decline reply");
        assert!(declined.decline);

        for bad in [
            json!({}),
            json!({"index": 0, "text": "both"}),
            json!({"text": "   "}),
            json!({"decline": false}),
        ] {
            assert!(
                ask_reply_from_action(&bad).is_err(),
                "invalid answer accepted: {bad}"
            );
        }
    }

    #[test]
    fn the_snapshot_carries_the_active_goal() {
        let mut ui = super::DaemonUi::new();
        let session = ui.ensure_session("sess_goal");
        session.goal = json!({"objective": "finish", "status": "active"});
        ui.active = String::from("sess_goal");
        let snapshot = ui.snapshot();
        assert_eq!(snapshot["goal"]["status"], "active");
        assert_eq!(snapshot["goal"]["objective"], "finish");
    }

    #[test]
    fn a_closing_display_appends_when_no_say_block_is_open() {
        let mut session = DaemonSession::new(
            String::from("sess_test"),
            String::from("Fix the parser"),
            "fixture-model",
        );
        let fact = json!({
            "summary": "fixed the parser",
            "suggestions": [],
            "questions": ["ship it?"],
        });
        let object = fact.as_object().expect("the fact is an object");
        apply_closing_display(&mut session.transcript, &mut session.delta_block, 7, object);
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.transcript[0]["type"], "closing");
        assert_eq!(session.transcript[0]["questions"][0], "ship it?");
    }

    #[test]
    fn reasoning_deltas_build_one_thought_block_without_answer_text() {
        let mut session = DaemonSession::new(
            String::from("sess_thought"),
            String::from("Think"),
            "fixture-model",
        );
        apply_reasoning_delta(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-1", "text": "first "}),
        );
        apply_reasoning_delta(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-1", "text": "second"}),
        );
        assert_eq!(session.transcript.len(), 1);
        let block = &session.transcript[0];
        assert_eq!(block["type"], "thought");
        assert_eq!(block["text"], "first second");
        assert_eq!(block["id"], "thought-run-1");
        assert!(
            session.delta_block.is_none(),
            "reasoning must not create answer text"
        );
    }

    #[test]
    fn implicit_section_is_retitled_by_the_first_model_section() {
        let mut session = DaemonSession::new(
            String::from("sess_section"),
            String::from("Sections"),
            "fixture-model",
        );
        ensure_section(&mut session, 1);
        apply_reasoning_delta(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "r1", "call": 1, "attempt": 1, "text": "plan", "elapsed_ms": 250}),
        );
        assert_eq!(session.transcript[0]["type"], "section");
        assert_eq!(session.transcript[0]["title"], "Activity");
        assert_eq!(session.transcript[1]["seconds"], 0.25);

        apply_reasoning_finished(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "r1", "call": 1, "attempt": 1, "seconds": 1.5}),
        );
        apply_section_event(&mut session, 2, "Fix parser tests", "repair the split");
        assert_eq!(session.transcript.len(), 2);
        assert_eq!(session.transcript[0]["title"], "Fix parser tests");
        assert!(session.transcript[0].get("implicit").is_none());
        assert_eq!(session.transcript[1]["seconds"], 1.5);

        apply_section_event(&mut session, 3, "Next step", "");
        assert_eq!(session.transcript.len(), 3);
        assert_eq!(session.transcript[2]["title"], "Next step");
    }

    #[test]
    fn rewind_invalidates_context_rounds_and_stream_block_handles() {
        let mut session = DaemonSession::new(
            String::from("sess_rewind"),
            String::from("Rewind"),
            "fixture-model",
        );
        session.context["rounds"] = json!([{"round": 0, "messages": [{"text": "hidden"}]}]);
        session.delta_block = Some(4);
        session.thought_block = Some(2);
        session.reasoning_run = Some(String::from("run-1"));
        session.current_run = Some(String::from("run-1"));
        invalidate_after_rewind(
            &mut session.delta_block,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &mut session.current_run,
            &mut session.context,
        );
        assert!(session.delta_block.is_none());
        assert!(session.thought_block.is_none());
        assert!(session.reasoning_run.is_none());
        assert!(session.current_run.is_none());
        assert_eq!(session.context["rounds"], json!([]));
    }

    #[test]
    fn rewind_hides_suffix_but_keeps_it_in_debug_archive() {
        let mut session = DaemonSession::new(
            String::from("sess_rewind"),
            String::from("Rewind"),
            "fixture-model",
        );
        session
            .transcript
            .push(json!({"type": "user", "id": "u1", "text": "kept"}));
        session
            .transcript
            .push(json!({"type": "say", "id": "s1", "text": "hidden one"}));
        session
            .transcript
            .push(json!({"type": "user", "id": "u2", "text": "hidden two"}));
        hide_rewound_suffix(&mut session.transcript, &mut session.hidden_transcript, 1);
        assert_eq!(session.transcript.len(), 1);
        assert_eq!(session.hidden_transcript.len(), 2);
        assert_eq!(session.hidden_transcript[0]["text"], "hidden one");
        assert_eq!(session.hidden_transcript[1]["text"], "hidden two");
    }

    #[test]
    fn undo_rewind_restores_hidden_suffix_and_fork_copies_retained_prefix() {
        let mut session = DaemonSession::new(
            String::from("sess_rewind"),
            String::from("Rewind"),
            "fixture-model",
        );
        session
            .transcript
            .push(json!({"type": "user", "id": "u1", "text": "kept"}));
        session
            .transcript
            .push(json!({"type": "say", "id": "s1", "text": "hidden"}));
        session
            .transcript
            .push(json!({"type": "user", "id": "u2", "text": "also hidden"}));
        let branch = fork_session_projection(&session, String::from("forked"), 1);
        assert_eq!(branch.transcript.len(), 2);
        assert_eq!(branch.title, "Rewind (fork)");
        hide_rewound_suffix(&mut session.transcript, &mut session.hidden_transcript, 1);
        session.rewind_hidden_count = 2;
        session.rewind_note_id = Some(String::from("rewind-1"));
        session.transcript.push(json!({
            "type": "note",
            "id": "rewind-1",
            "text": "Conversation rewound"
        }));
        restore_rewound_suffix(
            &mut session.transcript,
            &mut session.hidden_transcript,
            &mut session.rewind_note_id,
            &mut session.rewind_hidden_count,
        );
        assert_eq!(session.transcript.len(), 3);
        assert_eq!(session.transcript[1]["id"], "s1");
        assert_eq!(session.transcript[2]["id"], "u2");
        assert!(session.hidden_transcript.is_empty());
        assert_eq!(session.rewind_hidden_count, 0);
    }

    #[test]
    fn opaque_reasoning_blocks_get_an_unavailable_label_block() {
        let mut session = DaemonSession::new(
            String::from("sess_reasoning"),
            String::from("Reasoning"),
            "fixture-model",
        );
        apply_reasoning_block(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-1", "kind": "redacted_thinking", "displayable": false}),
        );
        assert_eq!(session.transcript.len(), 1);
        let block = &session.transcript[0];
        assert_eq!(block["type"], "thought");
        assert_eq!(block["unavailable"], true);
        assert_eq!(block["kind"], "redacted_thinking");
        assert_eq!(block["text"], "");
        // A displayable summary is delivered through reasoning.delta, not a
        // second unavailable block.
        apply_reasoning_block(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-2", "kind": "thinking", "displayable": true}),
        );
        assert_eq!(session.transcript.len(), 1);
    }

    #[test]
    fn reasoning_and_answers_split_by_call_in_event_order() {
        let mut session = DaemonSession::new(
            String::from("sess_calls"),
            String::from("Calls"),
            "fixture-model",
        );
        apply_reasoning_delta(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-1", "call": 1, "attempt": 1, "text": "plan one"}),
        );
        session.transcript.push(json!({
            "type": "cell", "id": "cell-0", "n": 0, "code": "work()"
        }));
        apply_reasoning_delta(
            &mut session.transcript,
            &mut session.thought_block,
            &mut session.reasoning_run,
            &json!({"run": "run-1", "call": 2, "attempt": 1, "text": "plan two"}),
        );
        assert_eq!(session.transcript.len(), 3);
        assert_eq!(session.transcript[0]["type"], "thought");
        assert_eq!(session.transcript[1]["type"], "cell");
        assert_eq!(session.transcript[2]["type"], "thought");
        assert_eq!(session.transcript[0]["text"], "plan one");
        assert_eq!(session.transcript[2]["text"], "plan two");
        assert_ne!(session.transcript[0]["id"], session.transcript[2]["id"]);
    }
}

#[cfg(test)]
mod live_context_tests {
    use super::update_live_context;
    use automata_proto::serde_json::json;

    #[test]
    fn live_context_estimate_keeps_provider_window_and_updates_percent() {
        let mut context = json!({
            "used": 0,
            "window": 1_048_576,
            "percent": 0,
            "measured": true,
            "source": "provider"
        });
        update_live_context(&mut context, 80_000);
        assert_eq!(context["used"], 80_000);
        assert_eq!(context["window"], 1_048_576);
        assert_eq!(context["percent"], 8);
        assert_eq!(context["source"], "estimate");
    }
}
