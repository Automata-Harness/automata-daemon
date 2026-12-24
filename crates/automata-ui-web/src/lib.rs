//! Rust/WASM frontend for Automata.
//!
//! The frontend owns a pure Rust DOM renderer over the snapshot/action
//! contract. It shares theme tokens with the native clients through
//! `automata-ui` and connects to the Rust web backend over SSE and JSON.

// Recovered TUI/web/gui/lsp clients predate strict clippy adoption; their
// behaviour is covered by the TUI and web gate tests.
#![allow(
    clippy::assigning_clones,
    clippy::bool_assert_comparison,
    clippy::bool_to_int_with_if,
    clippy::branches_sharing_code,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::collapsible_if,
    clippy::collapsible_match,
    dead_code,
    clippy::assert_is_empty,
    clippy::manual_assert_eq,
    clippy::needless_borrow,
    clippy::single_char_pattern,
    clippy::derivable_impls,
    clippy::doc_link_with_quotes,
    clippy::doc_markdown,
    clippy::double_must_use,
    clippy::empty_line_after_doc_comments,
    clippy::expect_used,
    clippy::field_reassign_with_default,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::future_not_send,
    clippy::if_not_else,
    clippy::if_same_then_else,
    clippy::items_after_statements,
    clippy::manual_checked_ops,
    clippy::manual_clamp,
    clippy::manual_div_ceil,
    clippy::manual_is_multiple_of,
    clippy::manual_is_variant_and,
    clippy::map_unwrap_or,
    clippy::match_like_matches_macro,
    clippy::match_same_arms,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::needless_continue,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_pass_by_value,
    clippy::nonminimal_bool,
    clippy::option_if_let_else,
    clippy::or_fun_call,
    clippy::redundant_clone,
    clippy::semicolon_if_nothing_returned,
    clippy::significant_drop_in_scrutinee,
    clippy::significant_drop_tightening,
    clippy::single_match_else,
    clippy::struct_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unnested_or_patterns,
    clippy::unnecessary_join,
    clippy::unreadable_literal,
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::unwrap_used,
    clippy::useless_format,
    clippy::useless_let_if_seq
)]

use std::cell::RefCell;
use std::collections::HashSet;

use automata_ui::ThemeCatalog;
use automata_ui::custom_pane::{
    CustomPaneSpec, PanePrimitive, PaneRender, parse_custom_pane, sandbox_html_document,
};
use automata_ui::document::{
    ActionId, Intrinsic, ResolvedItem, ResolvedNode, Scalar, SurfaceFeatures, UiDocument, UiSurface,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    Document, Element, Event, EventSource, HtmlElement, HtmlInputElement, HtmlSelectElement,
    HtmlTextAreaElement, KeyboardEvent, MessageEvent, Window,
};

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
    run: RunInfo,
    #[serde(default)]
    effort: EffortInfo,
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
    automations: Value,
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
    caption: String,
    #[serde(default)]
    seconds: f64,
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
    considered_rules: Vec<String>,
    #[serde(default)]
    default: String,
    #[serde(default)]
    decision: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    expires_in_ms: Option<u64>,
    #[serde(default)]
    suggestions: Vec<String>,
    #[serde(default)]
    questions: Vec<String>,
    #[serde(default)]
    annotations: Vec<String>,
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

struct AppState {
    snapshot: Option<Snapshot>,
    expanded_thoughts: HashSet<String>,
    expanded_tracebacks: HashSet<usize>,
    inspector_tab: String,
    sidebar_open: bool,
    inspector_open: bool,
    palette_open: bool,
    palette_query: String,
    palette_index: usize,
    help_open: bool,
    artifact: Option<(String, String, String, String)>,
    density_compact: bool,
    draft: String,
    error: Option<String>,
    notice: Option<String>,
    mobile_init: bool,
    connected: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            snapshot: None,
            expanded_thoughts: HashSet::new(),
            expanded_tracebacks: HashSet::new(),
            inspector_tab: String::from("context"),
            sidebar_open: true,
            inspector_open: true,
            palette_open: false,
            palette_query: String::new(),
            palette_index: 0,
            help_open: false,
            artifact: None,
            density_compact: false,
            draft: String::new(),
            error: None,
            notice: None,
            mobile_init: false,
            connected: false,
        }
    }
}

thread_local! {
    static APP: RefCell<AppState> = RefCell::new(AppState::default());
}

fn with_app<R>(f: impl FnOnce(&mut AppState) -> R) -> R {
    APP.with(|cell| f(&mut cell.borrow_mut()))
}

fn accept_snapshot(snapshot: Snapshot) -> bool {
    with_app(|app| {
        if let Some(current) = &app.snapshot {
            if snapshot.epoch < current.epoch
                || (snapshot.epoch == current.epoch && snapshot.revision < current.revision)
            {
                return false;
            }
        }
        app.snapshot = Some(snapshot);
        app.connected = true;
        true
    })
}

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
    let document = window
        .document()
        .ok_or_else(|| JsValue::from_str("no document"))?;
    install_listeners(&window, &document)?;
    render_loading(&document);
    let window_clone = window.clone();
    spawn_local(async move {
        if let Ok(value) = fetch_json(&window_clone, "/api/state", None).await {
            if let Ok(snapshot) = serde_json::from_value::<Snapshot>(value) {
                with_app(|app| {
                    if !app.mobile_init {
                        let width = window_clone
                            .inner_width()
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(1280.0);
                        if width <= 1000.0 {
                            app.sidebar_open = false;
                        }
                        if width <= 1220.0 {
                            app.inspector_open = false;
                        }
                        app.mobile_init = true;
                    }
                });
                if accept_snapshot(snapshot) {
                    draw(&window_clone, &document);
                }
            }
        }
        connect_stream(window_clone);
    });
    Ok(())
}

fn connect_stream(window: Window) {
    let Ok(source) = EventSource::new("/api/events") else {
        return;
    };
    let window_for_message = window.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        if let Some(data) = event.data().as_string() {
            if let Ok(snapshot) = serde_json::from_str::<Snapshot>(&data) {
                if accept_snapshot(snapshot) {
                    if let Some(document) = window_for_message.document() {
                        draw(&window_for_message, &document);
                    }
                }
            }
        }
    });
    source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    on_message.forget();
    let window_for_error = window.clone();
    let on_error = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        with_app(|app| app.connected = false);
        if let Some(document) = window_for_error.document() {
            draw(&window_for_error, &document);
        }
    });
    source.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();
    std::mem::forget(source);
}

async fn fetch_json(window: &Window, path: &str, body: Option<Value>) -> Result<Value, JsValue> {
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
}

fn post_action(action: Value) {
    let window = web_sys::window().expect("window");
    let document = window.document().expect("document");
    let action_type = action
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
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
                        with_app(|app| app.error = Some(error.to_owned()));
                    }
                } else if let Ok(snapshot) = serde_json::from_value::<Snapshot>(value) {
                    if accept_snapshot(snapshot) {
                        with_app(|app| {
                            app.error = None;
                            app.notice = None;
                            if action_type == "submit" || action_type == "plugin_command" {
                                if action_type == "submit" || app.draft.trim().starts_with('/') {
                                    app.draft.clear();
                                }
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
                with_app(|app| app.error = Some(message));
            }
        }
        draw(&window, &document);
    });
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
                    snapshot.style = name.to_owned();
                }
            }
            "apply_theme" => {
                if let (Some(name), Some(snapshot)) = (
                    effect.get("theme").and_then(Value::as_str),
                    app.snapshot.as_mut(),
                ) {
                    snapshot.theme = name.to_owned();
                }
            }
            _ => {}
        }
    }
}

fn install_listeners(window: &Window, document: &Document) -> Result<(), JsValue> {
    let click_window = window.clone();
    let on_click = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(target) = event
            .target()
            .and_then(|target| target.dyn_into::<Element>().ok())
        else {
            return;
        };
        let mut current = Some(target);
        let mut action: Option<String> = None;
        while let Some(element) = current {
            if let Some(value) = element.get_attribute("data-act") {
                action = Some(value);
                break;
            }
            current = element.parent_element();
        }
        let Some(action) = action else { return };
        handle_click(&click_window, &action);
    });
    document.add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref())?;
    on_click.forget();

    let input_window = window.clone();
    let on_input = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(target) = event
            .target()
            .and_then(|target| target.dyn_into::<Element>().ok())
        else {
            return;
        };
        let testid = target.get_attribute("data-testid").unwrap_or_default();
        match testid.as_str() {
            "composer-input" => {
                if let Ok(input) = target.clone().dyn_into::<HtmlTextAreaElement>() {
                    let value = input.value();
                    with_app(|app| app.draft = value);
                }
            }
            "palette-input" => {
                if let Ok(input) = target.clone().dyn_into::<HtmlInputElement>() {
                    let value = input.value();
                    with_app(|app| {
                        app.palette_query = value;
                        app.palette_index = 0;
                    });
                    if let Some(document) = input_window.document() {
                        draw(&input_window, &document);
                    }
                }
            }
            _ => {}
        }
    });
    document.add_event_listener_with_callback("input", on_input.as_ref().unchecked_ref())?;
    on_input.forget();

    let change_window = window.clone();
    let on_change = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(target) = event
            .target()
            .and_then(|target| target.dyn_into::<Element>().ok())
        else {
            return;
        };
        let testid = target.get_attribute("data-testid").unwrap_or_default();
        match testid.as_str() {
            "style-select" => {
                if let Ok(select) = target.clone().dyn_into::<HtmlSelectElement>() {
                    post_action(json!({"type": "set_style", "style": select.value()}));
                }
            }
            "effort-select" => {
                if let Ok(select) = target.clone().dyn_into::<HtmlSelectElement>() {
                    post_action(json!({"type": "set_effort", "level": select.value()}));
                }
            }
            "agent-select" => {
                if let Ok(select) = target.clone().dyn_into::<HtmlSelectElement>() {
                    with_app(|app| {
                        if let Some(snapshot) = app.snapshot.as_mut() {
                            let _ = snapshot;
                        }
                    });
                    let _ = change_window;
                    let _ = select;
                }
            }
            _ => {}
        }
    });
    document.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref())?;
    on_change.forget();

    let key_window = window.clone();
    let on_keydown = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        handle_keydown(&key_window, &event);
    });
    document.add_event_listener_with_callback("keydown", on_keydown.as_ref().unchecked_ref())?;
    on_keydown.forget();

    let resize_window = window.clone();
    let on_resize = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        if let Some(document) = resize_window.document() {
            draw(&resize_window, &document);
        }
    });
    window.add_event_listener_with_callback("resize", on_resize.as_ref().unchecked_ref())?;
    on_resize.forget();
    Ok(())
}

fn handle_click(window: &Window, action: &str) {
    if let Some(id) = action.strip_prefix("plugin-command:") {
        post_action(json!({"type": "plugin_command", "id": id}));
        return;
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
        return;
    }
    if let Some(id) = action.strip_prefix("automation-run:") {
        post_action(json!({"type": "automation_run_now", "id": id}));
        return;
    }
    if let Some(id) = action.strip_prefix("automation-approve:") {
        post_action(json!({"type": "automation_approve", "occurrence": id, "approve": true}));
        return;
    }
    if let Some(id) = action.strip_prefix("automation-deny:") {
        post_action(json!({"type": "automation_approve", "occurrence": id, "approve": false}));
        return;
    }
    if action == "automation-pause" {
        post_action(json!({"type": "automation_pause"}));
        return;
    }
    if action == "automation-resume" {
        post_action(json!({"type": "automation_resume"}));
        return;
    }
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
                with_app(|app| app.inspector_open = !app.inspector_open);
                redraw(window);
            }
            "dismiss" => {
                with_app(|app| app.error = None);
                redraw(window);
            }
            _ => {}
        }
        return;
    }
    if let Some(style) = action.strip_prefix("style:") {
        post_action(json!({"type": "set_style", "style": style}));
        return;
    }
    if let Some(id) = action.strip_prefix("session:") {
        post_action(json!({"type": "select_session", "session": id}));
        return;
    }
    if let Some(rest) = action.strip_prefix("permission:") {
        if let Some((decision, id)) = rest.split_once(':') {
            post_action(
                json!({"type": "permission_answer", "permission": id, "decision": decision}),
            );
        }
        return;
    }
    if let Some(rest) = action.strip_prefix("askindex:") {
        if let Some((id, index)) = rest.rsplit_once(':')
            && let Ok(index) = index.parse::<u64>()
        {
            post_action(json!({"type": "ask_answer", "question": id, "index": index}));
        }
        return;
    }
    if let Some(id) = action.strip_prefix("askdecline:") {
        post_action(json!({"type": "ask_answer", "question": id, "decline": true}));
        return;
    }
    if let Some(id) = action.strip_prefix("asktext:") {
        let text = window
            .document()
            .and_then(|document| document.get_element_by_id(&format!("question-input-{id}")))
            .and_then(|element| element.dyn_into::<HtmlInputElement>().ok())
            .map(|input| input.value())
            .unwrap_or_default();
        if !text.trim().is_empty() {
            post_action(json!({"type": "ask_answer", "question": id, "text": text.trim()}));
        }
        return;
    }
    if let Some(index) = action.strip_prefix("rerun:") {
        if let Ok(index) = index.parse::<usize>() {
            post_action(json!({"type": "rerun", "cell": index}));
        }
        return;
    }
    if let Some(rest) = action.strip_prefix("thought:") {
        with_app(|app| {
            if !app.expanded_thoughts.remove(rest) {
                app.expanded_thoughts.insert(rest.to_owned());
            }
        });
        redraw(window);
        return;
    }
    if let Some(index) = action.strip_prefix("traceback:") {
        if let Ok(index) = index.parse::<usize>() {
            with_app(|app| {
                if !app.expanded_tracebacks.remove(&index) {
                    app.expanded_tracebacks.insert(index);
                }
            });
            redraw(window);
        }
        return;
    }
    if let Some(rest) = action.strip_prefix("artifact:") {
        if let Some((block_id, index)) = rest.rsplit_once(':') {
            if let Ok(index) = index.parse::<usize>() {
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
        }
        return;
    }
    if let Some(tab) = action.strip_prefix("tab:") {
        with_app(|app| app.inspector_tab = tab.to_owned());
        redraw(window);
        return;
    }
    if let Some(command) = action.strip_prefix("palette-cmd:") {
        with_app(|app| {
            app.palette_open = false;
            app.palette_query.clear();
        });
        match command {
            "new-session" => post_action(json!({"type": "new_session"})),
            "toggle-inspector" => {
                with_app(|app| app.inspector_open = !app.inspector_open);
                redraw(window);
            }
            "style:loom" | "style:folio" | "style:signal" => {
                if let Some(style) = command.strip_prefix("style:") {
                    post_action(json!({"type": "set_style", "style": style}));
                }
            }
            "density" => {
                with_app(|app| app.density_compact = !app.density_compact);
                redraw(window);
            }
            "help" => {
                with_app(|app| app.help_open = true);
                redraw(window);
            }
            "stop" => post_action(json!({"type": "cancel"})),
            _ => {}
        }
        return;
    }
    match action {
        "new-session" => post_action(json!({"type": "new_session"})),
        "submit" => submit_composer_draft(),
        "cancel" => post_action(json!({"type": "cancel"})),
        "refresh" => post_action(json!({"type": "refresh"})),
        "toggle-sidebar" => {
            with_app(|app| app.sidebar_open = !app.sidebar_open);
            redraw(window);
        }
        "close-sidebar" => {
            with_app(|app| app.sidebar_open = false);
            redraw(window);
        }
        "toggle-inspector" => {
            with_app(|app| app.inspector_open = !app.inspector_open);
            redraw(window);
        }
        "close-inspector" => {
            with_app(|app| app.inspector_open = false);
            redraw(window);
        }
        "open-palette" => {
            with_app(|app| {
                app.palette_open = true;
                app.palette_query.clear();
                app.palette_index = 0;
            });
            redraw(window);
        }
        "close-palette" => {
            with_app(|app| app.palette_open = false);
            redraw(window);
        }
        "open-help" => {
            with_app(|app| app.help_open = true);
            redraw(window);
        }
        "close-help" => {
            with_app(|app| app.help_open = false);
            redraw(window);
        }
        "close-artifact" => {
            with_app(|app| app.artifact = None);
            redraw(window);
        }
        "dismiss-error" => {
            with_app(|app| app.error = None);
            redraw(window);
        }
        _ => {}
    }
}

fn submit_composer_draft() {
    let draft = with_app(|app| app.draft.trim().to_owned());
    if draft.is_empty() {
        return;
    }
    let plugin_command = with_app(|app| {
        app.snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .plugin_commands
                .iter()
                .find(|command| {
                    command.slash.as_deref() == Some(draft.as_str())
                        && command.contexts.iter().any(|context| context == "slash")
                })
                .map(|command| command.id.clone())
        })
    });
    if let Some(id) = plugin_command {
        post_action(json!({"type": "plugin_command", "id": id}));
    } else {
        post_action(json!({"type": "submit", "text": draft}));
    }
}

fn handle_keydown(window: &Window, event: &KeyboardEvent) {
    let key = event.key();
    let ctrl = event.ctrl_key() || event.meta_key();
    if ctrl && key.eq_ignore_ascii_case("k") {
        event.prevent_default();
        with_app(|app| {
            app.palette_open = !app.palette_open;
            app.palette_query.clear();
            app.palette_index = 0;
        });
        redraw(window);
        return;
    }
    if key == "Escape" {
        with_app(|app| {
            if app.palette_open {
                app.palette_open = false;
            } else if app.help_open {
                app.help_open = false;
            } else if app.artifact.is_some() {
                app.artifact = None;
            } else if app.inspector_open {
                app.inspector_open = false;
            } else if app.sidebar_open {
                app.sidebar_open = false;
            }
        });
        redraw(window);
        return;
    }
    let target_tag = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
        .map(|element| element.tag_name())
        .unwrap_or_default();
    let typing = target_tag == "INPUT" || target_tag == "TEXTAREA" || target_tag == "SELECT";
    if key == "F1" || (!typing && key == "?") {
        event.prevent_default();
        with_app(|app| app.help_open = true);
        redraw(window);
        return;
    }
    let textarea = event
        .target()
        .and_then(|target| target.dyn_into::<HtmlTextAreaElement>().ok());
    if let Some(textarea) = textarea {
        if textarea.get_attribute("data-testid").as_deref() == Some("composer-input")
            && key == "Enter"
            && !event.shift_key()
        {
            event.prevent_default();
            submit_composer_draft();
            return;
        }
    }
    let palette_input = event
        .target()
        .and_then(|target| target.dyn_into::<HtmlInputElement>().ok())
        .filter(|input| input.get_attribute("data-testid").as_deref() == Some("palette-input"));
    if palette_input.is_some() && (key == "ArrowDown" || key == "ArrowUp" || key == "Enter") {
        event.prevent_default();
        let commands = filtered_commands();
        let mut chosen: Option<String> = None;
        with_app(|app| match key.as_str() {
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
                    app.palette_open = false;
                    app.palette_query.clear();
                }
            }
            _ => {}
        });
        if let Some(command) = chosen {
            handle_click(window, &command);
            return;
        }
        redraw(window);
        return;
    }
    if let Some(command_id) = plugin_command_for_key(event, &key) {
        event.prevent_default();
        post_action(json!({"type": "plugin_command", "id": command_id}));
    }
}

fn key_spec_matches(spec: &str, key: &str, ctrl: bool, alt: bool, shift: bool) -> bool {
    let lower = spec.to_lowercase();
    let parts: Vec<&str> = lower.split('+').collect();
    let Some((last, modifiers)) = parts.split_last() else {
        return false;
    };
    let (mut spec_ctrl, mut spec_alt, mut spec_shift) = (false, false, false);
    for modifier in modifiers {
        match *modifier {
            "ctrl" | "control" => spec_ctrl = true,
            "alt" | "meta" => spec_alt = true,
            "shift" => spec_shift = true,
            _ => return false,
        }
    }
    if spec_ctrl != ctrl || spec_alt != alt {
        return false;
    }
    if last.len() > 1 && spec_shift != shift {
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
    let ctrl = event.ctrl_key() || event.meta_key();
    let alt = event.alt_key();
    let shift = event.shift_key();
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
                    .any(|spec| key_spec_matches(spec, key, ctrl, alt, shift))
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

fn filtered_commands() -> Vec<PaletteCommand> {
    let query = with_app(|app| app.palette_query.to_lowercase());
    let plugin_commands = with_app(|app| {
        app.snapshot
            .as_ref()
            .map(|snapshot| snapshot.plugin_commands.clone())
            .unwrap_or_default()
    });
    let builtins = [
        ("new-session", "New session", "Create a fresh session"),
        (
            "toggle-inspector",
            "Toggle inspector",
            "Show or hide the inspector",
        ),
        ("style:loom", "Style: Loom", "Ink-blue working notebook"),
        ("style:folio", "Style: Folio", "Editorial calm"),
        ("style:signal", "Style: Signal", "High-contrast instrument"),
        (
            "density",
            "Toggle density",
            "Compact or comfortable transcript",
        ),
        ("stop", "Stop current run", "Cancel the active turn"),
        ("help", "Keyboard shortcuts", "Open help"),
    ];
    let mut commands: Vec<PaletteCommand> = builtins
        .into_iter()
        .map(|(id, label, description)| PaletteCommand {
            action: format!("palette-cmd:{id}"),
            testid: format!("palette-item-{id}"),
            label: label.to_owned(),
            description: description.to_owned(),
        })
        .collect();
    for command in plugin_commands.into_iter().filter(|command| {
        command.palette && command.contexts.iter().any(|context| context == "palette")
    }) {
        let mut description = command.description;
        if let Some(slash) = command.slash.filter(|slash| !slash.is_empty()) {
            if !description.is_empty() {
                description.push(' ');
            }
            description.push_str(&format!("({slash})"));
        }
        if !command.keys.is_empty() {
            if !description.is_empty() {
                description.push(' ');
            }
            description.push_str(&format!("[{}]", command.keys.join(", ")));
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

fn draw(window: &Window, document: &Document) {
    let Some(root) = document.get_element_by_id("app") else {
        return;
    };
    let (
        snapshot,
        sidebar_open,
        inspector_open,
        inspector_tab,
        palette_open,
        palette_query,
        palette_index,
        help_open,
        artifact,
        density,
        draft,
        error,
        notice,
        connected,
    ) = with_app(|app| {
        (
            app.snapshot.clone(),
            app.sidebar_open,
            app.inspector_open,
            app.inspector_tab.clone(),
            app.palette_open,
            app.palette_query.clone(),
            app.palette_index,
            app.help_open,
            app.artifact.clone(),
            app.density_compact,
            app.draft.clone(),
            app.error.clone(),
            app.notice.clone(),
            app.connected,
        )
    });
    let Some(snapshot) = snapshot else {
        render_loading(document);
        return;
    };
    let style = if snapshot.style.is_empty() {
        "loom"
    } else {
        &snapshot.style
    };
    let theme_name = if snapshot.theme.is_empty() {
        "ayu-dark"
    } else {
        &snapshot.theme
    };
    let html = document.document_element().expect("html");
    html.set_attribute("data-style", style).ok();
    html.set_attribute(
        "data-density",
        if density { "compact" } else { "comfortable" },
    )
    .ok();
    if let Some(body) = document.body() {
        body.set_attribute("data-sidebar", if sidebar_open { "open" } else { "closed" })
            .ok();
        body.set_attribute(
            "data-inspector",
            if inspector_open { "open" } else { "closed" },
        )
        .ok();
    }
    if let Ok(theme) = ThemeCatalog::bundled().get(theme_name) {
        html.set_attribute("data-theme", &theme.name).ok();
    } else {
        html.set_attribute("data-theme", "ayu-dark").ok();
    }
    let mut body_html = String::new();
    body_html.push_str("<div class=\"app-shell\">");
    body_html.push_str(&render_topbar(&snapshot, connected));
    body_html.push_str("<div class=\"workspace\">");
    body_html.push_str(&render_sidebar(&snapshot));
    body_html.push_str("<div class=\"side-backdrop\" data-act=\"close-sidebar\"></div>");
    body_html.push_str("<main class=\"main\" role=\"main\">");
    body_html.push_str(&render_ui_document(&snapshot));
    body_html.push_str("<div class=\"transcript-wrap\"><div class=\"transcript-scroll\" id=\"transcript-scroll\" data-testid=\"transcript-scroll\"><div class=\"transcript\" role=\"feed\" aria-label=\"Session transcript\">");
    for block in &snapshot.transcript {
        body_html.push_str(&render_block(block));
    }
    body_html.push_str("</div></div></div>");
    body_html.push_str(&render_composer(&snapshot, &draft));
    body_html.push_str("</main>");
    body_html.push_str(&render_inspector(&snapshot, &inspector_tab));
    body_html.push_str("<div class=\"inspector-backdrop\" data-act=\"close-inspector\"></div>");
    body_html.push_str("</div>");
    if let Some(error) = error.as_ref().or(snapshot.error.as_ref()) {
        body_html.push_str(&format!("<div class=\"error-banner\" role=\"alert\" data-testid=\"error-banner\"><span>{}</span><button class=\"icon-button\" data-act=\"dismiss-error\" data-testid=\"error-dismiss\" aria-label=\"Dismiss error\">×</button></div>", escape_html(error)));
    }
    if let Some(notice) = notice.as_ref() {
        body_html.push_str(&format!(
            "<div class=\"status-toast\" role=\"status\" data-testid=\"notice-toast\">{}</div>",
            escape_html(notice)
        ));
    }
    if snapshot.status == "permission" {
        body_html.push_str("<div class=\"status-toast\">Waiting for permission</div>");
    }
    if palette_open {
        body_html.push_str(&render_palette(&palette_query, palette_index));
    }
    if help_open {
        body_html.push_str(&render_help());
    }
    if let Some((title, filename, summary, content)) = artifact {
        body_html.push_str(&render_artifact(&title, &filename, &summary, &content));
    }
    body_html.push_str("</div>");
    root.set_inner_html(&body_html);
    if let Some(style_el) = document
        .query_selector("[data-testid='theme-style']")
        .ok()
        .flatten()
    {
        if let Some(el) = style_el.dyn_ref::<HtmlElement>() {
            let _ = el.set_attribute("data-style", style);
        }
    }
    if let Some(scroll) = document.get_element_by_id("transcript-scroll") {
        scroll.set_scroll_top(scroll.scroll_height());
    }
    if palette_open {
        if let Some(input) = document
            .query_selector("[data-testid='palette-input']")
            .ok()
            .flatten()
        {
            if let Some(input) = input.dyn_ref::<HtmlInputElement>() {
                let _ = input.focus();
            }
        }
    }
    if let Some(input) = document
        .query_selector("[data-testid='composer-input']")
        .ok()
        .flatten()
    {
        if let Some(input) = input.dyn_ref::<HtmlTextAreaElement>() {
            if input.value() != draft {
                input.set_value(&draft);
            }
        }
    }
    let _ = window;
    let _ = style;
}

fn render_topbar(snapshot: &Snapshot, connected: bool) -> String {
    let style = if snapshot.style.is_empty() {
        "loom"
    } else {
        &snapshot.style
    };
    let status: &str = if snapshot.status.is_empty() {
        snapshot.session.status.as_str()
    } else {
        snapshot.status.as_str()
    };
    let status_label = match status {
        "streaming" => "Streaming",
        "permission" => "Permission",
        "idle" => "Idle",
        "stopped" => "Stopped",
        "error" => "Error",
        _ => "Complete",
    };
    let status_class = match status {
        "streaming" => "streaming",
        "permission" => "warning",
        "error" | "stopped" => "danger",
        "idle" => "idle",
        _ => "complete",
    };
    let options = ["loom", "folio", "signal"]
        .iter()
        .map(|name| {
            let label = match *name {
                "loom" => "Loom",
                "folio" => "Folio",
                _ => "Signal",
            };
            let selected = if *name == style { " selected" } else { "" };
            format!("<option value=\"{name}\"{selected}>{label}</option>")
        })
        .collect::<String>();
    format!(
        r#"<header class="topbar" role="banner">
<button class="icon-button menu-button" data-act="toggle-sidebar" data-testid="topbar-menu" aria-label="Toggle sessions">☰</button>
<div class="topbar-brand" data-testid="topbar-brand">automata <span class="brand-mark">/</span> harness</div>
<div class="title-block"><span class="session-name" data-testid="session-title">{title}</span><span class="branch-name" data-testid="session-branch">⑂ {branch}</span></div>
<div class="topbar-right">
<span class="connection-dot {conn}" title="{conn_label}"></span>
<span class="status-pill {status_class}" data-testid="status-pill"><span>{status_label}</span></span>
{stop_button}
<label class="sr-only" for="style-select">Visual style</label>
<select id="style-select" class="style-picker" data-testid="style-select" aria-label="Visual style">{options}</select>
<button class="command-button" data-act="open-palette" data-testid="topbar-palette" aria-label="Open commands"><span>Commands</span><kbd>⌘K</kbd></button>
<button class="icon-button help-button" data-act="open-help" data-testid="topbar-help" aria-label="Keyboard shortcuts">?</button>
<button class="icon-button" data-act="toggle-inspector" data-testid="topbar-inspector" aria-label="Toggle inspector" aria-pressed="{inspector_pressed}">◫</button>
</div>
</header>"#,
        title = escape_html(&snapshot.session.title),
        branch = escape_html(if snapshot.session.branch.is_empty() {
            "main"
        } else {
            &snapshot.session.branch
        }),
        conn = if connected { "online" } else { "offline" },
        conn_label = if connected {
            "Connected"
        } else {
            "Disconnected"
        },
        inspector_pressed = with_app(|app| app.inspector_open),
        stop_button = if status == "streaming" || status == "permission" {
            "<button class=\"stop-button\" data-act=\"cancel\" data-testid=\"topbar-stop\">Stop</button>"
        } else {
            ""
        },
    )
}

fn render_sidebar(snapshot: &Snapshot) -> String {
    let mut html = String::from(
        r#"<aside class="sidebar" role="complementary" aria-label="Sessions" data-testid="session-sidebar">"#,
    );
    html.push_str("<div class=\"brand-row\"><span class=\"brand-word\">automata</span><span class=\"brand-sub\">harness</span></div>");
    html.push_str(&format!("<div class=\"workspace-meta\"><div class=\"workspace-name\">automata-workspace</div><div class=\"workspace-branch\">⑂ {}</div></div>", escape_html(if snapshot.session.branch.is_empty() { "main" } else { &snapshot.session.branch })));
    html.push_str("<button class=\"new-session-button\" data-act=\"new-session\" data-testid=\"new-session\">+ New session</button>");
    html.push_str("<nav class=\"session-list\" aria-label=\"Session list\"><p class=\"section-label\">Sessions</p>");
    for session in &snapshot.sessions {
        let active = if session.active { " active" } else { "" };
        let status_icon = match session.status.as_str() {
            "permission" => "◌",
            "error" => "△",
            "streaming" => "◐",
            _ => "✓",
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
        html.push_str(&format!(
            "<button class=\"session-item{active}\" data-act=\"session:{}\" data-testid=\"session-{}\"><span class=\"session-dot\" aria-hidden=\"true\">{status_icon}</span><span class=\"session-item-text\"><span class=\"session-item-title\">{}</span><span class=\"session-item-meta\">{meta}</span></span></button>",
            escape_html(&session.id), escape_html(&session.id), escape_html(&session.title)
        ));
    }
    html.push_str("</nav><div class=\"sidebar-footer\"><span class=\"connection-dot online\"></span> Rust web backend</div></aside>");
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

fn default_role(kind: Intrinsic) -> Option<&'static str> {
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

fn render_ui_items(items: &[ResolvedItem], in_tabs: bool) -> String {
    if in_tabs {
        items
            .iter()
            .map(|item| {
                let active = if item.active { " active" } else { "" };
                format!(
                    r#"<button type="button" role="tab" class="ui-tab{active}" aria-selected="{selected}" data-act="session:{id}" data-ui-item="{id}" data-testid="ui-tab-{id}">{text}</button>"#,
                    selected = item.active,
                    id = escape_html(&item.id),
                    text = escape_html(&item.text),
                )
            })
            .collect()
    } else {
        items
            .iter()
            .map(|item| {
                let active = if item.active { " active" } else { "" };
                format!(
                    r#"<li class="ui-list-item{active}" data-ui-item="{id}" data-testid="ui-item-{id}">{text}</li>"#,
                    id = escape_html(&item.id),
                    text = escape_html(&item.text),
                )
            })
            .collect()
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
    render_rendered_node(
        id,
        *kind,
        text.as_deref(),
        title.as_deref(),
        *action,
        hints,
        props,
        children,
        items,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_rendered_node(
    id: &str,
    kind: Intrinsic,
    text: Option<&str>,
    title: Option<&str>,
    action: Option<ActionId>,
    hints: &std::collections::BTreeMap<String, String>,
    props: &std::collections::BTreeMap<String, Scalar>,
    children: &[ResolvedNode],
    items: &[ResolvedItem],
) -> String {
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
            let items_html = render_ui_items(items, false);
            format!(
                r#"<div class="ui-node ui-list-wrap"{testid}{role_attr}{aria_attr}>{title_html}<ul class="ui-list">{items_html}</ul>{children_html}</div>"#
            )
        }
        Intrinsic::TabStrip => {
            let tabs_html = render_ui_items(items, true);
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
            let items_html = render_ui_items(items, false);
            format!(
                r#"<div class="ui-node ui-tree"{testid}{role_attr}{aria_attr}>{title_html}<ul class="ui-list">{items_html}</ul>{text_html}{children_html}</div>"#
            )
        }
        Intrinsic::SceneRef => format!(
            r#"<div class="ui-node ui-fallback"{testid}{role_attr}{aria_attr}>{text_html}</div>"#
        ),
    }
}

fn render_composer(snapshot: &Snapshot, draft: &str) -> String {
    let disabled = if snapshot.status == "streaming" || snapshot.status == "permission" {
        " disabled"
    } else {
        ""
    };
    let hint = if snapshot.status == "permission" {
        "Waiting for a permission decision…"
    } else {
        "Send Enter · Shift+Enter newline"
    };
    let effort = if snapshot.effort.offered.is_empty() {
        String::new()
    } else {
        let options = snapshot
            .effort
            .offered
            .iter()
            .map(|level| {
                let selected = if level == &snapshot.effort.level {
                    " selected"
                } else {
                    ""
                };
                format!(
                    "<option value=\"{}\"{}>{}</option>",
                    escape_html(level),
                    selected,
                    escape_html(level)
                )
            })
            .collect::<String>();
        format!(
            "<label class=\"effort-label\">Effort <select data-testid=\"effort-select\" aria-label=\"Reasoning effort\">{options}</select></label>"
        )
    };
    format!(
        r#"<div class="composer-area"><div class="composer"><textarea data-testid="composer-input" aria-label="Message the agent" placeholder="Message the agent…" rows="1"{disabled}>{}</textarea><button class="send-button" data-act="submit" data-testid="composer-submit" aria-label="Send"{disabled}><span>Send</span> ➤</button></div><div class="composer-footer"><label class="agent-label">AGENT <select data-testid="agent-select" aria-label="Agent"><option>Default</option><option>Plan</option></select></label>{effort}<span class="composer-hint">{hint}</span></div></div>"#,
        escape_html(draft)
    )
}

fn render_block(block: &Block) -> String {
    match block.kind.as_str() {
        "user" => format!(
            r#"<div class="block block-user" data-testid="block-user"><div class="block-label">You</div><p>{}</p></div>"#,
            escape_html(&block.text)
        ),
        "thought" => {
            let expanded = with_app(|app| app.expanded_thoughts.contains(&block.id));
            let body = if expanded {
                format!(
                    "<div class=\"thought-body\">{}</div><div class=\"thought-warning\">Working note — not a verified explanation.</div>",
                    escape_html(&block.text)
                )
            } else {
                String::new()
            };
            format!(
                r#"<button class="thought{cls}" data-act="thought:{id}" data-testid="thought-{id}" aria-expanded="{expanded}"><span class="thought-label">Thought</span><span class="thought-preview">{preview}</span><span class="thought-time">{secs:.1} s</span></button>{body}"#,
                cls = if expanded { " expanded" } else { "" },
                id = escape_html(&block.id),
                expanded = expanded,
                preview = escape_html(block.text.lines().next().unwrap_or("")),
                secs = block.seconds,
            )
        }
        "say" => render_say(block),
        "closing" => render_closing(block),
        "cell" => render_cell(block),
        "permission" => render_permission(block),
        "note" => format!(
            r#"<div class="block block-note" data-testid="block-note">{}</div>"#,
            escape_html(&block.text)
        ),
        _ => format!(
            r#"<div class="block block-generic">{}</div>"#,
            escape_html(&block.text)
        ),
    }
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
        html.push_str(&format!(
            r#"<div class="closing-list"><div class="say-title">{label}</div><ul>"#
        ));
        for item in items {
            html.push_str(&format!("<li>{}</li>", escape_html(item)));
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
        html.push_str(&format!(
            "<button class=\"artifact-chip\" data-act=\"artifact:{}:{index}\" data-testid=\"artifact-{index}\"><span class=\"artifact-icon\">▢</span><span class=\"artifact-chip-text\"><span class=\"artifact-chip-title\">{}</span><span class=\"artifact-chip-summary\">{}</span></span><span class=\"artifact-arrow\">›</span></button>",
            escape_html(&block.id), escape_html(&artifact.title), escape_html(&artifact.summary)
        ));
    }
    html.push_str("</div>");
    html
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
    let rerun = if block.state == "ok" {
        format!(
            "<button class=\"mini-button\" data-act=\"rerun:{}\" data-testid=\"cell-rerun-{}\">Rerun</button>",
            block.n, block.n
        )
    } else {
        String::new()
    };
    let n = block.n;
    let expanded = with_app(|app| app.expanded_tracebacks.contains(&block.n));
    let traceback = if block.traceback.is_empty() {
        String::new()
    } else {
        let toggle = format!(
            "<button class=\"mini-button traceback-toggle\" data-act=\"traceback:{n}\" data-testid=\"traceback-toggle-{n}\">{} Traceback</button>",
            if expanded { "▾" } else { "▸" }
        );
        if expanded {
            format!(
                "{toggle}<pre class=\"traceback\" data-testid=\"traceback-{n}\">{}</pre>",
                escape_html(&block.traceback)
            )
        } else {
            toggle
        }
    };
    let rerun_label = match block.rerun_of {
        Some(index) => format!("<span class=\"rerun-label\">rerun of cell {index}</span>"),
        None => String::new(),
    };
    let stdout = if block.stdout.is_empty() {
        String::new()
    } else {
        format!(
            "<pre class=\"cell-output\" data-testid=\"cell-output-{}\">{}</pre>",
            block.n,
            escape_html(&block.stdout)
        )
    };
    let result = if block.result.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"cell-result\">{}</div>",
            escape_html(&block.result)
        )
    };
    let annotations = if block.annotations.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"cell-annotations\">{}</div>",
            block
                .annotations
                .iter()
                .map(|annotation| format!(
                    "<span class=\"annotation-chip\">{}</span>",
                    escape_html(annotation)
                ))
                .collect::<Vec<_>>()
                .join("")
        )
    };
    format!(
        r#"<article class="block cell cell-{state_class}" data-testid="cell-{n}" aria-label="REPL cell {n}, {state_label}">
<div class="cell-head"><span class="cell-state">{state_label}</span><span class="cell-number">cell {n}</span>{rerun_label}<span class="cell-spacer"></span>{rerun}</div>
<pre class="cell-code" data-testid="cell-code-{n}">{code}</pre>
{stdout}{result}{annotations}{traceback}
</article>"#,
        n = block.n,
        code = escape_html(&block.code),
        state_class = state_class,
        state_label = state_label,
    )
}

fn render_permission(block: &Block) -> String {
    if block.action == "operator.ask" {
        return render_question(block);
    }
    let pending = block.state == "pending";
    let state_label = match block.state.as_str() {
        "approved" => "Permission approved",
        "denied" => "Permission denied",
        _ => "Permission pending",
    };
    let status = match block.state.as_str() {
        "approved" => format!(
            "<div class=\"permission-status approved\" role=\"status\">Approved — the action was allowed to proceed.</div>"
        ),
        "denied" => format!(
            "<div class=\"permission-status denied\" role=\"status\">Denied — the action did not run.</div>"
        ),
        _ => String::new(),
    };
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
    .map(|(label, value)| {
        format!(
            "<div><span class=\"meta-label\">{label}</span><code>{}</code></div>",
            escape_html(value)
        )
    })
    .collect::<String>();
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
        "expired" => "Question expired",
        "cancelled" => "Question cancelled",
        _ => "Question pending",
    };
    let options = if block.options.is_empty() {
        String::new()
    } else {
        let mut out = String::from(r#"<div class="question-options">"#);
        for (index, option) in block.options.iter().enumerate() {
            let disabled = if pending { "" } else { " disabled" };
            out.push_str(&format!(
                r#"<button class="button question-option" data-act="askindex:{id}:{index}" data-testid="question-option-{id}-{index}"{disabled}>{}. {}</button>"#,
                index + 1,
                escape_html(option)
            ));
        }
        out.push_str("</div>");
        out
    };
    let free_text = if pending && block.options.is_empty() {
        format!(
            r#"<div class="question-answer"><input id="question-input-{id}" data-testid="question-input-{id}" placeholder="Type your answer"><button class="button approve-button" data-act="asktext:{id}" data-testid="question-send-{id}">Send</button></div>"#
        )
    } else {
        String::new()
    };
    let actions = if pending {
        format!(
            r#"<div class="permission-actions"><button class="button deny-button" data-act="askdecline:{id}" data-testid="question-decline-{id}">Decline</button></div>"#
        )
    } else {
        String::new()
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
        r#"<section class="block block-question question-{state}" data-testid="question-{id}" role="region" aria-label="Operator question">
<div class="permission-head"><span class="permission-dot"></span><span>{state_label}</span></div>
<h3 class="permission-title">{ask}</h3>
{options}{free_text}{answer}{actions}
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
        ("plugins", "Plugins"),
        ("automations", "Automations"),
    ];
    let tab_html = tabs.iter().map(|(id, label)| {
        let selected = if *id == tab { "active" } else { "" };
        format!("<button class=\"inspector-tab {selected}\" role=\"tab\" aria-selected=\"{selected_bool}\" data-act=\"tab:{id}\" data-testid=\"inspector-tab-{id}\">{label}</button>", selected_bool = *id == tab)
    }).collect::<String>();
    let panel = match tab {
        "repl" => render_repl_panel(snapshot),
        "run" => render_run_panel(snapshot),
        "plugins" => render_plugins_panel(snapshot),
        "automations" => render_automations_panel(snapshot),
        _ => render_context_panel(snapshot),
    };
    format!(
        r#"<aside class="inspector" role="complementary" aria-label="Session inspector" data-testid="inspector">
<div class="inspector-head"><div class="inspector-tabs" role="tablist" aria-label="Inspector sections">{tab_html}</div><button class="icon-button close-inspector" data-act="close-inspector" data-testid="inspector-close" aria-label="Close inspector">×</button></div>
<div class="inspector-panel" role="tabpanel">{panel}</div>
</aside>"#
    )
}

fn render_context_panel(snapshot: &Snapshot) -> String {
    let sections = snapshot.context.sections.iter().map(|section| {
        format!("<div class=\"context-row\"><span>{}</span><span class=\"context-tokens\">{}</span></div><progress class=\"context-bar\" max=\"{}\" value=\"{}\"></progress>", escape_html(&section.label), section.tokens, snapshot.context.window.max(1), section.tokens)
    }).collect::<String>();
    let annotations = snapshot.repl.annotations.iter().map(|annotation| {
        format!("<div class=\"annotation\"><div class=\"annotation-head\"><code>{}</code><span class=\"annotation-state {}\">{}</span></div><p>{}</p></div>", escape_html(&annotation.name), escape_html(&annotation.state), escape_html(&annotation.state), escape_html(&annotation.summary))
    }).collect::<String>();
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
    let cells = snapshot.transcript.iter().filter(|block| block.kind == "cell").map(|block| {
        format!("<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>cell {}</strong><div class=\"event-detail\">{} · {}</div></div></div>", block.n, escape_html(if block.code.is_empty() { "empty" } else { block.code.lines().next().unwrap_or("") }), escape_html(&block.state))
    }).collect::<String>();
    format!(
        "<div class=\"repl-panel\"><div class=\"panel-section-label\">Executions</div>{cells}</div>"
    )
}

fn render_run_panel(snapshot: &Snapshot) -> String {
    let events = snapshot.run.events.iter().map(|event| {
        format!("<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>{}</strong><div class=\"event-detail\">{}</div></div></div>", escape_html(&event.label), escape_html(&event.detail))
    }).collect::<String>();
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
        .map(|action| {
            format!(
                r#"<button type="button" class="custom-pane-action" data-pane-action="{action}" data-custom-pane="{pane}" aria-label="{action}">{action}</button>"#,
                action = escape_html(action),
                pane = escape_html(&spec.id),
            )
        })
        .collect();
    format!(
        r#"<div class="custom-pane-actions" role="toolbar" aria-label="Pane actions">{nodes}</div>"#
    )
}

fn render_custom_pane_scene(spec: &CustomPaneSpec, primitives: &[PanePrimitive]) -> String {
    let mut body = String::new();
    for primitive in primitives {
        match primitive {
            PanePrimitive::Text { x, y, text } => body.push_str(&format!(
                r#"<text x="{x}" y="{y}" font-size="1.4" fill="currentColor">{}</text>"#,
                escape_html(text)
            )),
            PanePrimitive::Rect {
                x,
                y,
                width,
                height,
            } => body.push_str(&format!(
                r#"<rect x="{x}" y="{y}" width="{width}" height="{height}" fill="currentColor" fill-opacity="0.12" stroke="currentColor"/>"#
            )),
            PanePrimitive::Line { x1, y1, x2, y2 } => body.push_str(&format!(
                r#"<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="currentColor"/>"#
            )),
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

fn render_plugins_panel(snapshot: &Snapshot) -> String {
    let plugins = if let Some(projections) = snapshot
        .plugin_projections
        .get("plugins")
        .and_then(Value::as_array)
    {
        projections
            .iter()
            .map(|plugin| {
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
                let mut warning_html = String::new();
                for warning in [
                    plugin.get("isolation_warning").and_then(Value::as_str),
                    plugin.get("trust_warning").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .filter(|warning| !warning.is_empty())
                {
                    warning_html.push_str(&format!(
                        "<div class=\"plugin-warning\" role=\"status\">{}</div>",
                        escape_html(warning)
                    ));
                }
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
            })
            .collect::<String>()
    } else {
        snapshot
            .plugins
            .iter()
            .map(|plugin| {
                format!(
                    "<div class=\"plugin-row\"><span class=\"plugin-dot {}\"></span><div><strong>{}</strong><div class=\"event-detail\">{}</div></div></div>",
                    escape_html(&plugin.state),
                    escape_html(&plugin.name),
                    escape_html(&plugin.description)
                )
            })
            .collect::<String>()
    };
    let pane = snapshot
        .plugin_pane
        .as_ref()
        .map(|pane| {
            let mut html = String::from("<div class=\"plugin-pane\" data-testid=\"plugin-pane\">");
            if let Some(nodes) = pane
                .get("scene")
                .and_then(|scene| scene.get("nodes"))
                .and_then(Value::as_array)
            {
                for node in nodes {
                    let name = node.get("name").and_then(Value::as_str).unwrap_or("");
                    let text = node.get("text").and_then(Value::as_str).unwrap_or("");
                    html.push_str(&format!(
                        "<div class=\"plugin-node\"><strong>{}</strong><p>{}</p></div>",
                        escape_html(name),
                        escape_html(text)
                    ));
                }
            }
            if let Some(custom) = pane.get("custom_pane") {
                html.push_str(&render_custom_pane_web(custom));
            }
            html.push_str("</div>");
            html
        })
        .unwrap_or_default();
    format!(
        "<div class=\"plugins-panel\"><div class=\"panel-section-label\">Go UI plugins</div>{pane}{plugins}</div>"
    )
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
    html.push_str(&format!(
        "<div class=\"panel-section-label\">Durable automations · {}</div>",
        if paused { "paused" } else { "running" }
    ));
    html.push_str(&format!(
        "<button class=\"mini-button\" data-act=\"{}\" data-testid=\"automation-pause-toggle\">{}</button>",
        if paused {
            "automation-resume"
        } else {
            "automation-pause"
        },
        if paused { "Resume" } else { "Pause" }
    ));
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
        html.push_str(&format!(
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
        ));
    }
    let approvals = snapshot
        .automations
        .get("pending_approvals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !approvals.is_empty() {
        html.push_str("<div class=\"panel-section-label\">Pending approvals</div>");
        for approval in approvals {
            let occurrence = approval.get("id").and_then(Value::as_str).unwrap_or("");
            html.push_str(&format!(
                "<div class=\"automation-approval\" data-testid=\"automation-approval\"><div class=\"event-detail\">{}</div><div class=\"automation-actions\"><button class=\"mini-button\" data-act=\"automation-approve:{}\">Approve</button><button class=\"mini-button\" data-act=\"automation-deny:{}\">Deny</button></div></div>",
                escape_html(occurrence),
                escape_html(occurrence),
                escape_html(occurrence),
            ));
        }
    }
    let runs = snapshot
        .automations
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !runs.is_empty() {
        html.push_str("<div class=\"panel-section-label\">Recent runs</div>");
        for run in runs.iter().take(8) {
            let id = run
                .get("automation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = run.get("status").and_then(Value::as_str).unwrap_or("");
            let attempts = run.get("attempts").and_then(Value::as_u64).unwrap_or(0);
            html.push_str(&format!(
                "<div class=\"run-event\"><span class=\"event-dot\"></span><div><strong>{}</strong><div class=\"event-detail\">{} · attempts {}</div></div></div>",
                escape_html(id),
                escape_html(status),
                attempts
            ));
        }
    }
    html.push_str("</div>");
    html
}

fn render_palette(query: &str, index: usize) -> String {
    let commands = filtered_commands();
    let items = commands
        .iter()
        .enumerate()
        .map(|(item_index, command)| {
            let selected = if item_index == index { " selected" } else { "" };
            format!(
                r#"<button class="palette-item{selected}" data-act="{}" data-testid="{}"><span class="palette-item-title">{}</span><span class="palette-item-desc">{}</span></button>"#,
                escape_html(&command.action),
                escape_html(&command.testid),
                escape_html(&command.label),
                escape_html(&command.description),
            )
        })
        .collect::<String>();
    format!(
        r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="close-palette"></div><div class="command-palette" role="dialog" aria-modal="true" aria-label="Command palette" data-testid="command-palette"><div class="palette-search"><span aria-hidden="true">⌕</span><input data-testid="palette-input" aria-label="Search commands" placeholder="Search commands…" value="{}" autofocus /></div><div class="palette-list">{items}</div><div class="palette-footer">↑↓ navigate · Enter run · Esc close</div></div></div>"#,
        escape_html(query)
    )
}

fn render_help() -> String {
    r#"<div class="modal-layer" role="presentation"><div class="modal-backdrop" data-act="close-help"></div><div class="modal-card help-dialog" role="dialog" aria-modal="true" aria-label="Keyboard shortcuts" data-testid="help-dialog"><div class="modal-head"><h2>Keyboard shortcuts</h2><button class="icon-button" data-act="close-help" data-testid="help-close" aria-label="Close help">×</button></div><div class="help-grid"><div><kbd>Ctrl/⌘ K</kbd><span>Command palette</span></div><div><kbd>Enter</kbd><span>Send prompt</span></div><div><kbd>Shift Enter</kbd><span>New line</span></div><div><kbd>Esc</kbd><span>Close overlay / cancel</span></div><div><kbd>F1 / ?</kbd><span>Open help</span></div><div><kbd>t</kbd><span>Cycle style in palette</span></div></div><p class="help-note">All controls remain reachable by keyboard. Permission dialogs block the run until approved or denied.</p></div></div>"#.to_owned()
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

fn markdown_to_html(text: &str) -> String {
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
            html.push_str(&format!("<h2>{}</h2>", inline_markdown(rest)));
        } else if let Some(rest) = line.strip_prefix("# ") {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            html.push_str(&format!("<h1>{}</h1>", inline_markdown(rest)));
        } else if let Some(rest) = line.strip_prefix("- ") {
            if !in_list {
                html.push_str("<ul>");
                in_list = true;
            }
            html.push_str(&format!("<li>{}</li>", inline_markdown(rest)));
        } else {
            if in_list {
                html.push_str("</ul>");
                in_list = false;
            }
            html.push_str(&format!("<p>{}</p>", inline_markdown(line)));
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

#[allow(dead_code)]
fn parse_block_value(value: &Value) -> Block {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{Block, Snapshot, render_block, render_ui_document};
    use serde_json::{Value, json};

    fn document_snapshot(document: Option<Value>) -> Snapshot {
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
        .expect("document snapshot")
    }

    #[test]
    fn shared_document_renders_accessible_tabs_hover_and_fallback() {
        let snapshot = document_snapshot(None);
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
    }

    #[test]
    fn shared_document_escapes_text_patches_override_and_rejects_unknown_node() {
        let snapshot = document_snapshot(Some(json!({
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
        })));
        let html = render_ui_document(&snapshot);
        assert!(!html.contains("<img src=x"), "{html}");
        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "{html}"
        );
        assert!(html.contains("Override fallback"), "{html}");

        let invalid = document_snapshot(Some(json!({
            "schema_version": 1,
            "root": {"id": "root", "kind": "script"}
        })));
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
            let document: serde_json::Value = serde_json::from_str(fixture).expect("json");
            let hostile = document_snapshot(Some(document));
            let rendered = render_ui_document(&hostile);
            assert!(
                rendered.contains(r#"data-testid="ui-document-error""#)
                    && rendered.contains(r#"data-error-code="document."#),
                "hostile document failed closed: {rendered}"
            );
        }
        let attribute = document_snapshot(Some(json!({
            "schema_version": 1,
            "root": {
                "id": "ordinary.text",
                "kind": "text",
                "text": "\" onmouseover=\"alert(1)"
            }
        })));
        let html = render_ui_document(&attribute);
        assert!(!html.contains(r#"onmouseover="alert"#), "{html}");
        assert!(html.contains("&quot; onmouseover=&quot;alert(1)"), "{html}");
    }

    #[test]
    fn shared_region_document_covers_every_region_and_overlay_changes_dom() {
        use automata_ui::regions::{DISPLAYED_REGIONS, merge_overlay, overlay_from_nodes};
        let default_value: Value = serde_json::from_str(automata_ui::document::fixtures::REGIONS)
            .expect("regions fixture");
        let snapshot = document_snapshot(Some(default_value.clone()));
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
        let overlay = overlay_from_nodes(&Value::Array(nodes)).expect("overlay nodes");
        let merged = merge_overlay(&overlay).expect("merged region document");
        let merged_value = serde_json::to_value(&merged.document).expect("document json");
        let overridden = document_snapshot(Some(merged_value));
        let overridden_html = render_ui_document(&overridden);
        for (index, spec) in DISPLAYED_REGIONS.iter().enumerate() {
            assert!(
                overridden_html.contains(&format!("WEBREGION{index}")),
                "web override missing region {}",
                spec.id
            );
        }
        assert!(overridden_html.contains("WEBAPPENDED"));
        let hostile = document_snapshot(Some(json!({
            "schema_version": 1,
            "root": {"id": "permission.prompt", "kind": "modal", "text": "claimed"}
        })));
        let error_html = render_ui_document(&hostile);
        assert!(
            error_html.contains(r#"data-error-code="document.protected_region""#),
            "{error_html}"
        );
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
        let html = render_block(&block);
        assert!(html.contains("Which board is live?"), "{html}");
        assert!(html.contains("question-option-ask_1-0"), "{html}");
        assert!(html.contains(".automata/todo"), "{html}");
        assert!(html.contains("question-decline-ask_1"), "{html}");

        let open = Block {
            kind: String::from("permission"),
            id: String::from("ask_2"),
            action: String::from("operator.ask"),
            ask: String::from("What should I call it?"),
            state: String::from("pending"),
            ..Block::default()
        };
        let html = render_block(&open);
        assert!(html.contains("question-input-ask_2"), "{html}");
        assert!(html.contains("question-send-ask_2"), "{html}");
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
        let html = render_block(&block);
        assert!(html.contains("block-closing"), "{html}");
        assert!(html.contains("Yes, finished."), "{html}");
        assert!(html.contains("Fixed the parser."), "{html}");
        assert!(html.contains("tidy the census"), "{html}");
        assert!(html.contains("Suggestions"), "{html}");
        assert!(!html.contains("Questions"), "{html}");
        assert!(!html.contains("{\"summary\""), "{html}");
    }
    #[test]
    fn custom_pane_renders_canvas_scene_sandbox_and_fallbacks_safely() {
        let mut snapshot = document_snapshot(None);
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
            let html = super::render_plugins_panel(&snapshot);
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
        let html = super::render_plugins_panel(&snapshot);
        assert!(html.contains(r#"data-pane-kind="fallback""#), "{html}");
        assert!(html.contains("No web view"), "{html}");
    }
    #[test]
    fn plugin_projection_labels_show_trust_isolation_and_warnings() {
        let mut snapshot = document_snapshot(None);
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
    }
}
