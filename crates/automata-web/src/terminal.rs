// SPDX-License-Identifier: MIT OR Apache-2.0
//! Terminal snapshot, delta and safe text projection shared by web/TUI/GUI.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub const TERMINAL_SNAPSHOT_SCHEMA: &str = "automata.terminal-snapshot.v1";
pub const TERMINAL_DELTA_SCHEMA: &str = "automata.terminal-delta.v1";
pub const MAX_TERMINAL_TEXT: usize = 16_384;

/// Remove ANSI escape sequences and control characters from display text.
#[must_use]
#[allow(clippy::while_let_on_iterator)]
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\n' || ch == '\t' || ch == '\r' {
            out.push(ch);
        } else if ch.is_control() {
            out.push('\u{b7}');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Cap display text by characters while preserving a clear truncation marker.
#[must_use]
pub fn cap_text(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }
    let keep = max_chars.saturating_sub(14);
    let mut out: String = input.chars().take(keep).collect();
    out.push_str("… [truncated]");
    out
}

/// Sanitize model/terminal text before any UI renderer receives it.
#[must_use]
pub fn sanitize_text(input: &str, max_chars: usize) -> String {
    cap_text(&strip_ansi(input), max_chars)
}

/// Reduce markdown links/images to their visible label and cap the result.
#[must_use]
#[allow(clippy::while_let_on_iterator)]
pub fn sanitize_markdown(input: &str, max_chars: usize) -> String {
    let stripped = strip_ansi(input);
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '!' && chars.peek() == Some(&'[') {
            chars.next();
            let mut label = String::new();
            while let Some(next) = chars.next() {
                if next == ']' {
                    break;
                }
                label.push(next);
            }
            if chars.peek() == Some(&'(') {
                chars.next();
                for next in chars.by_ref() {
                    if next == ')' {
                        break;
                    }
                }
            }
            out.push_str(&label);
        } else if ch == '[' {
            let mut label = String::new();
            let mut lookahead = chars.clone();
            let mut closed = false;
            while let Some(next) = lookahead.next() {
                if next == ']' {
                    closed = true;
                    break;
                }
                label.push(next);
            }
            if closed && lookahead.peek() == Some(&'(') {
                chars = lookahead;
                chars.next();
                for next in chars.by_ref() {
                    if next == ')' {
                        break;
                    }
                }
                out.push_str(&label);
            } else {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    cap_text(&out, max_chars)
}

/// Return safe fallback text for a terminal event, including unknown kinds.
#[must_use]
pub fn event_fallback_text(event: &Value) -> String {
    let kind = event
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let payload = event.get("payload").cloned().unwrap_or(Value::Null);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            payload
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            payload
                .get("diff")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    if matches!(
        kind,
        "run_started" | "output_delta" | "semantic_cell" | "run_finished" | "terminal_state"
    ) {
        if let Some(text) = text {
            if kind == "semantic_cell" {
                let cell = payload
                    .get("cell")
                    .and_then(Value::as_str)
                    .unwrap_or("semantic");
                return format!("[{cell}] {}", sanitize_text(&text, 4096));
            }
            return sanitize_text(&text, 4096);
        }
    } else if let Some(text) = text {
        return format!("[{kind}] {}", sanitize_text(&text, 4096));
    }
    match kind {
        "run_started" => String::from("[run started]"),
        "run_finished" => format!(
            "[run finished: {}]",
            payload
                .get("run_state")
                .and_then(Value::as_str)
                .unwrap_or("done")
        ),
        "terminal_state" => format!(
            "[terminal {}]",
            payload
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("updated")
        ),
        other => format!("[{other}] {}", sanitize_text(&payload.to_string(), 512)),
    }
}

fn run_state(cell: &Value) -> &'static str {
    match cell.get("state").and_then(Value::as_str).unwrap_or("ok") {
        "error" | "failed" => "error",
        "running" | "pending" => "running",
        "cancelled" | "interrupted" => "cancelled",
        _ => "ok",
    }
}

fn terminal_state(cell: &Value, run: &str) -> String {
    if let Some(state) = cell.get("terminal_state").and_then(Value::as_str) {
        return state.to_owned();
    }
    match run {
        "running" => String::from("running"),
        _ => String::from("idle"),
    }
}

fn semantic_cells(cell: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(items) = cell.get("semantic_cells").and_then(Value::as_array) {
        out.extend(items.iter().cloned());
    }
    if let Some(diff) = cell.get("diff").and_then(Value::as_str) {
        out.push(json!({
            "cell": "diff",
            "path": cell.get("path").and_then(Value::as_str).unwrap_or(""),
            "summary": cell.get("summary").and_then(Value::as_str).unwrap_or("diff"),
            "diff": diff,
        }));
    }
    out
}

fn terminal_event(
    seq: u64,
    chat_session_id: &str,
    terminal_id: &str,
    run_id: Option<&str>,
    kind: &str,
    payload: Value,
    read_only: bool,
) -> Value {
    let cursor = format!("c0:{seq}");
    json!({
        "schema": "automata.terminal-event.v1",
        "seq": seq,
        "ts_ms": seq.saturating_mul(1000),
        "chat_session_id": chat_session_id,
        "terminal_id": terminal_id,
        "run_id": run_id,
        "kind": kind,
        "cursor": cursor,
        "read_only": read_only,
        "payload": payload,
    })
}

struct TerminalBuilder {
    id: String,
    chat_session_id: String,
    kind: String,
    purpose: String,
    state: String,
    read_only: bool,
    seq: u64,
    runs: Vec<Value>,
    events: Vec<Value>,
    tools_executed: Vec<String>,
}

impl TerminalBuilder {
    fn new(chat_session_id: &str, id: &str, read_only: bool) -> Self {
        Self {
            id: id.to_owned(),
            chat_session_id: chat_session_id.to_owned(),
            kind: String::from("python"),
            purpose: format!("python terminal {id}"),
            state: String::from("idle"),
            read_only,
            seq: 0,
            runs: Vec::new(),
            events: Vec::new(),
            tools_executed: Vec::new(),
        }
    }

    fn record_tools(&mut self, block: &Value) {
        let Some(items) = block.get("tools_executed").and_then(Value::as_array) else {
            return;
        };
        for item in items {
            let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
                continue;
            };
            if self.tools_executed.len() >= 64 {
                break;
            }
            if !self.tools_executed.iter().any(|existing| existing == name) {
                self.tools_executed.push(name.to_owned());
            }
        }
    }

    fn push_event(&mut self, run_id: Option<&str>, kind: &str, payload: Value) -> String {
        self.seq += 1;
        let event = terminal_event(
            self.seq,
            &self.chat_session_id,
            &self.id,
            run_id,
            kind,
            payload,
            self.read_only,
        );
        let cursor = event
            .get("cursor")
            .and_then(Value::as_str)
            .unwrap_or("c0:0")
            .to_owned();
        self.events.push(event);
        cursor
    }

    fn finish(self) -> Value {
        let cursor = if self.seq == 0 {
            String::from("c0")
        } else {
            format!("c0:{}", self.seq)
        };
        json!({
            "schema": "automata.terminal.v1",
            "id": self.id,
            "chat_session_id": self.chat_session_id,
            "kind": self.kind,
            "state": self.state,
            "owner_chat_session_id": self.chat_session_id,
            "read_only": self.read_only,
            "purpose": self.purpose,
            "created_at_ms": 0,
            "cursor": cursor,
            "unread": 0,
            "active_run_id": Value::Null,
            "program": Value::Null,
            "events": self.events,
            "runs": self.runs,
            "tools_executed": self.tools_executed,
        })
    }
}

/// Project transcript cell blocks into terminal views and delta records.
#[must_use]
pub fn project_terminals(
    transcript: &[Value],
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
) -> (Vec<Value>, Vec<Value>) {
    project_terminals_inner(transcript, chat_session_id, read_only, revision, true)
}

/// Project only the terminal view rows, skipping the legacy delta envelope.
///
/// The lean TUI snapshot reads `terminals` directly; building deltas cloned
/// every terminal event a second time only to discard them after serialisation.
#[must_use]
pub fn project_terminals_light(
    transcript: &[Value],
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
) -> Vec<Value> {
    project_terminals_inner(transcript, chat_session_id, read_only, revision, false).0
}

/// Maximum events kept per terminal in the lean TUI snapshot.
///
/// The TUI only renders the tail of the event stream: terminal cells read the
/// last 200 events and the replay journal the last 24 events of each of the
/// last 64 runs. Without a cap the lean snapshot carried every event (and the
/// full `runs` list duplicating their output) since session start, so every
/// poll serialised and parsed the whole history.
pub const LEAN_TERMINAL_EVENT_LIMIT: usize = 200;
/// Approximate byte budget for the retained event tail of one terminal.
pub const LEAN_TERMINAL_EVENT_BYTES: usize = 32 * 1024;

fn approximate_event_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 4,
        Value::Number(number) => number.to_string().len(),
        Value::String(text) => text.len().saturating_add(2),
        Value::Array(items) => items
            .iter()
            .map(approximate_event_len)
            .fold(2usize, usize::saturating_add),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| {
                key.len()
                    .saturating_add(approximate_event_len(item))
                    .saturating_add(3)
            })
            .fold(2usize, usize::saturating_add),
    }
}

/// Bound one terminal row for the lean TUI snapshot.
///
/// The terminal metadata (state, purpose, cursor, tools) stays whole; only the
/// historical `events` tail is bounded by count and approximate bytes, and
/// the redundant `runs` list is dropped because the TUI reads events only.
fn trim_terminal_for_lean(mut terminal: Value) -> Value {
    let Some(object) = terminal.as_object_mut() else {
        return terminal;
    };
    object.insert(String::from("runs"), Value::Array(Vec::new()));
    let Some(events) = object.get_mut("events").and_then(Value::as_array_mut) else {
        return terminal;
    };
    let mut start = events.len();
    let mut bytes = 0usize;
    while start > 0 {
        let next = start - 1;
        let size = approximate_event_len(&events[next]);
        let kept = events.len() - start;
        if kept > 0
            && (kept >= LEAN_TERMINAL_EVENT_LIMIT
                || bytes.saturating_add(size) > LEAN_TERMINAL_EVENT_BYTES)
        {
            break;
        }
        bytes = bytes.saturating_add(size);
        start = next;
    }
    if start > 0 {
        // Keep whole runs: move the cut to the next run_started when the
        // window starts in the middle of a run.
        if let Some(offset) = events[start..]
            .iter()
            .position(|event| event.get("kind").and_then(Value::as_str) == Some("run_started"))
        {
            start += offset;
        } else {
            start = events.len();
        }
    }
    if start > 0 {
        events.drain(..start);
    }
    terminal
}

/// Bound every terminal row for the lean TUI snapshot.
#[must_use]
pub fn trim_terminals_for_lean(terminals: Vec<Value>) -> Vec<Value> {
    terminals.into_iter().map(trim_terminal_for_lean).collect()
}

/// Cell blocks kept when projecting terminal rows for the lean TUI snapshot.
///
/// The TUI renders at most the newest 200 events (roughly 60 completed cells)
/// per terminal; the lean projection walks the old cells only to count them
/// for the sequence numbers and builds JSON events for the retained tail.
pub const LEAN_TERMINAL_TAIL_CELLS: usize = 72;

/// Project bounded terminal rows for the lean TUI snapshot.
///
/// Walks the transcript once: leading cells (beyond the retained tail) only
/// advance the per-terminal metadata (state, purpose, kind, tools, event
/// sequence count), while the tail cells construct the JSON events the TUI
/// renders. The resulting rows match `trim_terminals_for_lean` applied to
/// `project_terminals_light` with the same retention bound, without building
/// events for the whole history.
#[must_use]
pub fn project_terminals_lean(
    transcript: &[Value],
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
) -> Vec<Value> {
    struct LeanTerminal {
        chat_session_id: String,
        id: String,
        kind: String,
        purpose: String,
        state: String,
        read_only: bool,
        seq: u64,
        events: Vec<Value>,
        tools_executed: Vec<String>,
    }
    impl LeanTerminal {
        fn new(chat_session_id: &str, id: &str, read_only: bool) -> Self {
            Self {
                chat_session_id: chat_session_id.to_owned(),
                id: id.to_owned(),
                kind: String::from("python"),
                purpose: format!("python terminal {id}"),
                state: String::from("idle"),
                read_only,
                seq: 0,
                events: Vec::new(),
                tools_executed: Vec::new(),
            }
        }

        fn record_tools(&mut self, block: &Value) {
            let Some(items) = block.get("tools_executed").and_then(Value::as_array) else {
                return;
            };
            for item in items {
                let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty())
                else {
                    continue;
                };
                if self.tools_executed.len() >= 64 {
                    break;
                }
                if !self.tools_executed.iter().any(|existing| existing == name) {
                    self.tools_executed.push(name.to_owned());
                }
            }
        }

        fn push_event(&mut self, run_id: &str, kind: &str, payload: Value) {
            self.seq += 1;
            self.events.push(terminal_event(
                self.seq,
                &self.chat_session_id,
                &self.id,
                Some(run_id),
                kind,
                payload,
                self.read_only,
            ));
        }

        /// Whether one cell would contribute more than one event. Skipped
        /// leading cells still count their events toward `seq`.
        fn event_count(block: &Value) -> u64 {
            let mut count = 2u64;
            let output_nonempty = block
                .get("stdout")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
                || block
                    .get("result")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                || block
                    .get("traceback")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty());
            if output_nonempty {
                count += 1;
            }
            count += semantic_cells(block).len() as u64;
            count += block
                .get("unknown_events")
                .and_then(Value::as_array)
                .map_or(0, |items| items.len() as u64);
            count
        }

        fn apply_cell_events(&mut self, block: &Value, index: usize) {
            let terminal_id = block
                .get("terminal_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .unwrap_or("main")
                .to_owned();
            let number = block
                .get("n")
                .and_then(Value::as_u64)
                .unwrap_or(index as u64);
            let run_id = block
                .get("run_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{terminal_id}-run-{}", number + 1));
            let state = run_state(block);
            let code = block.get("code").and_then(Value::as_str).unwrap_or("");
            self.push_event(
                &run_id,
                "run_started",
                json!({
                    "run_id": run_id,
                    "kind": "run_boundary",
                    "text": code,
                    "state": state,
                    "terminal_id": terminal_id,
                    "cell_index": number,
                    "rerun_of": block.get("rerun_of").cloned().unwrap_or(Value::Null),
                }),
            );
            let mut output = String::new();
            if let Some(stdout) = block.get("stdout").and_then(Value::as_str) {
                output.push_str(stdout);
            }
            if let Some(result) = block.get("result").and_then(Value::as_str)
                && !result.is_empty()
            {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str(result);
            }
            if let Some(traceback) = block.get("traceback").and_then(Value::as_str)
                && !traceback.is_empty()
            {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str(traceback);
            }
            if !output.is_empty() {
                self.push_event(
                    &run_id,
                    "output_delta",
                    json!({"text": output, "stream": "stdout"}),
                );
            }
            let semantics = semantic_cells(block);
            let mut semantic_names = Vec::new();
            for semantic in &semantics {
                let cell = semantic
                    .get("cell")
                    .and_then(Value::as_str)
                    .unwrap_or("semantic");
                semantic_names.push(cell.to_owned());
                self.push_event(&run_id, "semantic_cell", semantic.clone());
            }
            if let Some(extras) = block.get("unknown_events").and_then(Value::as_array) {
                for extra in extras {
                    let extra_kind = extra
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown_event");
                    let extra_payload = extra.get("payload").cloned().unwrap_or(Value::Null);
                    self.push_event(&run_id, extra_kind, extra_payload);
                }
            }
            self.push_event(
                &run_id,
                "run_finished",
                json!({
                    "run_id": run_id,
                    "run_state": state,
                    "exception": block.get("traceback").cloned().unwrap_or(Value::Null),
                    "semantic_events": semantic_names,
                    "terminal_id": terminal_id,
                    "cell_index": number,
                }),
            );
        }

        fn finish(self) -> Value {
            let cursor = if self.seq == 0 {
                String::from("c0")
            } else {
                format!("c0:{}", self.seq)
            };
            json!({
                "schema": "automata.terminal.v1",
                "id": self.id,
                "chat_session_id": self.chat_session_id,
                "kind": self.kind,
                "state": self.state,
                "owner_chat_session_id": self.chat_session_id,
                "read_only": self.read_only,
                "purpose": self.purpose,
                "created_at_ms": 0,
                "cursor": cursor,
                "unread": 0,
                "active_run_id": Value::Null,
                "program": Value::Null,
                "events": self.events,
                "runs": [],
                "tools_executed": self.tools_executed,
            })
        }
    }

    let _ = revision;
    let mut builders: BTreeMap<String, LeanTerminal> = BTreeMap::new();
    builders.insert(
        String::from("main"),
        LeanTerminal::new(chat_session_id, "main", read_only),
    );
    // The tail bound is per terminal: a terminal used only early in the
    // session still keeps its own bounded event history, matching what the
    // trimmed full projection would send.
    let mut cells_per_terminal: BTreeMap<String, usize> = BTreeMap::new();
    for block in transcript {
        if block.get("type").and_then(Value::as_str) != Some("cell") {
            continue;
        }
        let terminal_id = block
            .get("terminal_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or("main")
            .to_owned();
        *cells_per_terminal.entry(terminal_id).or_insert(0) += 1;
    }
    let tail_before = |terminal_id: &str| -> usize {
        cells_per_terminal
            .get(terminal_id)
            .map_or(0, |count| count.saturating_sub(LEAN_TERMINAL_TAIL_CELLS))
    };
    let mut seen_per_terminal: BTreeMap<String, usize> = BTreeMap::new();
    for (index, block) in transcript.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("cell") {
            continue;
        }
        let terminal_id = block
            .get("terminal_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or("main")
            .to_owned();
        let position = {
            let counter = seen_per_terminal.entry(terminal_id.clone()).or_insert(0);
            let current = *counter;
            *counter += 1;
            current
        };
        let builder = builders
            .entry(terminal_id.clone())
            .or_insert_with(|| LeanTerminal::new(chat_session_id, &terminal_id, read_only));
        if let Some(purpose) = block.get("purpose").and_then(Value::as_str) {
            builder.purpose = purpose.to_owned();
        }
        if let Some(kind) = block.get("terminal_kind").and_then(Value::as_str) {
            builder.kind = kind.to_owned();
        }
        builder.record_tools(block);
        let state = run_state(block);
        builder.state = terminal_state(block, state);
        if state == "running" {
            builder.state = String::from("running");
        }
        if position < tail_before(&terminal_id) {
            builder.seq += LeanTerminal::event_count(block);
            continue;
        }
        builder.apply_cell_events(block, index);
    }
    builders
        .into_values()
        .map(|builder| trim_terminal_for_lean(builder.finish()))
        .collect()
}

fn project_terminals_inner(
    transcript: &[Value],
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
    include_deltas: bool,
) -> (Vec<Value>, Vec<Value>) {
    let _ = revision;
    let mut builders: BTreeMap<String, TerminalBuilder> = BTreeMap::new();
    builders.insert(
        String::from("main"),
        TerminalBuilder::new(chat_session_id, "main", read_only),
    );
    for (index, block) in transcript.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("cell") {
            continue;
        }
        let terminal_id = block
            .get("terminal_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or("main")
            .to_owned();
        let builder = builders
            .entry(terminal_id.clone())
            .or_insert_with(|| TerminalBuilder::new(chat_session_id, &terminal_id, read_only));
        if let Some(purpose) = block.get("purpose").and_then(Value::as_str) {
            builder.purpose = purpose.to_owned();
        }
        if let Some(kind) = block.get("terminal_kind").and_then(Value::as_str) {
            builder.kind = kind.to_owned();
        }
        builder.record_tools(block);
        let number = block
            .get("n")
            .and_then(Value::as_u64)
            .unwrap_or(index as u64);
        let run_id = block
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{terminal_id}-run-{}", number + 1));
        let state = run_state(block);
        builder.state = terminal_state(block, state);
        let code = block.get("code").and_then(Value::as_str).unwrap_or("");
        let start_cursor = builder.push_event(
            Some(&run_id),
            "run_started",
            json!({
                "run_id": run_id,
                "kind": "run_boundary",
                "text": code,
                "state": state,
                "terminal_id": terminal_id,
                "cell_index": number,
                "rerun_of": block.get("rerun_of").cloned().unwrap_or(Value::Null),
            }),
        );
        let mut output = String::new();
        if let Some(stdout) = block.get("stdout").and_then(Value::as_str) {
            output.push_str(stdout);
        }
        if let Some(result) = block.get("result").and_then(Value::as_str)
            && !result.is_empty()
        {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(result);
        }
        if let Some(traceback) = block.get("traceback").and_then(Value::as_str)
            && !traceback.is_empty()
        {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(traceback);
        }
        if !output.is_empty() {
            builder.push_event(
                Some(&run_id),
                "output_delta",
                json!({"text": output, "stream": "stdout"}),
            );
        }
        let semantics = semantic_cells(block);
        let mut semantic_names = Vec::new();
        for semantic in &semantics {
            let cell = semantic
                .get("cell")
                .and_then(Value::as_str)
                .unwrap_or("semantic");
            semantic_names.push(cell.to_owned());
            builder.push_event(Some(&run_id), "semantic_cell", semantic.clone());
        }
        if let Some(extras) = block.get("unknown_events").and_then(Value::as_array) {
            for extra in extras {
                let extra_kind = extra
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown_event");
                let extra_payload = extra.get("payload").cloned().unwrap_or(Value::Null);
                builder.push_event(Some(&run_id), extra_kind, extra_payload);
            }
        }
        let finish_cursor = builder.push_event(
            Some(&run_id),
            "run_finished",
            json!({
                "run_id": run_id,
                "run_state": state,
                "exception": block.get("traceback").cloned().unwrap_or(Value::Null),
                "semantic_events": semantic_names,
                "terminal_id": terminal_id,
                "cell_index": number,
            }),
        );
        let _ = start_cursor;
        builder.runs.push(json!({
            "schema": "automata.terminal-run.v1",
            "run_id": run_id,
            "terminal_id": terminal_id,
            "state": state,
            // The transcript does not carry wall-clock times for a cell, and
            // the snapshot revision is not one: it moves every time the model
            // streams and would make every historical run share the same
            // growing timestamp. Report them as unknown instead.
            "started_at_ms": Value::Null,
            "ended_at_ms": Value::Null,
            "stdout_text": output,
            "last_expression": block.get("result").cloned().unwrap_or(Value::Null),
            "exception": block.get("traceback").cloned().unwrap_or(Value::Null),
            "exit_status": match state { "ok" => json!(0), "error" => json!(1), _ => Value::Null },
            "truncated": false,
            "cursor": finish_cursor,
            "artifacts": block.get("artifacts").cloned().unwrap_or_else(|| json!([])),
            "semantic_events": semantic_names,
        }));
        if state == "running" {
            builder.state = String::from("running");
        }
    }
    let mut terminals = Vec::new();
    let mut deltas = Vec::new();
    let mut sequence = 0u64;
    for builder in builders.into_values() {
        let terminal = builder.finish();
        if include_deltas && let Some(events) = terminal.get("events").and_then(Value::as_array) {
            for event in events {
                sequence += 1;
                let terminal_id = event
                    .get("terminal_id")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                deltas.push(json!({
                    "schema": TERMINAL_DELTA_SCHEMA,
                    "seq": sequence,
                    "terminal_id": terminal_id,
                    "cursor": event.get("cursor").cloned().unwrap_or(Value::Null),
                    "event": event,
                }));
            }
        }
        terminals.push(terminal);
    }
    (terminals, deltas)
}

/// Build the canonical terminal snapshot envelope for one session view.
#[must_use]
pub fn terminal_snapshot(
    chat_session_id: &str,
    caller_chat_session_id: &str,
    read_only: bool,
    generated_at_ms: u64,
    terminals: &[Value],
    deltas: &[Value],
) -> Value {
    let sequence = deltas
        .last()
        .and_then(|delta| delta.get("seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "schema": TERMINAL_SNAPSHOT_SCHEMA,
        "chat_session_id": chat_session_id,
        "caller_chat_session_id": caller_chat_session_id,
        "generated_at_ms": generated_at_ms,
        "read_only": read_only,
        "generated_from": "registry",
        "sequence": sequence,
        "terminals": terminals,
        "tombstones": [],
        "subscriptions": [],
        "pending_notifications": [],
        "budget": {"max_chars": 8000, "used_chars": 0, "truncated": false},
    })
}

/// Attach terminals, snapshot envelope and deltas to a session snapshot.
pub fn attach_terminal_projection(
    snapshot: &mut Value,
    transcript: &[Value],
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
) {
    let (terminals, deltas) = project_terminals(transcript, chat_session_id, read_only, revision);
    attach_terminal_values(
        snapshot,
        terminals,
        deltas,
        chat_session_id,
        read_only,
        revision,
    );
}

/// Attach an already-computed terminal projection to a snapshot.
///
/// This lets callers project from the original transcript slice instead of
/// cloning the transcript solely to hand it to `attach_terminal_projection`.
pub fn attach_terminal_values(
    snapshot: &mut Value,
    terminals: Vec<Value>,
    deltas: Vec<Value>,
    chat_session_id: &str,
    read_only: bool,
    revision: u64,
) {
    let envelope = terminal_snapshot(
        chat_session_id,
        chat_session_id,
        read_only,
        revision.saturating_mul(1000),
        &terminals,
        &deltas,
    );
    snapshot["terminals"] = json!(terminals);
    snapshot["terminal_snapshot"] = envelope;
    snapshot["terminal_deltas"] = json!(deltas);
    snapshot["read_only"] = json!(read_only);
}

/// Mark an existing snapshot as an observer read-only projection.
pub fn mark_observer(snapshot: &mut Value) {
    snapshot["read_only"] = json!(true);
    snapshot["observer"] = json!(true);
    if let Some(terminals) = snapshot.get_mut("terminals").and_then(Value::as_array_mut) {
        for terminal in terminals {
            terminal["read_only"] = json!(true);
            if let Some(events) = terminal.get_mut("events").and_then(Value::as_array_mut) {
                for event in events {
                    event["read_only"] = json!(true);
                }
            }
        }
    }
    if let Some(envelope) = snapshot
        .get_mut("terminal_snapshot")
        .and_then(Value::as_object_mut)
    {
        envelope.insert(String::from("read_only"), json!(true));
        if let Some(terminals) = envelope.get_mut("terminals").and_then(Value::as_array_mut) {
            for terminal in terminals {
                terminal["read_only"] = json!(true);
                if let Some(events) = terminal.get_mut("events").and_then(Value::as_array_mut) {
                    for event in events {
                        event["read_only"] = json!(true);
                    }
                }
            }
        }
    }
}

/// Apply one delta event to a terminal list, deduplicating by event seq.
pub fn apply_terminal_delta(terminals: &mut Vec<Value>, delta: &Value) {
    let Some(terminal_id) = delta.get("terminal_id").and_then(Value::as_str) else {
        return;
    };
    let Some(event) = delta.get("event") else {
        return;
    };
    let Some(seq) = event.get("seq").and_then(Value::as_u64) else {
        return;
    };
    if let Some(terminal) = terminals
        .iter_mut()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(terminal_id))
    {
        let existing = terminal
            .get("events")
            .and_then(Value::as_array)
            .map_or(0, Vec::len) as u64;
        if seq <= existing {
            return;
        }
        if let Some(events) = terminal.get_mut("events").and_then(Value::as_array_mut) {
            events.push(event.clone());
            if let Some(cursor) = event.get("cursor").cloned() {
                terminal["cursor"] = cursor;
            }
        }
        return;
    }
    terminals.push(json!({
        "schema": "automata.terminal.v1",
        "id": terminal_id,
        "chat_session_id": event.get("chat_session_id").cloned().unwrap_or(Value::Null),
        "kind": "python",
        "state": "idle",
        "owner_chat_session_id": event.get("chat_session_id").cloned().unwrap_or(Value::Null),
        "read_only": event.get("read_only").cloned().unwrap_or(json!(false)),
        "purpose": format!("python terminal {terminal_id}"),
        "created_at_ms": 0,
        "cursor": event.get("cursor").cloned().unwrap_or(Value::Null),
        "unread": 0,
        "active_run_id": Value::Null,
        "program": Value::Null,
        "events": [event.clone()],
        "runs": [],
        "tools_executed": [],
    }));
}

/// Rebuild terminals from a base snapshot plus deltas after reconnect.
#[must_use]
pub fn rebuild_from_snapshot(base: &Value, deltas: &[Value]) -> Vec<Value> {
    let mut terminals = base
        .get("terminals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for delta in deltas {
        apply_terminal_delta(&mut terminals, delta);
    }
    terminals
}
