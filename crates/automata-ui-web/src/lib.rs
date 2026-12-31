//! Rust/WASM frontend for Automata.
//!
//! The frontend owns a pure Rust DOM renderer over the snapshot/action
//! contract. It shares theme tokens with the native clients through
//! `automata-ui` and connects to the Rust web backend over SSE and JSON.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;

#[cfg(test)]
use automata_ui::SYNTAX_ROLE_NAMES;
use automata_ui::custom_pane::{
    CustomPaneSpec, PanePrimitive, PaneRender, parse_custom_pane, sandbox_html_document,
};
use automata_ui::document::{
    ActionId, Intrinsic, ResolvedItem, ResolvedNode, Scalar, SurfaceFeatures, UiDocument, UiSurface,
};
use automata_ui::{Theme, ThemeCatalog};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    Document, Element, Event, EventSource, FileReader, HtmlElement, HtmlInputElement,
    HtmlSelectElement, HtmlTextAreaElement, KeyboardEvent, MessageEvent, Window,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellDefault {
    Open,
    Closed,
}

impl CellDefault {
    const fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }
}

impl From<bool> for CellDefault {
    fn from(open: bool) -> Self {
        if open { Self::Open } else { Self::Closed }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisclosureState {
    Expanded,
    Collapsed,
}

impl DisclosureState {
    const fn is_expanded(self) -> bool {
        matches!(self, Self::Expanded)
    }
}

impl From<bool> for DisclosureState {
    fn from(expanded: bool) -> Self {
        if expanded {
            Self::Expanded
        } else {
            Self::Collapsed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessMode {
    ReadOnly,
    Writable,
}

impl AccessMode {
    const fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

impl From<bool> for AccessMode {
    fn from(read_only: bool) -> Self {
        if read_only {
            Self::ReadOnly
        } else {
            Self::Writable
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerMode {
    Observer,
    Interactive,
}

impl ViewerMode {
    const fn is_observer(self) -> bool {
        matches!(self, Self::Observer)
    }
}

impl From<bool> for ViewerMode {
    fn from(observer: bool) -> Self {
        if observer {
            Self::Observer
        } else {
            Self::Interactive
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionState {
    Connected,
    Offline,
}

impl ConnectionState {
    const fn is_connected(self) -> bool {
        matches!(self, Self::Connected)
    }
}

impl From<bool> for ConnectionState {
    fn from(connected: bool) -> Self {
        if connected {
            Self::Connected
        } else {
            Self::Offline
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinState {
    Pinned,
    Unpinned,
}

impl PinState {
    const fn is_pinned(self) -> bool {
        matches!(self, Self::Pinned)
    }
}

impl From<bool> for PinState {
    fn from(is_pinned: bool) -> Self {
        if is_pinned {
            Self::Pinned
        } else {
            Self::Unpinned
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarTerminalsView {
    Terminals,
    Other,
}

impl SidebarTerminalsView {
    const fn is_terminals_view(self) -> bool {
        matches!(self, Self::Terminals)
    }
}

impl From<bool> for SidebarTerminalsView {
    fn from(terminals_view: bool) -> Self {
        if terminals_view {
            Self::Terminals
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiItemLayout {
    Tabs,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueMode {
    NextRound,
    NextTurn,
}

impl QueueMode {
    const fn is_next_round(self) -> bool {
        matches!(self, Self::NextRound)
    }
}

impl From<bool> for QueueMode {
    fn from(next_round: bool) -> Self {
        if next_round {
            Self::NextRound
        } else {
            Self::NextTurn
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct KeyModifiers {
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl KeyModifiers {
    fn from_event(event: &KeyboardEvent) -> Self {
        Self {
            ctrl: event.ctrl_key() || event.meta_key(),
            alt: event.alt_key(),
            shift: event.shift_key(),
        }
    }
}

struct ReplayGeneration {
    label: String,
    changed: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Snapshot {
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    status: String,
    #[serde(default)]
    style: String,
    #[serde(default)]
    theme: String,
    #[serde(default)]
    session: SessionInfo,
    #[serde(default)]
    sessions: Vec<SessionSummary>,
    #[serde(default)]
    open_sessions: Vec<SessionSummary>,
    #[serde(default)]
    workspace: WorkspaceInfo,
    #[serde(default)]
    ui_document: Option<Value>,
    #[serde(default)]
    transcript: Vec<Block>,
    #[serde(default)]
    context: ContextInfo,
    #[serde(default)]
    repl: ReplInfo,
    #[serde(default)]
    terminals: Vec<Value>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    observer: bool,
    #[serde(default)]
    run: RunInfo,
    #[serde(default)]
    effort: EffortInfo,
    #[serde(default)]
    goal: Value,
    #[serde(default)]
    graph: Value,
    #[serde(default)]
    queue: Vec<QueueItem>,
    #[serde(default)]
    queue_paused: Option<String>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    hidden_transcript: Vec<Block>,
    #[serde(default)]
    instructions: Vec<Value>,
    #[serde(default)]
    symbols: Vec<Value>,
    #[serde(default)]
    subagents: Vec<Value>,
    #[serde(default)]
    plugins: Vec<PluginInfo>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    plugin_pane: Option<Value>,
    #[serde(default)]
    plugin_commands: Vec<PluginCommandInfo>,
    #[serde(default)]
    plugin_projections: Value,
    #[serde(default)]
    plugin_control: Value,
    #[serde(default)]
    automations: Value,
    #[serde(default)]
    presence: Value,
    #[serde(default)]
    notifications: Value,
    #[serde(default)]
    background: Value,
    #[serde(default)]
    delegation: Value,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct QueueItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    attachments: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
struct AttachmentInfo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    created_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
struct RewindDialog {
    index: usize,
    expected_revision: String,
    preview: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PluginCommandInfo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    palette: bool,
    #[serde(default)]
    slash: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    contexts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct SessionInfo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    effort: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
struct SessionSummary {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    cells: usize,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    workspace_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
struct WorkspaceInfo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Block {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    say_kind: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    system_kind: String,
    #[serde(default)]
    collapsed: bool,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    seconds: Option<f64>,
    #[serde(default)]
    n: usize,
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    result: String,
    #[serde(default)]
    traceback: String,
    #[serde(default)]
    rerun_of: Option<usize>,
    #[serde(default)]
    action: String,
    #[serde(default)]
    resource: String,
    #[serde(default)]
    ask: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    prose: String,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    requesting: String,
    #[serde(default)]
    need: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    consequence: String,
    #[serde(default)]
    source_layers: Vec<String>,
    #[serde(default)]
    winning_rule: String,
    #[serde(default)]
    default: String,
    #[serde(default)]
    suggestions: Vec<String>,
    #[serde(default)]
    questions: Vec<String>,
    #[serde(default)]
    annotations: Vec<String>,
    #[serde(default)]
    show_kind: String,
    #[serde(default)]
    value: Value,
    #[serde(default)]
    fallback: String,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    context: Value,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Artifact {
    #[serde(default)]
    title: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ContextInfo {
    #[serde(default)]
    used: Option<u64>,
    #[serde(default)]
    window: u64,
    #[serde(default)]
    percent: Option<u8>,
    #[serde(default)]
    measured: bool,
    #[serde(default)]
    sections: Vec<ContextSection>,
    #[serde(default)]
    rounds: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ContextSection {
    #[serde(default)]
    label: String,
    #[serde(default)]
    tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ReplInfo {
    #[serde(default)]
    count: usize,
    #[serde(default)]
    annotations: Vec<Annotation>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Annotation {
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    summary: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RunInfo {
    #[serde(default)]
    model: String,
    #[serde(default)]
    turns: u64,
    #[serde(default)]
    events: Vec<RunEvent>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RunEvent {
    #[serde(default)]
    label: String,
    #[serde(default)]
    detail: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct EffortInfo {
    #[serde(default)]
    level: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    offered: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct PluginInfo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    description: String,
}

struct PanelVisibility {
    sidebar_open: bool,
    inspector_open: bool,
    palette_open: bool,
}

struct OverlayState {
    help_open: bool,
    search_open: bool,
    attachments_open: bool,
}

struct SessionFlags {
    slash_dismissed: bool,
    mobile_init: bool,
    connected: bool,
}

struct AppState {
    snapshot: Option<Snapshot>,
    expanded_thoughts: HashSet<String>,
    expanded_cells: HashSet<String>,
    collapsed_cells: HashSet<String>,
    inspector_tab: String,
    panels: PanelVisibility,
    palette_query: String,
    palette_index: usize,
    overlays: OverlayState,
    artifact: Option<(String, String, String, String)>,
    density_compact: bool,
    draft: String,
    slash_index: usize,
    flags: SessionFlags,
    error: Option<String>,
    notice: Option<String>,
    failed_action: Option<Value>,
    renaming: Option<(String, String)>,
    deleting: Option<(String, String)>,
    rewind: Option<RewindDialog>,
    goal_objective: String,
    goal_evidence: String,
    goal_tokens: String,
    goal_turns: String,
    graph_filter: String,
    search_query: String,
    search_index: usize,
    attachments: Vec<AttachmentInfo>,
    attachment_preview: Option<(AttachmentInfo, String)>,
    queue_next_round: bool,
    background_diff: Option<Value>,
    replay_review: Option<(String, String)>,
    workspace_view: String,
    terminal_selected: Option<String>,
    session_filter: String,
    pinned_sessions: HashSet<String>,
    subagent_selected: Option<String>,
    subagent_filter: String,
}

impl AppState {
    #[cfg(test)]
    fn clear_cell_state(&mut self) {
        self.expanded_cells.clear();
        self.collapsed_cells.clear();
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            snapshot: None,
            expanded_thoughts: HashSet::new(),
            expanded_cells: HashSet::new(),
            collapsed_cells: HashSet::new(),
            inspector_tab: String::from("context"),
            panels: PanelVisibility {
                sidebar_open: true,
                inspector_open: true,
                palette_open: false,
            },
            palette_query: String::new(),
            palette_index: 0,
            overlays: OverlayState {
                help_open: false,
                search_open: false,
                attachments_open: false,
            },
            artifact: None,
            density_compact: false,
            draft: String::new(),
            slash_index: 0,
            flags: SessionFlags {
                slash_dismissed: false,
                mobile_init: false,
                connected: false,
            },
            error: None,
            notice: None,
            failed_action: None,
            renaming: None,
            deleting: None,
            rewind: None,
            goal_objective: String::new(),
            goal_evidence: String::new(),
            goal_tokens: String::new(),
            goal_turns: String::new(),
            graph_filter: String::new(),
            search_query: String::new(),
            search_index: 0,
            attachments: Vec::new(),
            attachment_preview: None,
            queue_next_round: true,
            background_diff: None,
            replay_review: None,
            workspace_view: String::from("conversation"),
            terminal_selected: None,
            session_filter: String::new(),
            pinned_sessions: HashSet::new(),
            subagent_selected: None,
            subagent_filter: String::new(),
        }
    }
}

thread_local! {
    static APP: RefCell<AppState> = RefCell::new(AppState::default());
}

fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> R {
    APP.with(|cell| f(&mut cell.borrow_mut()))
}

fn block_cell_key(block: &Block) -> String {
    if block.id.is_empty() {
        format!("cell:{}", block.n)
    } else {
        format!("id:{}", block.id)
    }
}

fn run_cell_key(terminal_id: &str, run_id: &str) -> String {
    format!("run:{terminal_id}:{run_id}")
}

fn cell_is_expanded_in_app(app: &AppState, key: &str, default_open: CellDefault) -> bool {
    if app.expanded_cells.contains(key) {
        true
    } else if app.collapsed_cells.contains(key) {
        false
    } else {
        default_open.is_open()
    }
}

fn cell_is_expanded(key: &str, default_open: CellDefault) -> bool {
    with_app(|app| cell_is_expanded_in_app(app, key, default_open))
}

fn toggle_cell_in_app(app: &mut AppState, key: &str, default_open: CellDefault) {
    if cell_is_expanded_in_app(app, key, default_open) {
        app.expanded_cells.remove(key);
        app.collapsed_cells.insert(key.to_owned());
    } else {
        app.collapsed_cells.remove(key);
        app.expanded_cells.insert(key.to_owned());
    }
}

fn snapshot_cell_states(snapshot: &Snapshot) -> Vec<(String, bool)> {
    let mut states = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |key: String, default_open: bool| {
        if seen.insert(key.clone()) {
            states.push((key, default_open));
        }
    };
    for block in &snapshot.transcript {
        if block.kind == "cell" {
            push(block_cell_key(block), block.state == "error");
        }
    }
    for terminal in &snapshot.terminals {
        let terminal_id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
        let mut order: Vec<String> = Vec::new();
        let mut run_states: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for event in terminal
            .get("events")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
            let payload = event.get("payload").unwrap_or(&Value::Null);
            let run_id = payload
                .get("run_id")
                .and_then(Value::as_str)
                .or_else(|| event.get("run_id").and_then(Value::as_str));
            if let Some(run_id) = run_id {
                if !run_states.contains_key(run_id) {
                    order.push(run_id.to_owned());
                    run_states.insert(run_id.to_owned(), String::from("running"));
                }
                if kind == "run_finished" {
                    let state = payload
                        .get("run_state")
                        .and_then(Value::as_str)
                        .unwrap_or("ok");
                    run_states.insert(run_id.to_owned(), state.to_owned());
                } else if kind == "run_started" {
                    let state = payload
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("running");
                    run_states.insert(run_id.to_owned(), state.to_owned());
                }
            }
        }
        for run_id in order {
            let state = run_states.get(&run_id).map_or("running", String::as_str);
            push(run_cell_key(terminal_id, &run_id), state == "error");
        }
    }
    states
}

fn snapshot_cell_default(key: &str, snapshot: &Snapshot) -> Option<bool> {
    snapshot_cell_states(snapshot)
        .into_iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, default_open)| default_open)
}

fn toggle_all_cells_in_app(app: &mut AppState, snapshot: &Snapshot) {
    let states = snapshot_cell_states(snapshot);
    if states.is_empty() {
        return;
    }
    let all_open = states.iter().all(|(key, default_open)| {
        cell_is_expanded_in_app(app, key, CellDefault::from(*default_open))
    });
    for (key, _) in states {
        if all_open {
            app.expanded_cells.remove(&key);
            app.collapsed_cells.insert(key);
        } else {
            app.collapsed_cells.remove(&key);
            app.expanded_cells.insert(key);
        }
    }
}

fn update_presence_indicator(presence: &Value) {
    let count = presence.get("count").and_then(Value::as_u64).unwrap_or(0);
    if let Some(window) = web_sys::window()
        && let Some(document) = window.document()
        && let Some(element) = document
            .query_selector("[data-testid='presence-count']")
            .ok()
            .flatten()
    {
        element.set_text_content(Some(&format!(" | {count} connected")));
    }
}

fn accept_snapshot(snapshot: Snapshot) -> bool {
    let presence_update = with_app(|app| {
        if let Some(current) = &app.snapshot {
            if snapshot.epoch < current.epoch
                || (snapshot.epoch == current.epoch && snapshot.revision < current.revision)
            {
                return None;
            }
            if snapshot.epoch == current.epoch && snapshot.revision == current.revision {
                if snapshot.presence == current.presence {
                    return None;
                }
                let presence = snapshot.presence;
                if let Some(snapshot) = app.snapshot.as_mut() {
                    snapshot.presence = presence.clone();
                }
                return Some(presence);
            }
        }
        let previous_session = app
            .snapshot
            .as_ref()
            .map(|current| current.session.id.clone());
        let next_session = snapshot.session.id.clone();
        app.snapshot = Some(snapshot);
        if previous_session.as_deref() != Some(next_session.as_str()) {
            app.expanded_cells.clear();
            app.collapsed_cells.clear();
        }
        app.flags.connected = true;
        Some(Value::Null)
    });
    match presence_update {
        Some(presence) if !presence.is_null() => {
            update_presence_indicator(&presence);
            false
        }
        Some(_) => true,
        None => false,
    }
}

fn read_style_preference() -> Option<String> {
    let storage = web_sys::window()?.local_storage().ok()??;
    storage
        .get_item("automata.style")
        .ok()
        .flatten()
        .filter(|value| !value.is_empty())
}

fn save_style_preference(style: &str) {
    if let Some(storage) = web_sys::window()
        .and_then(|window| window.local_storage().ok())
        .flatten()
    {
        let _ = storage.set_item("automata.style", style);
    }
}

fn read_pinned_sessions() -> HashSet<String> {
    web_sys::window()
        .and_then(|window| window.local_storage().ok())
        .flatten()
        .and_then(|storage| storage.get_item("automata.pinned").ok().flatten())
        .map_or_default(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

fn save_pinned_sessions(pins: &HashSet<String>) {
    let mut ids: Vec<&str> = pins.iter().map(String::as_str).collect();
    ids.sort_unstable();
    if let Some(storage) = web_sys::window()
        .and_then(|window| window.local_storage().ok())
        .flatten()
    {
        let _ = storage.set_item("automata.pinned", &ids.join(","));
    }
}

/// Start the WASM application.
///
/// # Errors
///
/// Returns a JavaScript error when the browser window or document is missing
/// or when the DOM listeners cannot be installed.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
    let document = window
        .document()
        .ok_or_else(|| JsValue::from_str("no document"))?;
    install_listeners(&window, &document)?;
    with_app(|app| app.pinned_sessions = read_pinned_sessions());
    render_loading(&document);
    let window_clone = window;
    spawn_local(async move {
        if let Ok(value) = fetch_json(&window_clone, "/api/state", None).await
            && let Ok(snapshot) = serde_json::from_value::<Snapshot>(value)
        {
            with_app(|app| {
                if !app.flags.mobile_init {
                    let width = window_clone
                        .inner_width()
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1280.0);
                    if width <= 1000.0 {
                        app.panels.sidebar_open = false;
                    }
                    if width <= 1220.0 {
                        app.panels.inspector_open = false;
                    }
                    app.flags.mobile_init = true;
                }
            });
            let has_session = |session: &str| {
                snapshot.sessions.iter().any(|item| item.id == session)
                    || snapshot.open_sessions.iter().any(|item| item.id == session)
            };
            let requested_session = window_clone
                .location()
                .search()
                .ok()
                .and_then(|search| {
                    search
                        .trim_start_matches('?')
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("session="))
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
                .filter(|session| has_session(session));
            let saved_style = read_style_preference();
            let style_known = saved_style.as_deref().is_some_and(|style| {
                style_options(&snapshot)
                    .iter()
                    .any(|(name, _, _)| name == style)
            });
            let current_style = snapshot.style.clone();
            if accept_snapshot(snapshot) {
                draw(&window_clone, &document);
            }
            if let Some(session) = requested_session {
                post_action(json!({"type": "select_session", "session": session}));
            }
            if style_known
                && let Some(style) = saved_style
                && style != current_style
            {
                post_action(json!({"type": "set_style", "style": style}));
            }
        }
        connect_stream(window_clone);
    });
    Ok(())
}

fn observer_query_enabled(window: &Window) -> bool {
    window
        .location()
        .search()
        .is_ok_and(|search| search.contains("observer=1") || search.contains("observer=true"))
}

fn with_observer_query(window: &Window, path: &str) -> String {
    if !observer_query_enabled(window) {
        return path.to_owned();
    }
    if path.contains('?') {
        format!("{path}&observer=1")
    } else {
        format!("{path}?observer=1")
    }
}

fn connect_stream(window: Window) {
    let path = with_observer_query(&window, "/api/events");
    let Ok(source) = EventSource::new(&path) else {
        return;
    };
    let window_for_message = window.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        if let Some(data) = event.data().as_string()
            && let Ok(snapshot) = serde_json::from_str::<Snapshot>(&data)
            && accept_snapshot(snapshot)
            && let Some(document) = window_for_message.document()
        {
            draw(&window_for_message, &document);
        }
    });
    source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    on_message.forget();
    let window_for_open = window.clone();
    let on_open = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        let changed = with_app(|app| {
            let was = app.flags.connected;
            app.flags.connected = true;
            !was
        });
        if let Some(document) = window_for_open.document() {
            if let Some(html) = document.document_element() {
                let _ = html.set_attribute("data-stream", "open");
            }
            if changed {
                draw(&window_for_open, &document);
            }
        }
    });
    source.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();
    let window_for_error = window;
    let on_error = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        let changed = with_app(|app| {
            let was = app.flags.connected;
            app.flags.connected = false;
            was
        });
        if let Some(document) = window_for_error.document() {
            if let Some(html) = document.document_element() {
                let _ = html.set_attribute("data-stream", "closed");
            }
            if changed {
                draw(&window_for_error, &document);
            }
        }
    });
    source.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();
    std::mem::forget(source);
}

fn fetch_json<'a>(
    window: &'a Window,
    path: &'a str,
    body: Option<Value>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, JsValue>> + 'a>> {
    Box::pin(async move {
        let path = if path == "/api/state" || path == "/api/action" {
            with_observer_query(window, path)
        } else {
            path.to_owned()
        };
        let path = path.as_str();
        let (method, init) = match (&body, path) {
            (Some(payload), _) => {
                let opts = web_sys::RequestInit::new();
                opts.set_method("POST");
                opts.set_body(&JsValue::from_str(&payload.to_string()));
                let headers = web_sys::Headers::new()?;
                headers.set("Content-Type", "application/json")?;
                headers.set("X-Automata-UI", "1")?;
                opts.set_headers(&headers);
                ("POST", opts)
            }
            (None, _) => ("GET", web_sys::RequestInit::new()),
        };
        let request = web_sys::Request::new_with_str_and_init(path, &init)?;
        request.headers().set("Accept", "application/json")?;
        let _ = method;
        let promise = window.fetch_with_request(&request);
        let response = wasm_bindgen_futures::JsFuture::from(promise).await?;
        let response: web_sys::Response = response.dyn_into()?;
        let text = wasm_bindgen_futures::JsFuture::from(response.text()?).await?;
        let text = text.as_string().unwrap_or_default();
        serde_json::from_str(&text).map_err(|error| JsValue::from_str(&error.to_string()))
    })
}

fn post_action(action: Value) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let action_type = action
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let retry = action.clone();
    spawn_local(async move {
        match fetch_json(&window, "/api/action", Some(action)).await {
            Ok(value) => {
                let effects = value
                    .get("plugin_effects")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if value.get("epoch").is_none() {
                    if let Some(error) = value.get("error").and_then(Value::as_str) {
                        with_app(|app| {
                            app.error = Some(error.to_owned());
                            app.failed_action = Some(retry.clone());
                        });
                    }
                } else if let Ok(snapshot) = serde_json::from_value::<Snapshot>(value) {
                    let in_sync = with_app(|app| {
                        app.snapshot.as_ref().is_none_or(|current| {
                            snapshot.epoch > current.epoch
                                || (snapshot.epoch == current.epoch
                                    && snapshot.revision == current.revision)
                        })
                    });
                    let applied = accept_snapshot(snapshot);
                    if applied || in_sync {
                        with_app(|app| {
                            app.error = None;
                            app.failed_action = None;
                            app.notice = None;
                            if action_type == "submit"
                                || (action_type == "plugin_command"
                                    && app.draft.trim().starts_with('/'))
                            {
                                app.draft.clear();
                            }
                            apply_plugin_effects(app, &effects);
                        });
                    }
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("the backend refused the action"));
                with_app(|app| {
                    app.error = Some(message);
                    app.failed_action = Some(retry.clone());
                    app.flags.connected = false;
                });
            }
        }
        draw(&window, &document);
    });
}

fn tr(key: &str) -> String {
    let fallback = match key {
        "commands" => "Commands",
        "send" => "Send",
        "queue" => "Queue",
        "new_session" => "+ New session",
        "search" => "Search",
        "sessions" => "Sessions",
        "settings" => "Visual style",
        "attach" => "Attach",
        "pause" => "Pause",
        "resume" => "Resume",
        "reconnect" => "Reconnect",
        "inspector" => "Toggle inspector",
        "help" => "Keyboard shortcuts",
        "queue_next_round" => "Next round",
        "queue_next_turn" => "Next turn",
        "dialog_rewind" => "Rewind conversation",
        "dialog_rename" => "Rename session",
        "dialog_delete" => "Delete session",
        "unsupported" => "Not available on this surface",
        _ => key,
    };
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window()
            && let Ok(overrides) =
                js_sys::Reflect::get(&window, &JsValue::from_str("__automataI18n"))
            && !overrides.is_undefined()
            && !overrides.is_null()
            && let Ok(value) = js_sys::Reflect::get(&overrides, &JsValue::from_str(key))
            && let Some(text) = value.as_string()
        {
            return text;
        }
    }
    fallback.to_owned()
}

fn base64_decode(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a' + 26),
            b'0'..=b'9' => u32::from(byte - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return out,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    out
}

fn attachment_preview_text(data: &str) -> String {
    let bytes = base64_decode(data);
    let preview_len = bytes.len().min(65536);
    let slice = &bytes[..preview_len];
    let mut out = String::new();
    if let Ok(text) = std::str::from_utf8(slice) {
        for (index, line) in text.lines().take(200).enumerate() {
            if index > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        if text.lines().count() > 200 || bytes.len() > preview_len {
            out.push_str("\n... preview truncated");
        }
    } else {
        for (index, chunk) in bytes
            .iter()
            .take(512)
            .collect::<Vec<_>>()
            .chunks(16)
            .enumerate()
        {
            if index > 0 {
                out.push('\n');
            }
            for byte in chunk {
                let _ = write!(out, "{byte:02x} ");
            }
        }
        if bytes.len() > 512 {
            out.push_str("\n... binary preview truncated");
        }
    }
    out
}

fn block_preview(block: &Block) -> String {
    for candidate in [
        &block.text,
        &block.summary,
        &block.prose,
        &block.code,
        &block.ask,
        &block.title,
    ] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(140).collect();
        }
    }
    block.id.clone()
}

fn open_rewind(window: Window, index: usize) {
    let preview = with_app(|app| {
        app.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.transcript.get(index))
            .map_or_default(block_preview)
    });
    spawn_local(async move {
        match fetch_json(
            &window,
            "/api/action",
            Some(json!({"type": "rewind_revision"})),
        )
        .await
        {
            Ok(value) => {
                if let Some(revision) = value.get("revision").and_then(Value::as_str) {
                    with_app(|app| {
                        app.rewind = Some(RewindDialog {
                            index,
                            expected_revision: revision.to_owned(),
                            preview: preview.clone(),
                        });
                        app.error = None;
                    });
                } else {
                    with_app(|app| {
                        app.error = Some(String::from(
                            "the backend returned no conversation revision for rewind",
                        ));
                    });
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("could not read the rewind revision"));
                with_app(|app| app.error = Some(message));
            }
        }
        redraw(&window);
    });
}

fn take_queued_prompt(window: Window) {
    spawn_local(async move {
        match fetch_json(&window, "/api/action", Some(json!({"type": "queue_take"}))).await {
            Ok(value) => {
                let taken = value
                    .get("taken")
                    .and_then(|taken| taken.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if value.get("epoch").is_some()
                    && let Ok(snapshot) = serde_json::from_value::<Snapshot>(value)
                {
                    accept_snapshot(snapshot);
                }
                if let Some(text) = taken {
                    with_app(|app| {
                        app.draft = text;
                        app.error = None;
                    });
                } else {
                    with_app(|app| {
                        app.error = Some(String::from("no queued prompt to take"));
                    });
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("could not take the queued prompt"));
                with_app(|app| app.error = Some(message));
            }
        }
        redraw(&window);
    });
}

fn load_attachments(window: Window) {
    spawn_local(async move {
        match fetch_json(
            &window,
            "/api/action",
            Some(json!({"type": "attachment_list"})),
        )
        .await
        {
            Ok(value) => {
                let items = value
                    .get("items")
                    .cloned()
                    .and_then(|items| serde_json::from_value::<Vec<AttachmentInfo>>(items).ok())
                    .unwrap_or_default();
                with_app(|app| {
                    app.attachments = items;
                    app.overlays.attachments_open = true;
                    app.error = None;
                });
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("could not list attachments"));
                with_app(|app| app.error = Some(message));
            }
        }
        redraw(&window);
    });
}

fn preview_attachment(window: Window, id: String) {
    spawn_local(async move {
        match fetch_json(
            &window,
            "/api/action",
            Some(json!({"type": "attachment_get", "id": id})),
        )
        .await
        {
            Ok(value) => {
                let meta = value
                    .get("attachment")
                    .cloned()
                    .and_then(|meta| serde_json::from_value::<AttachmentInfo>(meta).ok());
                let data = value.get("data").and_then(Value::as_str).unwrap_or("");
                if let Some(meta) = meta {
                    let preview = attachment_preview_text(data);
                    with_app(|app| {
                        app.attachment_preview = Some((meta, preview));
                        app.error = None;
                    });
                } else {
                    with_app(|app| {
                        app.error = Some(String::from("attachment metadata was not returned"));
                    });
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("could not read the attachment"));
                with_app(|app| app.error = Some(message));
            }
        }
        redraw(&window);
    });
}

fn upload_attachment_bytes(window: Window, name: String, base64: String) {
    spawn_local(async move {
        let action = json!({"type": "attachment_put", "name": name, "data": base64});
        match fetch_json(&window, "/api/action", Some(action)).await {
            Ok(value) => {
                if let Some(error) = value.get("error").and_then(Value::as_str) {
                    with_app(|app| app.error = Some(error.to_owned()));
                    redraw(&window);
                    return;
                }
                let meta = value
                    .get("attachment")
                    .cloned()
                    .and_then(|meta| serde_json::from_value::<AttachmentInfo>(meta).ok());
                if let Some(meta) = meta {
                    let mention = format!("@attachment:{} ({}) ", meta.id, meta.name);
                    with_app(|app| {
                        if !app.attachments.iter().any(|item| item.id == meta.id) {
                            app.attachments.insert(0, meta.clone());
                        }
                        if !app.draft.contains(&format!("@attachment:{}", meta.id)) {
                            app.draft.push_str(&mention);
                        }
                        app.error = None;
                    });
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("attachment upload failed"));
                with_app(|app| app.error = Some(message));
            }
        }
        redraw(&window);
    });
}

fn reconnect_now(window: Window) {
    spawn_local(async move {
        match fetch_json(&window, "/api/state", None).await {
            Ok(value) => {
                if let Ok(snapshot) = serde_json::from_value::<Snapshot>(value) {
                    accept_snapshot(snapshot);
                    with_app(|app| {
                        app.flags.connected = true;
                        // A failed action stays retryable after reconnecting:
                        // only clear the connection error when no action failed.
                        if app.failed_action.is_none() {
                            app.error = None;
                        }
                    });
                }
            }
            Err(error) => {
                let message = error
                    .as_string()
                    .unwrap_or_else(|| String::from("still offline"));
                with_app(|app| {
                    app.flags.connected = false;
                    app.error = Some(message);
                });
            }
        }
        redraw(&window);
    });
}

fn remove_attachment_mention(draft: &str, id: &str) -> String {
    let marker = format!("@attachment:{id}");
    let Some(start) = draft.find(&marker) else {
        return draft.to_owned();
    };
    let rest = &draft[start + marker.len()..];
    let end = rest.find(')').map_or(start + marker.len(), |offset| {
        start + marker.len() + offset + 1
    });
    let mut next = format!("{}{}", &draft[..start], &draft[end..]);
    next = next.trim_end().to_owned();
    if !next.is_empty() {
        next.push(' ');
    }
    next
}

fn apply_plugin_effects(app: &mut AppState, effects: &[Value]) {
    for effect in effects {
        match effect.get("type").and_then(Value::as_str).unwrap_or("") {
            "notify" => {
                if let Some(text) = effect.get("text").and_then(Value::as_str) {
                    app.notice = Some(text.to_owned());
                }
            }
            "apply_style" => {
                if let (Some(name), Some(snapshot)) = (
                    effect.get("style").and_then(Value::as_str),
                    app.snapshot.as_mut(),
                ) {
                    name.clone_into(&mut snapshot.style);
                }
            }
            "apply_theme" => {
                if let (Some(name), Some(snapshot)) = (
                    effect.get("theme").and_then(Value::as_str),
                    app.snapshot.as_mut(),
                ) {
                    name.clone_into(&mut snapshot.theme);
                }
            }
            _ => {}
        }
    }
}

fn install_listeners(window: &Window, document: &Document) -> Result<(), JsValue> {
    install_click_listener(window, document)?;
    install_input_listener(window, document)?;
    install_change_listener(window, document)?;
    install_connection_listeners(window)?;
    install_key_resize_listeners(window, document)?;
    Ok(())
}

fn install_click_listener(window: &Window, document: &Document) -> Result<(), JsValue> {
    let click_window = window.clone();
    let on_click = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(action) = click_action(&event) else {
            return;
        };
        handle_click(&click_window, &action);
    });
    document.add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref())?;
    on_click.forget();
    Ok(())
}

fn click_action(event: &Event) -> Option<String> {
    let target = event.target()?.dyn_into::<Element>().ok()?;
    let mut current = Some(target);
    while let Some(element) = current {
        if let Some(value) = element.get_attribute("data-act") {
            return Some(value);
        }
        current = element.parent_element();
    }
    None
}

fn install_input_listener(window: &Window, document: &Document) -> Result<(), JsValue> {
    let input_window = window.clone();
    let on_input = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        handle_input_event(&input_window, &event);
    });
    document.add_event_listener_with_callback("input", on_input.as_ref().unchecked_ref())?;
    on_input.forget();
    Ok(())
}

fn redraw_document(window: &Window) {
    if let Some(document) = window.document() {
        draw(window, &document);
    }
}

fn handle_input_event(window: &Window, event: &Event) {
    let Some(target) = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return;
    };
    let testid = target.get_attribute("data-testid").unwrap_or_default();
    match testid.as_str() {
        "composer-input" => {
            if let Ok(input) = target.dyn_into::<HtmlTextAreaElement>() {
                let value = input.value();
                with_app(|app| {
                    let was_empty = app.draft.is_empty();
                    app.draft = value;
                    app.slash_index = 0;
                    if was_empty || app.draft.is_empty() {
                        app.flags.slash_dismissed = false;
                    }
                });
                refresh_slash_menu(window);
            }
        }
        "palette-input" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| {
                    app.palette_query = value;
                    app.palette_index = 0;
                });
                redraw_document(window);
            }
        }
        "search-input" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| {
                    app.search_query = value;
                    app.search_index = 0;
                });
                redraw_document(window);
            }
        }
        "graph-filter" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| app.graph_filter = value);
                redraw_document(window);
            }
        }
        "session-filter" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| app.session_filter = value);
                redraw_document(window);
            }
        }
        "subagent-filter" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| app.subagent_filter = value);
                redraw_document(window);
            }
        }
        "goal-objective-input"
        | "goal-tokens-input"
        | "goal-turns-input"
        | "goal-evidence-input" => {
            if let Ok(input) = target.dyn_into::<HtmlInputElement>() {
                let value = input.value();
                with_app(|app| match testid.as_str() {
                    "goal-objective-input" => app.goal_objective = value,
                    "goal-tokens-input" => app.goal_tokens = value,
                    "goal-turns-input" => app.goal_turns = value,
                    "goal-evidence-input" => app.goal_evidence = value,
                    _ => {}
                });
            }
        }
        _ => {}
    }
}

fn install_change_listener(window: &Window, document: &Document) -> Result<(), JsValue> {
    let change_window = window.clone();
    let on_change = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        handle_change_event(&change_window, &event);
    });
    document.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref())?;
    on_change.forget();
    Ok(())
}

fn handle_change_event(window: &Window, event: &Event) {
    let Some(target) = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return;
    };
    let testid = target.get_attribute("data-testid").unwrap_or_default();
    match testid.as_str() {
        "style-select" => {
            if let Ok(select) = target.dyn_into::<HtmlSelectElement>() {
                let style = select.value();
                save_style_preference(&style);
                post_action(json!({"type": "set_style", "style": style}));
            }
        }
        "theme-select" => {
            if let Ok(select) = target.dyn_into::<HtmlSelectElement>() {
                post_action(json!({"type": "set_theme", "theme": select.value()}));
            }
        }
        "effort-select" => {
            if let Ok(select) = target.dyn_into::<HtmlSelectElement>() {
                post_action(json!({"type": "set_effort", "level": select.value()}));
            }
        }
        "agent-select" => {
            if let Ok(select) = target.dyn_into::<HtmlSelectElement>() {
                with_app(|app| {
                    if let Some(snapshot) = app.snapshot.as_mut() {
                        let _ = snapshot;
                    }
                });
                let _ = select;
            }
        }
        "attachment-file" => handle_attachment_file_event(window, &target),
        _ => {}
    }
}

fn handle_attachment_file_event(window: &Window, target: &Element) {
    let Ok(input) = target.clone().dyn_into::<HtmlInputElement>() else {
        return;
    };
    let Some(files) = input.files() else {
        return;
    };
    for index in 0..files.length() {
        let Some(file) = files.get(index) else {
            continue;
        };
        if file.size() > 25.0 * 1024.0 * 1024.0 {
            with_app(|app| {
                app.error = Some(String::from("attachment exceeds the 25 MiB limit"));
            });
            continue;
        }
        let name = file.name();
        let Ok(reader) = FileReader::new() else {
            continue;
        };
        let reader_for_load = reader.clone();
        let load_window = window.clone();
        let onload = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            if let Ok(result) = reader_for_load.result()
                && let Some(text) = result.as_string()
                && let Some((_, data)) = text.split_once(',')
            {
                upload_attachment_bytes(load_window.clone(), name.clone(), data.to_owned());
            }
        });
        reader.set_onload(Some(onload.as_ref().unchecked_ref()));
        onload.forget();
        let _ = reader.read_as_data_url(&file);
    }
    input.set_value("");
}

fn install_connection_listeners(window: &Window) -> Result<(), JsValue> {
    let offline_window = window.clone();
    let on_offline = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        with_app(|app| app.flags.connected = false);
        redraw_document(&offline_window);
    });
    window.add_event_listener_with_callback("offline", on_offline.as_ref().unchecked_ref())?;
    on_offline.forget();
    let online_window = window.clone();
    let on_online = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        reconnect_now(online_window.clone());
    });
    window.add_event_listener_with_callback("online", on_online.as_ref().unchecked_ref())?;
    on_online.forget();
    Ok(())
}

fn install_key_resize_listeners(window: &Window, document: &Document) -> Result<(), JsValue> {
    let key_window = window.clone();
    let on_keydown = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        handle_keydown(&key_window, &event);
    });
    document.add_event_listener_with_callback("keydown", on_keydown.as_ref().unchecked_ref())?;
    on_keydown.forget();
    let resize_window = window.clone();
    let on_resize = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        redraw_document(&resize_window);
    });
    window.add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref())?;
    on_resize.forget();
    Ok(())
}

fn load_background_diff(window: Window, id: String) {
    spawn_local(async move {
        match fetch_json(
            &window,
            "/api/action",
            Some(json!({"type": "background_diff", "id": id})),
        )
        .await
        {
            Ok(value) => {
                let diff = value.get("background_diff").cloned();
                with_app(|app| {
                    app.background_diff = diff;
                    app.error = None;
                });
            }
            Err(error) => {
                with_app(|app| {
                    app.error = Some(
                        error
                            .as_string()
                            .unwrap_or_else(|| String::from("could not load background diff")),
                    );
                });
            }
        }
        redraw(&window);
    });
}

fn handle_click(window: &Window, action: &str) {
    let _ = handle_background_click(window, action)
        || handle_notification_click(action)
        || handle_ui_cell_click(window, action)
        || handle_ask_terminal_click(window, action)
        || handle_replay_thought_click(window, action)
        || handle_artifact_view_click(window, action)
        || handle_palette_click(window, action)
        || handle_dialog_click(window, action)
        || handle_goal_attachment_click(window, action)
        || handle_shell_click(window, action)
        || handle_session_click(window, action)
        || handle_queue_search_click(window, action);
}

fn handle_background_click(window: &Window, action: &str) -> bool {
    if let Some(index) = action.strip_prefix("slash-pick:") {
        if let Ok(index) = index.parse::<usize>() {
            handle_slash_pick(window, index);
        }
        return true;
    }
    if action == "background-refresh" {
        post_action(json!({"type": "background_list"}));
        return true;
    }
    if action == "background-start-demo" {
        post_action(json!({
            "type": "background_start",
            "title": "Web background demo",
            "program": "/bin/sh",
            "args": ["-c", "printf 'background demo from web\\n' > background-demo.txt"]
        }));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-pause:") {
        post_action(json!({"type": "background_pause", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-resume:") {
        post_action(json!({"type": "background_resume", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-cancel:") {
        post_action(json!({"type": "background_cancel", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-fork:") {
        post_action(json!({"type": "background_fork", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-cleanup:") {
        post_action(json!({"type": "background_cleanup", "id": id, "force": true}));
        return true;
    }
    if let Some(id) = action.strip_prefix("background-diff:") {
        load_background_diff(window.clone(), id.to_owned());
        return true;
    }
    false
}

fn handle_notification_click(action: &str) -> bool {
    if action == "notify-toggle" {
        let enabled = with_app(|app| {
            app.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.notifications.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        post_action(json!({"type": "notification_settings", "enabled": !enabled}));
        return true;
    }
    if action == "notify-test" {
        post_action(json!({
            "type": "notification_test",
            "event": "test",
            "title": "Automata test notification",
            "summary": "synthetic test requested from the web inspector"
        }));
        return true;
    }
    if action == "notify-clear-quiet" {
        post_action(json!({"type": "notification_quiet", "clear": true}));
        return true;
    }
    if let Some(id) = action.strip_prefix("plugin-command:") {
        post_action(json!({"type": "plugin_command", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("automation-toggle:") {
        let enabled = with_app(|app| {
            app.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.automations.get("automations"))
                .and_then(Value::as_array)
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
                })
                .and_then(|item| item.get("enabled").and_then(Value::as_bool))
                .unwrap_or(false)
        });
        let action_type = if enabled {
            "automation_disable"
        } else {
            "automation_enable"
        };
        post_action(json!({"type": action_type, "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("automation-run:") {
        post_action(json!({"type": "automation_run_now", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("automation-approve:") {
        post_action(json!({"type": "automation_approve", "occurrence": id, "approve": true}));
        return true;
    }
    if let Some(id) = action.strip_prefix("automation-deny:") {
        post_action(json!({"type": "automation_approve", "occurrence": id, "approve": false}));
        return true;
    }
    if action == "automation-pause" {
        post_action(json!({"type": "automation_pause"}));
        return true;
    }
    if action == "automation-resume" {
        post_action(json!({"type": "automation_resume"}));
        return true;
    }
    false
}

fn handle_ui_cell_click(window: &Window, action: &str) -> bool {
    if let Some(action) = action.strip_prefix("ui-action:") {
        match action {
            "new_session" => post_action(json!({"type": "new_session"})),
            "cancel" => post_action(json!({"type": "cancel"})),
            "submit" => {
                let draft = with_app(|app| app.draft.trim().to_owned());
                if !draft.is_empty() {
                    post_action(json!({"type": "submit", "text": draft}));
                }
            }
            "toggle" => {
                with_app(|app| app.panels.inspector_open = !app.panels.inspector_open);
                redraw(window);
            }
            "dismiss" => {
                with_app(|app| app.error = None);
                redraw(window);
            }
            _ => {}
        }
        return true;
    }
    if let Some(style) = action.strip_prefix("style:") {
        save_style_preference(style);
        post_action(json!({"type": "set_style", "style": style}));
        return true;
    }
    if action == "cell:toggle_all" {
        let snapshot = with_app(|app| app.snapshot.clone());
        if let Some(snapshot) = snapshot {
            with_app(|app| toggle_all_cells_in_app(app, &snapshot));
        }
        redraw(window);
        return true;
    }
    if let Some(key) = action.strip_prefix("cell:toggle:") {
        let default_open = with_app(|app| {
            app.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot_cell_default(key, snapshot))
                .unwrap_or(false)
        });
        with_app(|app| toggle_cell_in_app(app, key, CellDefault::from(default_open)));
        redraw(window);
        return true;
    }
    if let Some(id) = action.strip_prefix("session-pin:") {
        with_app(|app| {
            if !app.pinned_sessions.remove(id) {
                app.pinned_sessions.insert(id.to_owned());
            }
            save_pinned_sessions(&app.pinned_sessions);
        });
        redraw(window);
        return true;
    }
    if let Some(id) = action.strip_prefix("subagent-select:") {
        with_app(|app| app.subagent_selected = Some(id.to_owned()));
        redraw(window);
        return true;
    }
    if let Some(id) = action.strip_prefix("session:") {
        with_app(|app| {
            app.expanded_cells.clear();
            app.collapsed_cells.clear();
        });
        post_action(json!({"type": "select_session", "session": id}));
        return true;
    }
    false
}

fn handle_ask_terminal_click(window: &Window, action: &str) -> bool {
    if let Some(rest) = action.strip_prefix("permission:") {
        if let Some((decision, id)) = rest.split_once(':') {
            post_action(
                json!({"type": "permission_answer", "permission": id, "decision": decision}),
            );
        }
        return true;
    }
    if let Some(rest) = action.strip_prefix("askindex:") {
        if let Some((id, index)) = rest.rsplit_once(':')
            && let Ok(index) = index.parse::<u64>()
        {
            post_action(json!({"type": "ask_answer", "question": id, "index": index}));
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("askdecline:") {
        post_action(json!({"type": "ask_answer", "question": id, "decline": true}));
        return true;
    }
    if let Some(id) = action.strip_prefix("asktext:") {
        let text = window
            .document()
            .and_then(|document| document.get_element_by_id(&format!("question-input-{id}")))
            .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
            .map_or_default(|input| input.value());
        if !text.trim().is_empty() {
            post_action(json!({"type": "ask_answer", "question": id, "text": text.trim()}));
        }
        return true;
    }
    if let Some(index) = action.strip_prefix("rerun:") {
        if let Ok(index) = index.parse::<usize>() {
            post_action(json!({"type": "rerun", "cell": index}));
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("terminal-run:") {
        let code = window
            .document()
            .and_then(|document| document.get_element_by_id(&format!("terminal-input-{id}")))
            .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
            .map_or_default(|input| input.value());
        if !code.trim().is_empty() {
            post_action(json!({
                "type": "terminal_run",
                "terminal_id": id,
                "code": code,
            }));
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("terminal-interrupt:") {
        post_action(json!({"type": "terminal_interrupt", "terminal_id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("terminal-terminate:") {
        post_action(json!({"type": "terminal_terminate", "terminal_id": id}));
        return true;
    }
    false
}

fn handle_replay_thought_click(window: &Window, action: &str) -> bool {
    if let Some(rest) = action.strip_prefix("replay-review:") {
        if let Some((terminal_id, run_id)) = rest.split_once(':') {
            with_app(|app| {
                let key = (terminal_id.to_owned(), run_id.to_owned());
                if app.replay_review.as_ref() == Some(&key) {
                    app.replay_review = None;
                } else {
                    app.replay_review = Some(key);
                }
            });
            redraw(window);
        }
        return true;
    }
    if let Some(index) = action.strip_prefix("replay-fork:") {
        if let Ok(index) = index.parse::<usize>() {
            open_rewind(window.clone(), index);
        }
        return true;
    }
    if let Some(rest) = action.strip_prefix("thought:") {
        with_app(|app| {
            if !app.expanded_thoughts.remove(rest) {
                app.expanded_thoughts.insert(rest.to_owned());
            }
        });
        redraw(window);
        return true;
    }
    false
}

fn handle_artifact_view_click(window: &Window, action: &str) -> bool {
    if let Some(rest) = action.strip_prefix("artifact:") {
        if let Some((block_id, index)) = rest.rsplit_once(':')
            && let Ok(index) = index.parse::<usize>()
        {
            with_app(|app| {
                let artifact = app.snapshot.as_ref().and_then(|snapshot| {
                    let block = snapshot
                        .transcript
                        .iter()
                        .find(|block| block.id == block_id)?;
                    let item = block.artifacts.get(index)?;
                    Some((
                        item.title.clone(),
                        item.filename.clone(),
                        item.summary.clone(),
                        item.content.clone(),
                    ))
                });
                app.artifact = artifact;
            });
            redraw(window);
        }
        return true;
    }
    if let Some(view) = action.strip_prefix("view:") {
        if matches!(
            view,
            "conversation"
                | "terminals"
                | "context"
                | "instructions"
                | "symbols"
                | "subagents"
                | "debug"
        ) {
            with_app(|app| view.clone_into(&mut app.workspace_view));
            redraw(window);
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("terminal-select:") {
        with_app(|app| {
            app.workspace_view = String::from("terminals");
            app.terminal_selected = Some(id.to_owned());
        });
        redraw(window);
        return true;
    }
    if let Some(tab) = action.strip_prefix("tab:") {
        with_app(|app| tab.clone_into(&mut app.inspector_tab));
        redraw(window);
        return true;
    }
    false
}

fn handle_palette_click(window: &Window, action: &str) -> bool {
    if let Some(command) = action.strip_prefix("palette-cmd:") {
        with_app(|app| {
            app.panels.palette_open = false;
            app.palette_query.clear();
        });
        match command {
            cmd if cmd.starts_with("view:") => {
                let view = cmd.trim_start_matches("view:").to_owned();
                with_app(|app| app.workspace_view = view);
                redraw(window);
            }
            "new-session" => post_action(json!({"type": "new_session"})),
            "toggle-inspector" => {
                with_app(|app| app.panels.inspector_open = !app.panels.inspector_open);
                redraw(window);
            }
            cmd if cmd.starts_with("style:") => {
                let style = cmd.trim_start_matches("style:");
                save_style_preference(style);
                post_action(json!({"type": "set_style", "style": style}));
            }
            "density" => {
                with_app(|app| app.density_compact = !app.density_compact);
                redraw(window);
            }
            "help" => {
                with_app(|app| app.overlays.help_open = true);
                redraw(window);
            }
            "stop" => post_action(json!({"type": "cancel"})),
            "search" => {
                with_app(|app| app.overlays.search_open = true);
                redraw(window);
            }
            "attachments" => load_attachments(window.clone()),
            "goal" => {
                with_app(|app| {
                    app.inspector_tab = String::from("goal");
                    app.panels.inspector_open = true;
                });
                redraw(window);
            }
            "graph" => {
                with_app(|app| {
                    app.inspector_tab = String::from("graph");
                    app.panels.inspector_open = true;
                });
                redraw(window);
            }
            "pause-harness" => {
                let paused = with_app(|app| {
                    app.snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.paused)
                });
                post_action(json!({
                    "type": if paused { "harness_resume" } else { "harness_pause" }
                }));
            }
            "undo-rewind" => post_action(json!({"type": "rewind_undo"})),
            "queue-clear" => post_action(json!({"type": "queue_clear"})),
            "reconnect" => reconnect_now(window.clone()),
            _ => {}
        }
        return true;
    }
    false
}

fn handle_dialog_click(window: &Window, action: &str) -> bool {
    if let Some(id) = action.strip_prefix("close-tab:") {
        post_action(json!({"type": "close_session_tab", "session": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("rename-open:") {
        let current = with_app(|app| {
            app.snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.title.clone())
            })
        });
        with_app(|app| app.renaming = current.map(|title| (id.to_owned(), title)));
        redraw(window);
        return true;
    }
    if let Some(id) = action.strip_prefix("delete-open:") {
        let current = with_app(|app| {
            app.snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.title.clone())
            })
        });
        with_app(|app| app.deleting = current.map(|title| (id.to_owned(), title)));
        redraw(window);
        return true;
    }
    if let Some(rest) = action.strip_prefix("rewind-open:") {
        if let Ok(index) = rest.parse::<usize>() {
            open_rewind(window.clone(), index);
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("queue-cancel:") {
        post_action(json!({"type": "queue_cancel", "id": id}));
        return true;
    }
    if let Some(id) = action.strip_prefix("queue-edit:") {
        let text = with_app(|app| {
            app.snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .queue
                    .iter()
                    .find(|item| item.id == id)
                    .map(|item| item.text.clone())
            })
        });
        if let Some(text) = text {
            with_app(|app| app.draft = text);
            post_action(json!({"type": "queue_cancel", "id": id}));
        }
        return true;
    }
    if let Some(id) = action.strip_prefix("attachment-remove:") {
        with_app(|app| {
            app.draft = remove_attachment_mention(&app.draft, id);
        });
        redraw(window);
        return true;
    }
    if let Some(id) = action.strip_prefix("attachment-preview:") {
        preview_attachment(window.clone(), id.to_owned());
        return true;
    }
    false
}

fn handle_goal_attachment_click(window: &Window, action: &str) -> bool {
    if action == "goal-set" {
        let (objective, evidence, tokens, turns) = with_app(|app| {
            (
                app.goal_objective.trim().to_owned(),
                app.goal_evidence.trim().to_owned(),
                app.goal_tokens.trim().to_owned(),
                app.goal_turns.trim().to_owned(),
            )
        });
        let _ = evidence;
        if objective.is_empty() {
            with_app(|app| app.error = Some(String::from("a goal objective is required")));
            redraw(window);
            return true;
        }
        let mut request = json!({"type": "goal_action", "action": "set", "objective": objective});
        if let Ok(tokens) = tokens.parse::<u64>() {
            request["tokens"] = json!(tokens);
        }
        if let Ok(turns) = turns.parse::<u32>() {
            request["turns"] = json!(turns);
        }
        with_app(|app| {
            app.goal_objective.clear();
            app.error = None;
        });
        post_action(request);
        return true;
    }
    if action == "goal-complete" {
        let (evidence, objective) = with_app(|app| {
            (
                app.goal_evidence.trim().to_owned(),
                app.goal_objective.trim().to_owned(),
            )
        });
        let _ = objective;
        if evidence.is_empty() {
            with_app(|app| {
                app.error = Some(String::from("evidence is required to complete a goal"));
            });
            redraw(window);
            return true;
        }
        with_app(|app| app.goal_evidence.clear());
        post_action(json!({
            "type": "goal_action", "action": "complete", "evidence": evidence
        }));
        return true;
    }
    if action == "goal-pause" || action == "goal-resume" || action == "goal-clear" {
        let goal_action = match action {
            "goal-pause" => "pause",
            "goal-resume" => "resume",
            _ => "clear",
        };
        post_action(json!({"type": "goal_action", "action": goal_action}));
        return true;
    }
    if action == "attachment-preview-close" {
        with_app(|app| app.attachment_preview = None);
        redraw(window);
        return true;
    }
    if action == "attachments-open" {
        load_attachments(window.clone());
        return true;
    }
    if action == "attachments-close" {
        with_app(|app| app.overlays.attachments_open = false);
        redraw(window);
        return true;
    }
    false
}

fn handle_shell_click(window: &Window, action: &str) -> bool {
    match action {
        "new-session" => post_action(json!({"type": "new_session"})),
        "submit" => submit_composer_draft(window),
        "cancel" => post_action(json!({"type": "cancel"})),
        "refresh" => post_action(json!({"type": "refresh"})),
        "toggle-sidebar" => {
            with_app(|app| app.panels.sidebar_open = !app.panels.sidebar_open);
            redraw(window);
        }
        "close-sidebar" => {
            with_app(|app| app.panels.sidebar_open = false);
            redraw(window);
        }
        "toggle-inspector" => {
            with_app(|app| app.panels.inspector_open = !app.panels.inspector_open);
            redraw(window);
        }
        "close-inspector" => {
            with_app(|app| app.panels.inspector_open = false);
            redraw(window);
        }
        "open-palette" => {
            with_app(|app| {
                app.panels.palette_open = true;
                app.palette_query.clear();
                app.palette_index = 0;
            });
            redraw(window);
        }
        "close-palette" => {
            with_app(|app| app.panels.palette_open = false);
            redraw(window);
        }
        "open-help" => {
            with_app(|app| app.overlays.help_open = true);
            redraw(window);
        }
        "close-help" => {
            with_app(|app| app.overlays.help_open = false);
            redraw(window);
        }
        "close-artifact" => {
            with_app(|app| app.artifact = None);
            redraw(window);
        }
        _ => return false,
    }
    true
}

fn handle_session_click(window: &Window, action: &str) -> bool {
    match action {
        "rename-cancel" => {
            with_app(|app| app.renaming = None);
            redraw(window);
        }
        "rename-confirm" => {
            let target = with_app(|app| app.renaming.clone());
            if let Some((id, _)) = target {
                let title = window
                    .document()
                    .and_then(|document| document.get_element_by_id("rename-input"))
                    .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
                    .map_or_default(|input| input.value().trim().to_owned());
                if title.is_empty() {
                    with_app(|app| {
                        app.error = Some(String::from("a session title must not be empty"));
                    });
                } else {
                    with_app(|app| {
                        app.renaming = None;
                        app.error = None;
                    });
                    post_action(json!({"type": "rename_session", "session": id, "title": title}));
                }
            }
            redraw(window);
        }
        "delete-cancel" => {
            with_app(|app| app.deleting = None);
            redraw(window);
        }
        "delete-confirm" => {
            let target = with_app(|app| app.deleting.take());
            if let Some((id, _)) = target {
                post_action(json!({"type": "delete_session", "session": id}));
            }
            redraw(window);
        }
        "rewind-cancel" => {
            with_app(|app| app.rewind = None);
            redraw(window);
        }
        "rewind-confirm" | "rewind-fork-confirm" => {
            let dialog = with_app(|app| app.rewind.take());
            if let Some(dialog) = dialog {
                let mut request = if action == "rewind-fork-confirm" {
                    json!({
                        "type": "rewind_fork",
                        "index": dialog.index,
                        "expected_revision": dialog.expected_revision,
                    })
                } else {
                    let restore = window
                        .document()
                        .and_then(|document| document.get_element_by_id("rewind-restore"))
                        .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
                        .is_some_and(|input| input.checked());
                    json!({
                        "type": "rewind",
                        "index": dialog.index,
                        "expected_revision": dialog.expected_revision,
                        "restore_workspace": restore,
                    })
                };
                if action == "rewind-fork-confirm" {
                    request["action"] = json!("fork");
                }
                post_action(request);
            }
            redraw(window);
        }
        "rewind-undo" => post_action(json!({"type": "rewind_undo"})),
        _ => return false,
    }
    true
}

fn handle_queue_search_click(window: &Window, action: &str) -> bool {
    match action {
        "queue-take-next" => take_queued_prompt(window.clone()),
        "queue-clear" => post_action(json!({"type": "queue_clear"})),
        "queue-resume" => post_action(json!({"type": "queue_resume"})),
        "queue-mode-toggle" => {
            with_app(|app| app.queue_next_round = !app.queue_next_round);
            redraw(window);
        }
        "harness-toggle" => {
            let paused = with_app(|app| {
                app.snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.paused)
            });
            post_action(json!({
                "type": if paused { "harness_resume" } else { "harness_pause" }
            }));
        }
        "search-open" => {
            with_app(|app| app.overlays.search_open = true);
            redraw(window);
        }
        "search-close" => {
            with_app(|app| {
                app.overlays.search_open = false;
                app.search_query.clear();
                app.search_index = 0;
            });
            redraw(window);
        }
        "search-next" | "search-prev" => {
            with_app(|app| {
                let count = app.snapshot.as_ref().map_or(0, |snapshot| {
                    search_match_count(snapshot, &app.search_query)
                });
                if count > 0 {
                    if action == "search-next" {
                        app.search_index = (app.search_index + 1) % count;
                    } else {
                        app.search_index = (app.search_index + count - 1) % count;
                    }
                }
            });
            redraw(window);
        }
        "reconnect" => reconnect_now(window.clone()),
        "retry-action" => {
            let failed = with_app(|app| {
                app.error = None;
                app.failed_action.take()
            });
            if let Some(failed) = failed {
                post_action(failed);
            } else {
                redraw(window);
            }
        }
        "dismiss-error" => {
            with_app(|app| {
                app.error = None;
                app.failed_action = None;
            });
            redraw(window);
        }
        _ => return false,
    }
    true
}
fn submit_composer_draft(window: &Window) {
    let draft = with_app(|app| app.draft.trim().to_owned());
    if draft.is_empty() {
        return;
    }
    if let Some((token, args)) = automata_ui::slash::split_input(&draft) {
        if let Some(command) =
            automata_ui::slash::find_builtin(automata_ui::slash::SlashSurface::Web, token)
            && execute_web_slash(window, command.action, args)
        {
            set_web_composer_draft(window, "");
            refresh_slash_menu(window);
            return;
        }
        let plugin = with_app(|app| {
            app.snapshot.as_ref().and_then(|snapshot| {
                snapshot
                    .plugin_commands
                    .iter()
                    .find(|command| {
                        command.slash.as_deref() == Some(token)
                            && command.contexts.iter().any(|context| context == "slash")
                    })
                    .map(|command| command.id.clone())
            })
        });
        if let Some(id) = plugin {
            let context = if args.is_empty() {
                json!({})
            } else {
                json!({"args": args})
            };
            post_action(json!({"type": "plugin_command", "id": id, "context": context}));
            set_web_composer_draft(window, "");
            refresh_slash_menu(window);
            return;
        }
    }
    let mode = with_app(|app| {
        if app.queue_next_round {
            "next_round"
        } else {
            "queue"
        }
    });
    let snapshot_for_meta = with_app(|app| app.snapshot.clone());
    let attachment_ids: Vec<String> = draft
        .split("@attachment:")
        .skip(1)
        .filter_map(|rest| {
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            (!id.is_empty()).then_some(id)
        })
        .collect();
    let _ = snapshot_for_meta;
    let mut action = json!({"type": "submit", "text": draft, "mode": mode});
    if !attachment_ids.is_empty() {
        action["attachments"] = json!(attachment_ids);
    }
    post_action(action);
}

fn handle_keydown(window: &Window, event: &KeyboardEvent) {
    let key = event.key();
    let ctrl = event.ctrl_key() || event.meta_key();
    if ctrl && key.eq_ignore_ascii_case("k") {
        event.prevent_default();
        with_app(|app| {
            app.panels.palette_open = !app.panels.palette_open;
            app.palette_query.clear();
            app.palette_index = 0;
        });
        redraw(window);
        return;
    }
    if ctrl && key.eq_ignore_ascii_case("f") {
        event.prevent_default();
        with_app(|app| app.overlays.search_open = true);
        redraw(window);
        return;
    }
    let composer_target = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
        .is_some_and(|element| {
            element.get_attribute("data-testid").as_deref() == Some("composer-input")
        });
    if composer_target && handle_web_slash_key(window, event) {
        event.prevent_default();
        return;
    }
    if key == "Escape" {
        close_topmost_overlay();
        redraw(window);
        return;
    }
    let target_tag = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
        .map_or_default(|element| element.tag_name());
    let typing = target_tag == "INPUT" || target_tag == "TEXTAREA" || target_tag == "SELECT";
    if key == "F1" || (!typing && key == "?") {
        event.prevent_default();
        with_app(|app| app.overlays.help_open = true);
        redraw(window);
        return;
    }
    let textarea = event
        .target()
        .and_then(|target| target.dyn_into::<HtmlTextAreaElement>().ok());
    if let Some(textarea) = textarea
        && textarea.get_attribute("data-testid").as_deref() == Some("composer-input")
        && key == "Enter"
        && !event.shift_key()
    {
        event.prevent_default();
        submit_composer_draft(window);
        return;
    }
    let search_input = event
        .target()
        .and_then(|target| target.dyn_into::<HtmlInputElement>().ok())
        .filter(|input| input.get_attribute("data-testid").as_deref() == Some("search-input"));
    if search_input.is_some() && (key == "Enter" || key == "ArrowDown" || key == "ArrowUp") {
        event.prevent_default();
        advance_search_selection(window, &key);
        return;
    }
    let palette_input = event
        .target()
        .and_then(|target| target.dyn_into::<HtmlInputElement>().ok())
        .filter(|input| input.get_attribute("data-testid").as_deref() == Some("palette-input"));
    if palette_input.is_some() && (key == "ArrowDown" || key == "ArrowUp" || key == "Enter") {
        event.prevent_default();
        handle_palette_input_key(window, &key);
        return;
    }
    if let Some(command_id) = plugin_command_for_key(event, &key) {
        event.prevent_default();
        post_action(json!({"type": "plugin_command", "id": command_id}));
    }
}

fn close_topmost_overlay() {
    with_app(|app| {
        if app.attachment_preview.is_some() {
            app.attachment_preview = None;
        } else if app.overlays.attachments_open {
            app.overlays.attachments_open = false;
        } else if app.rewind.is_some() {
            app.rewind = None;
        } else if app.renaming.is_some() {
            app.renaming = None;
        } else if app.deleting.is_some() {
            app.deleting = None;
        } else if app.panels.palette_open {
            app.panels.palette_open = false;
        } else if app.overlays.help_open {
            app.overlays.help_open = false;
        } else if app.artifact.is_some() {
            app.artifact = None;
        } else if app.overlays.search_open {
            app.overlays.search_open = false;
            app.search_query.clear();
            app.search_index = 0;
        } else if app.panels.inspector_open {
            app.panels.inspector_open = false;
        } else if app.panels.sidebar_open {
            app.panels.sidebar_open = false;
        }
    });
}

fn advance_search_selection(window: &Window, key: &str) {
    with_app(|app| {
        let count = app.snapshot.as_ref().map_or(0, |snapshot| {
            search_match_count(snapshot, &app.search_query)
        });
        if count > 0 {
            let forward = key != "ArrowUp";
            if forward {
                app.search_index = (app.search_index + 1) % count;
            } else {
                app.search_index = (app.search_index + count - 1) % count;
            }
        }
    });
    redraw(window);
}

fn handle_palette_input_key(window: &Window, key: &str) {
    let commands = filtered_commands();
    let mut chosen: Option<String> = None;
    with_app(|app| match key {
        "ArrowDown" => {
            if !commands.is_empty() {
                app.palette_index = (app.palette_index + 1) % commands.len();
            }
        }
        "ArrowUp" => {
            if !commands.is_empty() {
                app.palette_index = (app.palette_index + commands.len() - 1) % commands.len();
            }
        }
        "Enter" => {
            if let Some(command) =
                commands.get(app.palette_index.min(commands.len().saturating_sub(1)))
            {
                chosen = Some(command.action.clone());
                app.panels.palette_open = false;
                app.palette_query.clear();
            }
        }
        _ => {}
    });
    if let Some(command) = chosen {
        handle_click(window, &command);
    } else {
        redraw(window);
    }
}

fn key_spec_matches(spec: &str, key: &str, modifiers: KeyModifiers) -> bool {
    let lower = spec.to_lowercase();
    let parts: Vec<&str> = lower.split('+').collect();
    let Some((last, spec_modifiers)) = parts.split_last() else {
        return false;
    };
    let (mut spec_ctrl, mut spec_alt, mut spec_shift) = (false, false, false);
    for modifier in spec_modifiers {
        match *modifier {
            "ctrl" | "control" => spec_ctrl = true,
            "alt" | "meta" => spec_alt = true,
            "shift" => spec_shift = true,
            _ => return false,
        }
    }
    if spec_ctrl != modifiers.ctrl || spec_alt != modifiers.alt {
        return false;
    }
    if last.len() > 1 && spec_shift != modifiers.shift {
        return false;
    }
    let key_lower = key.to_lowercase();
    if last.len() == 1 {
        key_lower == *last
    } else {
        match *last {
            "esc" | "escape" => key_lower == "escape",
            other => key_lower == other,
        }
    }
}

fn plugin_command_for_key(event: &KeyboardEvent, key: &str) -> Option<String> {
    let modifiers = KeyModifiers::from_event(event);
    with_app(|app| {
        app.snapshot
            .as_ref()?
            .plugin_commands
            .iter()
            .find_map(|command| {
                let contexts_ok = command
                    .contexts
                    .iter()
                    .any(|context| context == "global" || context == "conversation");
                if !contexts_ok {
                    return None;
                }
                command
                    .keys
                    .iter()
                    .any(|spec| key_spec_matches(spec, key, modifiers))
                    .then(|| command.id.clone())
            })
    })
}

#[derive(Debug, Clone)]
struct PaletteCommand {
    action: String,
    testid: String,
    label: String,
    description: String,
}

const BUILTIN_PALETTE_COMMANDS: &[(&str, &str, &str)] = &[
    ("new-session", "New session", "Create a fresh session"),
    (
        "toggle-inspector",
        "Toggle inspector",
        "Show or hide the inspector",
    ),
    (
        "view:conversation",
        "View: Conversation",
        "Transcript and live conversation",
    ),
    (
        "view:terminals",
        "View: Terminals",
        "Inspect each terminal the agent created",
    ),
    (
        "view:context",
        "View: Context",
        "Token budget, sections and captured rounds",
    ),
    (
        "view:instructions",
        "View: Instructions",
        "Injected prompt fragments",
    ),
    (
        "view:symbols",
        "View: Symbols",
        "Annotated symbols kept across compaction",
    ),
    (
        "view:subagents",
        "View: Subagents",
        "Delegated runs and traces",
    ),
    ("view:debug", "View: Debug raw", "Raw session snapshot"),
    (
        "density",
        "Toggle density",
        "Compact or comfortable transcript",
    ),
    ("stop", "Stop current run", "Cancel the active turn"),
    (
        "search",
        "Search transcript",
        "Find text in the session transcript",
    ),
    (
        "attachments",
        "Manage attachments",
        "Preview session attachment files",
    ),
    (
        "goal",
        "Goal panel",
        "Set, pause, complete or clear the session goal",
    ),
    (
        "graph",
        "Graph inspector",
        "Inspect workspace symbols and edges",
    ),
    (
        "pause-harness",
        "Pause or resume harness",
        "Queue follow-up prompts at the next boundary",
    ),
    (
        "undo-rewind",
        "Undo last rewind",
        "Restore the hidden conversation suffix",
    ),
    (
        "queue-clear",
        "Clear queued prompts",
        "Remove every waiting follow-up prompt",
    ),
    (
        "reconnect",
        "Reconnect",
        "Reload state after a dropped connection",
    ),
    ("help", "Keyboard shortcuts", "Open help"),
];

fn filtered_commands() -> Vec<PaletteCommand> {
    let query = with_app(|app| app.palette_query.to_lowercase());
    let plugin_commands = with_app(|app| {
        app.snapshot
            .as_ref()
            .map_or_default(|snapshot| snapshot.plugin_commands.clone())
    });
    let mut commands: Vec<PaletteCommand> = BUILTIN_PALETTE_COMMANDS
        .iter()
        .copied()
        .map(|(id, label, description)| PaletteCommand {
            action: format!("palette-cmd:{id}"),
            testid: format!("palette-item-{id}"),
            label: label.to_owned(),
            description: description.to_owned(),
        })
        .collect();
    let style_snapshot = with_app(|app| app.snapshot.clone());
    if let Some(snapshot) = style_snapshot {
        for (name, label, description) in style_options(&snapshot) {
            commands.push(PaletteCommand {
                action: format!("palette-cmd:style:{name}"),
                testid: format!("palette-item-style-{name}"),
                label: format!("Style: {label}"),
                description,
            });
        }
    }
    for command in plugin_commands.into_iter().filter(|command| {
        command.palette && command.contexts.iter().any(|context| context == "palette")
    }) {
        let mut description = command.description;
        if let Some(slash) = command.slash.filter(|slash| !slash.is_empty()) {
            if !description.is_empty() {
                description.push(' ');
            }
            let _ = write!(description, "({slash})");
        }
        if !command.keys.is_empty() {
            if !description.is_empty() {
                description.push(' ');
            }
            let _ = write!(description, "[{}]", command.keys.join(", "));
        }
        commands.push(PaletteCommand {
            action: format!("plugin-command:{}", command.id),
            testid: format!("palette-item-{}", command.id),
            label: format!("Plugin command: {}", command.title),
            description,
        });
    }
    commands.retain(|command| {
        query.is_empty()
            || command.label.to_lowercase().contains(&query)
            || command.description.to_lowercase().contains(&query)
    });
    commands
}

fn redraw(window: &Window) {
    if let Some(document) = window.document() {
        draw(window, &document);
    }
}

fn render_loading(document: &Document) {
    if let Some(root) = document.get_element_by_id("app") {
        root.set_inner_html("<div class=\"loading-card\" role=\"status\">Loading Automata…</div>");
    }
}

struct DrawFlags {
    connected: bool,
    queue_next_round: bool,
    failed_action: bool,
}

struct DrawState {
    snapshot: Option<Snapshot>,
    panels: PanelVisibility,
    overlays: OverlayState,
    inspector_tab: String,
    palette_query: String,
    palette_index: usize,
    artifact: Option<(String, String, String, String)>,
    density: bool,
    draft: String,
    error: Option<String>,
    notice: Option<String>,
    flags: DrawFlags,
    renaming: Option<(String, String)>,
    deleting: Option<(String, String)>,
    rewind: Option<RewindDialog>,
    attachments: Vec<AttachmentInfo>,
    attachment_preview: Option<(AttachmentInfo, String)>,
    search_query: String,
    search_index: usize,
    workspace_view: String,
    terminal_selected: Option<String>,
}

fn current_draw_state() -> DrawState {
    with_app(|app| DrawState {
        snapshot: app.snapshot.clone(),
        panels: PanelVisibility {
            sidebar_open: app.panels.sidebar_open,
            inspector_open: app.panels.inspector_open,
            palette_open: app.panels.palette_open,
        },
        overlays: OverlayState {
            help_open: app.overlays.help_open,
            search_open: app.overlays.search_open,
            attachments_open: app.overlays.attachments_open,
        },
        inspector_tab: app.inspector_tab.clone(),
        palette_query: app.palette_query.clone(),
        palette_index: app.palette_index,
        artifact: app.artifact.clone(),
        density: app.density_compact,
        draft: app.draft.clone(),
        error: app.error.clone(),
        notice: app.notice.clone(),
        flags: DrawFlags {
            connected: app.flags.connected,
            queue_next_round: app.queue_next_round,
            failed_action: app.failed_action.is_some(),
        },
        renaming: app.renaming.clone(),
        deleting: app.deleting.clone(),
        rewind: app.rewind.clone(),
        attachments: app.attachments.clone(),
        attachment_preview: app.attachment_preview.clone(),
        search_query: app.search_query.clone(),
        search_index: app.search_index,
        workspace_view: app.workspace_view.clone(),
        terminal_selected: app.terminal_selected.clone(),
    })
}

fn apply_draw_document(
    window: &Window,
    document: &Document,
    snapshot: &Snapshot,
    state: &DrawState,
) {
    let style = if snapshot.style.is_empty() {
        "pulse"
    } else {
        &snapshot.style
    };
    let theme_name = if snapshot.theme.is_empty() {
        "signal"
    } else {
        &snapshot.theme
    };
    let Some(html) = document.document_element() else {
        return;
    };
    html.set_attribute("data-style", style).ok();
    html.set_attribute(
        "data-density",
        if state.density {
            "compact"
        } else {
            "comfortable"
        },
    )
    .ok();
    html.set_attribute(
        "data-connected",
        if state.flags.connected {
            "online"
        } else {
            "offline"
        },
    )
    .ok();
    let locale = js_sys::Reflect::get(window, &JsValue::from_str("__automataLocale"))
        .ok()
        .and_then(|value| value.as_string())
        .or_else(|| html.get_attribute("lang"))
        .unwrap_or_else(|| String::from("en"));
    html.set_attribute("lang", &locale).ok();
    if let Some(body) = document.body() {
        body.set_attribute(
            "data-sidebar",
            if state.panels.sidebar_open {
                "open"
            } else {
                "closed"
            },
        )
        .ok();
        body.set_attribute(
            "data-inspector",
            if state.panels.inspector_open {
                "open"
            } else {
                "closed"
            },
        )
        .ok();
    }
    let resolved_theme = ThemeCatalog::bundled()
        .get(theme_name)
        .cloned()
        .unwrap_or_else(|_| {
            ThemeCatalog::bundled()
                .get("signal")
                .cloned()
                .unwrap_or_else(|_| unreachable!())
        });
    apply_theme_document(document, &resolved_theme);
}

fn render_transcript_toolbar(snapshot: &Snapshot, cell_states: &[(String, bool)]) -> String {
    if snapshot.hidden_transcript.is_empty() && cell_states.is_empty() {
        return String::new();
    }
    let all_cells_open = with_app(|app| {
        cell_states.iter().all(|(key, default_open)| {
            cell_is_expanded_in_app(app, key, CellDefault::from(*default_open))
        })
    });
    let mut html = String::from("<div class=\"transcript-toolbar\">");
    if !snapshot.hidden_transcript.is_empty() {
        let _ = write!(
            html,
            r#"<span>{} hidden message(s) behind the last rewind</span><button class="mini-button" data-act="rewind-undo" data-testid="rewind-undo">Undo rewind</button>"#,
            snapshot.hidden_transcript.len()
        );
    }
    if !cell_states.is_empty() {
        let label = if all_cells_open {
            "Collapse all cells"
        } else {
            "Expand all cells"
        };
        let _ = write!(
            html,
            r#"<button class="mini-button cell-toggle-all" type="button" data-act="cell:toggle_all" data-testid="cells-toggle-all" aria-expanded="{all_cells_open}">{label}</button>"#
        );
    }
    html.push_str("</div>");
    html
}

fn render_transcript_feed(snapshot: &Snapshot, search_query: &str, search_index: usize) -> String {
    let mut body_html = String::new();
    body_html.push_str("<div class=\"transcript-wrap\">");
    let cell_states = snapshot_cell_states(snapshot);
    body_html.push_str(&render_transcript_toolbar(snapshot, &cell_states));
    body_html.push_str("<div class=\"transcript-scroll\" id=\"transcript-scroll\" data-testid=\"transcript-scroll\"><div class=\"transcript\" role=\"feed\" aria-label=\"Session transcript\" aria-busy=\"");
    body_html.push_str(if snapshot.status == "streaming" {
        "true"
    } else {
        "false"
    });
    body_html.push_str("\">");
    let query = search_query.trim().to_lowercase();
    if snapshot.transcript.is_empty() && query.is_empty() {
        body_html.push_str(&render_pulse_welcome(snapshot));
    }
    let has_terminals = !snapshot.terminals.is_empty();
    let matches: Vec<usize> = snapshot
        .transcript
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            (query.is_empty() || block_matches_search(block, &query))
                && !(has_terminals && block.kind == "cell")
        })
        .map(|(index, _)| index)
        .collect();
    let selected_match = if matches.is_empty() {
        usize::MAX
    } else {
        matches[search_index.min(matches.len().saturating_sub(1))]
    };
    if has_terminals {
        body_html.push_str(&render_terminal_summary(snapshot));
    }
    if matches.is_empty() && !query.is_empty() {
        body_html.push_str("<div class=\"empty-state\" role=\"status\" data-testid=\"search-empty\">No transcript matches.</div>");
    }
    for index in &matches {
        let block = &snapshot.transcript[*index];
        let selected = *index == selected_match && !query.is_empty();
        let _ = write!(
            body_html,
            "<div class=\"transcript-item{}\" data-transcript-index=\"{index}\">",
            if selected { " search-selected" } else { "" }
        );
        body_html.push_str(&render_block(block, *index));
        body_html.push_str("</div>");
    }
    body_html.push_str("</div></div></div>");
    body_html
}

fn render_conversation_view(state: &DrawState, snapshot: &Snapshot) -> String {
    let mut html = String::new();
    html.push_str(&render_ui_document(snapshot));
    if state.overlays.search_open {
        html.push_str(&render_search_bar(
            snapshot,
            &state.search_query,
            state.search_index,
        ));
    }
    html.push_str(&render_transcript_feed(
        snapshot,
        &state.search_query,
        state.search_index,
    ));
    html
}

fn render_workspace_view_content(
    snapshot: &Snapshot,
    active_view: &str,
    terminal_selected: Option<&str>,
) -> String {
    let mut html = String::from("<div class=\"view-wrap\" data-testid=\"workspace-view\">");
    match active_view {
        "terminals" => html.push_str(&render_terminals_view(snapshot, terminal_selected)),
        "context" => html.push_str(&render_context_view(snapshot)),
        "instructions" => html.push_str(&render_instructions_view(snapshot)),
        "symbols" => html.push_str(&render_symbols_view(snapshot)),
        "subagents" => html.push_str(&render_subagents_view(snapshot)),
        "debug" => html.push_str(&render_debug_view(snapshot)),
        _ => {}
    }
    html.push_str("</div>");
    html
}

fn render_main_view(state: &DrawState, snapshot: &Snapshot) -> String {
    let active_view = match state.workspace_view.as_str() {
        "terminals" | "context" | "instructions" | "symbols" | "subagents" | "debug" => {
            state.workspace_view.as_str()
        }
        _ => "conversation",
    };
    let mut html = if active_view == "conversation" {
        render_conversation_view(state, snapshot)
    } else {
        render_workspace_view_content(snapshot, active_view, state.terminal_selected.as_deref())
    };
    if active_view == "conversation"
        && (!snapshot.queue.is_empty()
            || snapshot.queue_paused.is_some()
            || snapshot.paused
            || snapshot.status == "streaming"
            || snapshot.status == "permission")
    {
        html.push_str(&render_queue(
            snapshot,
            QueueMode::from(state.flags.queue_next_round),
        ));
    }
    html
}

fn render_overlay_layer(state: &DrawState, snapshot: &Snapshot) -> String {
    let mut html = String::new();
    if let Some(error) = state.error.as_ref().or(snapshot.error.as_ref()) {
        let retry = if state.flags.failed_action {
            "<button class=\"mini-button\" data-act=\"retry-action\" data-testid=\"error-retry\">Retry</button>"
        } else {
            ""
        };
        let _ = write!(
            html,
            r#"<div class="error-banner" role="alert" data-testid="error-banner"><span>{}</span>{}<button class="icon-button" data-act="dismiss-error" data-testid="error-dismiss" aria-label="Dismiss error">&times;</button></div>"#,
            escape_html(error),
            retry
        );
    }
    if let Some(notice) = state.notice.as_ref() {
        let _ = write!(
            html,
            "<div class=\"status-toast\" role=\"status\" data-testid=\"notice-toast\">{}</div>",
            escape_html(notice)
        );
    }
    if snapshot.status == "permission" {
        html.push_str("<div class=\"status-toast\">Waiting for permission</div>");
    }
    if state.panels.palette_open {
        html.push_str(&render_palette(&state.palette_query, state.palette_index));
    }
    if state.overlays.help_open {
        html.push_str(&render_help());
    }
    if let Some((title, filename, summary, content)) = state.artifact.as_ref() {
        html.push_str(&render_artifact(title, filename, summary, content));
    }
    if let Some((id, title)) = state.renaming.as_ref() {
        html.push_str(&render_rename_dialog(id, title));
    }
    if let Some((_, title)) = state.deleting.as_ref() {
        html.push_str(&render_delete_dialog(title));
    }
    if let Some(dialog) = state.rewind.as_ref() {
        html.push_str(&render_rewind_dialog(dialog));
    }
    if let Some((meta, preview)) = state.attachment_preview.as_ref() {
        html.push_str(&render_attachment_preview(meta, preview));
    }
    if state.overlays.attachments_open {
        html.push_str(&render_attachments_dialog(&state.attachments));
    }
    html
}

fn render_app_body(state: &DrawState, snapshot: &Snapshot) -> String {
    let mut body_html = String::new();
    body_html.push_str("<div class=\"app-shell\">");
    body_html.push_str(&render_topbar(
        snapshot,
        ConnectionState::from(state.flags.connected),
    ));
    if !state.flags.connected {
        let _ = write!(
            body_html,
            r#"<div class="connection-banner" role="alert" data-testid="connection-banner"><span>Connection lost. Cached session is shown while reconnecting.</span><button class="mini-button" data-act="reconnect" data-testid="reconnect">{}</button></div>"#,
            escape_html(&tr("reconnect"))
        );
    }
    body_html.push_str("<div class=\"workspace\">");
    body_html.push_str(&render_sidebar(snapshot));
    body_html.push_str("<div class=\"side-backdrop\" data-act=\"close-sidebar\"></div>");
    body_html.push_str("<main class=\"main\" role=\"main\">");
    body_html.push_str(&render_workspace_tabs(snapshot));
    body_html.push_str(&render_main_view(state, snapshot));
    body_html.push_str(&render_composer(snapshot, &state.draft));
    body_html.push_str("</main>");
    body_html.push_str(&render_inspector(snapshot, &state.inspector_tab));
    body_html.push_str("<div class=\"inspector-backdrop\" data-act=\"close-inspector\"></div>");
    body_html.push_str("</div>");
    body_html.push_str(&render_overlay_layer(state, snapshot));
    body_html.push_str("</div>");
    body_html
}

fn update_live_announcer(document: &Document, snapshot: &Snapshot) {
    let announcement = live_announcement_text(snapshot);
    if let Some(region) = document.get_element_by_id("live-announcer") {
        let current = region.text_content().unwrap_or_default();
        if current != announcement {
            region.set_text_content(Some(&announcement));
        }
    }
}

fn apply_theme_style(document: &Document, snapshot: &Snapshot) {
    let style = if snapshot.style.is_empty() {
        "pulse"
    } else {
        &snapshot.style
    };
    if let Some(style_el) = document
        .query_selector("[data-testid='theme-style']")
        .ok()
        .flatten()
        && let Some(el) = style_el.dyn_ref::<HtmlElement>()
    {
        let _ = el.set_attribute("data-style", style);
    }
}

fn apply_draw_initial_focus(document: &Document, state: &DrawState) {
    if let Some(input) = document
        .query_selector("[data-testid='rename-input']")
        .ok()
        .flatten()
        && let Some(input) = input.dyn_ref::<HtmlInputElement>()
    {
        let _ = input.focus();
    }
    if let Some(input) = document
        .query_selector("[data-testid='search-input']")
        .ok()
        .flatten()
        && state.overlays.search_open
        && let Some(input) = input.dyn_ref::<HtmlInputElement>()
    {
        let _ = input.focus();
    }
}

fn apply_draw_scroll(document: &Document, snapshot: &Snapshot, search_query: &str) {
    if search_query.trim().is_empty() {
        if let Some(scroll) = document.get_element_by_id("transcript-scroll") {
            let keep_welcome_top = snapshot.style == "pulse" && snapshot.transcript.is_empty();
            let top = if keep_welcome_top {
                0
            } else {
                scroll.scroll_height()
            };
            scroll.set_scroll_top(top);
        }
    } else if let Some(hit) = document
        .query_selector(".search-selected")
        .ok()
        .flatten()
        .and_then(|node| node.dyn_into::<HtmlElement>().ok())
        && let Some(scroll) = document.get_element_by_id("transcript-scroll")
    {
        let target = (hit.offset_top() - 80).max(0);
        scroll.set_scroll_top(target);
    }
}

fn apply_draw_focus_after_scroll(document: &Document, state: &DrawState, active_testid: &str) {
    if (active_testid == "session-filter" || active_testid == "subagent-filter")
        && let Some(input) = document
            .query_selector(&format!("[data-testid='{active_testid}']"))
            .ok()
            .flatten()
            .and_then(|input| input.dyn_into::<HtmlInputElement>().ok())
    {
        let _ = input.focus();
        let end = u32::try_from(input.value().chars().count()).unwrap_or(u32::MAX);
        let _ = input.set_selection_range(end, end);
    }
    if state.panels.palette_open
        && let Some(input) = document
            .query_selector("[data-testid='palette-input']")
            .ok()
            .flatten()
        && let Some(input) = input.dyn_ref::<HtmlInputElement>()
    {
        let _ = input.focus();
    }
    if let Some(input) = document
        .query_selector("[data-testid='composer-input']")
        .ok()
        .flatten()
        && let Some(input) = input.dyn_ref::<HtmlTextAreaElement>()
        && input.value() != state.draft
    {
        input.set_value(&state.draft);
    }
}

fn draw(window: &Window, document: &Document) {
    let Some(root) = document.get_element_by_id("app") else {
        return;
    };
    let state = current_draw_state();
    let Some(snapshot) = state.snapshot.as_ref() else {
        render_loading(document);
        return;
    };
    apply_draw_document(window, document, snapshot, &state);
    let body_html = render_app_body(&state, snapshot);
    let active_testid = document
        .active_element()
        .and_then(|element| element.get_attribute("data-testid"))
        .unwrap_or_default();
    root.set_inner_html(&body_html);
    update_live_announcer(document, snapshot);
    apply_theme_style(document, snapshot);
    apply_draw_initial_focus(document, &state);
    apply_draw_scroll(document, snapshot, &state.search_query);
    apply_draw_focus_after_scroll(document, &state, &active_testid);
}

fn style_options(snapshot: &Snapshot) -> Vec<(String, String, String)> {
    let mut options = vec![(
        String::from("pulse"),
        String::from("Pulse"),
        String::from("Black chassis, cyan-magenta statusline and one inset panel"),
    )];
    if let Some(styles) = snapshot
        .plugin_control
        .get("styles")
        .and_then(Value::as_array)
    {
        for style in styles {
            let Some(name) = style.get("name").and_then(Value::as_str) else {
                continue;
            };
            if automata_ui::is_retired_style_name(name) {
                continue;
            }
            let label = style
                .get("label")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(name);
            let description = style
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(existing) = options.iter_mut().find(|(item, _, _)| item == name) {
                label.clone_into(&mut existing.1);
                if !description.is_empty() {
                    existing.2 = description;
                }
            } else {
                options.push((name.to_owned(), label.to_owned(), description));
            }
        }
    }
    options
}

fn theme_options(snapshot: &Snapshot) -> Vec<(String, String)> {
    let catalog = ThemeCatalog::bundled();
    let mut themes: Vec<(String, String)> = catalog
        .themes()
        .iter()
        .map(|theme| (theme.name.clone(), theme.label.clone()))
        .collect();
    if let Some(extra) = snapshot
        .plugin_control
        .get("themes")
        .and_then(Value::as_array)
    {
        for theme in extra {
            let Some(name) = theme.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let label = theme
                .get("label")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(name);
            if let Some(existing) = themes.iter_mut().find(|(item, _)| item == name) {
                label.clone_into(&mut existing.1);
            } else {
                themes.push((name.to_owned(), label.to_owned()));
            }
        }
    }
    themes
}

fn render_topbar(snapshot: &Snapshot, connected: ConnectionState) -> String {
    let style = if snapshot.style.is_empty() {
        "pulse"
    } else {
        &snapshot.style
    };
    let status: &str = if snapshot.status.is_empty() {
        snapshot.session.status.as_str()
    } else {
        snapshot.status.as_str()
    };
    let (status_label, status_class) = if snapshot.paused {
        ("Paused", "warning")
    } else {
        match status {
            "streaming" => ("Streaming", "streaming"),
            "permission" => ("Permission", "warning"),
            "idle" => ("Idle", "idle"),
            "stopped" => ("Stopped", "danger"),
            "error" => ("Error", "danger"),
            _ => ("Complete", "complete"),
        }
    };
    let options = render_style_select_options(snapshot, style);
    let current_theme = if snapshot.theme.is_empty() {
        "signal"
    } else {
        snapshot.theme.as_str()
    };
    let theme_options = render_theme_select_options(snapshot, current_theme);
    let busy = status == "streaming" || status == "permission";
    format!(
        r#"<header class="topbar" role="banner">
<button class="icon-button menu-button" data-act="toggle-sidebar" data-testid="topbar-menu" aria-label="Toggle sessions">&#9776;</button>
<div class="topbar-brand" data-testid="topbar-brand"><span class="brand-sigil" aria-hidden="true">&#955;</span>automata <span class="brand-mark">/</span> harness</div>
<div class="title-block"><span class="session-name" data-testid="session-title">{title}</span><span class="branch-name" data-testid="session-branch">&#9098; {branch}</span></div>
<div class="topbar-right">
<span class="connection-dot {conn}" role="img" aria-label="{conn_label}" title="{conn_label}"></span>
<span class="sr-only" data-testid="connection-text">{conn_label}</span>
<span class="status-pill {status_class}" data-testid="status-pill"><span>{status_label}</span></span>
{stop_button}
<button class="icon-button" data-act="search-open" data-testid="topbar-search" aria-label="Search transcript">&#8981;</button>
<button class="mini-button" data-act="harness-toggle" data-testid="topbar-pause" aria-pressed="{paused}">{pause_label}</button>
<label class="sr-only" for="style-select">{style_label}</label>
<select id="style-select" class="style-picker" data-testid="style-select" aria-label="{style_label}">{options}</select>
<label class="sr-only" for="theme-select">Theme</label>
<select id="theme-select" class="style-picker" data-testid="theme-select" aria-label="Theme">{theme_options}</select>
<button class="command-button" data-act="open-palette" data-testid="topbar-palette" aria-label="Open commands"><span>{commands}</span><kbd>Ctrl K</kbd></button>
<button class="icon-button help-button" data-act="open-help" data-testid="topbar-help" aria-label="{help_label}">?</button>
<button class="icon-button" data-act="toggle-inspector" data-testid="topbar-inspector" aria-label="{inspector_label}" aria-pressed="{inspector_pressed}">&#9635;</button>
</div>
</header>"#,
        title = escape_html(&snapshot.session.title),
        branch = escape_html(if snapshot.session.branch.is_empty() {
            "main"
        } else {
            &snapshot.session.branch
        }),
        conn = if connected.is_connected() {
            "online"
        } else {
            "offline"
        },
        conn_label = if connected.is_connected() {
            "Connected"
        } else {
            "Offline"
        },
        inspector_pressed = with_app(|app| app.panels.inspector_open),
        paused = snapshot.paused,
        pause_label = escape_html(&tr(if snapshot.paused { "resume" } else { "pause" })),
        style_label = escape_html(&tr("settings")),
        theme_options = theme_options,
        commands = escape_html(&tr("commands")),
        help_label = escape_html(&tr("help")),
        inspector_label = escape_html(&tr("inspector")),
        stop_button = if busy {
            "<button class=\"stop-button\" data-act=\"cancel\" data-testid=\"topbar-stop\">Stop</button>"
        } else {
            ""
        },
    )
}

fn render_style_select_options(snapshot: &Snapshot, style: &str) -> String {
    style_options(snapshot)
        .into_iter()
        .fold(String::new(), |mut options, (name, label, _)| {
            let selected = if name == style { " selected" } else { "" };
            let _ = write!(
                options,
                "<option value=\"{}\"{}>{}</option>",
                escape_html(&name),
                selected,
                escape_html(&label)
            );
            options
        })
}

fn render_theme_select_options(snapshot: &Snapshot, current_theme: &str) -> String {
    theme_options(snapshot)
        .into_iter()
        .fold(String::new(), |mut options, (name, label)| {
            let selected = if name == current_theme {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                options,
                "<option value=\"{}\"{}>{}</option>",
                escape_html(&name),
                selected,
                escape_html(&label)
            );
            options
        })
}

fn render_workspace_tabs(snapshot: &Snapshot) -> String {
    let active = with_app(|app| app.workspace_view.clone());
    let active = match active.as_str() {
        "term" | "repl" => "terminals",
        "conversation" | "terminals" | "context" | "instructions" | "symbols" | "subagents"
        | "debug" => active.as_str(),
        _ => "conversation",
    };
    let terminal_count = if snapshot.terminals.is_empty() {
        snapshot.repl.count
    } else {
        snapshot.terminals.len()
    };
    let items: [(&str, &str, Option<String>); 7] = [
        ("conversation", "Conversation", None),
        (
            "terminals",
            "Terminals",
            (terminal_count > 0).then(|| terminal_count.to_string()),
        ),
        (
            "context",
            "Context",
            snapshot
                .context
                .percent
                .map(|percent| format!("{percent}%")),
        ),
        (
            "instructions",
            "Instructions",
            (!snapshot.instructions.is_empty()).then(|| snapshot.instructions.len().to_string()),
        ),
        (
            "symbols",
            "Symbols",
            (!snapshot.symbols.is_empty()).then(|| snapshot.symbols.len().to_string()),
        ),
        (
            "subagents",
            "Subagents",
            (!snapshot.subagents.is_empty()).then(|| snapshot.subagents.len().to_string()),
        ),
        ("debug", "Debug raw", None),
    ];
    let mut html = String::from(
        r#"<nav class="workspace-tabs" role="tablist" aria-label="Workspace views" data-testid="workspace-tabs">"#,
    );
    for (id, label, count) in items {
        let selected = id == active;
        let count_html = count.map_or_else(String::new, |value| {
            format!(
                "<span class=\"workspace-tab-count\">{}</span>",
                escape_html(&value)
            )
        });
        let _ = write!(
            html,
            r#"<button class="workspace-tab{active}" role="tab" aria-selected="{selected}" data-act="view:{id}" data-testid="view-tab-{id}"><span class="workspace-tab-label">{label}</span>{count_html}</button>"#,
            active = if selected { " active" } else { "" },
            selected = selected,
            id = id,
            label = label,
        );
    }
    html.push_str("</nav>");
    html
}

fn ordered_terminals(snapshot: &Snapshot) -> Vec<&Value> {
    let mut terminals: Vec<&Value> = snapshot.terminals.iter().collect();
    terminals.sort_by_key(|terminal| {
        let id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
        (id != "main", id.to_owned())
    });
    terminals
}

fn render_terminal_summary(snapshot: &Snapshot) -> String {
    let terminals = ordered_terminals(snapshot);
    let count = terminals.len();
    let running = terminals
        .iter()
        .filter(|terminal| terminal.get("state").and_then(Value::as_str) == Some("running"))
        .count();
    let unread: u64 = terminals
        .iter()
        .filter_map(|terminal| terminal.get("unread").and_then(Value::as_u64))
        .sum();
    let ids = terminals
        .iter()
        .fold(String::new(), |mut ids, terminal| {
            let id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
            let state = terminal
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("idle");
            let _ = write!(
                ids,
                "<span class=\"terminal-summary-pill terminal-{state}\"><span class=\"terminal-dot\"></span>{id} <span class=\"terminal-summary-state\">{state}</span></span>",
                state = escape_html(state),
                id = escape_html(id),
            );
            ids
        });
    let observer = snapshot.read_only || snapshot.observer;
    format!(
        r#"<button class="terminal-summary-card" type="button" data-act="view:terminals" data-testid="terminal-summary-card"><span class="terminal-summary-mark" aria-hidden="true">&#9656;</span><span class="terminal-summary-body"><span class="terminal-summary-title">{count} terminal(s) &middot; {running} running &middot; {unread} unread</span><span class="terminal-summary-ids">{ids}</span></span><span class="terminal-summary-action">Open Terminals{observer}</span></button>"#,
        observer = if observer { " &middot; read-only" } else { "" },
    )
}

fn render_session_row(session: &SessionSummary, pinned: PinState) -> String {
    let is_pinned = pinned.is_pinned();
    let active = if session.active { " active" } else { "" };
    let pinned_class = if is_pinned { " pinned" } else { "" };
    let current = if session.active { "page" } else { "false" };
    let status_icon = match session.status.as_str() {
        "permission" => "&#9676;",
        "error" => "&#9651;",
        "streaming" => "&#9680;",
        _ => "&#10003;",
    };
    let meta = if session.status == "permission" {
        String::from("Approval needed")
    } else if session.status == "error" {
        String::from("Failed")
    } else if session.cells > 0 {
        format!("{} cells", session.cells)
    } else {
        String::from("No messages")
    };
    let meta = if session.workspace_name.is_empty() {
        meta
    } else {
        format!("{} · {meta}", session.workspace_name)
    };
    let pin_label = if is_pinned {
        format!("Unpin session {}", session.title)
    } else {
        format!("Pin session {}", session.title)
    };
    let pin_glyph = if is_pinned { "&#9733;" } else { "&#9734;" };
    let pin_state = if is_pinned { "true" } else { "false" };
    format!(
        r#"<div class="session-row{pinned_class}"><button class="session-item{active}" data-act="session:{id}" data-testid="session-{id}" aria-current="{current}"><span class="session-dot" aria-hidden="true">{status_icon}</span><span class="session-item-text"><span class="session-item-title">{title}</span><span class="session-item-meta">{meta}</span></span></button><span class="session-actions"><button class="icon-button session-action session-pin" data-act="session-pin:{id}" data-testid="session-pin-{id}" aria-label="{pin_label}" aria-pressed="{pin_state}" title="{pin_label}">{pin_glyph}</button><button class="icon-button session-action" data-act="rename-open:{id}" data-testid="session-rename-{id}" aria-label="Rename session {title}">&#9998;</button><button class="icon-button session-action" data-act="delete-open:{id}" data-testid="session-delete-{id}" aria-label="Delete session {title}">&times;</button></span></div>"#,
        id = escape_html(&session.id),
        title = escape_html(&session.title),
        status_icon = status_icon,
        meta = escape_html(&meta),
        pin_label = escape_html(&pin_label),
        pin_glyph = pin_glyph,
        pin_state = pin_state,
    )
}

fn render_sidebar_terminals(
    snapshot: &Snapshot,
    terminals_view: SidebarTerminalsView,
    selected_terminal: Option<&str>,
) -> String {
    let mut html = String::new();
    if snapshot.terminals.is_empty() {
        return html;
    }
    html.push_str(
        "<nav class=\"sidebar-terminals\" role=\"navigation\" aria-label=\"Terminals\"><p class=\"section-label\">Terminals</p>",
    );
    for (index, terminal) in ordered_terminals(snapshot).into_iter().enumerate() {
        let id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
        let state = terminal
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("idle");
        let purpose = terminal
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("python terminal");
        let unread = terminal.get("unread").and_then(Value::as_u64).unwrap_or(0);
        let active = terminals_view.is_terminals_view()
            && (selected_terminal == Some(id) || (selected_terminal.is_none() && index == 0));
        let _ = write!(
            html,
            r#"<button class="sidebar-terminal terminal-{state}{active}" data-act="terminal-select:{id}" data-testid="sidebar-terminal-{id}" aria-current="{current}" title="{purpose}"><span class="terminal-dot"></span><span class="sidebar-terminal-text"><span class="sidebar-terminal-id">{id}</span><span class="sidebar-terminal-purpose">{purpose}</span></span><span class="sidebar-terminal-meta">{state}{unread}</span></button>"#,
            active = if active { " active" } else { "" },
            current = if active { "true" } else { "false" },
            id = escape_html(id),
            purpose = escape_html(purpose),
            state = escape_html(state),
            unread = if unread > 0 {
                format!(" &middot; {unread}")
            } else {
                String::new()
            },
        );
    }
    html.push_str("</nav>");
    html
}

fn render_sidebar_sessions(snapshot: &Snapshot, pinned: &HashSet<String>, needle: &str) -> String {
    let visible: Vec<&SessionSummary> = snapshot
        .sessions
        .iter()
        .filter(|session| {
            needle.is_empty()
                || session.title.to_lowercase().contains(needle)
                || session.id.to_lowercase().contains(needle)
                || session.branch.to_lowercase().contains(needle)
        })
        .collect();
    let pinned_items: Vec<&SessionSummary> = visible
        .iter()
        .copied()
        .filter(|session| pinned.contains(&session.id))
        .collect();
    let other_items: Vec<&SessionSummary> = visible
        .iter()
        .copied()
        .filter(|session| !pinned.contains(&session.id))
        .collect();
    let mut html = String::from(
        "<nav class=\"session-list\" role=\"navigation\" aria-label=\"Session list\">",
    );
    if !pinned_items.is_empty() {
        let _ = write!(
            html,
            "<p class=\"section-label session-section-label\" data-testid=\"pinned-heading\"><span>Pinned</span><span class=\"session-section-count\">{}</span></p>",
            pinned_items.len()
        );
        for session in &pinned_items {
            html.push_str(&render_session_row(session, PinState::Pinned));
        }
    }
    if !other_items.is_empty() || pinned_items.is_empty() {
        let total = snapshot.sessions.len();
        let label = if needle.is_empty() {
            String::from("Sessions")
        } else {
            format!("Sessions {}/{}", other_items.len(), total)
        };
        let _ = write!(
            html,
            "<p class=\"section-label session-section-label\" data-testid=\"sessions-heading\"><span>{}</span></p>",
            escape_html(&label)
        );
        for session in other_items {
            html.push_str(&render_session_row(session, PinState::Unpinned));
        }
    }
    if visible.is_empty() {
        html.push_str("<p class=\"empty-state session-filter-empty\" data-testid=\"session-filter-empty\">No sessions match.</p>");
    }
    html.push_str("</nav>");
    html
}

fn render_sidebar(snapshot: &Snapshot) -> String {
    let mut html = String::from(
        r#"<aside class="sidebar" role="complementary" aria-label="Sessions" data-testid="session-sidebar">"#,
    );
    html.push_str("<div class=\"brand-row\"><span class=\"brand-word\"><span class=\"brand-sigil\" aria-hidden=\"true\">&#955;</span>automata</span><span class=\"brand-sub\">harness</span></div>");
    let workspace_name = if snapshot.workspace.name.is_empty() {
        "automata-workspace"
    } else {
        &snapshot.workspace.name
    };
    let _ = write!(
        html,
        "<div class=\"workspace-meta\"><div class=\"workspace-name\">{}</div><div class=\"workspace-branch\">&#9098; {}</div></div>",
        escape_html(workspace_name),
        escape_html(if snapshot.session.branch.is_empty() {
            "main"
        } else {
            &snapshot.session.branch
        })
    );
    let _ = write!(
        html,
        "<button class=\"new-session-button\" data-act=\"new-session\" data-testid=\"new-session\">{}</button>",
        escape_html(&tr("new_session"))
    );
    let session_filter = with_app(|app| app.session_filter.clone());
    let pinned = with_app(|app| app.pinned_sessions.clone());
    let _ = write!(
        html,
        r#"<div class="session-filter-wrap"><label class="sr-only" for="session-filter">Filter sessions</label><input id="session-filter" class="session-filter" data-testid="session-filter" type="search" placeholder="Filter sessions" autocomplete="off" value="{}" /><span class="session-filter-key" aria-hidden="true">/</span></div>"#,
        escape_html(&session_filter)
    );
    let selected_terminal = with_app(|app| app.terminal_selected.clone());
    let terminals_view =
        SidebarTerminalsView::from(with_app(|app| app.workspace_view == "terminals"));
    html.push_str(&render_sidebar_terminals(
        snapshot,
        terminals_view,
        selected_terminal.as_deref(),
    ));
    let needle = session_filter.trim().to_lowercase();
    html.push_str(&render_sidebar_sessions(snapshot, &pinned, &needle));
    let clients = snapshot
        .presence
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let _ = write!(
        html,
        "</nav><div class=\"sidebar-footer\"><span class=\"connection-dot online\"></span> Rust web backend <span data-testid=\"presence-count\"> | {clients} connected</span></div></aside>"
    );
    html
}

fn binding_snapshot(snapshot: &Snapshot) -> Value {
    json!({
        "sessions": snapshot.sessions,
        "open_sessions": snapshot.open_sessions,
        "workspace": snapshot.workspace,
    })
}

fn render_ui_document_error(report: &str, code: &str, message: &str) -> String {
    format!(
        r#"<section class="ui-document ui-document-error" role="region" aria-label="Shared UI document" data-testid="ui-document"><pre class="ui-capabilities" data-testid="ui-document-capabilities" hidden>{report}</pre><div class="ui-document-error-banner" role="alert" data-testid="ui-document-error" data-error-code="{code}">{message}</div></section>"#,
        report = escape_html(report),
        code = escape_html(code),
        message = escape_html(message),
    )
}

fn render_ui_document(snapshot: &Snapshot) -> String {
    let features = SurfaceFeatures::new(UiSurface::Web);
    let report = serde_json::to_string(&features.capability_report()).unwrap_or_default();
    let parsed = snapshot.ui_document.as_ref().map_or_else(
        || UiDocument::parse_str(automata_ui::document::fixtures::RESPONSIVE_PANELS),
        UiDocument::parse_value,
    );
    let document = match parsed {
        Ok(document) => document,
        Err(error) => {
            return render_ui_document_error(&report, error.code(), &error.to_string());
        }
    };
    let resolved = match document.resolve(&binding_snapshot(snapshot), &features) {
        Ok(resolved) => resolved,
        Err(error) => {
            return render_ui_document_error(&report, error.code(), &error.to_string());
        }
    };
    let label = match &resolved.root {
        ResolvedNode::Rendered {
            title: Some(title), ..
        } => title.clone(),
        _ => String::from("Workspace panels"),
    };
    let root_html = render_resolved_node(&resolved.root);
    format!(
        r#"<section class="ui-document" role="region" aria-label="{label}" data-testid="ui-document" data-surface="web" data-schema-version="{schema}" data-fallback-count="{fallback_count}"><pre class="ui-capabilities" data-testid="ui-document-capabilities" hidden>{report}</pre>{root_html}</section>"#,
        label = escape_html(&label),
        schema = resolved.schema_version,
        fallback_count = resolved.fallback_count(),
        report = escape_html(&report),
        root_html = root_html,
    )
}

fn prop_text(props: &std::collections::BTreeMap<String, Scalar>, key: &str) -> Option<String> {
    props.get(key).map(Scalar::as_text)
}

const fn default_role(kind: Intrinsic) -> Option<&'static str> {
    match kind {
        Intrinsic::Button => Some("button"),
        Intrinsic::TabStrip => Some("tablist"),
        Intrinsic::HoverCard => Some("tooltip"),
        Intrinsic::Toast => Some("status"),
        Intrinsic::Progress => Some("progressbar"),
        Intrinsic::Separator => Some("separator"),
        Intrinsic::List => Some("list"),
        Intrinsic::Tree => Some("tree"),
        Intrinsic::Table => Some("table"),
        Intrinsic::Modal => Some("dialog"),
        Intrinsic::Card => Some("article"),
        _ => None,
    }
}

fn render_ui_items(items: &[ResolvedItem], layout: UiItemLayout) -> String {
    if matches!(layout, UiItemLayout::Tabs) {
        items
            .iter()
            .fold(String::new(), |mut html, item| {
                let active = if item.active { " active" } else { "" };
                let _ = write!(
                    html,
                    r#"<span class="ui-tab-wrap"><button type="button" role="tab" class="ui-tab{active}" aria-selected="{selected}" data-act="session:{id}" data-ui-item="{id}" data-testid="ui-tab-{id}">{text}</button><button type="button" class="ui-tab-close" data-act="close-tab:{id}" data-testid="ui-tab-close-{id}" aria-label="Close session tab {text}">&times;</button></span>"#,
                    selected = item.active,
                    id = escape_html(&item.id),
                    text = escape_html(&item.text),
                );
                html
            })
    } else {
        items
            .iter()
            .fold(String::new(), |mut html, item| {
                let active = if item.active { " active" } else { "" };
                let _ = write!(
                    html,
                    r#"<li class="ui-list-item{active}" data-ui-item="{id}" data-testid="ui-item-{id}">{text}</li>"#,
                    id = escape_html(&item.id),
                    text = escape_html(&item.text),
                );
                html
            })
    }
}

fn render_resolved_node(node: &ResolvedNode) -> String {
    let ResolvedNode::Rendered {
        id,
        kind,
        text,
        title,
        action,
        hints,
        props,
        children,
        items,
    } = node
    else {
        if let ResolvedNode::Fallback { id, kind, text } = node {
            return format!(
                r#"<div class="ui-node ui-fallback" role="note" data-ui-node="{id}" data-ui-kind="{kind}" data-testid="ui-node-{id}">{text}</div>"#,
                id = escape_html(id),
                kind = escape_html(kind.as_str()),
                text = escape_html(text),
            );
        }
        return String::new();
    };
    render_rendered_node(&RenderedNodeInput {
        id,
        kind: *kind,
        text: text.as_deref(),
        title: title.as_deref(),
        action: *action,
        hints,
        props,
        children,
        items,
    })
}

struct RenderNodeAttrs {
    role_attr: String,
    aria_attr: String,
    text_html: String,
    title_html: String,
    children_html: String,
    action_attr: String,
    testid: String,
}

fn render_node_attrs(
    id: &str,
    kind: Intrinsic,
    text: Option<&str>,
    title: Option<&str>,
    action: Option<ActionId>,
    hints: &std::collections::BTreeMap<String, String>,
    children: &[ResolvedNode],
) -> RenderNodeAttrs {
    let node_id = escape_html(id);
    let role = hints
        .get("web.role")
        .map(String::as_str)
        .or_else(|| default_role(kind));
    let role_attr = role.map_or_else(String::new, |role| {
        format!(r#" role="{}""#, escape_html(role))
    });
    let label = hints
        .get("web.aria-label")
        .map(String::as_str)
        .or(title)
        .or(text)
        .unwrap_or(id);
    let aria_attr = if label.is_empty() {
        String::new()
    } else {
        format!(r#" aria-label="{}""#, escape_html(label))
    };
    let text_html = escape_html(text.unwrap_or(""));
    let title_html = title
        .filter(|value| !value.is_empty())
        .map_or_else(String::new, |title| {
            format!(r#"<span class="ui-title">{}</span>"#, escape_html(title))
        });
    let children_html: String = children.iter().map(render_resolved_node).collect();
    let action_attr = action.map_or_else(String::new, |action| {
        format!(r#" data-act="ui-action:{}""#, action.as_str())
    });
    let testid = format!(
        r#" data-ui-node="{node_id}" data-ui-kind="{kind}" data-testid="ui-node-{node_id}""#,
        kind = escape_html(kind.as_str()),
    );
    RenderNodeAttrs {
        role_attr,
        aria_attr,
        text_html,
        title_html,
        children_html,
        action_attr,
        testid,
    }
}

struct RenderedNodeInput<'a> {
    id: &'a str,
    kind: Intrinsic,
    text: Option<&'a str>,
    title: Option<&'a str>,
    action: Option<ActionId>,
    hints: &'a std::collections::BTreeMap<String, String>,
    props: &'a std::collections::BTreeMap<String, Scalar>,
    children: &'a [ResolvedNode],
    items: &'a [ResolvedItem],
}

fn render_rendered_node(input: &RenderedNodeInput<'_>) -> String {
    let attrs = render_node_attrs(
        input.id,
        input.kind,
        input.text,
        input.title,
        input.action,
        input.hints,
        input.children,
    );
    render_intrinsic_node(input.kind, input.text, input.props, input.items, &attrs)
}

fn render_intrinsic_node(
    kind: Intrinsic,
    text: Option<&str>,
    props: &std::collections::BTreeMap<String, Scalar>,
    items: &[ResolvedItem],
    attrs: &RenderNodeAttrs,
) -> String {
    let role_attr = &attrs.role_attr;
    let aria_attr = &attrs.aria_attr;
    let text_html = &attrs.text_html;
    let title_html = &attrs.title_html;
    let children_html = &attrs.children_html;
    let action_attr = &attrs.action_attr;
    let testid = &attrs.testid;
    match kind {
        Intrinsic::Stack
        | Intrinsic::Row
        | Intrinsic::Column
        | Intrinsic::Box
        | Intrinsic::Border => {
            let class = match kind {
                Intrinsic::Stack => "ui-stack",
                Intrinsic::Row => "ui-row",
                Intrinsic::Column => "ui-col",
                Intrinsic::Box => "ui-box",
                _ => "ui-border",
            };
            format!(
                r#"<div class="ui-node {class}"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}</div>"#
            )
        }
        Intrinsic::Text => format!(
            r#"<p class="ui-node ui-text"{testid}{role_attr}{aria_attr}>{title_html}{text_html}</p>"#
        ),
        Intrinsic::Markdown => format!(
            r#"<div class="ui-node ui-markdown md"{testid}{role_attr}{aria_attr}>{title_html}<div>{}</div></div>"#,
            markdown_to_html(text.unwrap_or("")),
        ),
        Intrinsic::Code => format!(
            r#"<pre class="ui-node ui-code"{testid}{role_attr}{aria_attr}><code>{text_html}</code></pre>"#
        ),
        Intrinsic::Diff => format!(
            r#"<pre class="ui-node ui-diff"{testid}{role_attr}{aria_attr}>{text_html}</pre>"#
        ),
        Intrinsic::Separator => {
            format!(r#"<hr class="ui-node ui-separator"{testid}{role_attr}{aria_attr} />"#)
        }
        Intrinsic::Progress => {
            let max = prop_text(props, "max")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(100)
                .max(1);
            let value = prop_text(props, "value")
                .and_then(|value| value.parse::<u64>().ok())
                .or_else(|| text.and_then(|value| value.parse::<u64>().ok()))
                .unwrap_or(0)
                .min(max);
            format!(
                r#"<progress class="ui-node ui-progress"{testid}{role_attr}{aria_attr} max="{max}" value="{value}">{text_html}</progress>"#
            )
        }
        Intrinsic::List => {
            let items_html = render_ui_items(items, UiItemLayout::List);
            format!(
                r#"<div class="ui-node ui-list-wrap"{testid}{role_attr}{aria_attr}>{title_html}<ul class="ui-list">{items_html}</ul>{children_html}</div>"#
            )
        }
        Intrinsic::TabStrip => {
            let tabs_html = render_ui_items(items, UiItemLayout::Tabs);
            format!(
                r#"<div class="ui-node ui-tab-strip"{testid}{role_attr}{aria_attr}>{title_html}<div class="ui-tabs">{tabs_html}{children_html}</div></div>"#
            )
        }
        Intrinsic::HoverCard => format!(
            r#"<div class="ui-node ui-hover-card"{testid}{role_attr}{aria_attr}>{title_html}<span class="ui-hover-text">{text_html}</span>{children_html}</div>"#
        ),
        Intrinsic::Card => format!(
            r#"<article class="ui-node ui-card"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}{action_attr}</article>"#
        ),
        Intrinsic::Button => format!(
            r#"<button type="button" class="ui-node ui-button"{testid}{role_attr}{aria_attr}{action_attr}>{title_html}{text_html}</button>"#
        ),
        other => render_control_intrinsic(other, props, items, attrs),
    }
}

fn render_control_intrinsic(
    kind: Intrinsic,
    props: &std::collections::BTreeMap<String, Scalar>,
    items: &[ResolvedItem],
    attrs: &RenderNodeAttrs,
) -> String {
    let role_attr = &attrs.role_attr;
    let aria_attr = &attrs.aria_attr;
    let text_html = &attrs.text_html;
    let title_html = &attrs.title_html;
    let children_html = &attrs.children_html;
    let action_attr = &attrs.action_attr;
    let testid = &attrs.testid;
    match kind {
        Intrinsic::Input => {
            let input_type = prop_text(props, "type").unwrap_or_else(|| String::from("text"));
            let placeholder = prop_text(props, "placeholder").unwrap_or_default();
            format!(
                r#"<input class="ui-node ui-input" type="{input_type}" value="{text_html}" placeholder="{placeholder}"{testid}{role_attr}{aria_attr} />"#,
                input_type = escape_html(&input_type),
                placeholder = escape_html(&placeholder),
            )
        }
        Intrinsic::Select => format!(
            r#"<select class="ui-node ui-select"{testid}{role_attr}{aria_attr}><option>{text_html}</option></select>"#
        ),
        Intrinsic::Toggle => {
            let checked =
                prop_text(props, "checked").is_some_and(|value| value == "true" || value == "1");
            format!(
                r#"<button type="button" class="ui-node ui-toggle" role="switch" aria-checked="{checked}"{testid}{aria_attr}{action_attr}>{title_html}{text_html}</button>"#
            )
        }
        Intrinsic::Overlay => format!(
            r#"<div class="ui-node ui-overlay"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}</div>"#
        ),
        Intrinsic::Modal => format!(
            r#"<div class="ui-node ui-modal" aria-modal="true"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}</div>"#
        ),
        Intrinsic::Toast => format!(
            r#"<div class="ui-node ui-toast"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}</div>"#
        ),
        Intrinsic::Table => format!(
            r#"<div class="ui-node ui-table"{testid}{role_attr}{aria_attr}>{title_html}{text_html}{children_html}</div>"#
        ),
        Intrinsic::Tree => {
            let items_html = render_ui_items(items, UiItemLayout::List);
            format!(
                r#"<div class="ui-node ui-tree"{testid}{role_attr}{aria_attr}>{title_html}<ul class="ui-list">{items_html}</ul>{text_html}{children_html}</div>"#
            )
        }
        Intrinsic::SceneRef => format!(
            r#"<div class="ui-node ui-fallback"{testid}{role_attr}{aria_attr}>{text_html}</div>"#
        ),
        _ => String::new(),
    }
}

fn block_matches_search(block: &Block, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    let mut haystack = String::new();
    for field in [
        &block.text,
        &block.title,
        &block.summary,
        &block.prose,
        &block.code,
        &block.stdout,
        &block.result,
        &block.traceback,
        &block.ask,
        &block.resource,
        &block.id,
    ] {
        haystack.push_str(field);
        haystack.push(' ');
    }
    for item in block
        .annotations
        .iter()
        .chain(block.labels.iter())
        .chain(block.options.iter())
        .chain(block.questions.iter())
        .chain(block.suggestions.iter())
    {
        haystack.push_str(item);
        haystack.push(' ');
    }
    haystack.to_lowercase().contains(query_lower)
}

fn search_match_count(snapshot: &Snapshot, query: &str) -> usize {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return 0;
    }
    snapshot
        .transcript
        .iter()
        .filter(|block| block_matches_search(block, &query))
        .count()
}

fn draft_attachment_ids(draft: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for part in draft.split("@attachment:").skip(1) {
        let id: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn render_search_bar(snapshot: &Snapshot, query: &str, index: usize) -> String {
    let count = search_match_count(snapshot, query);
    let current = if count == 0 {
        0
    } else {
        index.min(count.saturating_sub(1)) + 1
    };
    format!(
        r#"<div class="search-bar" role="search" data-testid="search-bar"><label class="sr-only" for="search-input">{label}</label><input id="search-input" type="search" data-testid="search-input" aria-label="{label}" placeholder="Search transcript..." value="{query}" /><span class="search-count" role="status" data-testid="search-count">{current} / {count}</span><button class="mini-button" data-act="search-prev" data-testid="search-prev" aria-label="Previous match">Previous</button><button class="mini-button" data-act="search-next" data-testid="search-next" aria-label="Next match">Next</button><button class="mini-button" data-act="search-close" data-testid="search-close" aria-label="Close search">Close</button></div>"#,
        label = escape_html(&tr("search")),
        query = escape_html(query),
    )
}

fn render_queue(snapshot: &Snapshot, queue_mode: QueueMode) -> String {
    let next_round = queue_mode.is_next_round();
    let mut html = String::from(
        r#"<section class="queue-strip" aria-label="Queued prompts and harness controls" data-testid="queue-strip">"#,
    );
    let count = snapshot.queue.len();
    let paused_label = if snapshot.paused {
        "harness paused"
    } else {
        snapshot.queue_paused.as_deref().unwrap_or("running")
    };
    let _ = write!(
        html,
        "<div class=\"queue-head\"><strong>Queue</strong><span class=\"queue-summary\" data-testid=\"queue-summary\">{} queued &middot; {}</span><span class=\"queue-spacer\"></span><button class=\"mini-button\" data-act=\"harness-toggle\" data-testid=\"queue-pause\" aria-pressed=\"{}\">{}</button><button class=\"mini-button\" data-act=\"queue-mode-toggle\" data-testid=\"queue-mode-toggle\" aria-pressed=\"{}\">{}</button><button class=\"mini-button\" data-act=\"queue-take-next\" data-testid=\"queue-take\"{}>Take next</button><button class=\"mini-button\" data-act=\"queue-clear\" data-testid=\"queue-clear\"{}>Clear</button>",
        count,
        escape_html(paused_label),
        snapshot.paused,
        escape_html(&tr(if snapshot.paused { "resume" } else { "pause" })),
        next_round,
        escape_html(&tr(if next_round {
            "queue_next_round"
        } else {
            "queue_next_turn"
        })),
        if count == 0 { " disabled" } else { "" },
        if count == 0 { " disabled" } else { "" },
    );
    if snapshot.queue_paused.is_some() {
        html.push_str(
            "<button class=\"mini-button\" data-act=\"queue-resume\" data-testid=\"queue-resume\">Resume queue</button>",
        );
    }
    html.push_str("</div>");
    if count == 0 {
        html.push_str("<p class=\"queue-empty\">No queued prompts.</p>");
    }
    for item in &snapshot.queue {
        let id = escape_html(&item.id);
        let mode = if item.mode == "next_round" {
            "Next model round"
        } else {
            "Next turn"
        };
        let attachments = if item.attachments.is_empty() {
            String::new()
        } else {
            format!(" &middot; {} attachment(s)", item.attachments.len())
        };
        let _ = write!(
            html,
            r#"<div class="queue-item" data-testid="queue-item-{id}"><span class="queue-mode">{mode}</span><span class="queue-text">{text}</span>{attachments}<span class="queue-spacer"></span><button class="mini-button" data-act="queue-edit:{id}" data-testid="queue-edit-{id}" aria-label="Edit queued prompt">Edit</button><button class="mini-button" data-act="queue-cancel:{id}" data-testid="queue-cancel-{id}" aria-label="Cancel queued prompt">Cancel</button></div>"#,
            text = escape_html(&item.text),
        );
    }
    html.push_str("</section>");
    html
}

fn compact_tokens_label(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}.{}M", tokens / 1_000_000, (tokens % 1_000_000) / 100_000)
    } else if tokens >= 1_000 {
        format!("{}.{}k", tokens / 1_000, (tokens % 1_000) / 100)
    } else {
        tokens.to_string()
    }
}

fn render_pulse_welcome(snapshot: &Snapshot) -> String {
    let model = if snapshot.session.model.is_empty() {
        "default"
    } else {
        snapshot.session.model.as_str()
    };
    let effort = if snapshot.effort.level.is_empty() {
        "default"
    } else {
        snapshot.effort.level.as_str()
    };
    let workspace = if snapshot.workspace.name.is_empty() {
        "automata-workspace"
    } else {
        snapshot.workspace.name.as_str()
    };
    let branch = if snapshot.session.branch.is_empty() {
        "main"
    } else {
        snapshot.session.branch.as_str()
    };
    let context = if snapshot.context.used.is_some() {
        format!(
            "ctx {}/{}",
            compact_tokens_label(snapshot.context.used.unwrap_or(0)),
            compact_tokens_label(snapshot.context.window)
        )
    } else {
        String::from("ctx not measured")
    };
    let mut recent = String::new();
    for session in snapshot.sessions.iter().filter(|item| !item.active).take(4) {
        let _ = write!(
            recent,
            r#"<button type="button" class="welcome-session" data-act="session:{id}" data-testid="welcome-session-{id}"><span class="welcome-session-title">{title}</span><span class="welcome-session-meta">{cells} cells &middot; {branch}</span></button>"#,
            id = escape_html(&session.id),
            title = escape_html(&session.title),
            cells = session.cells,
            branch = escape_html(if session.branch.is_empty() {
                "main"
            } else {
                session.branch.as_str()
            }),
        );
    }
    if recent.is_empty() {
        recent.push_str("<p class=\"welcome-empty\">No other sessions yet.</p>");
    }
    format!(
        r#"<section class="welcome-banner" data-testid="welcome-banner" aria-label="Welcome to Automata">
<div class="welcome-mark" aria-hidden="true">&#955;</div>
<div class="welcome-copy">
<h2>automata</h2>
<p class="welcome-tagline">Minimal agent surface. One inset panel, live state, nothing hidden.</p>
<div class="welcome-chips"><span class="welcome-chip">{model} / {effort}</span><span class="welcome-chip">{workspace}</span><span class="welcome-chip">{branch}</span><span class="welcome-chip">{context}</span></div>
</div>
<div class="welcome-grid">
<div class="welcome-card"><h3>Keys</h3><ul class="welcome-keys"><li><kbd>Ctrl K</kbd><span>Commands and styles</span></li><li><kbd>Alt 1..7</kbd><span>Workspace views</span></li><li><kbd>Enter</kbd><span>Send prompt</span></li><li><kbd>Shift Enter</kbd><span>New line</span></li><li><kbd>F1</kbd><span>Help</span></li></ul></div>
<div class="welcome-card"><h3>Recent sessions</h3><div class="welcome-sessions">{recent}</div></div>
</div>
</section>"#,
        model = escape_html(model),
        effort = escape_html(effort),
        workspace = escape_html(workspace),
        branch = escape_html(branch),
        context = escape_html(&context),
    )
}

fn render_pulse_statusline(snapshot: &Snapshot) -> String {
    let model = if snapshot.session.model.is_empty() {
        "default"
    } else {
        snapshot.session.model.as_str()
    };
    let effort = if snapshot.effort.level.is_empty() {
        "auto"
    } else {
        snapshot.effort.level.as_str()
    };
    let workspace = if snapshot.workspace.name.is_empty() {
        "automata-workspace"
    } else {
        snapshot.workspace.name.as_str()
    };
    let branch = if snapshot.session.branch.is_empty() {
        "main"
    } else {
        snapshot.session.branch.as_str()
    };
    let context = match (
        snapshot.context.percent,
        snapshot.context.used,
        snapshot.context.window,
    ) {
        (Some(percent), Some(used), window) if window > 0 => format!(
            "ctx {percent}% &middot; {}/{}",
            compact_tokens_label(used),
            compact_tokens_label(window)
        ),
        (Some(percent), _, _) => format!("ctx {percent}%"),
        _ => String::from("ctx --"),
    };
    let running = snapshot
        .subagents
        .iter()
        .filter(|item| {
            matches!(
                item.get("status")
                    .or_else(|| item.get("state"))
                    .and_then(Value::as_str),
                Some("running" | "streaming" | "queued")
            )
        })
        .count();
    let subagents = snapshot.subagents.len();
    let subagent_label = if subagents == 0 {
        String::from("0 subagents")
    } else if running > 0 {
        format!("{subagents} subagents &middot; {running} live")
    } else {
        format!("{subagents} subagents")
    };
    format!(
        r#"<div class="statusline" data-testid="pulse-statusline" role="status" aria-label="Session status line">
<span class="sl-brand" aria-hidden="true">&#955;</span>
<span class="sl-seg sl-model" data-testid="statusline-model"><span class="sl-label">model</span>{model}</span>
<span class="sl-seg sl-mode"><span class="sl-label">effort</span>{effort}</span>
<span class="sl-seg sl-path" title="{workspace}"><span class="sl-label">cwd</span>{workspace}</span>
<span class="sl-seg sl-git"><span class="sl-label">git</span>{branch}</span>
<span class="sl-seg sl-ctx" data-testid="statusline-context">{context}</span>
<button type="button" class="sl-seg sl-button sl-agents" data-act="view:subagents" data-testid="statusline-subagents">{subagent_label}</button>
<span class="sl-spacer"></span>
<button type="button" class="sl-seg sl-button sl-debug" data-act="view:debug" data-testid="statusline-debug">debug raw</button>
<span class="sl-session" title="{title}">{title}</span>
</div>"#,
        model = escape_html(model),
        effort = escape_html(effort),
        workspace = escape_html(workspace),
        branch = escape_html(branch),
        context = context,
        subagent_label = subagent_label,
        title = escape_html(&snapshot.session.title),
    )
}

fn render_composer(snapshot: &Snapshot, draft: &str) -> String {
    if observer_active(snapshot) {
        return r#"<div class="composer observer-readonly" data-testid="observer-readonly"><span>Observer view · read-only transcript; input, run and terminate controls are disabled.</span></div>"#.to_owned();
    }
    let busy = snapshot.status == "streaming" || snapshot.status == "permission" || snapshot.paused;
    let statusline = render_pulse_statusline(snapshot);
    let hint = if snapshot.status == "permission" {
        "Waiting for a permission decision..."
    } else if snapshot.paused {
        "Harness paused: prompts queue until resumed"
    } else if snapshot.status == "streaming" {
        "Prompts queue and run after the current turn"
    } else {
        "Send: Enter &middot; newline: Shift+Enter"
    };
    let effort = if snapshot.effort.offered.is_empty() {
        String::new()
    } else {
        let options = snapshot
            .effort
            .offered
            .iter()
            .fold(String::new(), |mut options, level| {
                let selected = if level == &snapshot.effort.level {
                    " selected"
                } else {
                    ""
                };
                let _ = write!(
                    options,
                    "<option value=\"{}\"{}>{}</option>",
                    escape_html(level),
                    selected,
                    escape_html(level)
                );
                options
            });
        format!(
            "<label class=\"effort-label\">Effort <select data-testid=\"effort-select\" aria-label=\"Reasoning effort\">{options}</select></label>"
        )
    };
    let slash_html = with_app(|app| {
        if app.flags.slash_dismissed {
            return String::new();
        }
        let Some(query) = automata_ui::slash::menu_query(draft) else {
            return String::new();
        };
        let entries = web_slash_entries(app.snapshot.as_ref(), query);
        slash_menu_html(&entries, app.slash_index)
    });
    let attachment_ids = draft_attachment_ids(draft);
    let (attachments, total_attachments) = with_app(|app| {
        let known = attachment_ids
            .iter()
            .map(|id| {
                app.attachments
                    .iter()
                    .find(|item| &item.id == id)
                    .cloned()
                    .unwrap_or_else(|| AttachmentInfo {
                        id: id.clone(),
                        name: id.clone(),
                        ..AttachmentInfo::default()
                    })
            })
            .collect::<Vec<_>>();
        (known, app.attachments.len())
    });
    let mut tray = String::new();
    if !attachments.is_empty() {
        tray.push_str("<div class=\"attachment-tray\" aria-label=\"Draft attachments\">");
        for item in &attachments {
            let id = escape_html(&item.id);
            let _ = write!(
                tray,
                r#"<span class="attachment-chip" data-testid="draft-attachment-{id}"><span class="attachment-name">{name}</span><button class="mini-button" data-act="attachment-preview:{id}" data-testid="attachment-preview-{id}" aria-label="Preview attachment {name}">Preview</button><button class="mini-button" data-act="attachment-remove:{id}" data-testid="attachment-remove-{id}" aria-label="Remove attachment {name}">Remove</button></span>"#,
                name = escape_html(&item.name),
            );
        }
        tray.push_str("</div>");
    }
    format!(
        r#"<div class="composer-area"><div id="slash-menu-root" data-testid="slash-menu-root">{slash_html}</div><div class="composer"><textarea data-testid="composer-input" aria-label="Message the agent" placeholder="Message the agent..." rows="1">{}</textarea><button class="send-button" data-act="submit" data-testid="composer-submit" aria-label="{}"><span>{}</span></button></div><div class="composer-attachments"><label class="attach-button" for="attachment-file" data-testid="attach-button">{}</label><input id="attachment-file" class="file-input-hidden" type="file" data-testid="attachment-file" aria-label="Attach file" multiple /><button class="mini-button" data-act="attachments-open" data-testid="composer-attachments">Attachments ({})</button></div>{tray}<div class="composer-footer"><label class="agent-label">AGENT <select data-testid="agent-select" aria-label="Agent"><option>Default</option><option>Plan</option></select></label>{effort}<span class="composer-hint">{}</span></div>{statusline}</div>"#,
        escape_html(draft),
        escape_html(&tr(if busy { "queue" } else { "send" })),
        escape_html(&tr(if busy { "queue" } else { "send" })),
        escape_html(&tr("attach")),
        total_attachments,
        escape_html(hint),
    )
}

fn web_slash_entries(
    snapshot: Option<&Snapshot>,
    query: &str,
) -> Vec<automata_ui::slash::SlashEntry> {
    let mut entries: Vec<automata_ui::slash::SlashEntry> = automata_ui::slash::BUILTINS
        .iter()
        .filter(|command| command.available_on(automata_ui::slash::SlashSurface::Web))
        .map(|command| automata_ui::slash::SlashEntry {
            name: command.name.to_owned(),
            aliases: command
                .aliases
                .iter()
                .map(|alias| (*alias).to_owned())
                .collect(),
            description: command.description.to_owned(),
            arguments: command.arguments.map(str::to_owned),
            action: Some(command.action),
            plugin_id: None,
        })
        .collect();
    if let Some(snapshot) = snapshot {
        for command in &snapshot.plugin_commands {
            let Some(slash) = command
                .slash
                .as_deref()
                .filter(|slash| slash.starts_with('/') && slash.len() > 1)
            else {
                continue;
            };
            if !command.contexts.iter().any(|context| context == "slash") {
                continue;
            }
            let description = if command.description.is_empty() {
                command.title.clone()
            } else {
                command.description.clone()
            };
            entries.push(automata_ui::slash::SlashEntry {
                name: slash.to_owned(),
                aliases: Vec::new(),
                description,
                arguments: None,
                action: None,
                plugin_id: Some(command.id.clone()),
            });
        }
    }
    automata_ui::slash::filter_entries(&entries, query)
}

fn slash_menu_html(entries: &[automata_ui::slash::SlashEntry], selected: usize) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut html = String::from(
        r#"<div class="slash-menu" role="listbox" aria-label="Slash commands" data-testid="slash-menu">"#,
    );
    let visible = entries.len().min(8);
    let selected = selected.min(entries.len().saturating_sub(1));
    let first = if selected >= visible {
        selected + 1 - visible
    } else {
        0
    };
    for (index, entry) in entries.iter().enumerate().skip(first).take(visible) {
        let active = if index == selected {
            " slash-selected"
        } else {
            ""
        };
        let mut label = format!(
            "<span class=\"slash-name\">{}</span><span class=\"slash-description\">{}</span>",
            escape_html(&entry.name),
            escape_html(&entry.description)
        );
        if let Some(arguments) = &entry.arguments {
            let _ = write!(
                label,
                "<span class=\"slash-arguments\">{}</span>",
                escape_html(arguments)
            );
        }
        let _ = write!(
            html,
            r#"<button type="button" role="option" aria-selected="{selected}" class="slash-item{active}" data-act="slash-pick:{index}" data-testid="slash-item-{index}">{label}</button>"#,
            selected = if index == selected { "true" } else { "false" },
        );
    }
    html.push_str("</div>");
    html
}

fn active_web_slash_entries() -> Vec<automata_ui::slash::SlashEntry> {
    with_app(|app| {
        if app.flags.slash_dismissed {
            return Vec::new();
        }
        let Some(query) = automata_ui::slash::menu_query(&app.draft) else {
            return Vec::new();
        };
        web_slash_entries(app.snapshot.as_ref(), query)
    })
}

fn refresh_slash_menu(window: &Window) {
    let html = with_app(|app| {
        if app.flags.slash_dismissed {
            return String::new();
        }
        let Some(query) = automata_ui::slash::menu_query(&app.draft) else {
            return String::new();
        };
        let entries = web_slash_entries(app.snapshot.as_ref(), query);
        if entries.is_empty() {
            return String::new();
        }
        let selected = app.slash_index.min(entries.len() - 1);
        slash_menu_html(&entries, selected)
    });
    if let Some(document) = window.document()
        && let Ok(Some(root)) = document.query_selector("#slash-menu-root")
    {
        root.set_inner_html(&html);
    }
}

fn set_web_composer_draft(window: &Window, draft: &str) {
    with_app(|app| {
        draft.clone_into(&mut app.draft);
        app.slash_index = 0;
    });
    if let Some(document) = window.document()
        && let Ok(Some(input)) = document.query_selector("[data-testid='composer-input']")
        && let Some(input) = input.dyn_ref::<HtmlTextAreaElement>()
    {
        input.set_value(draft);
        let _ = input.focus();
    }
}

fn execute_web_goal(args: &str) {
    let argument = args.trim();
    let mut request = match argument {
        "" | "status" => json!({"type": "goal_action", "action": "get"}),
        "pause" => json!({"type": "goal_action", "action": "pause"}),
        "resume" => json!({"type": "goal_action", "action": "resume"}),
        "clear" => json!({"type": "goal_action", "action": "clear"}),
        "complete" => json!({"type": "goal_action", "action": "complete", "evidence": ""}),
        other if other.starts_with("complete ") => json!({
            "type": "goal_action",
            "action": "complete",
            "evidence": other.trim_start_matches("complete ").trim(),
        }),
        other => {
            let mut tokens = None;
            let mut turns = None;
            let mut text_parts: Vec<&str> = Vec::new();
            let words: Vec<&str> = other.split_whitespace().collect();
            let mut index = 0;
            while index < words.len() {
                match words[index] {
                    "--tokens" if index + 1 < words.len() => {
                        tokens = words[index + 1].parse::<u64>().ok();
                        index += 2;
                    }
                    "--turns" if index + 1 < words.len() => {
                        turns = words[index + 1].parse::<u32>().ok();
                        index += 2;
                    }
                    word => {
                        text_parts.push(word);
                        index += 1;
                    }
                }
            }
            let objective = text_parts.join(" ");
            if objective.is_empty() {
                with_app(|app| app.error = Some(String::from("a goal objective is required")));
                return;
            }
            let mut request = json!({
                "type": "goal_action",
                "action": "set",
                "objective": objective,
            });
            if let Some(tokens) = tokens {
                request["tokens"] = json!(tokens);
            }
            if let Some(turns) = turns {
                request["turns"] = json!(turns);
            }
            request
        }
    };
    if request.get("action").and_then(Value::as_str) == Some("complete")
        && request
            .get("evidence")
            .and_then(Value::as_str)
            .is_none_or(|evidence| evidence.trim().is_empty())
    {
        with_app(|app| app.notice = Some(String::from("goal complete needs evidence")));
        return;
    }
    request["type"] = json!("goal_action");
    post_action(request);
}

fn execute_web_slash(window: &Window, action: &str, args: &str) -> bool {
    match action {
        "new_session" => {
            post_action(json!({"type": "new_session"}));
            true
        }
        "search" => {
            with_app(|app| app.overlays.search_open = true);
            redraw(window);
            true
        }
        "help" => {
            with_app(|app| app.overlays.help_open = true);
            redraw(window);
            true
        }
        "harness_pause" => {
            post_action(json!({"type": "harness_pause"}));
            true
        }
        "harness_resume" => {
            post_action(json!({"type": "harness_resume"}));
            true
        }
        "stop" => {
            post_action(json!({"type": "cancel"}));
            true
        }
        "queue_clear" => {
            post_action(json!({"type": "queue_clear"}));
            true
        }
        "undo_rewind" => {
            post_action(json!({"type": "rewind_undo"}));
            true
        }
        "goal" => {
            execute_web_goal(args);
            true
        }
        _ => false,
    }
}

fn run_web_slash_entry(
    window: &Window,
    entry: &automata_ui::slash::SlashEntry,
    args: &str,
) -> bool {
    if let Some(id) = &entry.plugin_id {
        let context = if args.is_empty() {
            json!({})
        } else {
            json!({"args": args})
        };
        post_action(json!({"type": "plugin_command", "id": id, "context": context}));
        set_web_composer_draft(window, "");
        return true;
    }
    if let Some(action) = entry.action
        && execute_web_slash(window, action, args)
    {
        set_web_composer_draft(window, "");
        return true;
    }
    false
}

fn handle_slash_pick(window: &Window, index: usize) {
    let entry = active_web_slash_entries().into_iter().nth(index);
    let Some(entry) = entry else {
        return;
    };
    if entry.arguments.is_some() {
        set_web_composer_draft(window, &format!("{} ", entry.name));
        with_app(|app| app.flags.slash_dismissed = true);
        refresh_slash_menu(window);
        return;
    }
    let _ = run_web_slash_entry(window, &entry, "");
    refresh_slash_menu(window);
}

fn handle_web_slash_key(window: &Window, event: &KeyboardEvent) -> bool {
    let entries = active_web_slash_entries();
    if entries.is_empty() {
        if event.key() == "Escape"
            && automata_ui::slash::menu_query(&with_app(|app| app.draft.clone())).is_some()
        {
            with_app(|app| app.flags.slash_dismissed = true);
            refresh_slash_menu(window);
            return true;
        }
        return false;
    }
    match event.key().as_str() {
        "ArrowDown" => {
            with_app(|app| {
                let last = entries.len().saturating_sub(1);
                app.slash_index = (app.slash_index + 1).min(last);
            });
            refresh_slash_menu(window);
            true
        }
        "ArrowUp" => {
            with_app(|app| {
                app.slash_index = app.slash_index.saturating_sub(1);
            });
            refresh_slash_menu(window);
            true
        }
        "Escape" => {
            with_app(|app| app.flags.slash_dismissed = true);
            refresh_slash_menu(window);
            true
        }
        "Tab" => {
            let entry = entries
                .get(with_app(|app| app.slash_index).min(entries.len() - 1))
                .cloned();
            if let Some(entry) = entry {
                set_web_composer_draft(window, &format!("{} ", entry.name));
                with_app(|app| app.flags.slash_dismissed = true);
                refresh_slash_menu(window);
            }
            true
        }
        "Enter" => {
            let entry = entries
                .get(with_app(|app| app.slash_index).min(entries.len() - 1))
                .cloned();
            let Some(entry) = entry else {
                return false;
            };
            if entry.arguments.is_some() {
                set_web_composer_draft(window, &format!("{} ", entry.name));
                with_app(|app| app.flags.slash_dismissed = true);
            } else {
                let _ = run_web_slash_entry(window, &entry, "");
            }
            refresh_slash_menu(window);
            true
        }
        _ => false,
    }
}

fn render_rename_dialog(id: &str, title: &str) -> String {
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="rename-cancel"></div><div class="modal-card" role="dialog" aria-modal="true" aria-label="{label}" data-testid="rename-dialog"><div class="modal-head"><h2>{label}</h2><button class="icon-button" data-act="rename-cancel" aria-label="Cancel rename">&times;</button></div><label class="sr-only" for="rename-input">Session title</label><input id="rename-input" class="dialog-input" data-testid="rename-input" value="{title}" aria-label="Session title" /><div class="dialog-actions"><button class="button" data-act="rename-cancel" data-testid="rename-cancel">Cancel</button><button class="button approve-button" data-act="rename-confirm" data-testid="rename-confirm">Rename</button></div><p class="sr-only">Session id {id}</p></div></div>"#,
        label = escape_html(&tr("dialog_rename")),
        title = escape_html(title),
        id = escape_html(id),
    )
}

fn render_delete_dialog(title: &str) -> String {
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="delete-cancel"></div><div class="modal-card" role="alertdialog" aria-modal="true" aria-label="{label}" data-testid="delete-dialog"><div class="modal-head"><h2>{label}</h2><button class="icon-button" data-act="delete-cancel" aria-label="Cancel delete">&times;</button></div><p>Delete the session <strong>{title}</strong> and its transcript? This cannot be undone.</p><div class="dialog-actions"><button class="button" data-act="delete-cancel" data-testid="delete-cancel">Cancel</button><button class="button deny-button" data-act="delete-confirm" data-testid="delete-confirm">Delete session</button></div></div></div>"#,
        label = escape_html(&tr("dialog_delete")),
        title = escape_html(title),
    )
}

fn render_rewind_dialog(dialog: &RewindDialog) -> String {
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="rewind-cancel"></div><div class="modal-card" role="dialog" aria-modal="true" aria-label="{label}" data-testid="rewind-dialog"><div class="modal-head"><h2>{label}</h2><button class="icon-button" data-act="rewind-cancel" aria-label="Cancel rewind">&times;</button></div><p class="rewind-preview">{preview}</p><p class="rewind-note">Messages after the selected boundary are hidden from this conversation; the audit log keeps them. Workspace restore additionally resets tracked files captured by the Git checkpoint.</p><label class="checkbox-row"><input type="checkbox" id="rewind-restore" data-testid="rewind-restore" /> Also restore workspace Git checkpoint</label><input type="hidden" id="rewind-index" value="{index}" /><div class="dialog-actions"><button class="button" data-act="rewind-cancel" data-testid="rewind-cancel">Cancel</button><button class="button" data-act="rewind-fork-confirm" data-testid="rewind-fork-confirm">Fork from here</button><button class="button approve-button" data-act="rewind-confirm" data-testid="rewind-confirm">Rewind conversation</button></div></div></div>"#,
        label = escape_html(&tr("dialog_rewind")),
        preview = escape_html(&dialog.preview),
        index = dialog.index,
    )
}

fn render_attachment_preview(meta: &AttachmentInfo, preview: &str) -> String {
    let geometry = match (meta.width, meta.height) {
        (Some(width), Some(height)) => format!(" &middot; {width}x{height}"),
        _ => String::new(),
    };
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="attachment-preview-close"></div><div class="artifact-drawer" role="dialog" aria-modal="true" aria-label="Attachment preview" data-testid="attachment-preview"><div class="modal-head"><div><div class="artifact-head-title">{name}</div><div class="artifact-head-file">{kind} &middot; {mime} &middot; {bytes} bytes{geometry}</div></div><button class="icon-button" data-act="attachment-preview-close" data-testid="attachment-preview-close" aria-label="Close attachment preview">&times;</button></div><pre class="artifact-content" data-testid="attachment-preview-content">{preview}</pre></div></div>"#,
        name = escape_html(&meta.name),
        kind = escape_html(&meta.kind),
        mime = escape_html(&meta.mime),
        bytes = meta.bytes,
        geometry = geometry,
        preview = escape_html(preview),
    )
}

fn render_attachments_dialog(attachments: &[AttachmentInfo]) -> String {
    let mut items = String::new();
    if attachments.is_empty() {
        items.push_str("<p class=\"empty-state\" data-testid=\"attachments-empty\">No stored attachments for this session.</p>");
    }
    for item in attachments {
        let id = escape_html(&item.id);
        let geometry = match (item.width, item.height) {
            (Some(width), Some(height)) => format!("{width}x{height}"),
            _ => String::from("-"),
        };
        let _ = write!(
            items,
            r#"<div class="attachment-row" data-testid="attachment-item-{id}"><div><strong>{name}</strong><div class="event-detail">{kind} &middot; {mime} &middot; {bytes} bytes &middot; {geometry}</div></div><div class="automation-actions"><button class="mini-button" data-act="attachment-preview:{id}" data-testid="attachment-row-preview-{id}" aria-label="Preview attachment {name}">Preview</button></div></div>"#,
            name = escape_html(&item.name),
            kind = escape_html(&item.kind),
            mime = escape_html(&item.mime),
            bytes = item.bytes,
        );
    }
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="attachments-close"></div><div class="modal-card" role="dialog" aria-modal="true" aria-label="Session attachments" data-testid="attachments-dialog"><div class="modal-head"><h2>Session attachments</h2><button class="icon-button" data-act="attachments-close" data-testid="attachments-close" aria-label="Close attachments">&times;</button></div><div class="attachment-list">{items}</div><p class="help-note">Uploads are stored by the daemon's session attachment store (max 25 MiB). Mentions use @attachment:&lt;id&gt; in the prompt.</p></div></div>"#
    )
}

fn render_block(block: &Block, index: usize) -> String {
    let kind = block.kind.as_str();
    let mut html = match kind {
        "user" => format!(
            r#"<div class="block block-user" data-testid="block-user"><div class="block-label">You</div><p>{}</p></div>"#,
            escape_html(&block.text)
        ),
        "thought" => {
            let expanded = with_app(|app| app.expanded_thoughts.contains(&block.id));
            let body = if expanded {
                format!(
                    "<div class=\"thought-body\">{}</div><div class=\"thought-warning\">Working note - not a verified explanation.</div>",
                    escape_html(&block.text)
                )
            } else {
                String::new()
            };
            let time = block.seconds.map_or_else(String::new, |seconds| {
                if seconds < 0.05 {
                    String::from(r#"<span class="thought-time">&lt;0.1 s</span>"#)
                } else {
                    format!(r#"<span class="thought-time">{seconds:.1} s</span>"#)
                }
            });
            format!(
                r#"<button class="thought{cls}" data-act="thought:{id}" data-testid="thought-{id}" aria-expanded="{expanded}"><span class="thought-label">Thought</span><span class="thought-preview">{preview}</span>{time}</button>{body}"#,
                cls = if expanded { " expanded" } else { "" },
                id = escape_html(&block.id),
                expanded = expanded,
                preview = escape_html(block.text.lines().next().unwrap_or("")),
            )
        }
        "system" => {
            let kind = if block.system_kind.is_empty() {
                String::from("system")
            } else {
                block.system_kind.clone()
            };
            let title = if block.title.is_empty() {
                escape_html(&kind)
            } else {
                escape_html(&block.title)
            };
            let summary = if block.summary.is_empty() {
                escape_html(block.text.lines().next().unwrap_or(""))
            } else {
                escape_html(&block.summary)
            };
            let _ = block.collapsed;
            format!(
                r#"<details class="block block-system" data-testid="block-system" data-system-kind="{}"><summary><span class="block-label">System - {}</span><span class="system-summary">{}</span></summary><div class="system-body">{}</div></details>"#,
                escape_html(&kind),
                title,
                summary,
                escape_html(&block.text),
            )
        }
        "say" => render_say(block),
        "show" => render_show(block),
        "closing" => render_closing(block),
        "cell" => render_cell(block),
        "permission" => render_permission(block),
        "note" => format!(
            r#"<div class="block block-note" role="status" data-testid="block-note">{}</div>"#,
            escape_html(&block.text)
        ),
        "recap" => format!(
            r#"<div class="block block-note block-recap" role="status" data-testid="block-recap">{}</div>"#,
            escape_html(&block.text)
        ),
        _ => format!(
            r#"<div class="block block-generic">{}</div>"#,
            escape_html(&block.text)
        ),
    };
    if matches!(kind, "user" | "say" | "closing" | "thought") && !block.id.is_empty() {
        let _ = write!(
            html,
            r#"<div class="block-actions"><button class="mini-button block-rewind" data-act="rewind-open:{index}" data-testid="rewind-{index}" aria-label="Rewind conversation to this message">Rewind</button></div>"#
        );
    }
    html
}

fn show_cell_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::from("-"),
        other => other.to_string(),
    }
}

fn render_show_diff(value: &Value) -> (String, String) {
    let path = value.get("path").and_then(Value::as_str).unwrap_or("");
    let mut added_total = 0usize;
    let mut removed_total = 0usize;
    let mut body = String::from("<div class=\"show-diff\">");
    if let Some(hunks) = value.get("hunks").and_then(Value::as_array) {
        for hunk in hunks {
            let line_no = hunk.get("line").and_then(Value::as_u64).unwrap_or(0);
            let removed: Vec<&str> = hunk
                .get("removed")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let added: Vec<&str> = hunk
                .get("added")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            removed_total += removed.len();
            added_total += added.len();
            let _ = write!(
                body,
                "<div class=\"show-diff-hunk\"><div class=\"show-diff-hunk-head\">@@ {line_no} @@</div>"
            );
            for line in removed {
                let _ = write!(
                    body,
                    "<div class=\"show-diff-line remove\"><span class=\"show-diff-sign\">-</span><code>{}</code></div>",
                    escape_html(line)
                );
            }
            for line in added {
                let _ = write!(
                    body,
                    "<div class=\"show-diff-line add\"><span class=\"show-diff-sign\">+</span><code>{}</code></div>",
                    escape_html(line)
                );
            }
            body.push_str("</div>");
        }
    }
    body.push_str("</div>");
    let created = value
        .get("created")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deleted = value
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let detail = if path.is_empty() {
        format!("+{added_total} -{removed_total}")
    } else if created {
        format!("{path} &middot; created &middot; +{added_total}")
    } else if deleted {
        format!("{path} &middot; deleted &middot; -{removed_total}")
    } else {
        format!("{path} &middot; +{added_total} -{removed_total}")
    };
    (detail, body)
}

fn render_show_table(value: &Value) -> (String, String) {
    let headers: Vec<String> = value
        .get("headers")
        .and_then(Value::as_array)
        .map_or_default(|items| items.iter().map(show_cell_text).collect());
    let rows: Vec<Vec<String>> =
        value
            .get("rows")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(Value::as_array)
                    .map(|cells| cells.iter().map(show_cell_text).collect())
                    .collect()
            });
    let columns = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let right: Vec<bool> = (0..columns)
        .map(|col| {
            let mut any = false;
            for row in &rows {
                let Some(cell) = row.get(col) else {
                    continue;
                };
                let trimmed = cell.trim();
                if trimmed.is_empty() {
                    continue;
                }
                any = true;
                if trimmed.parse::<f64>().is_err() {
                    return false;
                }
            }
            any
        })
        .collect();
    let mut body = String::from("<div class=\"show-table-wrap\"><table class=\"show-table\">");
    if !headers.is_empty() {
        body.push_str("<thead><tr>");
        for header in &headers {
            let _ = write!(body, "<th>{}</th>", escape_html(header));
        }
        body.push_str("</tr></thead>");
    }
    body.push_str("<tbody>");
    for row in &rows {
        body.push_str("<tr>");
        for col in 0..columns {
            let cell = row.get(col).map_or("", String::as_str);
            let class = if right.get(col).copied().unwrap_or(false) {
                " class=\"num\""
            } else {
                ""
            };
            let _ = write!(body, "<td{class}>{}</td>", escape_html(cell));
        }
        body.push_str("</tr>");
    }
    body.push_str("</tbody></table></div>");
    let detail = format!("{} cols &middot; {} rows", columns, rows.len());
    (detail, body)
}

fn show_tree_is_cyclic(nodes: &[Value], index: usize) -> bool {
    let mut current = index;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        if !seen.insert(current) {
            return true;
        }
        let Some(node) = nodes.get(current) else {
            return false;
        };
        let Some(parent) = node
            .get("parent")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            return false;
        };
        if parent >= nodes.len() || parent == index {
            return true;
        }
        if parent == current {
            return true;
        }
        current = parent;
    }
}

fn render_show_tree_items(
    nodes: &[Value],
    children: &[Vec<usize>],
    index: usize,
    visited: &mut [bool],
) -> String {
    if visited[index] {
        return String::new();
    }
    visited[index] = true;
    let node = &nodes[index];
    let path = node.get("path").and_then(Value::as_str).unwrap_or("");
    let dir = node.get("dir").and_then(Value::as_bool).unwrap_or(false);
    let mut label = path.to_owned();
    if dir && !label.ends_with('/') {
        label.push('/');
    }
    let status = node.get("status").and_then(Value::as_str).unwrap_or("");
    let added = node.get("added").and_then(Value::as_u64);
    let removed = node.get("removed").and_then(Value::as_u64);
    let mut meta = String::new();
    if !status.is_empty() {
        let _ = write!(
            meta,
            "<span class=\"show-tree-status status-{}\">{}</span>",
            escape_html(status),
            escape_html(status)
        );
    }
    if let Some(added) = added {
        let _ = write!(meta, "<span class=\"show-tree-add\">+{added}</span>");
    }
    if let Some(removed) = removed {
        let _ = write!(meta, "<span class=\"show-tree-del\">-{removed}</span>");
    }
    let kind_class = if dir { " dir" } else { "" };
    let mut html = format!(
        "<li class=\"show-tree-item{kind_class}\"><span class=\"show-tree-row\"><span class=\"show-tree-path\">{}</span>{meta}</span>",
        escape_html(&label)
    );
    if !children[index].is_empty() {
        html.push_str("<ul class=\"show-tree-list\">");
        for child in &children[index] {
            html.push_str(&render_show_tree_items(nodes, children, *child, visited));
        }
        html.push_str("</ul>");
    }
    html.push_str("</li>");
    html
}

fn render_show_tree(value: &Value) -> (String, String) {
    let root = value.get("root").and_then(Value::as_str).unwrap_or("");
    let nodes: Vec<Value> = value
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let count = nodes.len();
    let cyclic: Vec<bool> = (0..count)
        .map(|index| show_tree_is_cyclic(&nodes, index))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut roots = Vec::new();
    for index in 0..count {
        if cyclic[index] {
            roots.push(index);
            continue;
        }
        let parent = nodes[index]
            .get("parent")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .filter(|parent| *parent < count && *parent != index);
        if let Some(parent) = parent {
            children[parent].push(index);
        } else {
            roots.push(index);
        }
    }
    let sort_key = |index: &usize| {
        nodes
            .get(*index)
            .and_then(|node| node.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    roots.sort_by_key(sort_key);
    for list in &mut children {
        list.sort_by_key(sort_key);
    }
    let mut html = String::from("<div class=\"show-tree\">");
    if !root.is_empty() {
        let _ = write!(
            html,
            "<div class=\"show-tree-root\">{}</div>",
            escape_html(root)
        );
    }
    if !roots.is_empty() {
        html.push_str("<ul class=\"show-tree-list\">");
        let mut visited = vec![false; count];
        for index in roots {
            html.push_str(&render_show_tree_items(
                &nodes,
                &children,
                index,
                &mut visited,
            ));
        }
        html.push_str("</ul>");
    }
    html.push_str("</div>");
    let detail = if root.is_empty() {
        format!("{count} nodes")
    } else {
        format!("{} &middot; {count} nodes", escape_html(root))
    };
    (detail, html)
}

fn render_show_json_value(value: &Value, indent: usize) -> String {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return String::from("<span class=\"json-punct\">{}</span>");
            }
            let pad = "  ".repeat(indent + 1);
            let close = "  ".repeat(indent);
            let mut out = String::from("<span class=\"json-punct\">{</span>\n");
            let len = map.len();
            for (position, (key, item)) in map.iter().enumerate() {
                out.push_str(&pad);
                let _ = write!(
                    out,
                    "<span class=\"json-key\">&quot;{}&quot;</span><span class=\"json-punct\">: </span>{}{}",
                    escape_html(key),
                    render_show_json_value(item, indent + 1),
                    if position + 1 == len {
                        ""
                    } else {
                        "<span class=\"json-punct\">,</span>"
                    }
                );
                out.push('\n');
            }
            out.push_str(&close);
            out.push_str("<span class=\"json-punct\">}</span>");
            out
        }
        Value::Array(items) => {
            if items.is_empty() {
                return String::from("<span class=\"json-punct\">[]</span>");
            }
            let pad = "  ".repeat(indent + 1);
            let close = "  ".repeat(indent);
            let mut out = String::from("<span class=\"json-punct\">[</span>\n");
            let len = items.len();
            for (position, item) in items.iter().enumerate() {
                out.push_str(&pad);
                out.push_str(&render_show_json_value(item, indent + 1));
                if position + 1 < len {
                    out.push_str("<span class=\"json-punct\">,</span>");
                }
                out.push('\n');
            }
            out.push_str(&close);
            out.push_str("<span class=\"json-punct\">]</span>");
            out
        }
        Value::String(text) => format!(
            "<span class=\"json-string\">&quot;{}&quot;</span>",
            escape_html(text)
        ),
        Value::Number(number) => {
            format!("<span class=\"json-number\">{number}</span>")
        }
        Value::Bool(flag) => format!("<span class=\"json-bool\">{flag}</span>"),
        Value::Null => String::from("<span class=\"json-bool\">null</span>"),
    }
}

fn percent_encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn media_source_url(source: &automata_ui::show_media::MediaSource) -> String {
    match source {
        automata_ui::show_media::MediaSource::Attachment(id) => {
            format!("/api/attachment/{}", percent_encode_component(id))
        }
        automata_ui::show_media::MediaSource::Path(path) => {
            format!("/api/media?path={}", percent_encode_component(path))
        }
    }
}

fn render_show_image(block: &Block) -> (String, String) {
    match automata_ui::show_media::parse_image(&block.value) {
        Ok(image) => {
            let src = media_source_url(&image.source);
            let alt_source = if image.alt.is_empty() {
                String::from("image")
            } else {
                image.alt.clone()
            };
            let alt = escape_html(&alt_source);
            let mut detail = image.mime.clone();
            let mut size = String::new();
            if let (Some(width), Some(height)) = (image.width, image.height) {
                size = format!(" width=\"{width}\" height=\"{height}\"");
                let _ = write!(detail, " | {width}x{height}");
            }
            let caption = if image.caption.is_empty() {
                String::new()
            } else {
                format!("<figcaption>{}</figcaption>", escape_html(&image.caption))
            };
            let body = format!(
                "<figure class=\"show-media show-image\"><img src=\"{}\" alt=\"{}\" loading=\"lazy\" decoding=\"async\"{}/>{}<div class=\"show-media-meta\">{}</div></figure>",
                escape_html(&src),
                alt,
                size,
                caption,
                escape_html(&detail)
            );
            (detail, body)
        }
        Err(error) => (
            String::from("invalid"),
            format!(
                "<pre class=\"show-plain\">{}</pre><div class=\"show-media-error\" role=\"note\">Unavailable: {}</div>",
                escape_html(&block.fallback),
                escape_html(&error)
            ),
        ),
    }
}

fn render_show_video(block: &Block) -> (String, String) {
    match automata_ui::show_media::parse_video(&block.value) {
        Ok(video) => {
            let src = media_source_url(&video.source);
            let poster = video.poster.as_ref().map_or_default(|source| {
                format!(" poster=\"{}\"", escape_html(&media_source_url(source)))
            });
            let poster_alt = if video.poster_alt.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"show-media-poster-alt\">{}</div>",
                    escape_html(&video.poster_alt)
                )
            };
            let caption = if video.caption.is_empty() {
                String::new()
            } else {
                format!("<figcaption>{}</figcaption>", escape_html(&video.caption))
            };
            let mut detail = video.mime.clone();
            if let Some(duration) = video.duration_ms {
                let _ = write!(detail, " | {duration} ms");
            }
            let body = format!(
                "<figure class=\"show-media show-video\"><video controls preload=\"metadata\"{poster}><source src=\"{}\" type=\"{}\" />Video unavailable</video>{poster_alt}{caption}<div class=\"show-media-meta\">{}</div></figure>",
                escape_html(&src),
                escape_html(&video.mime),
                escape_html(&detail)
            );
            (detail, body)
        }
        Err(error) => (
            String::from("invalid"),
            format!(
                "<pre class=\"show-plain\">{}</pre><div class=\"show-media-error\" role=\"note\">Unavailable: {}</div>",
                escape_html(&block.fallback),
                escape_html(&error)
            ),
        ),
    }
}

fn render_show_content(block: &Block, kind: &str) -> (String, String) {
    match kind {
        "markdown" => {
            let source = block.value.as_str().unwrap_or(&block.fallback);
            let mut html = String::from("<div class=\"show-body show-markdown md\">");
            html.push_str(&markdown_to_html(source));
            html.push_str("</div>");
            (String::new(), html)
        }
        "code" => {
            let source = block.value.as_str().unwrap_or(&block.fallback);
            let lines = source.lines().count();
            (
                format!("{lines} lines"),
                format!(
                    "<pre class=\"show-code\"><code>{}</code></pre>",
                    escape_html(source)
                ),
            )
        }
        "latex" => {
            let source = block.value.as_str().unwrap_or(&block.fallback);
            let rendered = automata_ui::math::render_latex(source);
            (
                String::from("display"),
                format!("<pre class=\"show-latex\">{}</pre>", escape_html(&rendered)),
            )
        }
        "image" => render_show_image(block),
        "video" => render_show_video(block),
        "plain" => {
            let source = block.value.as_str().unwrap_or(&block.fallback);
            (
                String::new(),
                format!("<pre class=\"show-plain\">{}</pre>", escape_html(source)),
            )
        }
        "log" => {
            let lines: Vec<String> = block
                .value
                .get("lines")
                .and_then(Value::as_array)
                .map_or_else(
                    || block.fallback.lines().map(str::to_owned).collect(),
                    |items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    },
                );
            let mut html = String::from("<div class=\"show-log\">");
            for (index, line) in lines.iter().enumerate() {
                let _ = write!(
                    html,
                    "<div class=\"show-log-line\"><span class=\"show-log-n\">{}</span><code>{}</code></div>",
                    index + 1,
                    escape_html(line)
                );
            }
            html.push_str("</div>");
            (format!("{} lines", lines.len()), html)
        }
        "diff" => render_show_diff(&block.value),
        "table" => render_show_table(&block.value),
        "tree" => render_show_tree(&block.value),
        "json" => {
            let html = format!(
                "<pre class=\"show-json\">{}</pre>",
                render_show_json_value(&block.value, 0)
            );
            let keys = block.value.as_object().map_or(0, serde_json::Map::len);
            (format!("{keys} keys"), html)
        }
        _ => (
            String::new(),
            format!(
                "<pre class=\"show-plain\">{}</pre>",
                escape_html(&block.fallback)
            ),
        ),
    }
}

fn render_show_targets(targets: &[String]) -> String {
    targets.iter().fold(String::new(), |mut html, target| {
        let class = if target == "context" {
            "context"
        } else {
            "user"
        };
        let _ = write!(
            html,
            "<span class=\"show-target show-target-{class}\">{}</span>",
            escape_html(target)
        );
        html
    })
}
fn render_show(block: &Block) -> String {
    let kind = if block.show_kind.is_empty() {
        "plain"
    } else {
        block.show_kind.as_str()
    };
    let targets_context = block.targets.iter().any(|target| target == "context");
    let label = block
        .context
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("show");
    let keep = block
        .context
        .get("keep")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chars = block.fallback.chars().count();
    let context_html = if targets_context {
        let suffix = if keep { " &middot; keep" } else { "" };
        format!(
            r#"<div class="show-context" data-testid="show-context-{id}"><span class="show-context-label">context</span> <span class="show-context-label-name">[{label}]</span> &middot; {kind} &middot; {chars} chars{suffix}</div>"#,
            id = escape_html(&block.id),
            label = escape_html(label),
            kind = escape_html(kind),
            chars = chars,
            suffix = suffix,
        )
    } else {
        String::new()
    };
    let (detail, body) = render_show_content(block, kind);
    let targets = render_show_targets(&block.targets);
    format!(
        r#"<section class="block show-block show-kind-{kind}" data-testid="show-{id}" data-show-kind="{kind}" aria-label="show {kind}">
<header class="show-head"><span class="show-mark">show</span><span class="show-kind">{kind}</span><span class="show-detail">{detail}</span><span class="show-targets">{targets}</span></header>
<div class="show-body-wrap">{body}</div>
{context_html}
</section>"#,
        id = escape_html(&block.id),
        kind = escape_html(kind),
        detail = detail,
        targets = targets,
        body = body,
        context_html = context_html,
    )
}

fn render_closing(block: &Block) -> String {
    let prose = if block.prose.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="md closing-prose">{}</div>"#,
            markdown_to_html(&block.prose)
        )
    };
    let mut html = format!(
        r#"<section class="block block-closing" data-testid="block-closing">{prose}<div class="say-title">Closing</div><div class="md">{}</div>"#,
        markdown_to_html(&block.summary)
    );
    for (label, items) in [
        ("Suggestions", &block.suggestions),
        ("Questions", &block.questions),
    ] {
        if items.is_empty() {
            continue;
        }
        let _ = write!(
            html,
            r#"<div class="closing-list"><div class="say-title">{label}</div><ul>"#
        );
        for item in items {
            let _ = write!(html, "<li>{}</li>", escape_html(item));
        }
        html.push_str("</ul></div>");
    }
    html.push_str("</section>");
    html
}

fn render_say(block: &Block) -> String {
    match block.say_kind.as_str() {
        "math" => {
            let title = if block.title.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"say-title\">{}</div>",
                    escape_html(&block.title)
                )
            };
            let caption = if block.caption.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"math-caption\">{}</div>",
                    escape_html(&block.caption)
                )
            };
            format!(
                r#"<div class="block block-say say-math" data-testid="say-math">{title}<div class="math-block" data-testid="math-block"><div class="math">{}</div>{caption}</div></div>"#,
                escape_html(&block.text)
            )
        }
        "diagram" => {
            let labels = block
                .labels
                .iter()
                .map(|label| format!("<div class=\"diagram-node\">{}</div>", escape_html(label)))
                .collect::<Vec<_>>()
                .join("<div class=\"diagram-arrow\" aria-hidden=\"true\">→</div>");
            let caption = if block.caption.is_empty() {
                String::new()
            } else {
                format!("<figcaption>{}</figcaption>", escape_html(&block.caption))
            };
            format!(
                r#"<figure class="block block-say say-diagram diagram" data-testid="say-diagram" aria-label="{}"><div class="diagram-flow" data-testid="diagram-flow">{labels}</div>{caption}</figure>"#,
                escape_html(&block.title)
            )
        }
        _ => {
            let title = if block.title.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"say-title\">{}</div>",
                    escape_html(&block.title)
                )
            };
            format!(
                r#"<section class="block block-say say-markdown" data-testid="say-markdown">{title}<div class="md">{}</div>{}</section>"#,
                markdown_to_html(&block.text),
                render_artifacts(block)
            )
        }
    }
}

fn render_artifacts(block: &Block) -> String {
    if block.artifacts.is_empty() {
        return String::new();
    }
    let mut html = String::from("<div class=\"artifact-chips\">");
    for (index, artifact) in block.artifacts.iter().enumerate() {
        let _ = write!(
            html,
            "<button class=\"artifact-chip\" data-act=\"artifact:{}:{index}\" data-testid=\"artifact-{index}\"><span class=\"artifact-icon\">▢</span><span class=\"artifact-chip-text\"><span class=\"artifact-chip-title\">{}</span><span class=\"artifact-chip-summary\">{}</span></span><span class=\"artifact-arrow\">›</span></button>",
            escape_html(&block.id),
            escape_html(&artifact.title),
            escape_html(&artifact.summary)
        );
    }
    html.push_str("</div>");
    html
}

fn render_semantic_cell(payload: &Value) -> String {
    let cell = payload
        .get("cell")
        .and_then(Value::as_str)
        .unwrap_or("semantic");
    match cell {
        "diff" => {
            let path = escape_html(payload.get("path").and_then(Value::as_str).unwrap_or(""));
            let summary = escape_html(
                payload
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("diff"),
            );
            let diff = escape_html(&sanitize_display_text(
                payload.get("diff").and_then(Value::as_str).unwrap_or(""),
                MAX_DISPLAY_TEXT,
            ));
            format!(
                r#"<div class="semantic-cell semantic-diff" data-testid="terminal-diff"><div class="semantic-head"><strong>{summary}</strong><span>{path}</span></div><pre class="terminal-diff">{diff}</pre></div>"#
            )
        }
        "table" => {
            let columns = payload
                .get("columns")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut html = String::from(
                r#"<div class="semantic-cell semantic-table" data-testid="terminal-table"><table><thead><tr>"#,
            );
            for column in columns.iter().take(32) {
                let _ = write!(
                    html,
                    "<th>{}</th>",
                    escape_html(&sanitize_display_text(&column.to_string(), 128))
                );
            }
            html.push_str("</tr></thead><tbody>");
            for row in rows.iter().take(64) {
                html.push_str("<tr>");
                if let Some(cells) = row.as_array() {
                    for cell in cells.iter().take(32) {
                        let _ = write!(
                            html,
                            "<td>{}</td>",
                            escape_html(&sanitize_display_text(&cell.to_string(), 256))
                        );
                    }
                }
                html.push_str("</tr>");
            }
            html.push_str("</tbody></table></div>");
            html
        }
        "markdown" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            format!(
                r#"<div class="semantic-cell semantic-markdown md" data-testid="terminal-markdown">{}</div>"#,
                markdown_to_html(&sanitize_markdown_safe(text))
            )
        }
        _ => format!(
            r#"<div class="semantic-cell semantic-fallback" data-testid="terminal-semantic-fallback"><pre>{}</pre></div>"#,
            escape_html(&terminal_event_text(
                &json!({"kind": "semantic_cell", "payload": payload})
            ))
        ),
    }
}

fn render_terminal_event(event: &Value) -> String {
    let kind = event
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let payload = event.get("payload").cloned().unwrap_or(Value::Null);
    match kind {
        "run_started" => {
            let run_id = escape_html(
                payload
                    .get("run_id")
                    .and_then(Value::as_str)
                    .unwrap_or("run"),
            );
            let code = escape_html(&sanitize_display_text(
                payload.get("text").and_then(Value::as_str).unwrap_or(""),
                MAX_DISPLAY_TEXT,
            ));
            format!(
                r#"<div class="terminal-run-boundary" data-run-id="{run_id}">run {run_id}</div><pre class="terminal-code">{code}</pre>"#
            )
        }
        "output_delta" => {
            let text = escape_html(&sanitize_display_text(
                payload.get("text").and_then(Value::as_str).unwrap_or(""),
                MAX_DISPLAY_TEXT,
            ));
            format!(r#"<pre class="terminal-output" data-testid="terminal-output">{text}</pre>"#)
        }
        "semantic_cell" => render_semantic_cell(&payload),
        "run_finished" => {
            let state = escape_html(
                payload
                    .get("run_state")
                    .and_then(Value::as_str)
                    .unwrap_or("done"),
            );
            let cell_index = payload.get("cell_index").and_then(Value::as_u64);
            let exception_text = payload
                .get("exception")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| sanitize_display_text(value, 4096));
            let exception = exception_text.map_or_else(String::new, |text| {
                cell_index.map_or_else(
                    || {
                        format!(
                            r#"<pre class="terminal-exception">{}</pre>"#,
                            escape_html(&text)
                        )
                    },
                    |index| {
                        format!(
                            r#"<pre class="terminal-exception" data-testid="traceback-{index}">{}</pre>"#,
                            escape_html(&text)
                        )
                    },
                )
            });
            format!(
                r#"<div class="terminal-run-finished" data-state="{state}">run finished · {state}</div>{exception}"#
            )
        }
        "terminal_state" => format!(
            r#"<div class="terminal-state-event">{}</div>"#,
            escape_html(&terminal_event_text(event))
        ),
        _ => format!(
            r#"<pre class="terminal-unknown" data-testid="terminal-unknown">{}</pre>"#,
            escape_html(&terminal_event_text(event))
        ),
    }
}

const MAX_RENDERED_TERMINAL_EVENTS: usize = 512;
const MAX_RENDERED_REPLAY_EVENTS: usize = 64;
const MAX_RENDERED_REPLAY_RUNS: usize = 64;

fn terminal_tools_executed(terminal: &Value) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    if let Some(items) = terminal.get("tools_executed").and_then(Value::as_array) {
        for item in items {
            if let Some(name) = item.as_str() {
                let name = sanitize_display_text(name.trim(), 96);
                if !name.is_empty() && !tools.contains(&name) && tools.len() < 32 {
                    tools.push(name);
                }
            }
        }
    }
    for event in terminal
        .get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if matches!(
            event.get("kind").and_then(Value::as_str),
            Some("tool_called" | "tool_executed")
        ) && let Some(name) = event
            .get("payload")
            .and_then(|payload| payload.get("tool"))
            .and_then(Value::as_str)
        {
            let name = sanitize_display_text(name.trim(), 96);
            if !name.is_empty() && !tools.contains(&name) && tools.len() < 32 {
                tools.push(name);
            }
        }
    }
    tools
}

fn terminal_tools_html(terminal: &Value, safe_id: &str) -> String {
    let tools = terminal_tools_executed(terminal);
    let mut text = if tools.is_empty() {
        String::from("none")
    } else {
        tools
            .iter()
            .take(16)
            .map(|tool| escape_html(tool))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if tools.len() > 16 {
        let _ = write!(text, " (+{} more)", tools.len().saturating_sub(16));
    }
    format!(
        r#"<div class="terminal-tools" data-testid="terminal-tools-{safe_id}"><span class="terminal-tools-label">REPL-Tools</span><span class="terminal-tools-list">{text}</span></div>"#
    )
}

#[cfg(test)]
fn terminal_tab_html(terminal: &Value, observer: ViewerMode) -> String {
    let id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
    let safe_id = escape_html(id);
    let purpose = escape_html(
        terminal
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("python terminal"),
    );
    let state = escape_html(
        terminal
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("idle"),
    );
    let unread = terminal.get("unread").and_then(Value::as_u64).unwrap_or(0);
    let read_only = observer.is_observer()
        || terminal
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let mut label = format!("{id}: {purpose}, {state}");
    if unread > 0 {
        let _ = write!(label, ", {unread} unread");
    }
    if read_only {
        label.push_str(", read-only");
    }
    let unread_badge = if unread > 0 {
        format!(
            r#"<span class="terminal-tab-unread" data-testid="terminal-tab-unread-{safe_id}">{unread} unread</span>"#
        )
    } else {
        String::new()
    };
    format!(
        r##"<a class="terminal-tab terminal-tab-{state}" href="#terminal-{safe_id}" data-testid="terminal-tab-{safe_id}" aria-label="{}"><span class="terminal-tab-id">{safe_id}</span><span class="terminal-tab-purpose">{purpose}</span><span class="terminal-tab-state">{state}</span>{unread_badge}</a>"##,
        escape_html(&label)
    )
}

fn replay_run_state<'a>(run_events: &[&'a Value]) -> &'a str {
    run_events
        .iter()
        .rev()
        .find_map(|event| {
            (event.get("kind").and_then(Value::as_str) == Some("run_finished"))
                .then(|| {
                    event
                        .get("payload")
                        .and_then(|payload| payload.get("run_state"))
                        .and_then(Value::as_str)
                })
                .flatten()
        })
        .or_else(|| {
            run_events.iter().find_map(|event| {
                (event.get("kind").and_then(Value::as_str) == Some("run_started"))
                    .then(|| {
                        event
                            .get("payload")
                            .and_then(|payload| payload.get("state"))
                            .and_then(Value::as_str)
                    })
                    .flatten()
            })
        })
        .unwrap_or("running")
}

fn replay_run_generations(run_events: &[&Value]) -> Vec<String> {
    let mut generations: Vec<String> = Vec::new();
    for event in run_events {
        let Some(generation) = event
            .get("payload")
            .and_then(|payload| payload.get("generation"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !generations.iter().any(|known| known == generation) {
            generations.push(generation.to_owned());
        }
    }
    generations
}

fn replay_run_detail_html(
    run_events: &[&Value],
    safe_run_id: &str,
    generation: Option<&ReplayGeneration>,
) -> String {
    let mut detail = String::new();
    let omitted = run_events.len().saturating_sub(MAX_RENDERED_REPLAY_EVENTS);
    let visible = &run_events[omitted..];
    let generation_meta = generation.map_or_else(String::new, |generation| {
        format!("generation {}; ", generation.label)
    });
    let changed = generation.is_some_and(|generation| generation.changed);
    let _ = write!(
        detail,
        r#"<div class="replay-detail" data-testid="replay-detail-{safe_run_id}"><div class="replay-detail-meta">{generation_meta}{} event(s){}{}</div><ol class="replay-events">"#,
        run_events.len(),
        if changed {
            " · changed generation components"
        } else {
            ""
        },
        if omitted > 0 {
            format!(" · {omitted} earlier event(s) omitted")
        } else {
            String::new()
        }
    );
    for event in visible {
        let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let kind = escape_html(
            event
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
        );
        let cursor = escape_html(event.get("cursor").and_then(Value::as_str).unwrap_or("c0"));
        let generation = event
            .get("payload")
            .and_then(|payload| payload.get("generation"))
            .and_then(Value::as_str)
            .map(escape_html);
        let text = escape_html(&sanitize_display_text(&terminal_event_text(event), 512));
        let generation_span = generation.map_or_else(String::new, |generation| {
            format!(r#"<span class="replay-event-gen">{generation}</span>"#)
        });
        let _ = write!(
            detail,
            r#"<li data-testid="replay-event-{safe_run_id}-{seq}"><span class="replay-event-kind">{kind}</span><span class="replay-event-cursor">{cursor}</span>{generation_span}<span class="replay-event-text">{text}</span></li>"#
        );
    }
    detail.push_str("</ol></div>");
    detail
}

fn render_replay_run(
    terminal_id: &str,
    run_id: &str,
    run_events: &[&Value],
    observer: ViewerMode,
) -> String {
    let safe_run_id = escape_html(run_id);
    let safe_terminal = escape_html(terminal_id);
    let state = replay_run_state(run_events);
    let safe_state = escape_html(state);
    let cell_index = run_events.iter().find_map(|event| {
        event
            .get("payload")
            .and_then(|payload| payload.get("cell_index"))
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
    });
    let generations = replay_run_generations(run_events);
    let generation = (!generations.is_empty()).then(|| ReplayGeneration {
        label: escape_html(&generations.join(", ")),
        changed: generations.len() > 1,
    });
    let safe_generation = generation
        .as_ref()
        .map_or_else(String::new, |generation| generation.label.clone());
    let selected = with_app(|app| {
        app.replay_review
            .as_ref()
            .is_some_and(|(terminal, run)| terminal == terminal_id && run == run_id)
    });
    let review_label = if selected { "Hide review" } else { "Review" };
    let mut buttons = format!(
        r#"<button class="mini-button" data-act="replay-review:{}:{}" data-testid="replay-review-{safe_run_id}" aria-expanded="{}">{review_label}</button>"#,
        safe_terminal,
        safe_run_id,
        if selected { "true" } else { "false" }
    );
    if !observer.is_observer()
        && let Some(index) = cell_index
    {
        let _ = write!(
            buttons,
            r#"<button class="mini-button" data-act="replay-fork:{index}" data-testid="replay-fork-{safe_run_id}">Fork from here</button>"#
        );
    }
    let detail = if selected {
        replay_run_detail_html(run_events, &safe_run_id, generation.as_ref())
    } else {
        String::new()
    };
    let generation_span = generation.as_ref().map_or_else(String::new, |generation| {
        format!(
            r#"<span class="replay-run-generation">generation {}{}</span>"#,
            generation.label,
            if generation.changed {
                " (changed generation components)"
            } else {
                ""
            }
        )
    });
    let mut article = String::new();
    let _ = write!(
        article,
        r#"<article class="replay-run" data-testid="replay-run-{safe_run_id}" data-run-id="{safe_run_id}" data-state="{safe_state}" data-generation="{safe_generation}"><div class="replay-run-head"><span class="replay-run-id">{safe_run_id}</span><span class="replay-run-terminal">{safe_terminal}</span><span class="replay-run-state">{safe_state}</span>{generation_span}<span class="replay-run-count">{} events</span>{buttons}</div>{detail}</article>"#,
        run_events.len()
    );
    article
}

fn render_replay_journal(snapshot: &Snapshot, observer: ViewerMode) -> String {
    let mut entries = String::new();
    let mut total = 0usize;
    for terminal in &snapshot.terminals {
        let terminal_id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
        let Some(events) = terminal.get("events").and_then(Value::as_array) else {
            continue;
        };
        let mut order: Vec<String> = Vec::new();
        let mut grouped: std::collections::BTreeMap<String, Vec<&Value>> =
            std::collections::BTreeMap::new();
        for event in events {
            if let Some(run_id) = event.get("run_id").and_then(Value::as_str) {
                if !grouped.contains_key(run_id) {
                    order.push(run_id.to_owned());
                }
                grouped.entry(run_id.to_owned()).or_default().push(event);
            }
        }
        let omitted_runs = order.len().saturating_sub(MAX_RENDERED_REPLAY_RUNS);
        if omitted_runs > 0 {
            let safe_terminal = escape_html(terminal_id);
            let _ = write!(
                entries,
                r#"<div class="replay-omitted" data-testid="replay-omitted-{safe_terminal}">{omitted_runs} earlier run(s) omitted; bounded replay journal rendering.</div>"#
            );
        }
        for run_id in order.into_iter().skip(omitted_runs) {
            let Some(run_events) = grouped.get(&run_id) else {
                continue;
            };
            total += 1;
            entries.push_str(&render_replay_run(
                terminal_id,
                &run_id,
                run_events,
                observer,
            ));
        }
    }
    if total == 0 {
        return String::new();
    }
    format!(
        r#"<section class="replay-journal" data-testid="replay-journal" aria-label="Replay and journal browser"><div class="replay-head"><strong>Replay &amp; journal</strong><span class="replay-note" data-testid="replay-note">Recorded events replay exactly; fork branches the session; live re-execution can diverge when generation components change.</span></div>{entries}</section>"#
    )
}

fn close_terminal_run(
    html: &mut String,
    expanded: DisclosureState,
    state: &str,
    safe_run_id: &str,
    tail: &[String],
) {
    if expanded.is_expanded() {
        html.push_str("</div>");
    } else if state == "running" && !tail.is_empty() {
        let _ = write!(
            html,
            r#"<pre class="terminal-live-tail" data-testid="terminal-tail-{safe_run_id}">{}</pre>"#,
            escape_html(&tail.join("\n"))
        );
    }
    html.push_str("</div>");
}

struct TerminalView {
    id: String,
    safe_id: String,
    purpose: String,
    state: String,
    unread: u64,
    read_only: bool,
}

fn terminal_view(terminal: &Value, observer: ViewerMode) -> TerminalView {
    let id = terminal
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("main")
        .to_owned();
    let safe_id = escape_html(&id);
    let purpose = escape_html(
        terminal
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("python terminal"),
    );
    let state = escape_html(
        terminal
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("idle"),
    );
    let unread = terminal.get("unread").and_then(Value::as_u64).unwrap_or(0);
    let read_only = observer.is_observer()
        || terminal
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    TerminalView {
        id,
        safe_id,
        purpose,
        state,
        unread,
        read_only,
    }
}

fn render_terminal_head(terminal: &Value, view: &TerminalView) -> String {
    let mut html = String::new();
    let _ = write!(
        html,
        r#"<article id="terminal-{safe_id}" class="terminal-panel terminal-{state}" data-testid="terminal-{safe_id}" data-state="{state}" aria-label="Terminal {safe_id}">"#,
        safe_id = view.safe_id,
        state = view.state,
    );
    let _ = write!(
        html,
        r#"<header class="terminal-head"><span class="terminal-id">{safe_id}</span><span class="terminal-purpose">{purpose}</span><span class="terminal-state" data-testid="terminal-state-{safe_id}">{state}</span>"#,
        safe_id = view.safe_id,
        purpose = view.purpose,
        state = view.state,
    );
    if view.unread > 0 {
        let _ = write!(
            html,
            r#"<span class="terminal-unread" data-testid="terminal-unread-{safe_id}">{} unread</span>"#,
            view.unread,
            safe_id = view.safe_id,
        );
    }
    if view.read_only {
        html.push_str(
            r#"<span class="terminal-readonly" data-testid="terminal-readonly">read-only</span>"#,
        );
    }
    html.push_str("</header>");
    html.push_str(&terminal_tools_html(terminal, &view.safe_id));
    html
}

fn terminal_events_start(events: &[Value]) -> usize {
    if events.len() > MAX_RENDERED_TERMINAL_EVENTS {
        let cutoff = events.len() - MAX_RENDERED_TERMINAL_EVENTS;
        events[cutoff..]
            .iter()
            .position(|event| event.get("kind").and_then(Value::as_str) == Some("run_started"))
            .map_or(cutoff, |offset| cutoff + offset)
    } else {
        0
    }
}

struct TerminalRunMetrics {
    final_state: String,
    summary_html: String,
}

fn terminal_run_metrics(
    events: &[Value],
    start: usize,
    offset: usize,
    payload: &Value,
) -> TerminalRunMetrics {
    let mut final_state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("running")
        .to_owned();
    let mut output_lines = 0usize;
    let mut semantic_count = 0usize;
    let mut has_exception = false;
    for next in &events[start + offset + 1..] {
        let next_kind = next
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if next_kind == "run_started" {
            break;
        }
        let next_payload = next.get("payload").unwrap_or(&Value::Null);
        match next_kind {
            "run_finished" => {
                if let Some(state) = next_payload.get("run_state").and_then(Value::as_str) {
                    state.clone_into(&mut final_state);
                }
                if next_payload
                    .get("exception")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
                {
                    has_exception = true;
                }
            }
            "output_delta" => {
                output_lines += next_payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |text| text.lines().count());
            }
            "semantic_cell" => semantic_count += 1,
            _ => {}
        }
    }
    let mut summary_parts = Vec::new();
    if output_lines > 0 {
        summary_parts.push(format!(
            "{output_lines} stdout {}",
            if output_lines == 1 { "line" } else { "lines" }
        ));
    }
    if semantic_count > 0 {
        summary_parts.push(format!("{semantic_count} semantic"));
    }
    if has_exception {
        summary_parts.push(String::from("exception"));
    }
    let summary = summary_parts.join(" · ");
    let summary_html = if summary.is_empty() {
        String::new()
    } else {
        format!(
            r#"<span class="cell-summary">{}</span>"#,
            escape_html(&summary)
        )
    };
    TerminalRunMetrics {
        final_state,
        summary_html,
    }
}

fn begin_terminal_run(
    html: &mut String,
    payload: &Value,
    final_state: &str,
    summary_html: &str,
    id: &str,
    read_only: AccessMode,
) -> (String, DisclosureState) {
    let raw_run_id = payload
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .to_owned();
    let safe_run_id = escape_html(&raw_run_id);
    let key = run_cell_key(id, &raw_run_id);
    let default_open = final_state == "error";
    let expanded = cell_is_expanded(&key, CellDefault::from(default_open));
    let marker = if expanded { "▾" } else { "▸" };
    let safe_state = escape_html(final_state);
    let cell_index = payload.get("cell_index").and_then(Value::as_u64);
    let rerun_of = payload.get("rerun_of").and_then(Value::as_u64);
    let testid = cell_index.map_or_else(
        || format!("terminal-run-{safe_run_id}"),
        |n| format!("terminal-run-{n}"),
    );
    let _ = write!(
        html,
        r#"<div class="terminal-run" data-testid="{testid}" data-run-id="{safe_run_id}" data-cell-key="{key}" data-state="{safe_state}">"#,
        key = escape_html(&key),
    );
    let _ = write!(
        html,
        r#"<div class="terminal-run-boundary" data-run-id="{safe_run_id}"><button class="cell-toggle terminal-run-toggle" type="button" data-act="cell:toggle:{key}" data-testid="run-toggle-{safe_run_id}" aria-expanded="{expanded}" aria-controls="run-body-{safe_run_id}"><span class="cell-chevron" aria-hidden="true">{marker}</span><span class="terminal-run-label">run {safe_run_id} · {safe_state}</span>{summary_html}</button>"#,
        key = escape_html(&key),
        safe_run_id = safe_run_id,
        expanded = expanded,
        marker = marker,
        summary_html = summary_html,
    );
    if let Some(index) = cell_index {
        let _ = write!(
            html,
            r#" <span class="terminal-run-cell">cell {index}</span>"#
        );
        if let Some(of) = rerun_of {
            let _ = write!(
                html,
                r#" <span class="rerun-label">rerun of cell {of}</span>"#
            );
        }
        if !read_only.is_read_only() {
            let _ = write!(
                html,
                r#" <button class="mini-button" data-act="rerun:{index}" data-testid="terminal-rerun-{index}">Rerun</button>"#
            );
        }
    }
    html.push_str("</div>");
    if expanded {
        let _ = write!(
            html,
            r#"<div class="terminal-run-body" id="run-body-{safe_run_id}" data-testid="run-body-{safe_run_id}">"#
        );
        let code = escape_html(&sanitize_display_text(
            payload.get("text").and_then(Value::as_str).unwrap_or(""),
            MAX_DISPLAY_TEXT,
        ));
        let _ = write!(html, r#"<pre class="terminal-code">{code}</pre>"#);
    }
    (safe_run_id, DisclosureState::from(expanded))
}

fn terminal_controls_html(safe_id: &str) -> String {
    let mut html = String::new();
    let _ = write!(
        html,
        r#"<div class="terminal-controls"><label class="sr-only" for="terminal-input-{safe_id}">Run code in {safe_id}</label><input id="terminal-input-{safe_id}" data-testid="terminal-input-{safe_id}" class="terminal-input" type="text" placeholder="Run Python in {safe_id}..." /><button class="mini-button" data-act="terminal-run:{safe_id}" data-testid="terminal-run-{safe_id}">Run</button><button class="mini-button" data-act="terminal-interrupt:{safe_id}" data-testid="terminal-interrupt-{safe_id}">Interrupt</button><button class="mini-button deny-button" data-act="terminal-terminate:{safe_id}" data-testid="terminal-terminate-{safe_id}">Terminate</button></div>"#
    );
    html
}

fn render_terminal_article(terminal: &Value, observer: ViewerMode) -> String {
    let view = terminal_view(terminal, observer);
    let mut html = render_terminal_head(terminal, &view);
    html.push_str(r#"<div class="terminal-transcript">"#);
    if let Some(events) = terminal.get("events").and_then(Value::as_array) {
        let start = terminal_events_start(events);
        if start > 0 {
            let _ = write!(
                html,
                r#"<div class="terminal-omitted" data-testid="terminal-omitted-{safe_id}">{start} earlier event(s) omitted; bounded transcript rendering.</div>"#,
                safe_id = view.safe_id,
            );
        }
        let mut open_run = false;
        let mut open_run_id = String::new();
        let mut open_run_expanded = DisclosureState::Collapsed;
        let mut open_run_state = String::new();
        let mut open_run_tail: Vec<String> = Vec::new();
        for (offset, event) in events[start..].iter().enumerate() {
            let kind = event
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if kind == "run_started" {
                if open_run {
                    close_terminal_run(
                        &mut html,
                        open_run_expanded,
                        &open_run_state,
                        &open_run_id,
                        &open_run_tail,
                    );
                }
                let payload = event.get("payload").unwrap_or(&Value::Null);
                let metrics = terminal_run_metrics(events, start, offset, payload);
                let (safe_run_id, expanded) = begin_terminal_run(
                    &mut html,
                    payload,
                    &metrics.final_state,
                    &metrics.summary_html,
                    &view.id,
                    AccessMode::from(view.read_only),
                );
                open_run = true;
                open_run_id = safe_run_id;
                open_run_expanded = expanded;
                open_run_state = metrics.final_state;
                open_run_tail.clear();
            } else if !open_run {
                html.push_str(&render_terminal_event(event));
            } else {
                if !open_run_expanded.is_expanded() {
                    let payload = event.get("payload").unwrap_or(&Value::Null);
                    if kind == "output_delta" {
                        let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                        for line in text.lines() {
                            if !line.trim().is_empty() {
                                open_run_tail.push(line.to_owned());
                            }
                        }
                        let excess = open_run_tail.len().saturating_sub(3);
                        if excess > 0 {
                            open_run_tail.drain(..excess);
                        }
                    } else if kind == "run_finished"
                        && let Some(state) = payload.get("run_state").and_then(Value::as_str)
                    {
                        state.clone_into(&mut open_run_state);
                    }
                }
                if open_run_expanded.is_expanded() {
                    html.push_str(&render_terminal_event(event));
                }
                if kind == "run_finished" {
                    close_terminal_run(
                        &mut html,
                        open_run_expanded,
                        &open_run_state,
                        &open_run_id,
                        &open_run_tail,
                    );
                    open_run = false;
                }
            }
        }
        if open_run {
            close_terminal_run(
                &mut html,
                open_run_expanded,
                &open_run_state,
                &open_run_id,
                &open_run_tail,
            );
        }
    }
    html.push_str("</div>");
    if !view.read_only {
        html.push_str(&terminal_controls_html(&view.safe_id));
    }
    html.push_str("</article>");
    html
}

fn render_cell_toggle_all_button(snapshot: &Snapshot) -> String {
    let states = snapshot_cell_states(snapshot);
    if states.is_empty() {
        return String::new();
    }
    let all_open = with_app(|app| {
        states.iter().all(|(key, default_open)| {
            cell_is_expanded_in_app(app, key, CellDefault::from(*default_open))
        })
    });
    let label = if all_open {
        "Collapse all cells"
    } else {
        "Expand all cells"
    };
    format!(
        r#"<button class="mini-button cell-toggle-all" type="button" data-act="cell:toggle_all" data-testid="cells-toggle-all" aria-expanded="{all_open}">{label}</button>"#
    )
}

#[cfg(test)]
fn render_terminals(snapshot: &Snapshot) -> String {
    if snapshot.terminals.is_empty() {
        return String::new();
    }
    let observer = ViewerMode::from(observer_active(snapshot));
    let mut html = String::from(
        r#"<section class="terminal-view" data-testid="terminal-view" aria-label="Terminal transcript">"#,
    );
    html.push_str(r#"<div class="terminal-view-head"><strong>Terminals</strong>"#);
    if observer.is_observer() {
        html.push_str(
            r#"<span class="observer-badge" data-testid="observer-badge">Read-only observer</span>"#,
        );
    }
    html.push_str(&render_cell_toggle_all_button(snapshot));
    html.push_str("</div>");
    html.push_str(
        r#"<nav class="terminal-tabs" aria-label="Terminal switcher" data-testid="terminal-tabs">"#,
    );
    for terminal in &snapshot.terminals {
        html.push_str(&terminal_tab_html(terminal, observer));
    }
    html.push_str("</nav>");
    for terminal in &snapshot.terminals {
        html.push_str(&render_terminal_article(terminal, observer));
    }
    html.push_str("</section>");
    html.push_str(&render_replay_journal(snapshot, observer));
    html
}

fn render_terminals_view(snapshot: &Snapshot, selected: Option<&str>) -> String {
    let observer = ViewerMode::from(observer_active(snapshot));
    let mut html = String::from(
        r#"<section class="workspace-view terminals-workspace" data-testid="terminals-view">"#,
    );
    html.push_str(
        r#"<header class="view-head"><div class="view-heading"><h2>Terminals</h2><p>Each terminal the agent created has its own tab. Select one to inspect its runs, tools and transcript.</p></div>"#,
    );
    if observer.is_observer() {
        html.push_str(
            r#"<span class="observer-badge" data-testid="observer-badge">Read-only observer</span>"#,
        );
    }
    html.push_str(&render_cell_toggle_all_button(snapshot));
    html.push_str("</header>");
    if snapshot.terminals.is_empty() {
        html.push_str(
            r#"<p class="empty-state" data-testid="terminals-empty">No terminals recorded for this session. REPL cells appear in the Conversation transcript.</p></section>"#,
        );
        return html;
    }
    let terminals = ordered_terminals(snapshot);
    let selected_index = selected
        .and_then(|wanted| {
            terminals
                .iter()
                .position(|terminal| terminal.get("id").and_then(Value::as_str) == Some(wanted))
        })
        .unwrap_or(0);
    let selected_terminal = terminals[selected_index];
    let selected_id = selected_terminal
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("main");
    html.push_str(
        r#"<div class="terminal-workspace-tabs" role="tablist" aria-label="Select terminal" data-testid="terminal-tabs">"#,
    );
    for (index, terminal) in terminals.iter().enumerate() {
        let id = terminal.get("id").and_then(Value::as_str).unwrap_or("main");
        let safe_id = escape_html(id);
        let state = terminal
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("idle");
        let safe_state = escape_html(state);
        let purpose = escape_html(
            terminal
                .get("purpose")
                .and_then(Value::as_str)
                .unwrap_or("python terminal"),
        );
        let unread = terminal.get("unread").and_then(Value::as_u64).unwrap_or(0);
        let active = index == selected_index;
        let unread_html = if unread > 0 {
            format!(r#"<span class="terminal-tab-unread">{unread}</span>"#)
        } else {
            String::new()
        };
        let _ = write!(
            html,
            r#"<button class="terminal-tab terminal-tab-{safe_state}{active}" role="tab" aria-selected="{selected}" data-act="terminal-select:{safe_id}" data-testid="terminal-tab-{safe_id}"><span class="terminal-dot"></span><span class="terminal-tab-id">{safe_id}</span><span class="terminal-tab-purpose">{purpose}</span><span class="terminal-tab-state">{safe_state}</span>{unread_html}</button>"#,
            active = if active { " active" } else { "" },
            selected = active,
        );
    }
    html.push_str("</div>");
    html.push_str(&render_terminal_article(selected_terminal, observer));
    let mut filtered = snapshot.clone();
    filtered
        .terminals
        .retain(|terminal| terminal.get("id").and_then(Value::as_str) == Some(selected_id));
    html.push_str(&render_replay_journal(&filtered, observer));
    html.push_str("</section>");
    html
}

fn render_workspace_head(title: &str, subtitle: &str, extra: &str) -> String {
    format!(
        r#"<header class="view-head"><div class="view-heading"><h2>{title}</h2><p>{subtitle}</p></div>{extra}</header>"#,
        title = escape_html(title),
        subtitle = escape_html(subtitle),
        extra = extra,
    )
}

fn render_context_rounds(snapshot: &Snapshot) -> String {
    let rounds = &snapshot.context.rounds;
    let mut html = String::from(
        r#"<section class="context-rounds" data-testid="context-rounds"><div class="panel-section-label">Captured rounds</div>"#,
    );
    if rounds.is_empty() {
        html.push_str(
            r#"<p class="empty-state" data-testid="context-rounds-empty">No context rounds captured yet.</p></section>"#,
        );
        return html;
    }
    for (index, round) in rounds.iter().enumerate() {
        let turn = round.get("turn").and_then(Value::as_u64).unwrap_or(0);
        let number = round.get("round").and_then(Value::as_u64).unwrap_or(0);
        let prompt_tokens = round
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = round
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut messages = String::new();
        if let Some(items) = round.get("messages").and_then(Value::as_array) {
            for message in items {
                let role = message
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                let n = message.get("n").and_then(Value::as_u64).unwrap_or(0);
                let tokens = message
                    .get("tokens_est")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let meta = message.get("meta").and_then(Value::as_str).unwrap_or("");
                let text = message.get("text").and_then(Value::as_str).unwrap_or("");
                let meta_html = if meta.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span class=\"context-message-meta\">{}</span>",
                        escape_html(meta)
                    )
                };
                let _ = write!(
                    messages,
                    r#"<div class="context-message" data-role="{role}"><div class="context-message-head"><span class="context-role">{role}</span><span class="context-message-n">#{n}</span><span class="context-message-tokens">~{tokens} tok</span>{meta_html}</div><p>{text}</p></div>"#,
                    role = escape_html(role),
                    n = n,
                    tokens = tokens,
                    meta_html = meta_html,
                    text = escape_html(text),
                );
            }
        }
        let _ = write!(
            html,
            r#"<article class="context-round" data-testid="context-round-{index}"><header class="context-round-head"><strong>turn {turn} &middot; round {number}</strong><span class="context-round-tokens">prompt {prompt_tokens} tok &middot; completion {completion_tokens} tok</span></header>{messages}</article>"#
        );
    }
    html.push_str("</section>");
    html
}

fn render_context_view(snapshot: &Snapshot) -> String {
    let mut html =
        String::from(r#"<section class="workspace-view context-view" data-testid="context-view">"#);
    html.push_str(&render_workspace_head(
        "Context",
        "What the model sees now: window budget, retained sections, annotations and captured rounds.",
        "",
    ));
    html.push_str(&render_context_panel(snapshot));
    html.push_str(&render_context_rounds(snapshot));
    html.push_str("</section>");
    html
}

fn render_instructions_view(snapshot: &Snapshot) -> String {
    let extra = format!(
        "<span class=\"view-count\">{} fragments</span>",
        snapshot.instructions.len()
    );
    format!(
        r#"<section class="workspace-view instructions-view" data-testid="instructions-view">{}{}</section>"#,
        render_workspace_head(
            "Instructions",
            "Prompt fragments injected into this session, in precedence order.",
            &extra,
        ),
        render_instructions_panel(snapshot),
    )
}

fn render_symbols_view(snapshot: &Snapshot) -> String {
    let extra = format!(
        "<span class=\"view-count\">{} symbols</span>",
        snapshot.symbols.len()
    );
    format!(
        r#"<section class="workspace-view symbols-view" data-testid="symbols-view">{}{}</section>"#,
        render_workspace_head(
            "Symbols",
            "Annotated definitions that persist with the session across compaction.",
            &extra,
        ),
        render_symbols_panel(snapshot),
    )
}

fn subagent_text<'a>(item: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(Value::as_str))
        .unwrap_or("")
}

fn subagent_status(item: &Value) -> &str {
    let status = subagent_text(item, &["status", "state"]);
    if status.is_empty() { "unknown" } else { status }
}

fn subagent_activity(item: &Value) -> String {
    let activity = subagent_text(item, &["activity", "current_tool", "intent"]);
    if !activity.is_empty() {
        return activity.to_owned();
    }
    let tools = item
        .get("tools")
        .and_then(Value::as_array)
        .map_or_default(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        });
    if tools.is_empty() {
        String::from("waiting for activity")
    } else {
        format!("tools {tools}")
    }
}

fn subagent_tools_html(item: &Value) -> String {
    item.get("tools")
        .and_then(Value::as_array)
        .map_or_default(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .fold(String::new(), |mut html, tool| {
                    let _ = write!(
                        html,
                        "<span class=\"agent-tool\">{}</span>",
                        escape_html(tool)
                    );
                    html
                })
        })
}

fn subagent_trace_html(item: &Value, id: &str) -> String {
    let trace = item
        .get("trace")
        .and_then(Value::as_array)
        .map_or_default(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        });
    if trace.is_empty() {
        String::from("<p class=\"empty-state\">No trace captured yet.</p>")
    } else {
        format!(
            "<details class=\"subagent-trace\" open><summary>Trace</summary><pre data-testid=\"subagent-trace-{id}\">{trace}</pre></details>",
            id = escape_html(id),
            trace = escape_html(&trace),
        )
    }
}

fn subagent_detail_meta(label: &str, value: &str) -> String {
    if value.is_empty() {
        String::new()
    } else {
        format!("<div><dt>{label}</dt><dd>{}</dd></div>", escape_html(value))
    }
}

fn render_subagent_inspector(item: Option<&Value>) -> String {
    let Some(item) = item else {
        return r#"<aside class="agent-inspector" data-testid="subagent-inspector" aria-label="Selected subagent"><p class="empty-state">No subagent selected.</p></aside>"#.to_owned();
    };
    let id = subagent_text(item, &["id"]);
    let task = subagent_text(item, &["task"]);
    let status = subagent_status(item);
    let role = subagent_text(item, &["role", "name"]);
    let model = subagent_text(item, &["model"]);
    let effort = subagent_text(item, &["effort"]);
    let finding = subagent_text(item, &["finding", "summary", "result"]);
    let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
    let cost = subagent_text(item, &["cost", "cost_label"]);
    let elapsed = subagent_text(item, &["elapsed", "duration"]);
    let read_only = item
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tools = subagent_tools_html(item);
    let trace_html = subagent_trace_html(item, id);
    let finding_html = if finding.is_empty() {
        String::from("<p class=\"empty-state\">No finding returned yet.</p>")
    } else {
        format!("<p>{}</p>", escape_html(finding))
    };
    let cost_meta = subagent_detail_meta("cost", cost);
    let elapsed_meta = subagent_detail_meta("elapsed", elapsed);
    format!(
        r#"<aside class="agent-inspector" data-testid="subagent-inspector" aria-label="Selected subagent">
<header class="agent-inspector-head"><div><span class="agent-inspector-id">{id}</span><h3>{task}</h3></div><span class="agent-chip agent-chip-{status_class}">{status}</span></header>
<dl class="agent-detail-grid">
<div><dt>role</dt><dd>{role}</dd></div>
<div><dt>model</dt><dd>{model}</dd></div>
<div><dt>effort</dt><dd>{effort}</dd></div>
<div><dt>tokens</dt><dd>{tokens}</dd></div>
{elapsed_meta}{cost_meta}
<div><dt>access</dt><dd>{access}</dd></div>
</dl>
<div class="agent-tools">{tools}</div>
<section class="agent-finding"><span class="panel-section-label">Latest finding</span>{finding_html}</section>
{trace_html}
</aside>"#,
        id = escape_html(if id.is_empty() { "subagent" } else { id }),
        task = escape_html(if task.is_empty() {
            "(no task recorded)"
        } else {
            task
        }),
        status = escape_html(status),
        status_class = escape_html(status),
        role = escape_html(if role.is_empty() { "implementer" } else { role }),
        model = escape_html(if model.is_empty() { "-" } else { model }),
        effort = escape_html(if effort.is_empty() { "-" } else { effort }),
        tokens = tokens,
        elapsed_meta = elapsed_meta,
        cost_meta = cost_meta,
        access = if read_only { "read-only" } else { "read-write" },
        tools = if tools.is_empty() {
            String::from("<span class=\"agent-tool agent-tool-empty\">no tools yet</span>")
        } else {
            tools
        },
        finding_html = finding_html,
        trace_html = trace_html,
    )
}

fn subagent_matches_filter(item: &Value, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {}",
        subagent_text(item, &["id"]),
        subagent_text(item, &["task"]),
        subagent_text(item, &["model"]),
        subagent_text(item, &["role", "name"]),
        subagent_status(item),
        subagent_text(item, &["finding", "summary", "result"]),
    )
    .to_lowercase();
    haystack.contains(needle)
}

fn subagent_summary_counts(snapshot: &Snapshot) -> (usize, usize, usize, u64) {
    let running = snapshot
        .subagents
        .iter()
        .filter(|item| matches!(subagent_status(item), "running" | "streaming" | "queued"))
        .count();
    let complete = snapshot
        .subagents
        .iter()
        .filter(|item| {
            matches!(
                subagent_status(item),
                "complete" | "done" | "ok" | "succeeded"
            )
        })
        .count();
    let errors = snapshot
        .subagents
        .iter()
        .filter(|item| {
            matches!(
                subagent_status(item),
                "error" | "failed" | "stopped" | "aborted"
            )
        })
        .count();
    let total_tokens: u64 = snapshot
        .subagents
        .iter()
        .filter_map(|item| item.get("tokens").and_then(Value::as_u64))
        .sum();
    (running, complete, errors, total_tokens)
}

fn subagent_roster_html(visible: &[&Value], selected: Option<&Value>) -> String {
    let mut roster = String::new();
    for item in visible {
        let id = subagent_text(item, &["id"]);
        let task = subagent_text(item, &["task"]);
        let status = subagent_status(item);
        let role = subagent_text(item, &["role", "name"]);
        let model = subagent_text(item, &["model"]);
        let effort = subagent_text(item, &["effort"]);
        let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let activity = subagent_activity(item);
        let is_selected = selected.is_some_and(|chosen| subagent_text(chosen, &["id"]) == id);
        let _ = write!(
            roster,
            r#"<button type="button" role="option" aria-selected="{aria}" class="subagent-row agent-row{active}" data-act="subagent-select:{id}" data-testid="subagent-row-{id}" data-status="{status}"><span class="agent-row-head"><span class="agent-dot agent-dot-{status}"></span><span class="agent-row-name">{name}</span><span class="agent-chip agent-chip-{status}">{status}</span></span><span class="agent-row-task">{task}</span><span class="agent-row-activity">{activity}</span><span class="agent-row-meta">{model} &middot; {effort} &middot; {tokens} tok</span></button>"#,
            aria = is_selected,
            active = if is_selected { " selected" } else { "" },
            id = escape_html(id),
            status = escape_html(status),
            name = escape_html(if role.is_empty() { id } else { role }),
            task = escape_html(if task.is_empty() { "(no task)" } else { task }),
            activity = escape_html(&activity),
            model = escape_html(if model.is_empty() { "-" } else { model }),
            effort = escape_html(if effort.is_empty() { "-" } else { effort }),
            tokens = tokens,
        );
    }
    if roster.is_empty() {
        roster.push_str(
            "<p class=\"empty-state agent-empty\" data-testid=\"subagent-empty\">No subagents match.</p>",
        );
    }
    roster
}

fn subagent_activity_html(visible: &[&Value]) -> String {
    let mut activity_log = String::new();
    for item in visible {
        let id = subagent_text(item, &["id"]);
        let task = subagent_text(item, &["task"]);
        let status = subagent_status(item);
        let finding = subagent_text(item, &["finding", "summary", "result"]);
        let detail = if finding.is_empty() {
            subagent_activity(item)
        } else {
            finding.to_owned()
        };
        let _ = write!(
            activity_log,
            r#"<div class="agent-activity-row" data-testid="agent-activity-{id}"><span class="agent-dot agent-dot-{status}"></span><span class="agent-activity-name">{name}</span><span class="agent-chip agent-chip-{status}">{status}</span><span class="agent-activity-text">{detail}</span></div>"#,
            id = escape_html(id),
            status = escape_html(status),
            name = escape_html(if task.is_empty() { id } else { task }),
            detail = escape_html(&detail),
        );
    }
    if activity_log.is_empty() {
        activity_log.push_str("<p class=\"empty-state\">No activity yet.</p>");
    }
    activity_log
}

fn subagent_workflows_html(snapshot: &Snapshot) -> String {
    let mut workflows = String::new();
    if let Some(items) = snapshot
        .delegation
        .get("workflows")
        .and_then(Value::as_array)
    {
        for run in items.iter().rev().take(6) {
            let id = run.get("id").and_then(Value::as_str).unwrap_or("");
            let name = run.get("template").and_then(Value::as_str).unwrap_or("");
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            let verified = run
                .get("verified")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let artifacts = run
                .get("artifacts")
                .and_then(Value::as_array)
                .map_or_default(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("path").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                });
            let _ = write!(
                workflows,
                "<div class=\"workflow-row\" data-testid=\"workflow-run-{id}\"><strong>Workflow {}</strong><span class=\"graph-kind\">{}</span><div class=\"event-detail\">{} &middot; verified {} &middot; {}</div></div>",
                escape_html(name),
                escape_html(status),
                escape_html(id),
                if verified { "yes" } else { "no" },
                escape_html(&artifacts),
            );
        }
    }
    if workflows.is_empty() {
        String::new()
    } else {
        format!(
            "<section class=\"agent-workflows\" data-testid=\"agent-workflows\"><p class=\"panel-section-label\">Workflows</p>{workflows}</section>"
        )
    }
}

fn render_subagents_view(snapshot: &Snapshot) -> String {
    let filter = with_app(|app| app.subagent_filter.clone());
    let selected_id = with_app(|app| app.subagent_selected.clone());
    let needle = filter.trim().to_lowercase();
    let visible: Vec<&Value> = snapshot
        .subagents
        .iter()
        .filter(|item| subagent_matches_filter(item, &needle))
        .collect();
    let selected = selected_id
        .as_deref()
        .and_then(|id| {
            visible
                .iter()
                .copied()
                .find(|item| subagent_text(item, &["id"]) == id)
        })
        .or_else(|| visible.first().copied());
    let (running, complete, errors, total_tokens) = subagent_summary_counts(snapshot);
    let roster = subagent_roster_html(&visible, selected);
    let activity_log = subagent_activity_html(&visible);
    let workflows_html = subagent_workflows_html(snapshot);
    let extra = format!(
        "<div class=\"view-actions\"><span class=\"view-count\">{} runs</span><button type=\"button\" class=\"mini-button\" data-act=\"view:debug\" data-testid=\"agent-hub-debug\">Debug raw</button></div>",
        snapshot.subagents.len()
    );
    format!(
        r#"<section class="workspace-view subagents-view agent-hub-view" data-testid="subagents-view">{head}
<div class="agent-hub" data-testid="agent-hub">
<div class="agent-hub-bar">
<div class="agent-hub-summary" data-testid="agent-hub-summary"><span class="hub-stat hub-stat-live"><span class="agent-dot agent-dot-running"></span>{running} live</span><span class="hub-stat">{complete} done</span><span class="hub-stat">{errors} failed</span><span class="hub-stat">{tokens} tokens</span></div>
<label class="sr-only" for="subagent-filter">Filter subagents</label><input id="subagent-filter" class="hub-search" data-testid="subagent-filter" type="search" placeholder="Filter agents or activity" autocomplete="off" value="{filter}" />
</div>
<div class="agent-hub-grid">
<div class="agent-roster" data-testid="subagent-roster" role="listbox" aria-label="Subagent roster">{roster}</div>
{inspector}
</div>
<section class="agent-activity" data-testid="agent-activity-log" aria-label="Activity log"><p class="panel-section-label">Activity</p>{activity_log}</section>
{workflows_html}
</div>
</section>"#,
        head = render_workspace_head(
            "Agent Hub",
            "Live subagent roster, focused inspector and activity log. Select an agent to inspect its state, tools, finding and trace.",
            &extra,
        ),
        running = running,
        complete = complete,
        errors = errors,
        tokens = compact_tokens_label(total_tokens),
        filter = escape_html(&filter),
        roster = roster,
        inspector = render_subagent_inspector(selected),
        activity_log = activity_log,
        workflows_html = workflows_html,
    )
}

fn render_debug_view(snapshot: &Snapshot) -> String {
    let raw = json!({
        "session": {
            "id": snapshot.session.id,
            "title": snapshot.session.title,
            "branch": snapshot.session.branch,
            "model": snapshot.session.model,
            "status": snapshot.session.status,
            "effort": snapshot.session.effort,
        },
        "status": snapshot.status,
        "style": snapshot.style,
        "theme": snapshot.theme,
        "run": {
            "model": snapshot.run.model,
            "turns": snapshot.run.turns,
            "events": snapshot.run.events.iter().map(|event| json!({"label": event.label, "detail": event.detail})).collect::<Vec<_>>(),
        },
        "context": {
            "used": snapshot.context.used,
            "window": snapshot.context.window,
            "percent": snapshot.context.percent,
            "sections": snapshot.context.sections.iter().map(|section| json!({"label": section.label, "tokens": section.tokens})).collect::<Vec<_>>(),
            "rounds": snapshot.context.rounds,
        },
        "effort": {
            "level": snapshot.effort.level,
            "model": snapshot.effort.model,
            "offered": snapshot.effort.offered,
        },
        "terminals": snapshot.terminals,
        "repl": {
            "count": snapshot.repl.count,
            "annotations": snapshot.repl.annotations.iter().map(|annotation| json!({"name": annotation.name, "state": annotation.state, "summary": annotation.summary})).collect::<Vec<_>>(),
        },
    });
    let pretty = serde_json::to_string_pretty(&raw).unwrap_or_default();
    let capped = sanitize_display_text(&pretty, 32_768);
    let body = format!(
        r#"<pre class="debug-raw" data-testid="debug-raw">{}</pre>"#,
        escape_html(&capped)
    );
    format!(
        r#"<section class="workspace-view debug-view" data-testid="debug-view">{}{}</section>"#,
        render_workspace_head(
            "Debug raw",
            "Low-level session snapshot fields for diagnostics; not a task view.",
            "<span class=\"view-count\">read-only</span>",
        ),
        body,
    )
}

fn block_cell_summary(block: &Block) -> String {
    let mut parts = Vec::new();
    let stdout_lines = block.stdout.trim_end().lines().count();
    if stdout_lines > 0 {
        parts.push(format!(
            "{stdout_lines} stdout {}",
            if stdout_lines == 1 { "line" } else { "lines" }
        ));
    }
    if !block.result.trim().is_empty() {
        parts.push(String::from("result"));
    }
    if !block.traceback.trim().is_empty() {
        parts.push(String::from("traceback"));
    }
    if !block.annotations.is_empty() {
        parts.push(format!(
            "{} {}",
            block.annotations.len(),
            if block.annotations.len() == 1 {
                "annotation"
            } else {
                "annotations"
            }
        ));
    }
    parts.join(" · ")
}

fn block_live_tail(block: &Block) -> String {
    let lines: Vec<&str> = block
        .stdout
        .trim_end()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(3);
    lines[start..].join("\n")
}

fn render_cell_body(block: &Block, n: usize, expanded: DisclosureState) -> String {
    if expanded.is_expanded() {
        let code = if block.code.is_empty() {
            String::new()
        } else {
            format!(
                r#"<pre class="cell-code" data-testid="cell-code-{n}">{}</pre>"#,
                highlight_code_html(&block.code, "python")
            )
        };
        let stdout = if block.stdout.is_empty() {
            String::new()
        } else {
            format!(
                r#"<pre class="cell-output" data-testid="cell-output-{n}">{}</pre>"#,
                escape_html(&block.stdout)
            )
        };
        let result = if block.result.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div class="cell-result" data-testid="cell-result-{n}">{}</div>"#,
                escape_html(&block.result)
            )
        };
        let annotations = if block.annotations.is_empty() {
            String::new()
        } else {
            format!(
                r#"<div class="cell-annotations">{}</div>"#,
                block
                    .annotations
                    .iter()
                    .fold(String::new(), |mut html, annotation| {
                        let _ = write!(
                            html,
                            r#"<span class="annotation-chip">{}</span>"#,
                            escape_html(annotation)
                        );
                        html
                    })
            )
        };
        let traceback = if block.traceback.is_empty() {
            String::new()
        } else {
            format!(
                r#"<pre class="traceback" data-testid="traceback-{n}">{}</pre>"#,
                escape_html(&block.traceback)
            )
        };
        format!(
            r#"<div class="cell-body" id="cell-body-{n}" data-testid="cell-body-{n}">{code}{stdout}{result}{annotations}{traceback}</div>"#
        )
    } else if block.state == "running" && !block.stdout.trim().is_empty() {
        format!(
            r#"<pre class="cell-live-tail" data-testid="cell-tail-{n}">{}</pre>"#,
            escape_html(&block_live_tail(block))
        )
    } else {
        String::new()
    }
}

fn render_cell(block: &Block) -> String {
    let state_label = match block.state.as_str() {
        "error" => "Failed",
        "cancelled" => "Cancelled",
        "running" => "Running",
        _ => "Done",
    };
    let state_class = match block.state.as_str() {
        "error" => "error",
        "cancelled" => "cancelled",
        "running" => "running",
        _ => "ok",
    };
    let n = block.n;
    let key = block_cell_key(block);
    let default_open = block.state == "error";
    let expanded = cell_is_expanded(&key, CellDefault::from(default_open));
    let summary = block_cell_summary(block);
    let has_body = !block.code.is_empty()
        || !block.stdout.is_empty()
        || !block.result.is_empty()
        || !block.traceback.is_empty()
        || !block.annotations.is_empty();
    let rerun = if block.state == "ok" {
        format!(
            r#"<button class="mini-button" data-act="rerun:{}" data-testid="cell-rerun-{}">Rerun</button>"#,
            block.n, block.n
        )
    } else {
        String::new()
    };
    let rerun_label = block.rerun_of.map_or_else(String::new, |index| {
        format!(r#"<span class="rerun-label">rerun of cell {index}</span>"#)
    });
    let marker = if expanded { "▾" } else { "▸" };
    let summary_html = if summary.is_empty() {
        String::new()
    } else {
        format!(
            r#"<span class="cell-summary">{}</span>"#,
            escape_html(&summary)
        )
    };
    let head_meta = format!(
        r#"<span class="cell-state">{state_label}</span><span class="cell-number">cell {n}</span>{summary_html}"#
    );
    let toggle = if has_body {
        format!(
            r#"<button class="cell-toggle" type="button" data-act="cell:toggle:{key}" data-testid="cell-toggle-{n}" aria-expanded="{expanded}" aria-controls="cell-body-{n}"><span class="cell-chevron" aria-hidden="true">{marker}</span>{head_meta}</button>"#,
            key = escape_html(&key),
            expanded = expanded,
            n = n,
            marker = marker,
            head_meta = head_meta,
        )
    } else {
        format!(
            r#"<span class="cell-toggle static"><span class="cell-chevron" aria-hidden="true">{marker}</span>{head_meta}</span>"#,
        )
    };
    let body = render_cell_body(block, n, DisclosureState::from(expanded));
    format!(
        r#"<article class="block cell cell-{state_class}{collapsed}" data-testid="cell-{n}" data-cell-key="{key}" aria-label="REPL cell {n}, {state_label}">
<div class="cell-head">{toggle}{rerun_label}<span class="cell-spacer"></span>{rerun}</div>
{body}
</article>"#,
        n = block.n,
        key = escape_html(&key),
        state_class = state_class,
        state_label = state_label,
        collapsed = if expanded { "" } else { " cell-collapsed" },
        toggle = toggle,
        rerun_label = rerun_label,
        rerun = rerun,
        body = body,
    )
}

fn render_permission(block: &Block) -> String {
    if block.action == "operator.ask" {
        return render_question(block);
    }
    if block.state != "pending" {
        return String::new();
    }
    let pending = true;
    let state_label = "Permission pending";
    let status = String::new();
    let actions = if pending {
        format!(
            r#"<div class="permission-actions"><button class="button deny-button" data-act="permission:deny:{id}" data-testid="permission-deny-{id}">Deny</button><button class="button approve-button" data-act="permission:once:{id}" data-testid="permission-approve-{id}">Approve once</button><button class="button approve-button" data-act="permission:session:{id}" data-testid="permission-session-{id}">Allow session</button><button class="button approve-button" data-act="permission:workspace:{id}" data-testid="permission-workspace-{id}">Allow workspace</button><button class="button approve-button" data-act="permission:global:{id}" data-testid="permission-global-{id}">Allow global</button></div>"#,
            id = escape_html(&block.id)
        )
    } else {
        String::new()
    };
    let provenance = [
        ("REQUESTING", &block.requesting),
        ("NEED", &block.need),
        ("PATTERN", &block.pattern),
        ("CONSEQUENCE", &block.consequence),
        ("SOURCE", &block.source_layers.join(", ")),
        ("WINNING RULE", &block.winning_rule),
        ("DEFAULT", &block.default),
    ]
    .iter()
    .filter(|(_, value)| !value.is_empty())
    .fold(String::new(), |mut provenance, (label, value)| {
        let _ = write!(
            provenance,
            "<div><span class=\"meta-label\">{label}</span><code>{}</code></div>",
            escape_html(value)
        );
        provenance
    });
    format!(
        r#"<section class="block block-permission permission-{state}" data-testid="permission-{id}" role="region" aria-label="Permission request">
<div class="permission-head"><span class="permission-dot"></span><span>{state_label}</span></div>
<h3 class="permission-title">{ask}</h3>
<div class="permission-meta"><div><span class="meta-label">ACTION</span><code>{action}</code></div><div><span class="meta-label">RESOURCE</span><code>{resource}</code></div>{provenance}</div>
{status}{actions}
</section>"#,
        id = escape_html(&block.id),
        state = escape_html(&block.state),
        state_label = state_label,
        ask = escape_html(if block.ask.is_empty() {
            "Allow this action?"
        } else {
            &block.ask
        }),
        action = escape_html(&block.action),
        resource = escape_html(&block.resource),
        provenance = provenance,
    )
}

fn render_question(block: &Block) -> String {
    let pending = block.state == "pending";
    let id = escape_html(&block.id);
    let state_label = match block.state.as_str() {
        "answered" => "Question answered",
        "declined" => "Question declined",
        "cancelled" => "Question cancelled",
        "expired" => "Question expired",
        _ => "Question pending",
    };
    let options = if block.options.is_empty() {
        String::new()
    } else {
        let mut out = format!(
            r#"<div class="question-options" role="group" aria-labelledby="question-title-{id}">"#
        );
        for (index, option) in block.options.iter().enumerate() {
            let disabled = if pending { "" } else { " disabled" };
            let _ = write!(
                out,
                r#"<button type="button" class="button question-option" data-act="askindex:{id}:{index}" data-testid="question-option-{id}-{index}"{disabled}>{}. {}</button>"#,
                index + 1,
                escape_html(option)
            );
        }
        out.push_str("</div>");
        out
    };
    let free_text = if pending && block.options.is_empty() {
        format!(
            r#"<div class="question-answer">
<label class="question-answer-label" for="question-input-{id}">Your answer</label>
<div class="question-answer-row"><input id="question-input-{id}" data-testid="question-input-{id}" type="text" autocomplete="off" placeholder="Type your answer"><button type="button" class="button approve-button" data-act="asktext:{id}" data-testid="question-send-{id}">Send</button></div>
</div>"#
        )
    } else {
        String::new()
    };
    let actions = if pending {
        format!(
            r#"<div class="question-actions"><button type="button" class="button deny-button" data-act="askdecline:{id}" data-testid="question-decline-{id}">Decline</button></div>"#
        )
    } else {
        String::new()
    };
    let hint = if pending {
        "<p class=\"question-hint\">This question stays open until you answer or decline.</p>"
    } else {
        ""
    };
    let answer = if block.answer.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="question-answer-recorded">Answer: {}</div>"#,
            escape_html(block.answer.trim())
        )
    };
    format!(
        r#"<section class="block block-question question-{state}" data-testid="question-{id}" role="region" aria-labelledby="question-title-{id}">
<div class="permission-head" role="status" aria-live="polite"><span class="permission-dot"></span><span>{state_label}</span></div>
<h3 class="question-title" id="question-title-{id}">{ask}</h3>
{hint}{options}{free_text}{answer}{actions}
</section>"#,
        state = escape_html(&block.state),
        ask = escape_html(if block.ask.is_empty() {
            "The agent asked a question."
        } else {
            &block.ask
        }),
    )
}

fn render_inspector(snapshot: &Snapshot, tab: &str) -> String {
    let tabs = [
        ("context", "Context"),
        ("repl", "REPL"),
        ("run", "Run"),
        ("goal", "Goal"),
        ("graph", "Graph"),
        ("plugins", "Plugins"),
        ("automations", "Automations"),
        ("notifications", "Notifications"),
        ("background", "Background"),
        ("instructions", "Instructions"),
        ("symbols", "Symbols"),
        ("subagents", "Subagents"),
    ];
    let tab_html = tabs.iter().fold(String::new(), |mut html, (id, label)| {
        let selected = if *id == tab { "active" } else { "" };
        let _ = write!(html, "<button class=\"inspector-tab {selected}\" role=\"tab\" aria-selected=\"{selected_bool}\" data-act=\"tab:{id}\" data-testid=\"inspector-tab-{id}\">{label}</button>", selected_bool = *id == tab);
        html
    });
    let panel = match tab {
        "repl" => render_repl_panel(snapshot),
        "run" => render_run_panel(snapshot),
        "goal" => render_goal_panel(snapshot),
        "graph" => render_graph_panel(snapshot),
        "plugins" => render_plugins_panel(snapshot),
        "automations" => render_automations_panel(snapshot),
        "notifications" => render_notifications_panel(snapshot),
        "background" => render_background_panel(snapshot),
        "instructions" => render_instructions_panel(snapshot),
        "symbols" => render_symbols_panel(snapshot),
        "subagents" => render_subagents_panel(snapshot),
        _ => render_context_panel(snapshot),
    };
    format!(
        r#"<aside class="inspector" role="complementary" aria-label="Session inspector" data-testid="inspector">
<div class="inspector-head"><div class="inspector-tabs" role="tablist" aria-label="Inspector sections">{tab_html}</div><button class="icon-button close-inspector" data-act="close-inspector" data-testid="inspector-close" aria-label="Close inspector">&times;</button></div>
<div class="inspector-panel" role="tabpanel">{panel}</div>
</aside>"#
    )
}

fn render_goal_panel(snapshot: &Snapshot) -> String {
    let (objective, evidence, tokens, turns) = with_app(|app| {
        (
            app.goal_objective.clone(),
            app.goal_evidence.clone(),
            app.goal_tokens.clone(),
            app.goal_turns.clone(),
        )
    });
    let goal = &snapshot.goal;
    let summary = if goal.is_object() {
        let goal_objective = goal.get("objective").and_then(Value::as_str).unwrap_or("");
        let status = goal
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active");
        let tokens_used = goal.get("tokens_used").and_then(Value::as_u64).unwrap_or(0);
        let token_budget = goal
            .get("token_budget")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let turns_used = goal.get("turns_used").and_then(Value::as_u64).unwrap_or(0);
        let turn_budget = goal.get("turn_budget").and_then(Value::as_u64).unwrap_or(0);
        let evidence_text = goal.get("evidence").and_then(Value::as_str).unwrap_or("");
        format!(
            r#"<div class="goal-summary" data-testid="goal-summary"><div class="goal-objective">{objective}</div><div class="goal-meta"><span class="goal-status" data-testid="goal-status">{status}</span><span>tokens {tokens_used} / {token_budget}</span><span>turns {turns_used} / {turn_budget}</span></div>{evidence}</div>"#,
            objective = escape_html(goal_objective),
            status = escape_html(status),
            evidence = if evidence_text.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"goal-evidence\">Evidence: {}</div>",
                    escape_html(evidence_text)
                )
            },
        )
    } else {
        String::from(
            "<p class=\"empty-state\" data-testid=\"goal-empty\">No goal set for this session.</p>",
        )
    };
    format!(
        r#"<div class="goal-panel" data-testid="goal-panel">{summary}<div class="panel-section-label">Set goal</div><label class="field-label" for="goal-objective-input">Objective</label><input id="goal-objective-input" class="dialog-input" data-testid="goal-objective-input" value="{objective}" placeholder="What should the agent finish?" /><div class="goal-budgets"><label class="field-label" for="goal-tokens-input">Token budget <input id="goal-tokens-input" class="dialog-input" data-testid="goal-tokens-input" value="{tokens}" inputmode="numeric" placeholder="2000000" /></label><label class="field-label" for="goal-turns-input">Turn budget <input id="goal-turns-input" class="dialog-input" data-testid="goal-turns-input" value="{turns}" inputmode="numeric" placeholder="24" /></label></div><div class="dialog-actions goal-actions"><button class="button approve-button" data-act="goal-set" data-testid="goal-set">Set goal</button><button class="button" data-act="goal-pause" data-testid="goal-pause">Pause</button><button class="button" data-act="goal-resume" data-testid="goal-resume">Resume</button><button class="button deny-button" data-act="goal-clear" data-testid="goal-clear">Clear</button></div><div class="panel-section-label">Complete goal</div><label class="field-label" for="goal-evidence-input">Evidence</label><input id="goal-evidence-input" class="dialog-input" data-testid="goal-evidence-input" value="{evidence}" placeholder="Proof that the objective is done" /><div class="dialog-actions"><button class="button approve-button" data-act="goal-complete" data-testid="goal-complete">Mark complete</button></div></div>"#,
        objective = escape_html(&objective),
        evidence = escape_html(&evidence),
        tokens = escape_html(&tokens),
        turns = escape_html(&turns),
    )
}

fn render_graph_panel(snapshot: &Snapshot) -> String {
    let filter = with_app(|app| app.graph_filter.clone());
    let filter_lower = filter.trim().to_lowercase();
    let graph = &snapshot.graph;
    let nodes = graph
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let edges = graph
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let matches = |value: &Value, fields: &[&str]| -> bool {
        if filter_lower.is_empty() {
            return true;
        }
        fields.iter().any(|field| {
            value
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|text| text.to_lowercase().contains(&filter_lower))
        })
    };
    let visible_nodes: Vec<&Value> = nodes
        .iter()
        .filter(|node| matches(node, &["id", "kind", "label", "path", "detail"]))
        .collect();
    let visible_edges: Vec<&Value> = edges
        .iter()
        .filter(|edge| matches(edge, &["from", "to", "kind"]))
        .collect();
    let mut node_html = String::new();
    for node in &visible_nodes {
        let id = node.get("id").and_then(Value::as_str).unwrap_or("");
        let _ = write!(
            node_html,
            r#"<div class="graph-node" data-testid="graph-node-{id}"><strong>{label}</strong><span class="graph-kind">{kind}</span><div class="event-detail">{path}:{line} &middot; {detail}</div></div>"#,
            id = escape_html(id),
            label = escape_html(node.get("label").and_then(Value::as_str).unwrap_or(id)),
            kind = escape_html(node.get("kind").and_then(Value::as_str).unwrap_or("node")),
            path = escape_html(node.get("path").and_then(Value::as_str).unwrap_or("")),
            line = node.get("line").and_then(Value::as_u64).unwrap_or(0),
            detail = escape_html(node.get("detail").and_then(Value::as_str).unwrap_or("")),
        );
    }
    let mut edge_html = String::new();
    for edge in &visible_edges {
        let from = edge.get("from").and_then(Value::as_str).unwrap_or("");
        let to = edge.get("to").and_then(Value::as_str).unwrap_or("");
        let _ = write!(
            edge_html,
            r#"<div class="graph-edge" data-testid="graph-edge-{from}-{to}"><code>{from}</code> &rarr; <code>{to}</code><span class="graph-kind">{kind}</span></div>"#,
            from = escape_html(from),
            to = escape_html(to),
            kind = escape_html(edge.get("kind").and_then(Value::as_str).unwrap_or("edge")),
        );
    }
    if nodes.is_empty() {
        node_html.push_str("<p class=\"empty-state\" data-testid=\"graph-empty\">No graph index data is available for this session.</p>");
    } else if visible_nodes.is_empty() {
        node_html.push_str("<p class=\"empty-state\" data-testid=\"graph-no-match\">No graph nodes match this filter.</p>");
    }
    format!(
        r#"<div class="graph-panel" data-testid="graph-panel"><label class="sr-only" for="graph-filter">Filter graph nodes</label><input id="graph-filter" class="dialog-input" data-testid="graph-filter" value="{filter}" placeholder="Filter nodes and edges..." /><div class="graph-count" role="status" data-testid="graph-count">{visible_nodes} / {total_nodes} nodes &middot; {visible_edges} / {total_edges} edges</div><div class="panel-section-label">Nodes</div>{node_html}<div class="panel-section-label">Edges</div>{edge_html}</div>"#,
        filter = escape_html(&filter),
        visible_nodes = visible_nodes.len(),
        total_nodes = nodes.len(),
        visible_edges = visible_edges.len(),
        total_edges = edges.len(),
    )
}

fn notification_rules_html(rules: &[Value]) -> String {
    let mut html = String::new();
    if rules.is_empty() {
        html.push_str("<p class=\"event-detail\">No notification rules configured.</p>");
    }
    for rule in rules {
        let id = rule.get("id").and_then(Value::as_str).unwrap_or("");
        let channel = rule.get("channel").and_then(Value::as_str).unwrap_or("");
        let events = rule
            .get("events")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            });
        let redaction = rule
            .get("redaction")
            .and_then(Value::as_str)
            .unwrap_or("strict");
        let _ = write!(
            html,
            "<div class=\"notification-rule\"><strong>{}</strong><div class=\"event-detail\">{} · channel {} · {} · redaction {}</div></div>",
            escape_html(id),
            escape_html(&events),
            escape_html(channel),
            if rule.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                "enabled"
            } else {
                "disabled"
            },
            escape_html(redaction)
        );
    }
    html
}

fn notification_audit_html(audit: &[Value]) -> String {
    let mut html = String::new();
    if !audit.is_empty() {
        html.push_str("<div class=\"panel-section-label\">Recent delivery audit</div>");
        for entry in audit.iter().rev().take(6) {
            let rule = entry.get("rule").and_then(Value::as_str).unwrap_or("");
            let outcome = entry.get("outcome").and_then(Value::as_str).unwrap_or("");
            let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
            let _ = write!(
                html,
                "<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>{}</strong> {}</div><div class=\"event-detail\">{}</div></div>",
                escape_html(rule),
                escape_html(outcome),
                escape_html(reason)
            );
        }
    }
    html
}

fn render_notifications_panel(snapshot: &Snapshot) -> String {
    let config = &snapshot.notifications;
    let enabled = config
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let channels = config
        .get("channels")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    let rules = config
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let audit = config
        .get("audit")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let quiet = config.get("quiet_hours").and_then(|hours| {
        let start = hours.get("start_hour").and_then(Value::as_u64)?;
        let end = hours.get("end_hour").and_then(Value::as_u64)?;
        Some(format!("UTC {start:02}:00-{end:02}:00"))
    });
    let mut html =
        String::from("<div class=\"notifications-panel\" data-testid=\"notifications-panel\">");
    let _ = write!(
        html,
        "<div class=\"panel-section-label\">Notifications <span data-testid=\"notification-status\">{}</span></div>",
        if enabled {
            "enabled"
        } else {
            "disabled (opt-in)"
        }
    );
    let _ = write!(
        html,
        "<div class=\"notification-actions\"><button class=\"mini-button\" data-act=\"notify-toggle\" data-testid=\"notification-toggle\">{}</button><button class=\"mini-button\" data-act=\"notify-test\" data-testid=\"notification-test\">Send test</button>{}</div>",
        if enabled { "Disable" } else { "Enable" },
        if quiet.is_some() {
            "<button class=\"mini-button\" data-act=\"notify-clear-quiet\" data-testid=\"notification-clear-quiet\">Clear quiet hours</button>"
        } else {
            ""
        }
    );
    let _ = write!(
        html,
        "<div class=\"event-detail\" data-testid=\"notifications-summary\">{channels} channels · {} rules{}</div>",
        rules.len(),
        quiet
            .as_ref()
            .map_or_else(String::new, |window| format!(" · quiet {window}"))
    );
    if let Some(error) = config.get("last_error").and_then(Value::as_str) {
        let _ = write!(
            html,
            "<div class=\"event-detail\" data-testid=\"notification-error\">{}</div>",
            escape_html(error)
        );
    }
    html.push_str(&notification_rules_html(&rules));
    html.push_str(&notification_audit_html(&audit));
    html.push_str("</div>");
    html
}

fn render_background_panel(snapshot: &Snapshot) -> String {
    let background = &snapshot.background;
    let tasks = background
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let limits = background.get("limits").cloned().unwrap_or(Value::Null);
    let diff = with_app(|app| app.background_diff.clone());
    let mut html =
        String::from("<div class=\"background-panel\" data-testid=\"background-panel\">");
    let _ = write!(
        html,
        "<div class=\"panel-section-label\">Background work · {} tasks · lanes {}</div>",
        tasks.len(),
        limits
            .get("max_concurrency")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    );
    html.push_str(
        "<div class=\"notification-actions\"><button class=\"mini-button\" data-act=\"background-refresh\" data-testid=\"background-refresh\">Refresh</button><button class=\"mini-button\" data-act=\"background-start-demo\" data-testid=\"background-start\">Start demo task</button></div>",
    );
    if tasks.is_empty() {
        html.push_str("<p class=\"event-detail\">No background tasks recorded.</p>");
    }
    for task in tasks {
        let id = task.get("id").and_then(Value::as_str).unwrap_or("");
        let title = task.get("title").and_then(Value::as_str).unwrap_or(id);
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let reason = task.get("reason").and_then(Value::as_str).unwrap_or("");
        let worktree = task.get("worktree").and_then(Value::as_str).unwrap_or("");
        let cleaned = task
            .get("cleaned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active = matches!(status, "queued" | "running" | "paused");
        let mut controls = String::new();
        if status == "running" {
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-pause:{id}\" data-testid=\"background-pause-{id}\">Pause</button>"
            );
        }
        if status == "paused" {
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-resume:{id}\" data-testid=\"background-resume-{id}\">Resume</button>"
            );
        }
        if active {
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-cancel:{id}\" data-testid=\"background-cancel-{id}\">Cancel</button>"
            );
        }
        if !cleaned {
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-diff:{id}\" data-testid=\"background-diff-{id}\">Review diff</button>"
            );
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-fork:{id}\" data-testid=\"background-fork-{id}\">Fork</button>"
            );
        }
        if !active && !cleaned {
            let _ = write!(
                controls,
                "<button class=\"mini-button\" data-act=\"background-cleanup:{id}\" data-testid=\"background-cleanup-{id}\">Cleanup</button>"
            );
        }
        let _ = write!(
            html,
            "<div class=\"background-row\" data-testid=\"background-task-{id}\"><div><strong>{}</strong> <span data-testid=\"background-status-{id}\">{}</span></div><div class=\"event-detail\">{} · {} · {}{}</div><div class=\"notification-actions\">{}</div></div>",
            escape_html(title),
            escape_html(status),
            escape_html(id),
            escape_html(reason),
            escape_html(worktree),
            if cleaned { " · cleaned" } else { "" },
            controls
        );
    }
    if let Some(diff) = diff {
        let formatted = serde_json::to_string_pretty(&diff).unwrap_or_default();
        let _ = write!(
            html,
            "<div class=\"panel-section-label\">Diff review</div><pre class=\"background-diff\" data-testid=\"background-diff\">{}</pre>",
            escape_html(&formatted)
        );
    }
    html.push_str("</div>");
    html
}

fn render_instructions_panel(snapshot: &Snapshot) -> String {
    let mut html = String::from(
        "<div class=\"instructions-panel\" data-testid=\"instructions-panel\"><div class=\"panel-section-label\">Injected prompt fragments</div>",
    );
    if snapshot.instructions.is_empty() {
        html.push_str(
            "<p class=\"empty-state\">No instruction fragments recorded for this session.</p>",
        );
    }
    for item in &snapshot.instructions {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("fragment");
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("instruction");
        let source = item.get("source").and_then(Value::as_str).unwrap_or("");
        let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let preview = item
            .get("preview")
            .or_else(|| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let _ = write!(
            html,
            r#"<div class="instruction-row"><strong>{name}</strong><span class="graph-kind">{kind}</span><div class="event-detail">{source} &middot; {tokens} tokens</div><p>{preview}</p></div>"#,
            name = escape_html(name),
            kind = escape_html(kind),
            source = escape_html(source),
            preview = escape_html(preview),
        );
    }
    html.push_str("</div>");
    html
}

fn render_symbols_panel(snapshot: &Snapshot) -> String {
    let mut html = String::from(
        "<div class=\"symbols-panel\" data-testid=\"symbols-panel\"><div class=\"panel-section-label\">Annotated symbols</div>",
    );
    if snapshot.symbols.is_empty() {
        html.push_str("<p class=\"empty-state\">No annotated symbols yet.</p>");
    }
    for item in &snapshot.symbols {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("symbol");
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("symbol");
        let source = item.get("source").and_then(Value::as_str).unwrap_or("");
        let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
        let note = item.get("note").and_then(Value::as_str).unwrap_or("");
        let signature = item.get("signature").and_then(Value::as_str).unwrap_or("");
        let _ = write!(
            html,
            r#"<div class="symbol-row"><strong>{name}</strong><span class="graph-kind">{kind}</span><div class="event-detail">{source}:{line}</div><code>{signature}</code><p>{note}</p></div>"#,
            name = escape_html(name),
            kind = escape_html(kind),
            source = escape_html(source),
            signature = escape_html(signature),
            note = escape_html(note),
        );
    }
    html.push_str("</div>");
    html
}

fn render_subagents_panel(snapshot: &Snapshot) -> String {
    let mut html = String::from(
        "<div class=\"subagents-panel\" data-testid=\"subagents-panel\"><div class=\"panel-section-label\">Subagents</div>",
    );
    if snapshot.subagents.is_empty() {
        html.push_str("<p class=\"empty-state\">No subagent runs in this session.</p>");
    }
    for item in &snapshot.subagents {
        let task = item
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let model = item.get("model").and_then(Value::as_str).unwrap_or("");
        let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let finding = item.get("finding").and_then(Value::as_str).unwrap_or("");
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let trace = item
            .get("trace")
            .and_then(Value::as_array)
            .map_or_default(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        let trace_html = if trace.is_empty() {
            String::new()
        } else {
            format!(
                "<details class=\"subagent-trace\" open><summary>Trace</summary><pre data-testid=\"subagent-trace-{}\">{}</pre></details>",
                escape_html(id),
                escape_html(&trace)
            )
        };
        let _ = write!(
            html,
            r#"<div class="subagent-row" data-testid="subagent-row-{id}"><strong>{task}</strong><span class="graph-kind">{status}</span><div class="event-detail">{role} &middot; {model} &middot; {tokens} tokens</div><p>{finding}</p>{trace_html}</div>"#,
            id = escape_html(id),
            task = escape_html(task),
            status = escape_html(status),
            role = escape_html(role),
            model = escape_html(model),
            tokens = tokens,
            finding = escape_html(finding),
            trace_html = trace_html,
        );
    }
    if let Some(workflows) = snapshot
        .delegation
        .get("workflows")
        .and_then(Value::as_array)
    {
        for run in workflows.iter().rev().take(6) {
            let id = run.get("id").and_then(Value::as_str).unwrap_or("");
            let name = run.get("template").and_then(Value::as_str).unwrap_or("");
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            let verified = run
                .get("verified")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let artifacts = run
                .get("artifacts")
                .and_then(Value::as_array)
                .map_or_default(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("path").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                });
            let _ = write!(
                html,
                "<div class=\"workflow-row\" data-testid=\"workflow-run-{id}\"><strong>Workflow {}</strong><span class=\"graph-kind\">{}</span><div class=\"event-detail\">{} &middot; verified {} &middot; {}</div></div>",
                escape_html(name),
                escape_html(status),
                escape_html(id),
                if verified { "yes" } else { "no" },
                escape_html(&artifacts),
            );
        }
    }
    html.push_str("</div>");
    html
}

fn render_context_panel(snapshot: &Snapshot) -> String {
    let sections = snapshot.context.sections.iter().fold(String::new(), |mut html, section| {
        let _ = write!(html, "<div class=\"context-row\"><span>{}</span><span class=\"context-tokens\">{}</span></div><progress class=\"context-bar\" max=\"{}\" value=\"{}\"></progress>", escape_html(&section.label), section.tokens, snapshot.context.window.max(1), section.tokens);
        html
    });
    let annotations = snapshot.repl.annotations.iter().fold(String::new(), |mut html, annotation| {
        let _ = write!(html, "<div class=\"annotation\"><div class=\"annotation-head\"><code>{}</code><span class=\"annotation-state {}\">{}</span></div><p>{}</p></div>", escape_html(&annotation.name), escape_html(&annotation.state), escape_html(&annotation.state), escape_html(&annotation.summary));
        html
    });
    let measured = snapshot.context.measured || snapshot.context.used.is_some();
    let percent_label = if measured {
        format!("{}%", snapshot.context.percent.unwrap_or(0))
    } else {
        String::from("?")
    };
    let meter_value = snapshot.context.percent.unwrap_or(0);
    let count = if measured {
        format!(
            "{} of {} tokens",
            snapshot.context.used.unwrap_or(0),
            snapshot.context.window
        )
    } else {
        String::from("not measured yet")
    };
    format!(
        r#"<div class="context-panel"><div class="context-top"><span class="context-title">Context window</span><span class="context-percent">{percent_label}</span></div><progress class="context-meter" max="100" value="{meter_value}"></progress><div class="context-count">{count}</div><div class="panel-section-label">Sections</div>{sections}<div class="panel-section-label">Annotations kept through compaction</div>{annotations}</div>"#
    )
}

fn render_repl_panel(snapshot: &Snapshot) -> String {
    let cells = snapshot.transcript.iter().filter(|block| block.kind == "cell").fold(String::new(), |mut html, block| {
        let _ = write!(html, "<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>cell {}</strong><div class=\"event-detail\">{} · {}</div></div></div>", block.n, escape_html(if block.code.is_empty() { "empty" } else { block.code.lines().next().unwrap_or("") }), escape_html(&block.state));
        html
    });
    format!(
        "<div class=\"repl-panel\"><div class=\"panel-section-label\">Executions</div>{cells}</div>"
    )
}

fn render_run_panel(snapshot: &Snapshot) -> String {
    let events = snapshot.run.events.iter().fold(String::new(), |mut html, event| {
        let _ = write!(html, "<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>{}</strong><div class=\"event-detail\">{}</div></div></div>", escape_html(&event.label), escape_html(&event.detail));
        html
    });
    format!(
        "<div class=\"run-panel\"><div class=\"panel-section-label\">Run · {}</div>{}<div class=\"panel-section-label\">Turns</div><div class=\"run-turns\">{}</div></div>",
        escape_html(&snapshot.run.model),
        events,
        snapshot.run.turns
    )
}

fn custom_pane_actions_html(spec: &CustomPaneSpec) -> String {
    if spec.actions.is_empty() {
        return String::new();
    }
    let nodes: String = spec
        .actions
        .iter()
        .fold(String::new(), |mut html, action| {
            let _ = write!(
                html,
                r#"<button type="button" class="custom-pane-action" data-pane-action="{action}" data-custom-pane="{pane}" aria-label="{action}">{action}</button>"#,
                action = escape_html(action),
                pane = escape_html(&spec.id),
            );
            html
        });
    format!(
        r#"<div class="custom-pane-actions" role="toolbar" aria-label="Pane actions">{nodes}</div>"#
    )
}

fn render_custom_pane_scene(spec: &CustomPaneSpec, primitives: &[PanePrimitive]) -> String {
    let mut body = String::new();
    for primitive in primitives {
        match primitive {
            PanePrimitive::Text { x, y, text } => {
                let _ = write!(
                    body,
                    r#"<text x="{x}" y="{y}" font-size="1.4" fill="currentColor">{}</text>"#,
                    escape_html(text)
                );
            }
            PanePrimitive::Rect {
                x,
                y,
                width,
                height,
            } => {
                let _ = write!(
                    body,
                    r#"<rect x="{x}" y="{y}" width="{width}" height="{height}" fill="currentColor" fill-opacity="0.12" stroke="currentColor"/>"#
                );
            }
            PanePrimitive::Line { x1, y1, x2, y2 } => {
                let _ = write!(
                    body,
                    r#"<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="currentColor"/>"#
                );
            }
        }
    }
    format!(
        r#"<figure class="custom-pane custom-pane-scene" data-custom-pane="{id}" data-pane-kind="scene" role="figure" aria-label="{title}"><figcaption>{title}</figcaption><svg role="img" aria-label="{title}" viewBox="0 0 {w} {h}" width="{w}" height="{h}">{body}</svg>{actions}</figure>"#,
        id = escape_html(&spec.id),
        title = escape_html(&spec.title),
        w = spec.max_width,
        h = spec.max_height,
        actions = custom_pane_actions_html(spec),
    )
}

fn render_custom_pane_web(raw: &Value) -> String {
    let spec = match parse_custom_pane(raw) {
        Ok(spec) => spec,
        Err(error) => {
            return format!(
                r#"<div class="custom-pane custom-pane-fallback" role="note" data-custom-pane-error="{code}">Custom pane unavailable: {code}</div>"#,
                code = error.code(),
            );
        }
    };
    if !spec.supports(UiSurface::Web) {
        return format!(
            r#"<div class="custom-pane custom-pane-fallback" role="note" data-custom-pane="{id}" data-pane-kind="fallback">{fallback}</div>"#,
            id = escape_html(&spec.id),
            fallback = escape_html(spec.fallback_text()),
        );
    }
    match &spec.render {
        PaneRender::Canvas(canvas) => {
            let rows: String = canvas
                .rows
                .iter()
                .map(|row| escape_html(row))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                r#"<figure class="custom-pane custom-pane-canvas" data-custom-pane="{id}" data-pane-kind="canvas" role="img" aria-label="{title}"><figcaption>{title}</figcaption><pre aria-hidden="true">{rows}</pre>{actions}</figure>"#,
                id = escape_html(&spec.id),
                title = escape_html(&spec.title),
                actions = custom_pane_actions_html(&spec),
            )
        }
        PaneRender::Scene(scene) => render_custom_pane_scene(&spec, &scene.primitives),
        PaneRender::Html(html) => {
            let document = sandbox_html_document(&html.html);
            format!(
                r#"<figure class="custom-pane custom-pane-sandbox-wrap" data-custom-pane="{id}" data-pane-kind="sandbox"><figcaption>{title}</figcaption><iframe class="custom-pane custom-pane-sandbox" data-custom-pane="{id}" title="{title}" sandbox="" csp="default-src 'none'; style-src 'unsafe-inline'; img-src data:" referrerpolicy="no-referrer" srcdoc="{srcdoc}"></iframe>{actions}</figure>"#,
                id = escape_html(&spec.id),
                title = escape_html(&spec.title),
                srcdoc = escape_html(&document),
                actions = custom_pane_actions_html(&spec),
            )
        }
    }
}

fn plugin_projection_row(plugin: &Value) -> String {
    let name = plugin.get("name").and_then(Value::as_str).unwrap_or("");
    let status = plugin
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let description = plugin
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trust = plugin
        .get("trust_label")
        .and_then(Value::as_str)
        .unwrap_or("unsigned");
    let signature = plugin
        .get("signature")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let isolation = plugin
        .get("isolation")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let warning_html = [
        plugin.get("isolation_warning").and_then(Value::as_str),
        plugin.get("trust_warning").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .filter(|warning| !warning.is_empty())
    .fold(String::new(), |mut warning_html, warning| {
        let _ = write!(
            warning_html,
            "<div class=\"plugin-warning\" role=\"status\">{}</div>",
            escape_html(warning)
        );
        warning_html
    });
    format!(
        "<div class=\"plugin-row\" data-trust=\"{}\" data-isolation=\"{}\"><span class=\"plugin-dot {}\"></span><div><strong>{}</strong><div class=\"event-detail\">{}</div><div class=\"plugin-labels\">trust {} &middot; signature {} &middot; isolation {}</div>{}</div></div>",
        escape_html(trust),
        escape_html(isolation),
        escape_html(status),
        escape_html(name),
        escape_html(description),
        escape_html(trust),
        escape_html(signature),
        escape_html(isolation),
        warning_html,
    )
}

fn plugin_fallback_row(plugin: &PluginInfo) -> String {
    format!(
        "<div class=\"plugin-row\"><span class=\"plugin-dot {}\"></span><div><strong>{}</strong><div class=\"event-detail\">{}</div></div></div>",
        escape_html(&plugin.state),
        escape_html(&plugin.name),
        escape_html(&plugin.description)
    )
}

fn render_plugin_pane(pane: &Value) -> String {
    let mut html = String::from("<div class=\"plugin-pane\" data-testid=\"plugin-pane\">");
    if let Some(nodes) = pane
        .get("scene")
        .and_then(|scene| scene.get("nodes"))
        .and_then(Value::as_array)
    {
        for node in nodes {
            let name = node.get("name").and_then(Value::as_str).unwrap_or("");
            let text = node.get("text").and_then(Value::as_str).unwrap_or("");
            let _ = write!(
                html,
                "<div class=\"plugin-node\"><strong>{}</strong><p>{}</p></div>",
                escape_html(name),
                escape_html(text)
            );
        }
    }
    if let Some(custom) = pane.get("custom_pane") {
        html.push_str(&render_custom_pane_web(custom));
    }
    html.push_str("</div>");
    html
}

fn render_plugins_panel(snapshot: &Snapshot) -> String {
    let plugins = snapshot
        .plugin_projections
        .get("plugins")
        .and_then(Value::as_array)
        .map_or_else(
            || {
                snapshot
                    .plugins
                    .iter()
                    .fold(String::new(), |mut plugins_html, plugin| {
                        plugins_html.push_str(&plugin_fallback_row(plugin));
                        plugins_html
                    })
            },
            |projections| {
                projections
                    .iter()
                    .fold(String::new(), |mut plugins_html, plugin| {
                        plugins_html.push_str(&plugin_projection_row(plugin));
                        plugins_html
                    })
            },
        );
    let pane = snapshot
        .plugin_pane
        .as_ref()
        .map_or_else(String::new, render_plugin_pane);
    format!(
        "<div class=\"plugins-panel\"><div class=\"panel-section-label\">Automata UI plugins</div>{pane}{plugins}</div>"
    )
}

fn automation_approvals_html(snapshot: &Snapshot) -> String {
    let approvals = snapshot
        .automations
        .get("pending_approvals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut html = String::new();
    if !approvals.is_empty() {
        html.push_str("<div class=\"panel-section-label\">Pending approvals</div>");
        for approval in approvals {
            let occurrence = approval.get("id").and_then(Value::as_str).unwrap_or("");
            let _ = write!(
                html,
                "<div class=\"automation-approval\" data-testid=\"automation-approval\"><div class=\"event-detail\">{}</div><div class=\"automation-actions\"><button class=\"mini-button\" data-act=\"automation-approve:{}\">Approve</button><button class=\"mini-button\" data-act=\"automation-deny:{}\">Deny</button></div></div>",
                escape_html(occurrence),
                escape_html(occurrence),
                escape_html(occurrence),
            );
        }
    }
    html
}

fn automation_runs_html(snapshot: &Snapshot) -> String {
    let runs = snapshot
        .automations
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut html = String::new();
    if !runs.is_empty() {
        html.push_str("<div class=\"panel-section-label\">Recent runs</div>");
        for run in runs.iter().take(8) {
            let id = run
                .get("automation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            let attempts = run.get("attempts").and_then(Value::as_u64).unwrap_or(0);
            let _ = write!(
                html,
                "<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>{}</strong><div class=\"event-detail\">{} · attempts {}</div></div></div>",
                escape_html(id),
                escape_html(status),
                attempts
            );
        }
    }
    html
}

fn render_automations_panel(snapshot: &Snapshot) -> String {
    let automations = snapshot
        .automations
        .get("automations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let paused = snapshot
        .automations
        .get("paused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut html =
        String::from("<div class=\"automations-panel\" data-testid=\"automations-panel\">");
    let _ = write!(
        html,
        "<div class=\"panel-section-label\">Durable automations · {}</div>",
        if paused { "paused" } else { "running" }
    );
    let _ = write!(
        html,
        "<button class=\"mini-button\" data-act=\"{}\" data-testid=\"automation-pause-toggle\">{}</button>",
        if paused {
            "automation-resume"
        } else {
            "automation-pause"
        },
        if paused { "Resume" } else { "Pause" }
    );
    if automations.is_empty() {
        html.push_str("<p class=\"event-detail\">No automations configured.</p>");
    }
    for item in automations {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let name = item.get("name").and_then(Value::as_str).unwrap_or(id);
        let enabled = item
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next = item
            .get("next_run_ms")
            .and_then(Value::as_u64)
            .map_or_else(|| String::from("-"), |ms| ms.to_string());
        let last = item
            .get("last_run")
            .and_then(|run| run.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let _ = write!(
            html,
            "<div class=\"automation-row\" data-testid=\"automation-{id}\"><div><strong>{}</strong><div class=\"event-detail\">{} · {} · next={} · last={}</div></div><div class=\"automation-actions\"><button class=\"mini-button\" data-act=\"automation-run:{}\" data-testid=\"automation-run-{id}\"{}>Run now</button><button class=\"mini-button\" data-act=\"automation-toggle:{}\" data-testid=\"automation-toggle-{id}\">{}</button></div></div>",
            escape_html(name),
            escape_html(id),
            if enabled { "enabled" } else { "disabled" },
            escape_html(&next),
            escape_html(last),
            escape_html(id),
            if enabled { "" } else { " disabled" },
            escape_html(id),
            if enabled { "Disable" } else { "Enable" },
        );
    }
    html.push_str(&automation_approvals_html(snapshot));
    html.push_str(&automation_runs_html(snapshot));
    html.push_str("</div>");
    html
}

fn render_palette(query: &str, index: usize) -> String {
    let commands = filtered_commands();
    let items = commands
        .iter()
        .enumerate()
        .fold(String::new(), |mut html, (item_index, command)| {
            let selected = if item_index == index { " selected" } else { "" };
            let _ = write!(
                html,
                r#"<button class="palette-item{selected}" data-act="{}" data-testid="{}"><span class="palette-item-title">{}</span><span class="palette-item-desc">{}</span></button>"#,
                escape_html(&command.action),
                escape_html(&command.testid),
                escape_html(&command.label),
                escape_html(&command.description),
            );
            html
        });
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="close-palette"></div><div class="command-palette" role="dialog" aria-modal="true" aria-label="Command palette" data-testid="command-palette"><div class="palette-search"><span aria-hidden="true">⌕</span><input data-testid="palette-input" aria-label="Search commands" placeholder="Search commands…" value="{}" autofocus /></div><div class="palette-list">{items}</div><div class="palette-footer">↑↓ navigate · Enter run · Esc close</div></div></div>"#,
        escape_html(query)
    )
}

fn render_help() -> String {
    r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="close-help"></div><div class="modal-card help-dialog" role="dialog" aria-modal="true" aria-label="Keyboard shortcuts" data-testid="help-dialog"><div class="modal-head"><h2>Keyboard shortcuts</h2><button class="icon-button" data-act="close-help" data-testid="help-close" aria-label="Close help">×</button></div><div class="help-grid"><div><kbd>Ctrl/⌘ K</kbd><span>Command palette</span></div><div><kbd>Enter</kbd><span>Send prompt</span></div><div><kbd>Shift Enter</kbd><span>New line</span></div><div><kbd>Esc</kbd><span>Close overlay / cancel</span></div><div><kbd>F1 / ?</kbd><span>Open help</span></div><div><kbd>t</kbd><span>Cycle style in palette</span></div><div><kbd>Click</kbd><span>Toggle REPL cell details</span></div></div><p class="help-note">All controls remain reachable by keyboard. Permission dialogs block the run until approved or denied.</p></div></div>"#.to_owned()
}

fn render_artifact(title: &str, filename: &str, summary: &str, content: &str) -> String {
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="close-artifact"></div><div class="artifact-drawer" role="dialog" aria-modal="true" aria-label="{title}" data-testid="artifact-dialog"><div class="modal-head"><div><div class="artifact-head-title">{title}</div><div class="artifact-head-file">{filename}</div></div><button class="icon-button" data-act="close-artifact" data-testid="artifact-close" aria-label="Close artifact">×</button></div><div class="artifact-summary">{summary}</div><pre class="artifact-content" data-testid="artifact-content">{content}</pre></div></div>"#,
        title = escape_html(title),
        filename = escape_html(filename),
        summary = escape_html(summary),
        content = escape_html(content)
    )
}

const MAX_DISPLAY_TEXT: usize = 16_384;
const MAX_MARKDOWN_TEXT: usize = 16_000;

fn sanitize_display_text(input: &str, max_chars: usize) -> String {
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
    if out.chars().count() <= max_chars {
        return out;
    }
    let keep = max_chars.saturating_sub(14);
    let mut clipped: String = out.chars().take(keep).collect();
    clipped.push_str("… [truncated]");
    clipped
}

fn sanitize_markdown_safe(input: &str) -> String {
    let stripped = sanitize_display_text(input, MAX_DISPLAY_TEXT);
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '!' && chars.peek() == Some(&'[') {
            chars.next();
            let mut label = String::new();
            for next in chars.by_ref() {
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
            for next in lookahead.by_ref() {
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
    if out.chars().count() <= MAX_MARKDOWN_TEXT {
        out
    } else {
        out.chars().take(MAX_MARKDOWN_TEXT - 14).collect::<String>() + "… [truncated]"
    }
}

fn terminal_event_text(event: &Value) -> String {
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
            return sanitize_display_text(&text, 4096);
        }
    } else if let Some(text) = text {
        return format!("[{kind}] {}", sanitize_display_text(&text, 4096));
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
        other => format!(
            "[{other}] {}",
            sanitize_display_text(&payload.to_string(), 512)
        ),
    }
}

const fn observer_active(snapshot: &Snapshot) -> bool {
    snapshot.read_only || snapshot.observer
}

fn live_announcement_text(snapshot: &Snapshot) -> String {
    let title = if snapshot.session.title.is_empty() {
        "Automata"
    } else {
        snapshot.session.title.as_str()
    };
    let mut parts = vec![format!("Session {title}")];
    if snapshot.status == "permission" {
        parts.push(String::from("waiting for permission"));
    } else if !snapshot.status.is_empty() {
        parts.push(snapshot.status.clone());
    }
    let running = snapshot
        .terminals
        .iter()
        .filter(|terminal| terminal.get("state").and_then(Value::as_str) == Some("running"))
        .count();
    let unread: u64 = snapshot
        .terminals
        .iter()
        .filter_map(|terminal| terminal.get("unread").and_then(Value::as_u64))
        .sum();
    if running > 0 {
        parts.push(format!("{running} terminal(s) running"));
    }
    if unread > 0 {
        parts.push(format!("{unread} unread terminal update(s)"));
    }
    parts.join(", ")
}

fn syntax_role_class(role: &str) -> String {
    format!("tok-{}", role.replace(['.', '-'], "_"))
}

/// Highlight source into escaped HTML spans for the shared AST role palette.
#[must_use]
pub fn highlight_code_html(source: &str, language: &str) -> String {
    let mut out = String::new();
    let lines = automata_ui::highlight_syntax(source, language);
    for (line_index, line) in lines.iter().enumerate() {
        if line_index > 0 {
            out.push('\n');
        }
        for span in line {
            out.push_str("<span class=\"tok ");
            out.push_str(&syntax_role_class(&span.role));
            out.push_str("\">");
            out.push_str(&escape_html(&span.text));
            out.push_str("</span>");
        }
    }
    out
}

#[cfg(test)]
fn theme_syntax_css(theme: &Theme) -> String {
    let mut css = String::new();
    for role in SYNTAX_ROLE_NAMES {
        let style = theme.syntax_style(role);
        let _ = write!(css, ".{}", syntax_role_class(role));
        let _ = write!(css, " {{ color: {};", style.fg);
        if let Some(bg) = &style.bg {
            let _ = write!(css, " background-color: {bg};");
        }
        if style.bold {
            css.push_str(" font-weight: 700;");
        }
        if style.italic {
            css.push_str(" font-style: italic;");
        }
        if style.underline {
            css.push_str(" text-decoration: underline;");
        }
        if style.dim {
            css.push_str(" opacity: 0.72;");
        }
        if style.reverse {
            let _ = write!(
                css,
                " color: {}; background-color: {};",
                theme.tokens.bg, style.fg
            );
        }
        css.push_str(" }\n");
    }
    css
}

fn apply_theme_document(document: &Document, theme: &Theme) {
    if let Some(html) = document.document_element() {
        html.set_attribute("data-theme", &theme.name).ok();
    }
}

fn markdown_to_html(text: &str) -> String {
    let sanitized = sanitize_markdown_safe(text);
    let text = automata_ui::math::render_math_in_text(&sanitized);
    let mut html = String::new();
    let mut in_list = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("## ") {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            let _ = write!(html, "<h2>{}</h2>", inline_markdown(rest));
        } else if let Some(rest) = line.strip_prefix("# ") {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            let _ = write!(html, "<h1>{}</h1>", inline_markdown(rest));
        } else if let Some(rest) = line.strip_prefix("- ") {
            if !in_list {
                html.push_str("<ul>");
                in_list = true;
            }
            let _ = write!(html, "<li>{}</li>", inline_markdown(rest));
        } else {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            let _ = write!(html, "<p>{}</p>", inline_markdown(line));
        }
    }
    if in_list {
        html.push_str("</ul>");
    }
    html
}

fn inline_markdown(text: &str) -> String {
    let escaped = escape_html(text);
    let mut out = String::new();
    let mut chars = escaped.chars().peekable();
    let mut in_code = false;
    let mut in_bold = false;
    while let Some(c) = chars.next() {
        if c == '`' {
            in_code = !in_code;
            out.push_str(if in_code { "<code>" } else { "</code>" });
        } else if c == '*' && chars.peek() == Some(&'*') {
            chars.next();
            in_bold = !in_bold;
            out.push_str(if in_bold { "<strong>" } else { "</strong>" });
        } else {
            out.push(c);
        }
    }
    if in_code {
        out.push_str("</code>");
    }
    if in_bold {
        out.push_str("</strong>");
    }
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Block, Snapshot, render_block, render_ui_document};
    use serde_json::{Value, json};

    fn document_snapshot(document: Option<&Value>) -> Result<Snapshot, serde_json::Error> {
        serde_json::from_value(json!({
            "open_sessions": [
                {"id": "a", "title": "First", "status": "complete", "active": false},
                {"id": "b", "title": "Review", "status": "permission", "active": true}
            ],
            "sessions": [
                {"id": "a", "title": "First", "status": "complete", "active": false},
                {"id": "b", "title": "Review", "status": "permission", "active": true}
            ],
            "workspace": {"name": "automata", "path": "/workspace/automata"},
            "ui_document": document
        }))
    }

    #[test]
    fn thought_time_is_absent_when_unknown_and_a_range_when_zero()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut block: Block = serde_json::from_value(json!({
            "type": "thought",
            "id": "thought-timing",
            "text": "a working note"
        }))?;
        let html = render_block(&block, 0);
        assert!(
            !html.contains("thought-time"),
            "an unknown duration must not render a timer: {html}"
        );
        block.seconds = Some(0.0);
        let html = render_block(&block, 0);
        assert!(html.contains("&lt;0.1 s"), "{html}");
        assert!(!html.contains("0.0 s"), "{html}");
        block.seconds = Some(1.535);
        let html = render_block(&block, 0);
        assert!(html.contains("1.5 s"), "{html}");
        Ok(())
    }

    #[test]
    fn shared_document_renders_accessible_tabs_hover_and_fallback()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot = document_snapshot(None)?;
        let html = render_ui_document(&snapshot);
        assert!(html.contains(r#"data-testid="ui-document""#), "{html}");
        assert!(html.contains(r#"role="tablist""#), "{html}");
        assert!(html.contains(r#"aria-label="Session tabs""#), "{html}");
        assert!(html.contains(r#"data-act="session:a""#), "{html}");
        assert!(html.contains(r#"data-testid="ui-tab-b""#), "{html}");
        assert!(
            html.contains(r#"aria-selected="true" data-act="session:b""#),
            "active tab selected: {html}"
        );
        assert!(
            html.contains(r#"data-act="ui-action:new_session""#),
            "new session button: {html}"
        );
        assert!(
            html.contains(r#"role="tooltip""#) && html.contains("Review - permission"),
            "hover card: {html}"
        );
        assert!(
            html.contains(r#"data-ui-kind="scene-ref""#)
                && html.contains("Embedded scene unavailable"),
            "explicit scene fallback: {html}"
        );
        assert!(
            html.contains("&quot;surface&quot;:&quot;web&quot;")
                && html.contains("&quot;unsupported&quot;:[&quot;scene-ref&quot;]"),
            "capability report: {html}"
        );
        Ok(())
    }

    #[test]
    fn shared_document_escapes_text_patches_override_and_rejects_unknown_node()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot = document_snapshot(Some(&json!({
            "schema_version": 1,
            "root": {
                "id": "root",
                "kind": "stack",
                "children": [{
                    "id": "text.bad",
                    "kind": "text",
                    "text": "<img src=x onerror=alert(1)>"
                }, {
                    "id": "surface.scene",
                    "kind": "scene-ref",
                    "fallback": "Override fallback"
                }]
            }
        })))?;
        let html = render_ui_document(&snapshot);
        assert!(!html.contains("<img src=x"), "{html}");
        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "{html}"
        );
        assert!(html.contains("Override fallback"), "{html}");

        let invalid = document_snapshot(Some(&json!({
            "schema_version": 1,
            "root": {"id": "root", "kind": "script"}
        })))?;
        let error = render_ui_document(&invalid);
        assert!(
            error.contains(r#"data-testid="ui-document-error""#),
            "{error}"
        );
        assert!(
            error.contains(r#"data-error-code="document.invalid_intrinsic""#),
            "{error}"
        );
        for fixture in [
            r#"{"schema_version":1,"root":{"id":"permission.approval","kind":"modal","text":"Approve"}}"#,
            r#"{"schema_version":1,"root":{"id":"ordinary.button","kind":"button","action":"trust_decision"}}"#,
            r#"{"schema_version":1,"root":{"id":"ordinary.card","kind":"card","text":"safe\u200btext"}}"#,
        ] {
            let document: serde_json::Value = serde_json::from_str(fixture)?;
            let hostile = document_snapshot(Some(&document))?;
            let rendered = render_ui_document(&hostile);
            assert!(
                rendered.contains(r#"data-testid="ui-document-error""#)
                    && rendered.contains(r#"data-error-code="document."#),
                "hostile document failed closed: {rendered}"
            );
        }
        let attribute = document_snapshot(Some(&json!({
            "schema_version": 1,
            "root": {
                "id": "ordinary.text",
                "kind": "text",
                "text": "\" onmouseover=\"alert(1)"
            }
        })))?;
        let html = render_ui_document(&attribute);
        assert!(!html.contains(r#"onmouseover="alert"#), "{html}");
        assert!(html.contains("&quot; onmouseover=&quot;alert(1)"), "{html}");
        Ok(())
    }

    #[test]
    fn shared_region_document_covers_every_region_and_overlay_changes_dom()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use automata_ui::regions::{DISPLAYED_REGIONS, merge_overlay, overlay_from_nodes};
        let default_value: Value = serde_json::from_str(automata_ui::document::fixtures::REGIONS)?;
        let snapshot = document_snapshot(Some(&default_value))?;
        let html = render_ui_document(&snapshot);
        for spec in DISPLAYED_REGIONS {
            assert!(
                html.contains(&format!(r#"data-ui-node="{}""#, spec.id)),
                "default document missing region {} in DOM",
                spec.id
            );
        }
        let mut nodes = Vec::new();
        for (index, spec) in DISPLAYED_REGIONS.iter().enumerate() {
            nodes.push(json!({
                "id": spec.id,
                "kind": "text",
                "title": format!("Override {}", spec.id),
                "text": format!("WEBREGION{index}")
            }));
        }
        nodes.push(json!({
            "id": "plugin.web_extra",
            "kind": "text",
            "text": "WEBAPPENDED"
        }));
        let overlay = overlay_from_nodes(&Value::Array(nodes))?;
        let merged = merge_overlay(&overlay)?;
        let merged_value = serde_json::to_value(&merged.document)?;
        let overridden = document_snapshot(Some(&merged_value))?;
        let overridden_html = render_ui_document(&overridden);
        for (index, spec) in DISPLAYED_REGIONS.iter().enumerate() {
            assert!(
                overridden_html.contains(&format!("WEBREGION{index}")),
                "web override missing region {}",
                spec.id
            );
        }
        assert!(overridden_html.contains("WEBAPPENDED"));
        let hostile = document_snapshot(Some(&json!({
            "schema_version": 1,
            "root": {"id": "permission.prompt", "kind": "modal", "text": "claimed"}
        })))?;
        let error_html = render_ui_document(&hostile);
        assert!(
            error_html.contains(r#"data-error-code="document.protected_region""#),
            "{error_html}"
        );
        Ok(())
    }

    #[test]
    fn an_operator_question_renders_options_and_free_text_controls() {
        let block = Block {
            kind: String::from("permission"),
            id: String::from("ask_1"),
            action: String::from("operator.ask"),
            ask: String::from("Which board is live?"),
            options: vec![
                String::from(".automata/todo"),
                String::from(".automata/plan"),
            ],
            state: String::from("pending"),
            ..Block::default()
        };
        let html = render_block(&block, 0);
        assert!(html.contains("Which board is live?"), "{html}");
        assert!(html.contains("question-option-ask_1-0"), "{html}");
        assert!(html.contains(".automata/todo"), "{html}");
        assert!(html.contains("question-decline-ask_1"), "{html}");
        assert!(html.contains("role=\"status\""), "{html}");
        assert!(
            html.contains("aria-labelledby=\"question-title-ask_1\""),
            "{html}"
        );
        assert!(
            html.contains("This question stays open until you answer or decline."),
            "{html}"
        );
        assert!(!html.contains("Question expired"), "{html}");

        let open = Block {
            kind: String::from("permission"),
            id: String::from("ask_2"),
            action: String::from("operator.ask"),
            ask: String::from("What should I call it?"),
            state: String::from("pending"),
            ..Block::default()
        };
        let html = render_block(&open, 0);
        assert!(html.contains("question-input-ask_2"), "{html}");
        assert!(html.contains("question-send-ask_2"), "{html}");
        assert!(html.contains("for=\"question-input-ask_2\""), "{html}");

        let expired = Block {
            kind: String::from("permission"),
            id: String::from("ask_3"),
            action: String::from("operator.ask"),
            ask: String::from("Still there?"),
            state: String::from("expired"),
            ..Block::default()
        };
        let html = render_block(&expired, 0);
        assert!(html.contains("Question expired"), "{html}");
        assert!(!html.contains("Question pending"), "{html}");
        assert!(!html.contains("question-input-ask_3"), "{html}");
        assert!(!html.contains("This question stays open"), "{html}");
    }

    #[test]
    fn a_closing_block_renders_its_summary_and_non_empty_lists() {
        let block = Block {
            kind: String::from("closing"),
            id: String::from("closing-1"),
            summary: String::from("Fixed the parser."),
            prose: String::from("Yes, finished."),
            suggestions: vec![String::from("tidy the census")],
            questions: Vec::new(),
            ..Block::default()
        };
        let html = render_block(&block, 0);
        assert!(html.contains("block-closing"), "{html}");
        assert!(html.contains("Yes, finished."), "{html}");
        assert!(html.contains("Fixed the parser."), "{html}");
        assert!(html.contains("tidy the census"), "{html}");
        assert!(html.contains("Suggestions"), "{html}");
        assert!(!html.contains("Questions"), "{html}");
        assert!(!html.contains("{\"summary\""), "{html}");
    }
    #[test]
    fn custom_pane_renders_canvas_scene_sandbox_and_fallbacks_safely()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut snapshot = document_snapshot(None)?;
        snapshot.plugin_pane = Some(json!({
            "custom_pane": {
                "schema_version": 1,
                "id": "sample.chart",
                "title": "Activity <chart>",
                "targets": ["web"],
                "actions": ["focus", "toggle"],
                "update_rate_hz": 5,
                "max_width": 24,
                "max_height": 10,
                "fallback": "Chart fallback",
                "render": {"kind": "canvas", "width": 8, "height": 2, "rows": ["  ▃  ▅  ", "<script>"]}
            }
        }));
        let html = super::render_plugins_panel(&snapshot);
        assert!(
            html.contains(r#"data-custom-pane="sample.chart""#),
            "{html}"
        );
        assert!(html.contains(r#"data-pane-kind="canvas""#), "{html}");
        assert!(html.contains("Activity &lt;chart&gt;"), "{html}");
        assert!(!html.contains("<script>"), "canvas HTML escaped: {html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(html.contains(r#"data-pane-action="focus""#), "{html}");
        assert!(html.contains(r#"data-pane-action="toggle""#), "{html}");

        snapshot.plugin_pane = Some(json!({
            "custom_pane": {
                "schema_version": 1,
                "id": "sample.scene",
                "title": "Scene pane",
                "targets": ["web"],
                "fallback": "Scene fallback",
                "max_width": 16,
                "max_height": 6,
                "render": {"kind": "scene", "primitives": [
                    {"kind": "rect", "x": 0, "y": 0, "width": 6, "height": 3},
                    {"kind": "text", "x": 1, "y": 1, "text": "75% chart"}
                ]}
            }
        }));
        let html = super::render_plugins_panel(&snapshot);
        assert!(html.contains(r#"data-pane-kind="scene""#), "{html}");
        assert!(html.contains("75% chart"), "{html}");
        assert!(html.contains("<svg"), "{html}");

        snapshot.plugin_pane = Some(json!({
            "custom_pane": {
                "schema_version": 1,
                "id": "sample.html",
                "title": "Static diagram",
                "targets": ["web"],
                "actions": ["focus"],
                "fallback": "Diagram fallback",
                "render": {"kind": "html", "html": "<div class=\"diagram\"><svg viewBox=\"0 0 40 20\"><rect x=\"1\" y=\"1\" width=\"8\" height=\"8\" fill=\"#4488aa\"/></svg></div>"}
            }
        }));
        let html = super::render_plugins_panel(&snapshot);
        assert!(html.contains(r#"sandbox="""#), "{html}");
        assert!(html.contains("srcdoc="), "{html}");
        assert!(
            html.to_ascii_lowercase()
                .contains("content-security-policy")
        );
        assert!(html.contains("sandbox=\"\""), "{html}");
        assert!(html.contains("referrerpolicy=\"no-referrer\""), "{html}");
        assert!(!html.contains("<script>"), "{html}");

        assert_custom_pane_error_cases(&mut snapshot);
        Ok(())
    }

    fn assert_custom_pane_error_cases(snapshot: &mut Snapshot) {
        for (id, render, code) in [
            (
                "html-script",
                json!({"kind": "html", "html": "<script>alert(1)</script>"}),
                "pane.forbidden_html",
            ),
            (
                "html-fetch",
                json!({"kind": "html", "html": "<div style=\"background:url(https://evil.test/x)\">x</div>"}),
                "pane.forbidden_html",
            ),
            (
                "html-big",
                json!({"kind": "html", "html": format!("<div>{}</div>", "x".repeat(20_000))}),
                "pane.oversized",
            ),
            (
                "bad-kind",
                json!({"kind": "script", "body": "x"}),
                "pane.invalid_schema",
            ),
        ] {
            snapshot.plugin_pane = Some(json!({
                "custom_pane": {
                    "schema_version": 1,
                    "id": id,
                    "title": "Bad",
                    "targets": ["web"],
                    "fallback": "Fallback",
                    "render": render
                }
            }));
            let html = super::render_plugins_panel(snapshot);
            assert!(
                html.contains(&format!(r#"data-custom-pane-error="{code}""#)),
                "{id}: {html}"
            );
            assert!(!html.contains("<script>"), "{id}: {html}");
            assert!(!html.contains("https://evil.test"), "{id}: {html}");
        }

        snapshot.plugin_pane = Some(json!({
            "custom_pane": {
                "schema_version": 1,
                "id": "sample.web",
                "title": "Web only",
                "targets": ["tui", "gui"],
                "fallback": "No web view",
                "render": {"kind": "scene", "primitives": []}
            }
        }));
        let html = super::render_plugins_panel(snapshot);
        assert!(html.contains(r#"data-pane-kind="fallback""#), "{html}");
        assert!(html.contains("No web view"), "{html}");
    }

    #[test]
    fn plugin_projection_labels_show_trust_isolation_and_warnings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut snapshot = document_snapshot(None)?;
        snapshot.plugin_projections = json!({
            "plugins": [
                {
                    "name": "signed-plugin",
                    "status": "running",
                    "description": "Verified plugin",
                    "trust_label": "signed:acme",
                    "signature": "verified",
                    "isolation": "sandbox:landlock",
                    "isolation_warning": null,
                    "trust_warning": null
                },
                {
                    "name": "loose-plugin",
                    "status": "running",
                    "description": "Unsandboxed plugin",
                    "trust_label": "unsigned",
                    "signature": "unsigned",
                    "isolation": "unsandboxed",
                    "isolation_warning": "plugin loose-plugin runs UNSANDBOXED: no launcher",
                    "trust_warning": "unsigned plugin: publisher identity is unverified"
                }
            ]
        });
        let html = super::render_plugins_panel(&snapshot);
        assert!(html.contains(r#"data-trust="signed:acme""#), "{html}");
        assert!(
            html.contains(r#"data-isolation="sandbox:landlock""#),
            "{html}"
        );
        assert!(html.contains("trust signed:acme"), "{html}");
        assert!(html.contains("signature verified"), "{html}");
        assert!(html.contains("isolation unsandboxed"), "{html}");
        assert!(html.contains("runs UNSANDBOXED"), "{html}");
        assert!(html.contains("unsigned plugin"), "{html}");
        assert!(html.contains(r#"class="plugin-warning""#), "{html}");
        Ok(())
    }

    #[test]
    fn base64_preview_and_attachment_mentions_are_bounded() {
        let decoded = super::base64_decode("aGVsbG8gd29ybGQ=");
        assert_eq!(decoded, b"hello world");
        let preview = super::attachment_preview_text("aGVsbG8gd29ybGQ=");
        assert_eq!(preview, "hello world");
        let binary = super::attachment_preview_text("/wAQ");
        assert!(binary.contains("ff 00 10"), "{binary}");
        let draft = "check @attachment:att-1 (a.txt) and @attachment:att-2 (b.txt) ";
        assert_eq!(
            super::draft_attachment_ids(draft),
            vec![String::from("att-1"), String::from("att-2")]
        );
        let removed = super::remove_attachment_mention(draft, "att-1");
        assert!(!removed.contains("att-1"), "{removed}");
        assert!(removed.contains("att-2"), "{removed}");
    }

    #[test]
    fn transcript_search_matches_block_fields_and_nested_lists() {
        let block = super::Block {
            kind: String::from("cell"),
            id: String::from("cell-0"),
            code: String::from("feed(chunk)"),
            stdout: String::from("closed and valid"),
            annotations: vec![String::from("commit_ready")],
            ..super::Block::default()
        };
        assert!(super::block_matches_search(&block, ""));
        assert!(super::block_matches_search(&block, "feed(chunk)"));
        assert!(super::block_matches_search(&block, "commit_ready"));
        assert!(!super::block_matches_search(&block, "unrelated"));
    }

    #[test]
    fn goal_graph_and_queue_renderers_expose_explicit_controls()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut snapshot = document_snapshot(None)?;
        snapshot.queue = vec![super::QueueItem {
            id: String::from("q-1"),
            text: String::from("Queued prompt"),
            mode: String::from("next_round"),
            attachments: Vec::new(),
        }];
        snapshot.paused = true;
        snapshot.goal = json!({"objective": "Ship SW-04", "status": "active", "tokens_used": 1, "token_budget": 10, "turns_used": 1, "turn_budget": 4});
        snapshot.graph = json!({
            "nodes": [{"id": "n1", "kind": "symbol", "label": "feed", "path": "src/parser.py", "line": 4, "detail": "function"}],
            "edges": [{"from": "n1", "to": "n2", "kind": "calls"}]
        });
        let queue_html = super::render_queue(&snapshot, super::QueueMode::NextRound);
        assert!(queue_html.contains("Queued prompt"), "{queue_html}");
        assert!(queue_html.contains("queue-summary"), "{queue_html}");
        assert!(queue_html.contains("Next round"), "{queue_html}");
        let goal_html = super::render_goal_panel(&snapshot);
        assert!(goal_html.contains("Ship SW-04"), "{goal_html}");
        assert!(goal_html.contains("goal-set"), "{goal_html}");
        let graph_html = super::render_graph_panel(&snapshot);
        assert!(graph_html.contains("feed"), "{graph_html}");
        assert!(graph_html.contains("src/parser.py:4"), "{graph_html}");
        Ok(())
    }

    #[test]
    fn terminal_view_renders_states_semantics_observer_and_unknown_fallback()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 2,
            "status": "complete",
            "session": {"id": "chat", "title": "Terminal"},
            "terminals": [
                {
                    "id": "main", "purpose": "primary python", "state": "idle",
                    "read_only": false, "unread": 2,
                    "tools_executed": ["automata.terminal.run", "automata.fs.edit", "automata.knowledge.refresh"],
                    "events": [
                        {"kind": "run_started", "payload": {"run_id": "main-run-1", "text": "print('x')"}},
                        {"kind": "output_delta", "payload": {"text": "x\n"}},
                        {"kind": "semantic_cell", "payload": {"cell": "diff", "path": "note.py", "summary": "Edited note.py", "diff": "-old\n+new\n"}},
                        {"kind": "semantic_cell", "payload": {"cell": "table", "columns": ["a", "b"], "rows": [["1", "2"]]}},
                        {"kind": "semantic_cell", "payload": {"cell": "markdown", "text": "**safe** [link](javascript:alert(1)) ![img](http://evil/x.png)"}},
                        {"kind": "run_finished", "payload": {"run_state": "ok", "exception": null}}
                    ]
                },
                {
                    "id": "worker", "purpose": "worker build", "state": "running",
                    "read_only": false, "unread": 0,
                    "tools_executed": ["automata.terminal.run", "automata.knowledge.search"],
                    "events": [{"kind": "mystery_event", "payload": {"text": "unknown payload"}}]
                }
            ]
        }))?;
        let html = super::render_terminals(&snapshot);
        assert!(html.contains("data-testid=\"terminal-main\""), "{html}");
        assert!(html.contains("data-testid=\"terminal-worker\""), "{html}");
        assert!(html.contains("primary python"), "{html}");
        assert!(html.contains("2 unread"), "{html}");
        assert!(!html.contains("semantic-diff"), "{html}");
        assert!(!html.contains("terminal-code"), "{html}");
        assert!(html.contains("1 stdout line"), "{html}");
        assert!(html.contains("unknown payload"), "{html}");
        super::with_app(|app| {
            app.expanded_cells
                .insert(String::from("run:main:main-run-1"));
        });
        let expanded = super::render_terminals(&snapshot);
        assert!(expanded.contains("semantic-diff"), "{expanded}");
        assert!(expanded.contains("semantic-table"), "{expanded}");
        assert!(
            expanded.contains("**safe**") || expanded.contains("<strong>safe</strong>"),
            "{expanded}"
        );
        assert!(!expanded.contains("javascript:"), "{expanded}");
        assert!(!expanded.contains("http://evil"), "{expanded}");
        assert!(expanded.contains("unknown payload"), "{expanded}");
        assert!(expanded.contains("terminal-run-main"), "{expanded}");
        super::with_app(super::AppState::clear_cell_state);
        assert!(
            html.contains(r#"data-testid="terminal-tools-main""#),
            "{html}"
        );
        assert!(html.contains("automata.fs.edit"), "{html}");
        assert!(
            html.contains(r#"data-testid="terminal-tools-worker""#),
            "{html}"
        );
        assert!(html.contains("automata.knowledge.search"), "{html}");
        let mut observer = snapshot;
        observer.read_only = true;
        let observer_html = super::render_terminals(&observer);
        assert!(observer_html.contains("observer-badge"), "{observer_html}");
        assert!(
            observer_html.contains("Read-only observer"),
            "{observer_html}"
        );
        assert!(
            !observer_html.contains("terminal-input-main"),
            "{observer_html}"
        );
        assert!(
            !observer_html.contains("data-testid=\"terminal-run-main\""),
            "{observer_html}"
        );
        assert!(super::render_composer(&observer, "").contains("observer-readonly"));
        Ok(())
    }

    #[test]
    fn cells_collapse_by_default_and_show_context_renders_typed_body()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let cell: super::Block = serde_json::from_value(json!({
            "type": "cell", "id": "cell-x", "n": 3, "state": "ok",
            "code": "print(42)", "stdout": "42\n", "result": "42",
            "annotations": ["answer"]
        }))?;
        super::with_app(super::AppState::clear_cell_state);
        let collapsed = super::render_block(&cell, 0);
        assert!(collapsed.contains("cell-toggle-3"), "{collapsed}");
        assert!(
            collapsed.contains(r#"aria-expanded="false""#),
            "{collapsed}"
        );
        assert!(collapsed.contains("1 stdout line"), "{collapsed}");
        assert!(!collapsed.contains(">print<"), "{collapsed}");
        assert!(!collapsed.contains("42\n"), "{collapsed}");
        super::with_app(|app| {
            app.expanded_cells.insert(String::from("id:cell-x"));
        });
        let expanded = super::render_block(&cell, 0);
        assert!(expanded.contains(r#"aria-expanded="true""#), "{expanded}");
        assert!(expanded.contains(">print<"), "{expanded}");
        assert!(expanded.contains(">42<"), "{expanded}");
        assert!(
            expanded.contains("tok-"),
            "AST highlight spans missing: {expanded}"
        );
        assert!(expanded.contains("cell-code-3"), "{expanded}");
        assert!(expanded.contains("cell-result-3"), "{expanded}");

        let failed: super::Block = serde_json::from_value(json!({
            "type": "cell", "id": "cell-failed", "n": 4, "state": "error",
            "code": "boom()", "stdout": "", "result": "",
            "traceback": "AssertionError: boom", "annotations": []
        }))?;
        let failed_html = super::render_block(&failed, 1);
        assert!(
            failed_html.contains(r#"aria-expanded="true""#),
            "{failed_html}"
        );
        assert!(failed_html.contains(">boom<"), "{failed_html}");
        assert!(
            failed_html.contains("AssertionError: boom"),
            "{failed_html}"
        );
        super::with_app(super::AppState::clear_cell_state);

        let context_show: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-context", "show_kind": "markdown",
            "value": "**visible context body**", "fallback": "visible context body",
            "targets": ["context"], "context": {"label": "notes", "keep": true}
        }))?;
        let show_html = super::render_block(&context_show, 2);
        assert!(show_html.contains("visible context body"), "{show_html}");
        assert!(
            show_html.contains("<strong>visible context body</strong>"),
            "{show_html}"
        );
        assert!(
            show_html.contains("show-context-show-context"),
            "{show_html}"
        );
        assert!(!show_html.contains("<details"), "{show_html}");
        Ok(())
    }

    #[test]
    fn global_cell_toggle_expands_and_collapses_every_cell()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: super::Snapshot = serde_json::from_value(json!({
            "epoch": 1, "revision": 1, "status": "complete",
            "session": {"id": "chat", "title": "Cells"},
            "transcript": [
                {"type": "cell", "id": "cell-1", "n": 1, "state": "ok", "code": "a = 1"},
                {"type": "cell", "id": "cell-2", "n": 2, "state": "error", "code": "boom()", "traceback": "bad"}
            ]
        }))?;
        super::with_app(|app| {
            app.snapshot = Some(snapshot.clone());
            app.clear_cell_state();
            super::toggle_all_cells_in_app(app, &snapshot);
        });
        super::with_app(|app| {
            assert!(app.expanded_cells.contains("id:cell-1"));
            assert!(app.expanded_cells.contains("id:cell-2"));
            assert!(!app.collapsed_cells.contains("id:cell-2"));
            super::toggle_all_cells_in_app(app, &snapshot);
            assert!(app.collapsed_cells.contains("id:cell-1"));
            assert!(app.collapsed_cells.contains("id:cell-2"));
            app.clear_cell_state();
            app.snapshot = None;
        });
        Ok(())
    }

    #[test]
    fn display_sanitizers_strip_ansi_links_images_html_and_cap_size() {
        let dirty = "\u{1b}[31mred\u{1b}[0m <script>alert(1)</script> [click](javascript:alert(1)) ![img](data:image/png;base64,AAAA)";
        let clean = super::sanitize_markdown_safe(dirty);
        assert!(!clean.contains('\u{1b}'), "{clean}");
        assert!(!clean.contains("javascript:"), "{clean}");
        assert!(!clean.contains("data:image"), "{clean}");
        assert!(clean.contains("click"), "{clean}");
        assert!(clean.contains("img"), "{clean}");
        let html = super::markdown_to_html(dirty);
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
        let huge = "x".repeat(50_000);
        let capped = super::sanitize_display_text(&huge, 100);
        assert!(capped.chars().count() <= 100, "{}", capped.chars().count());
        assert!(capped.contains("truncated"));
        let unknown = json!({"kind": "mystery", "payload": {"text": "bounded"}});
        assert!(super::terminal_event_text(&unknown).contains("bounded"));
    }
    fn parse_theme_css_blocks(css: &str) -> Vec<(String, Vec<(String, String)>)> {
        let mut blocks = Vec::new();
        let mut lines = css.lines();
        while let Some(line) = lines.next() {
            let trimmed = line.trim();
            let Some(name) = trimmed
                .strip_prefix("[data-theme='")
                .and_then(|rest| rest.strip_suffix("'] {"))
            else {
                continue;
            };
            let mut vars = Vec::new();
            for inner in lines.by_ref() {
                let inner = inner.trim();
                if inner == "}" {
                    break;
                }
                if let Some(body) = inner.strip_suffix(';')
                    && let Some((key, value)) = body.split_once(": ")
                {
                    vars.push((key.trim_start_matches("--").to_owned(), value.to_owned()));
                }
            }
            blocks.push((name.to_owned(), vars));
        }
        blocks
    }

    fn css_outside_token_blocks(css: &str) -> String {
        let mut out = String::new();
        let mut in_block = false;
        for line in css.lines() {
            let trimmed = line.trim();
            if trimmed == ":root {" {
                in_block = true;
                continue;
            }
            if trimmed.starts_with("[data-theme='") {
                if !trimmed.ends_with('}') {
                    in_block = true;
                }
                continue;
            }
            if in_block {
                if trimmed == "}" {
                    in_block = false;
                }
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn first_hex_colour(text: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let mut index = 0;
        while index + 7 <= bytes.len() {
            if bytes[index] == b'#'
                && bytes[index + 1..index + 7]
                    .iter()
                    .all(u8::is_ascii_hexdigit)
            {
                return Some(text[index..index + 7].to_owned());
            }
            index += 1;
        }
        None
    }

    #[test]
    fn web_css_theme_blocks_match_shared_tokens_and_primitives()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let css = include_str!("../styles.css");
        let blocks = parse_theme_css_blocks(css);
        let catalog = automata_ui::ThemeCatalog::bundled();
        assert!(blocks.len() >= 17, "static theme blocks preserved");
        for (name, _) in &blocks {
            catalog
                .get(name)
                .unwrap_or_else(|_| panic!("CSS block for unknown theme {name}"));
        }
        for theme in catalog.themes() {
            let Some((_, vars)) = blocks.iter().find(|(name, _)| name == &theme.name) else {
                continue;
            };
            let map: std::collections::BTreeMap<&str, &str> = vars
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            for role in automata_ui::tokens::TOKEN_ROLE_NAMES {
                assert_eq!(
                    map.get(role).copied(),
                    theme.tokens.role(role),
                    "{} CSS role {role}",
                    theme.name
                );
            }
            assert_eq!(
                map.get("color-scheme").copied(),
                Some(if theme.dark { "dark" } else { "light" }),
                "{} color-scheme",
                theme.name
            );
        }
        for name in ["ayu-dark", "ayu-light", "tokyo-night"] {
            let theme = catalog.get(name)?;
            let snapshot = automata_ui::tokens::snapshot(theme);
            let (_, vars) = blocks
                .iter()
                .find(|(block, _)| block == name)
                .ok_or("missing theme block")?;
            let map: std::collections::BTreeMap<&str, &str> = vars
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            for (role, colour) in &snapshot.roles {
                assert_eq!(map.get(role.as_str()).copied(), Some(colour.as_str()));
            }
        }
        for token in [
            "--space-4: 16px;",
            "--radius: 10px;",
            "--radius-chrome: 2px;",
            "--focus-ring-width: 2px;",
            "--motion-normal: 160ms;",
            "--motion-easing: ease-out;",
            "--touch-target-min: 44px;",
            "--status-observer: var(--focus);",
            "@media (prefers-reduced-motion: reduce)",
        ] {
            assert!(css.contains(token), "missing Web token primitive {token}");
        }
        let outside = css_outside_token_blocks(css);
        assert_eq!(
            first_hex_colour(&outside),
            None,
            "hardcoded hex colour outside token adapter blocks"
        );
        Ok(())
    }

    #[test]
    fn web_primitive_dom_snapshot_is_deterministic()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 2,
            "status": "complete",
            "session": {"id": "chat", "title": "Token primitives"},
            "terminals": [
                {
                    "id": "main", "purpose": "primary python", "state": "running",
                    "read_only": false, "unread": 1,
                    "tools_executed": ["automata.terminal.run", "automata.fs.edit"],
                    "events": [
                        {"kind": "run_started", "payload": {"run_id": "main-run-1", "text": "print('x')"}},
                        {"kind": "output_delta", "payload": {"text": "x\n"}},
                        {"kind": "semantic_cell", "payload": {"cell": "diff", "path": "note.py", "summary": "Edited note.py", "diff": "-old\n+new\n"}},
                        {"kind": "semantic_cell", "payload": {"cell": "table", "columns": ["a", "b"], "rows": [["1", "2"]]}},
                        {"kind": "run_finished", "payload": {"run_state": "ok", "exception": null}}
                    ]
                }
            ]
        }))?;
        super::with_app(|app| {
            app.expanded_cells
                .insert(String::from("run:main:main-run-1"));
        });
        let owner = super::render_terminals(&snapshot);
        let repeat = super::render_terminals(&snapshot);
        super::with_app(super::AppState::clear_cell_state);
        assert_eq!(owner, repeat, "owner DOM snapshot deterministic");
        assert!(owner.contains("terminal-tools"), "{owner}");
        for class in [
            "terminal-view",
            "terminal-panel terminal-running",
            "terminal-state",
            "semantic-cell semantic-diff",
            "semantic-cell semantic-table",
        ] {
            assert!(owner.contains(class), "missing DOM primitive class {class}");
        }
        let mut observer = snapshot;
        observer.read_only = true;
        let observer_html = super::render_terminals(&observer);
        assert!(observer_html.contains("observer-badge"), "{observer_html}");
        assert!(
            !observer_html.contains("terminal-input-main"),
            "{observer_html}"
        );
        if let Ok(dir) = std::env::var("AUTOMATA_SNAPSHOT_DIR") {
            std::fs::create_dir_all(&dir).ok();
            std::fs::write(format!("{dir}/web-primitives-owner.html"), &owner).ok();
            std::fs::write(
                format!("{dir}/web-primitives-observer.html"),
                &observer_html,
            )
            .ok();
        }
        Ok(())
    }
    #[test]
    fn terminal_tabs_replay_journal_observer_and_bounds()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 4,
            "status": "complete",
            "session": {"id": "chat", "title": "Replay browser"},
            "terminals": [
                {
                    "id": "main", "purpose": "primary python", "state": "idle",
                    "read_only": false, "unread": 2,
                    "tools_executed": ["automata.terminal.run", "automata.fs.edit"],
                    "events": [
                        {"seq": 1, "cursor": "c0:1", "run_id": "main-run-1", "kind": "run_started", "payload": {"run_id": "main-run-1", "text": "print('a')", "state": "ok", "cell_index": 0, "generation": "gen-a"}},
                        {"seq": 2, "cursor": "c0:2", "run_id": "main-run-1", "kind": "output_delta", "payload": {"text": "a\\n", "generation": "gen-a"}},
                        {"seq": 3, "cursor": "c0:3", "run_id": "main-run-1", "kind": "run_finished", "payload": {"run_id": "main-run-1", "run_state": "ok", "generation": "gen-b"}}
                    ]
                },
                {
                    "id": "worker", "purpose": "worker build", "state": "running",
                    "read_only": false, "unread": 0,
                    "events": [
                        {"seq": 1, "cursor": "c0:1", "run_id": "worker-run-1", "kind": "run_started", "payload": {"run_id": "worker-run-1", "text": "build()", "state": "running", "cell_index": 1}}
                    ]
                }
            ]
        }))?;
        let owner = super::render_terminals(&snapshot);
        for needle in [
            r#"data-testid="terminal-tabs""#,
            r#"data-testid="terminal-tab-main""#,
            r##"href="#terminal-main""##,
            r#"aria-label="main: primary python, idle, 2 unread""#,
            r#"data-testid="terminal-tab-worker""#,
            r#"data-testid="terminal-tools-main""#,
            "automata.fs.edit",
            r#"data-testid="replay-journal""#,
            r#"data-testid="replay-run-main-run-1""#,
            r#"data-testid="replay-review-main-run-1""#,
            r#"data-testid="replay-fork-main-run-1""#,
            "changed generation components",
            "live re-execution can diverge",
        ] {
            assert!(owner.contains(needle), "owner missing {needle}: {owner}");
        }
        assert!(
            !owner.contains("snapshot-rev-"),
            "unrecorded generation must not invent a snapshot revision: {owner}"
        );
        super::with_app(|app| {
            app.replay_review = Some((String::from("main"), String::from("main-run-1")));
        });
        let expanded = super::render_terminals(&snapshot);
        assert!(expanded.contains(r#"data-testid="replay-detail-main-run-1""#));
        assert!(expanded.contains(r#"aria-expanded="true""#));
        assert!(expanded.contains(r#"data-testid="replay-event-main-run-1-2""#));
        assert!(expanded.contains("output_delta"), "{expanded}");
        super::with_app(|app| app.replay_review = None);

        let mut observer = snapshot;
        observer.read_only = true;
        let observer_html = super::render_terminals(&observer);
        assert!(observer_html.contains(r#"data-testid="observer-badge""#));
        assert!(observer_html.contains(r#"data-testid="replay-review-main-run-1""#));
        assert!(!observer_html.contains("replay-fork-"), "{observer_html}");
        assert!(
            !observer_html.contains("terminal-input-main"),
            "{observer_html}"
        );
        assert!(
            !observer_html.contains("terminal-run-main"),
            "{observer_html}"
        );

        let many = bounded_terminal_events(600);
        let bounded: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 1,
            "session": {"id": "chat", "title": "Bounded"},
            "terminals": [{
                "id": "main", "purpose": "bounded", "state": "idle", "unread": 0,
                "events": many
            }]
        }))?;
        let bounded_html = super::render_terminals(&bounded);
        assert!(bounded_html.contains(r#"data-testid="terminal-omitted-main""#));
        assert!(bounded_html.contains("earlier event(s) omitted"));
        assert!(
            bounded_html.len() < 200_000,
            "bounded DOM {}",
            bounded_html.len()
        );
        Ok(())
    }

    fn bounded_terminal_events(count: u64) -> Vec<Value> {
        let mut many = Vec::new();
        for index in 0..count {
            let kind = if index % 3 == 0 {
                "run_started"
            } else {
                "output_delta"
            };
            many.push(json!({
                "seq": index + 1,
                "cursor": format!("c0:{}", index + 1),
                "run_id": format!("run-{}", index / 3),
                "kind": kind,
                "payload": {"run_id": format!("run-{}", index / 3), "text": "x", "state": "ok"}
            }));
        }
        many
    }

    #[test]
    fn live_announcer_and_help_cover_accessibility_state()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 1,
            "status": "permission",
            "session": {"id": "chat", "title": "Live"},
            "terminals": [
                {"id": "main", "state": "running", "unread": 2},
                {"id": "worker", "state": "idle", "unread": 0}
            ]
        }))?;
        let announcement = super::live_announcement_text(&snapshot);
        assert!(announcement.contains("Session Live"), "{announcement}");
        assert!(
            announcement.contains("waiting for permission"),
            "{announcement}"
        );
        assert!(
            announcement.contains("1 terminal(s) running"),
            "{announcement}"
        );
        assert!(
            announcement.contains("2 unread terminal update(s)"),
            "{announcement}"
        );
        let index = include_str!("../index.html");
        assert!(index.contains(r#"id="live-announcer""#));
        assert!(index.contains(r#"aria-live="polite""#));
        assert!(index.contains(r#"role="status""#));
        let help = super::render_help();
        assert!(help.contains("Keyboard shortcuts"), "{help}");
        assert!(help.contains("Esc"), "{help}");
        let css = include_str!("../styles.css");
        for needle in [
            ".terminal-tabs",
            ".terminal-tab",
            ".replay-journal",
            ".replay-run",
        ] {
            assert!(css.contains(needle), "missing CSS {needle}");
        }
        Ok(())
    }
    #[test]
    fn large_terminal_output_render_is_bounded_and_fast()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut events = Vec::with_capacity(5000);
        for index in 0..5000u64 {
            events.push(json!({
                "seq": index + 1,
                "cursor": format!("c0:{}", index + 1),
                "run_id": format!("run-{}", index / 5),
                "kind": if index % 5 == 0 { "run_started" } else { "output_delta" },
                "payload": {"run_id": format!("run-{}", index / 5), "text": "x".repeat(64), "state": "ok"}
            }));
        }
        let snapshot: Snapshot = serde_json::from_value(json!({
            "epoch": 1,
            "revision": 1,
            "session": {"id": "chat", "title": "Large output"},
            "terminals": [{"id": "main", "purpose": "large", "state": "idle", "unread": 0, "events": events}]
        }))?;
        let started = std::time::Instant::now();
        let html = super::render_terminals(&snapshot);
        let elapsed = started.elapsed().as_millis();
        assert!(html.contains(r#"data-testid="terminal-omitted-main""#));
        assert!(html.contains(r#"data-testid="replay-omitted-main""#));
        assert!(html.len() < 200_000, "bounded DOM was {} bytes", html.len());
        assert!(elapsed < 250, "render took {elapsed}ms, over 250ms budget");
        Ok(())
    }
    #[test]
    fn rework_workspace_tabs_terminals_and_pretty_shows_render()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        assert_pretty_show_blocks_render()?;
        let snapshot: super::Snapshot = serde_json::from_value(json!({
            "epoch": 1, "revision": 2, "status": "complete",
            "session": {"id": "chat", "title": "Studio", "status": "complete"},
            "context": {
                "used": 120, "window": 1000, "percent": 12, "measured": true,
                "sections": [{"label": "System", "tokens": 20}],
                "rounds": [{"turn": 1, "round": 1, "prompt_tokens": 20, "completion_tokens": 4,
                    "messages": [{"role": "user", "n": 1, "tokens_est": 12, "text": "Check the parser"}]}]
            },
            "repl": {"count": 0, "annotations": []},
            "terminals": [
                {"id": "worker", "purpose": "worker build", "state": "running", "unread": 0,
                 "tools_executed": ["automata.terminal.run"], "events": [{"kind": "run_started", "payload": {"run_id": "w1", "text": "build()"}}]},
                {"id": "main", "purpose": "primary python", "state": "idle", "unread": 1,
                 "tools_executed": ["automata.terminal.run"], "events": [{"kind": "output_delta", "payload": {"text": "ready\n"}}]}
            ],
            "sessions": [{"id": "chat", "title": "Studio", "status": "complete", "active": true}],
            "open_sessions": [{"id": "chat", "title": "Studio", "status": "complete", "active": true}],
            "workspace": {"name": "studio", "path": "/workspace/studio"}
        }))?;
        let tabs = super::render_workspace_tabs(&snapshot);
        for needle in [
            "data-testid=\"workspace-tabs\"",
            "data-testid=\"view-tab-terminals\"",
            "<span class=\"workspace-tab-count\">2</span>",
            "data-testid=\"view-tab-context\"",
            "<span class=\"workspace-tab-count\">12%</span>",
        ] {
            assert!(tabs.contains(needle), "tabs missing {needle}: {tabs}");
        }
        let terminals = super::render_terminals_view(&snapshot, Some("worker"));
        for needle in [
            "data-testid=\"terminal-tab-main\"",
            "data-testid=\"terminal-tab-worker\"",
            "data-act=\"terminal-select:main\"",
            "aria-selected=\"true\" data-act=\"terminal-select:worker\"",
            "data-testid=\"terminal-worker\"",
            "worker build",
        ] {
            assert!(
                terminals.contains(needle),
                "terminals missing {needle}: {terminals}"
            );
        }
        assert!(
            !terminals.contains("data-testid=\"terminal-main\""),
            "only the selected terminal pane renders: {terminals}"
        );
        let context = super::render_context_view(&snapshot);
        for needle in [
            "data-testid=\"context-view\"",
            "data-testid=\"context-round-0\"",
            "Check the parser",
            "context-rounds",
        ] {
            assert!(
                context.contains(needle),
                "context missing {needle}: {context}"
            );
        }
        let summary = super::render_terminal_summary(&snapshot);
        assert!(
            summary.contains("data-testid=\"terminal-summary-card\""),
            "{summary}"
        );
        assert!(summary.contains("1 running"), "{summary}");
        assert!(summary.contains("1 unread"), "{summary}");
        let sidebar = super::render_sidebar(&snapshot);
        assert!(
            sidebar.contains("data-testid=\"sidebar-terminal-main\""),
            "{sidebar}"
        );
        assert!(
            sidebar.contains("data-testid=\"sidebar-terminal-worker\""),
            "{sidebar}"
        );
        Ok(())
    }

    fn assert_pretty_show_blocks_render() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let diff: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-diff", "show_kind": "diff",
            "value": {"path": "src/parser.py", "hunks": [{"line": 186, "removed": ["old"], "added": ["new"]}]},
            "fallback": "src/parser.py", "targets": ["user"]
        }))?;
        let diff_html = super::render_block(&diff, 0);
        for needle in [
            "show-diff",
            "show-diff-line remove",
            "show-diff-line add",
            "src/parser.py",
            "+1 -1",
        ] {
            assert!(
                diff_html.contains(needle),
                "diff missing {needle}: {diff_html}"
            );
        }
        let table: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-table", "show_kind": "table",
            "value": {"headers": ["gate", "ms"], "rows": [["unit", 12], ["integration", 84]]},
            "fallback": "gate ms", "targets": ["user"]
        }))?;
        let table_html = super::render_block(&table, 0);
        for needle in ["show-table", "<th>gate</th>", "<td class=\"num\">84</td>"] {
            assert!(
                table_html.contains(needle),
                "table missing {needle}: {table_html}"
            );
        }
        let tree: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-tree", "show_kind": "tree",
            "value": {"root": "src", "nodes": [{"path": "parser.py", "status": "M", "added": 2}]},
            "fallback": "src", "targets": ["user"]
        }))?;
        let tree_html = super::render_block(&tree, 0);
        for needle in ["show-tree", "show-tree-root", "parser.py", "status-M", "+2"] {
            assert!(
                tree_html.contains(needle),
                "tree missing {needle}: {tree_html}"
            );
        }
        let json_block: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-json", "show_kind": "json",
            "value": {"ok": true, "passed": 14}, "fallback": "{}", "targets": ["user"]
        }))?;
        let json_html = super::render_block(&json_block, 0);
        for needle in ["show-json", "json-key", "ok", "json-number", "14"] {
            assert!(
                json_html.contains(needle),
                "json missing {needle}: {json_html}"
            );
        }
        let markdown: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-md", "show_kind": "markdown",
            "value": "## Verification\n\n**passed**", "fallback": "Verification",
            "targets": ["user", "context"], "context": {"label": "verification", "keep": true}
        }))?;
        let markdown_html = super::render_block(&markdown, 0);
        for needle in [
            "show-markdown",
            "<h2>Verification</h2>",
            "<strong>passed</strong>",
            "show-context",
            "keep",
        ] {
            assert!(
                markdown_html.contains(needle),
                "markdown missing {needle}: {markdown_html}"
            );
        }
        Ok(())
    }

    #[test]
    fn style_options_merge_builtin_and_plugin_styles()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot = super::Snapshot {
            plugin_control: json!({
                "styles": [
                    {"name": "atrium", "label": "Atrium", "description": "plugin atrium"},
                    {"name": "custom-soft", "label": "Custom Soft", "description": "from a Go plugin"}
                ]
            }),
            ..super::Snapshot::default()
        };
        let options = super::style_options(&snapshot);
        for name in ["pulse", "custom-soft"] {
            assert!(
                options.iter().any(|(item, _, _)| item == name),
                "missing style {name}: {options:?}"
            );
        }
        for retired in ["loom", "folio", "nocturne", "foundry", "ayu-slate"] {
            assert!(
                !options.iter().any(|(item, _, _)| item == retired),
                "retired style {retired} leaked: {options:?}"
            );
        }
        let themes = super::theme_options(&snapshot);
        assert!(
            themes.len() >= 45,
            "expected tinty theme catalog: {}",
            themes.len()
        );
        assert!(themes.iter().any(|(name, _)| name == "signal"));
        assert!(themes.iter().any(|(name, _)| name == "dracula"));
        assert!(themes.iter().any(|(name, _)| name == "rose-pine-moon"));
        assert_eq!(
            options
                .iter()
                .find(|(item, _, _)| item == "custom-soft")
                .map(|(_, label, desc)| (label.as_str(), desc.as_str())),
            Some(("Custom Soft", "from a Go plugin"))
        );
        let snapshot: super::Snapshot = serde_json::from_value(json!({
            "session": {"id": "chat", "title": "Styles"},
            "style": "custom-soft",
            "theme": "dracula",
            "plugin_control": {"styles": [{"name": "custom-soft", "label": "Custom Soft"}]}
        }))?;
        let topbar = super::render_topbar(&snapshot, super::ConnectionState::Connected);
        assert!(
            topbar.contains(r#"value="custom-soft" selected"#),
            "{topbar}"
        );
        assert!(topbar.contains("Custom Soft"), "{topbar}");
        assert!(topbar.contains(r#"data-testid="theme-select""#), "{topbar}");
        assert!(topbar.contains(r#"value="dracula" selected"#), "{topbar}");
        Ok(())
    }

    #[test]
    fn show_latex_markdown_math_and_media_render_safely()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let latex: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-tex", "show_kind": "latex",
            "value": "\\frac{1}{2} + \\sqrt{x^2}", "fallback": "", "targets": ["user"]
        }))?;
        let latex_html = super::render_block(&latex, 0);
        assert!(
            latex_html.contains("1/2 + \u{221a}(x\u{00b2})"),
            "{latex_html}"
        );
        assert!(!latex_html.contains("\\frac"), "{latex_html}");

        let markdown: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-math-md", "show_kind": "markdown",
            "value": "Inline $x^2$ and $$\\frac{1}{3}$$", "fallback": "",
            "targets": ["user"]
        }))?;
        let markdown_html = super::render_block(&markdown, 0);
        assert!(markdown_html.contains("x\u{00b2}"), "{markdown_html}");
        assert!(markdown_html.contains("1/3"), "{markdown_html}");
        assert!(!markdown_html.contains("\\frac"), "{markdown_html}");

        let image: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-img", "show_kind": "image",
            "value": {
                "path": "assets/chart.png", "alt": "Parser chart",
                "caption": "Flow", "width": 320, "height": 180
            },
            "fallback": "image fallback", "targets": ["user"]
        }))?;
        let image_html = super::render_block(&image, 0);
        for needle in [
            "show-img",
            "show-image",
            "src=\"/api/media?path=assets%2Fchart.png\"",
            "alt=\"Parser chart\"",
            "width=\"320\"",
            "height=\"180\"",
            "<figcaption>Flow</figcaption>",
            "image/png | 320x180",
        ] {
            assert!(
                image_html.contains(needle),
                "image missing {needle}: {image_html}"
            );
        }

        let video: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-vid", "show_kind": "video",
            "value": {
                "attachment": "att-video", "mime": "video/mp4",
                "duration_ms": 1500,
                "poster": {"path": "media/poster.png"},
                "caption": "Walkthrough"
            },
            "fallback": "video fallback", "targets": ["user"]
        }))?;
        let video_html = super::render_block(&video, 0);
        for needle in [
            "show-video",
            "<video controls preload=\"metadata\" poster=\"/api/media?path=media%2Fposter.png\">",
            "<source src=\"/api/attachment/att-video\" type=\"video/mp4\" />",
            "video/mp4 | 1500 ms",
            "<figcaption>Walkthrough</figcaption>",
        ] {
            assert!(
                video_html.contains(needle),
                "video missing {needle}: {video_html}"
            );
        }

        let unsafe_image: super::Block = serde_json::from_value(json!({
            "type": "show", "id": "show-bad", "show_kind": "image",
            "value": {"path": "../secret.png"},
            "fallback": "Unsafe fallback", "targets": ["user"]
        }))?;
        let unsafe_html = super::render_block(&unsafe_image, 0);
        assert!(unsafe_html.contains("Unsafe fallback"), "{unsafe_html}");
        assert!(unsafe_html.contains("Unavailable:"), "{unsafe_html}");
        assert!(!unsafe_html.contains("<img"), "{unsafe_html}");
        Ok(())
    }

    #[test]
    fn pulse_statusline_sidebar_pin_and_agent_hub_render()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "status": "complete",
            "session": {
                "id": "s1", "title": "Pulse task", "branch": "feat/pulse",
                "model": "deepseek-flash", "status": "complete"
            },
            "sessions": [
                {"id": "s1", "title": "Pulse task", "status": "complete", "cells": 3, "active": true, "branch": "feat/pulse"},
                {"id": "s2", "title": "Other task", "status": "error", "cells": 0, "active": false, "branch": "main"}
            ],
            "workspace": {"name": "automata", "path": "/workspace/automata"},
            "effort": {"level": "high", "model": "deepseek-flash", "offered": ["high"]},
            "context": {"used": 51200, "window": 1_048_576, "percent": 5},
            "subagents": [
                {"id": "sub_1", "name": "Scout", "role": "explorer", "task": "Inspect parser", "model": "deepseek-flash", "effort": "low", "tokens": 1820, "tools": ["read"], "status": "complete", "read_only": true, "finding": "Delimiter closes before commit", "activity": "read parser.py", "trace": ["spawned", "read parser.py", "completed"]},
                {"id": "sub_2", "name": "Verifier", "role": "tester", "task": "Run tests", "model": "deepseek-flash", "effort": "low", "tokens": 940, "tools": ["repl"], "status": "running", "read_only": false, "finding": "14 passed", "activity": "pytest", "trace": ["run pytest"]}
            ]
        }))?;
        let options = super::style_options(&snapshot);
        assert!(
            options
                .iter()
                .any(|(name, label, _)| name == "pulse" && label == "Pulse")
        );
        let statusline = super::render_pulse_statusline(&snapshot);
        assert!(statusline.contains(r#"data-testid="pulse-statusline""#));
        assert!(statusline.contains("deepseek-flash"), "{statusline}");
        assert!(statusline.contains("feat/pulse"), "{statusline}");
        assert!(statusline.contains("2 subagents"), "{statusline}");
        assert!(
            statusline.contains(r#"data-act="view:debug""#),
            "{statusline}"
        );
        super::with_app(|app| {
            app.session_filter = String::from("other");
            app.pinned_sessions.insert(String::from("s1"));
        });
        let sidebar = super::render_sidebar(&snapshot);
        assert!(sidebar.contains("Other task"), "{sidebar}");
        assert!(
            sidebar.contains(r#"data-testid="session-filter""#),
            "{sidebar}"
        );
        assert!(
            !sidebar.contains(r#"data-testid="session-s1""#),
            "{sidebar}"
        );
        super::with_app(|app| app.session_filter.clear());
        let sidebar = super::render_sidebar(&snapshot);
        assert!(sidebar.contains("Pinned"), "{sidebar}");
        assert!(
            sidebar.contains(r#"data-testid="session-pin-s1""#),
            "{sidebar}"
        );
        super::with_app(|app| {
            app.pinned_sessions.clear();
            app.subagent_selected = Some(String::from("sub_2"));
        });
        let sidebar = super::render_sidebar(&snapshot);
        assert!(
            sidebar.contains(r#"data-testid="session-pin-s1""#),
            "{sidebar}"
        );
        let hub = super::render_subagents_view(&snapshot);
        assert!(hub.contains("Agent Hub"), "{hub}");
        assert!(hub.contains(r#"data-testid="subagent-row-sub_1""#), "{hub}");
        assert!(hub.contains(r#"data-testid="subagent-row-sub_2""#), "{hub}");
        assert!(hub.contains("Run tests"), "{hub}");
        assert!(hub.contains("pytest"), "{hub}");
        assert!(hub.contains(r#"data-testid="subagent-inspector""#), "{hub}");
        assert!(
            hub.contains(r#"data-testid="subagent-trace-sub_2""#),
            "{hub}"
        );
        assert!(hub.contains(r#"data-testid="agent-activity-log""#), "{hub}");
        assert!(
            hub.contains(
                r#"aria-selected="true" class="subagent-row agent-row selected" data-act="subagent-select:sub_2""#
            ),
            "{hub}"
        );
        super::with_app(|app| app.subagent_filter = String::from("inspect"));
        let hub = super::render_subagents_view(&snapshot);
        assert!(hub.contains("Inspect parser"), "{hub}");
        assert!(
            !hub.contains(r#"data-testid="subagent-row-sub_2""#),
            "{hub}"
        );
        super::with_app(|app| {
            app.subagent_filter.clear();
            app.subagent_selected = None;
        });
        let welcome = super::render_pulse_welcome(&snapshot);
        assert!(welcome.contains(r#"data-testid="welcome-banner""#));
        assert!(welcome.contains("Other task"), "{welcome}");
        assert!(welcome.contains("deepseek-flash"), "{welcome}");
        Ok(())
    }
    #[test]
    fn tinty_catalog_ast_styles_and_highlighter_are_complete()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let catalog = automata_ui::ThemeCatalog::bundled();
        assert!(catalog.themes().len() >= 45);
        let tinty = catalog.get("dracula")?;
        assert!(automata_ui::SYNTAX_ROLE_NAMES.len() >= 40);
        let css = super::theme_syntax_css(tinty);
        for role in [
            "keyword.function",
            "function.definition",
            "variable.member",
            "invalid",
        ] {
            assert!(
                css.contains(&format!(".{}", super::syntax_role_class(role))),
                "{role}"
            );
        }
        assert!(
            css.contains("background-color:"),
            "highlight backgrounds present"
        );
        let html = super::highlight_code_html("def build(x): return parse(x.y) + 1.5", "python");
        assert!(html.contains("tok-keyword_function"), "{html}");
        assert!(html.contains("tok-function_definition"), "{html}");
        assert!(html.contains("tok-function_call"), "{html}");
        assert!(html.contains("tok-variable_member"), "{html}");
        assert!(html.contains("tok-number_float"), "{html}");
        Ok(())
    }

    #[test]
    fn a_session_row_names_its_workspace() {
        let session = super::SessionSummary {
            title: String::from("B session"),
            workspace_name: String::from("wsB"),
            status: String::from("complete"),
            ..Default::default()
        };
        let html = super::render_session_row(&session, super::PinState::Unpinned);
        assert!(html.contains("B session"), "{html}");
        assert!(html.contains("wsB"), "{html}");
    }
}
