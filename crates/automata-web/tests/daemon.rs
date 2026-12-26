// Recovered web backend integration test predates strict clippy adoption.
#![allow(
    clippy::assert_is_empty,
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
    clippy::manual_assert,
    clippy::manual_assert_eq,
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
    clippy::needless_borrow,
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
    clippy::single_char_pattern,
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

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use automata_web::WebState;
use serde_json::{Value, json};

fn daemon_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("AUTOMATA_DAEMON") {
        return PathBuf::from(path);
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let path = target_dir.join("debug").join("automatad");
    assert!(
        path.is_file(),
        "automatad binary missing at {}: run cargo build -p automata-daemon --bin automatad first",
        path.display()
    );
    path
}

fn workspace(name: &str) -> PathBuf {
    let dir = std::path::PathBuf::from("/tmp/opencode").join(format!(
        "automata-web-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join(".automata")).expect("workspace dir");
    dir
}

/// A state directory beside the workspace, never inside it: the kernel refuses
/// a cell-writable state directory, and each test daemon gets its own so two
/// tests never race on the same response artifact names.
fn state_dir_for(workspace: &std::path::Path) -> PathBuf {
    let parent = workspace
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/tmp"));
    let name = workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("automata-web");
    parent.join(format!("{name}-state"))
}

/// Start a daemon over `ws` with a trust record accepting every checkout
/// artifact. Providers declared in the test workspace are trust-gated, so the
/// fixture pins them explicitly rather than disabling the gate.
fn start_daemon(ws: &std::path::Path) -> Result<WebState, String> {
    let state_dir = state_dir_for(ws);
    let trust = state_dir.join("trust.toml");
    let mut gate =
        automata_config::TrustGate::new(ws, &trust).map_err(|error| error.to_string())?;
    for artifact in automata_config::inventory(ws).map_err(|error| error.to_string())? {
        gate.accept(&artifact, "2026-01-01T00:00:00Z")
            .map_err(|error| error.to_string())?;
    }
    WebState::new_daemon_with_trust(ws.to_path_buf(), Some(daemon_binary()), Some(trust))
}

fn wait_state(state: &WebState, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = state.snapshot();
        if predicate(&snapshot) {
            return snapshot;
        }
        if Instant::now() > deadline {
            panic!("condition not met; last snapshot: {snapshot}");
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&buffer);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("Content-Length: ")
                                .or_else(|| line.strip_prefix("content-length: "))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    buffer
}

fn is_title_request(buffer: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buffer);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    value
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains("You name coding sessions"))
            })
        })
}

fn write_sse(stream: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn title_sse(topic: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {"content": topic}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 4}}),
    )
}

fn serve_fixture(responses: usize) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fixture");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut served = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        while served < responses && Instant::now() < deadline && !stop_clone.load(Ordering::Relaxed)
        {
            match listener.accept() {
                Ok((stream, _)) => {
                    handle_fixture_request(stream, served);
                    served += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

fn body_is_tool_result(buffer: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buffer);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    value
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .any(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        })
        .unwrap_or(false)
}

fn handle_fixture_request(mut stream: TcpStream, index: usize) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&buffer);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("Content-Length: ")
                                .or_else(|| line.strip_prefix("content-length: "))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    if is_title_request(&buffer) {
        write_sse(&mut stream, &title_sse("Fixture topic"));
        return;
    }
    let request = String::from_utf8_lossy(&buffer);
    let has_tool_result =
        request.contains("\\\"role\\\":\\\"tool\\\"") || request.contains("\"role\":\"tool\"");
    let body = if !has_tool_result {
        // First call: emit one repl tool call.
        let args = json!({"code": "show('21 * 2 =', kind='code')\n21 * 2"}).to_string();
        let escaped_args = serde_json::to_string(&args).unwrap_or_default();
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"I will run the cell.\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_fixture_{index}\",\"type\":\"function\",\"function\":{{\"name\":\"repl\",\"arguments\":\"\"}}}}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{escaped_args}}}}}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":24,\"total_tokens\":144}}}}\n\n\
             data: [DONE]\n\n"
        )
    } else {
        "data: {\"choices\":[{\"delta\":{\"content\":\"## Fixture done\\n\\nThe provider fixture finished after the cell.\\n\\nSTOP\"}}]}\n\n\
         data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":140,\"completion_tokens\":18,\"total_tokens\":158}}\n\n\
         data: [DONE]\n\n"
            .to_owned()
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn provider_config(port: u16, ask_permissions: bool, state_dir: &std::path::Path) -> String {
    format!(
        "version = \"1.0\"\n\
         [workspace]\n\
         name = \"automata-web-test\"\n\
         state_dir = \"{state}\"\n\
         [providers.catalog.local-fixture]\n\
         kind = \"local\"\n\
         base_url = \"http://127.0.0.1:{port}/v1\"\n\
         default_model = \"fixture-model\"\n\
         [routing]\n\
         approved = [\"local-fixture\"]\n\
         [routing.roles]\n\
         implementation = [\"fixture-model\"]\n\
         [routing.models.fixture-model]\n\
         provider = \"local-fixture\"\n\
         model = \"fixture-model\"\n\
         context = 65536\n\
         cost = \"low\"\n\
         languages = [\"python\"]\n\
         vision = false\n\
         max_size = 4\n\
         {permissions}",
        state = state_dir.display(),
        permissions = if ask_permissions {
            format!(
                "[permissions]\nmode = \"ask\"\nallow = [\"net.http:http://127.0.0.1:{port}/**\", \"model.call:*\"]\n"
            )
        } else {
            String::from("[permissions]\nmode = \"allow\"\n")
        }
    )
}

/// A listener that answers the title request and one direct text answer.
fn serve_direct_once(answer: &'static str) -> std::io::Result<(u16, thread::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let request = read_request(&mut stream);
            let body = if is_title_request(&request) {
                title_sse("Direct topic")
            } else {
                format!(
                    "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices": [{"delta": {"content": answer}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}],
                           "usage": {"prompt_tokens": 10, "completion_tokens": 4}}),
                    json!({"choices": []}),
                )
            };
            write_sse(&mut stream, &body);
        }
    });
    Ok((port, handle))
}

#[test]
fn daemon_mode_streams_a_direct_answer_as_a_markdown_say_block() {
    let (port, handle) =
        serve_direct_once("first line\nsecond line\n\nSTOP").expect("direct listener");
    let ws = workspace("direct");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        provider_config(port, false, &state_dir),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let rt = runtime();
    rt.block_on(state.apply(&json!({"type": "submit", "text": "Answer directly"})))
        .expect("prompt accepted");
    let done = wait_state(&state, |snapshot| snapshot["status"] == "complete");
    let blocks = done["transcript"].as_array().expect("transcript");
    let say = blocks
        .iter()
        .find(|block| block["type"] == "say")
        .expect("the direct answer is a say block");
    assert_eq!(say["say_kind"], "markdown");
    assert_eq!(say["text"], "first line\nsecond line\n\nSTOP");
    assert!(
        blocks.iter().all(|block| block["type"] != "thought"),
        "a direct answer must not be projected as a thought: {blocks:?}"
    );
    let _ = handle.join();
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_projects_role_instructions() {
    let ws = workspace("instructions");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        format!(
            "version = \"1.0\"\n[workspace]\nname = \"automata-web-test\"\nstate_dir = \"{}\"\n",
            state_dir.display()
        ),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let snapshot = state.snapshot();
    let instructions = snapshot["instructions"]
        .as_array()
        .expect("instructions array");
    assert!(
        !instructions.is_empty(),
        "the role prompt must be projected: {snapshot}"
    );
    let fragment = &instructions[0];
    assert_eq!(fragment["name"], "implementer");
    assert_eq!(fragment["kind"], "role");
    assert!(
        fragment["source"]
            .as_str()
            .is_some_and(|source| !source.is_empty()),
        "{fragment}"
    );
    assert!(
        fragment["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{fragment}"
    );
    assert!(
        fragment["preview"]
            .as_str()
            .is_some_and(|preview| !preview.is_empty()),
        "{fragment}"
    );
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_captures_context_rounds_with_provider_usage() {
    let (port, handle) = serve_direct_once("captured answer\n\nSTOP").expect("direct listener");
    let ws = workspace("context-rounds");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        provider_config(port, false, &state_dir),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let rt = runtime();
    rt.block_on(state.apply(&json!({"type": "submit", "text": "Capture this context"})))
        .expect("prompt accepted");
    let done = wait_state(&state, |snapshot| snapshot["status"] == "complete");
    let rounds = done["context"]["rounds"]
        .as_array()
        .expect("captured rounds");
    assert!(
        !rounds.is_empty(),
        "the context round must be projected: {done}"
    );
    let round = rounds.last().expect("a captured round");
    let messages = round["messages"].as_array().expect("messages");
    assert!(
        messages.iter().any(|message| {
            message["role"] == "user"
                && message["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Capture this context"))
        }),
        "the user message sent to the model must be captured: {messages:?}"
    );
    assert!(
        messages.iter().all(|message| {
            message["n"].as_u64().is_some()
                && message["role"].is_string()
                && message["text"].is_string()
                && message["tokens_est"].as_u64().is_some()
        }),
        "{messages:?}"
    );
    assert!(
        round["prompt_tokens"].as_u64().unwrap_or(0) > 0,
        "provider prompt usage must reach the round: {round}"
    );
    assert!(
        round["completion_tokens"].as_u64().unwrap_or(0) > 0,
        "provider completion usage must reach the round: {round}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = state.snapshot();
        let revision = snapshot["revision"].as_u64().expect("snapshot revision");
        let (_, cheap_revision) = state.epoch_revision();
        if revision == cheap_revision {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "health/revision must not clone the snapshot: cheap {cheap_revision}, snapshot {revision}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let lean = state.snapshot_tui();
    let lean_rounds = lean["context"]["rounds"].as_array().expect("lean rounds");
    assert!(
        !lean_rounds.is_empty(),
        "lean snapshot keeps round metadata"
    );
    assert!(
        lean_rounds
            .iter()
            .all(|item| item.get("messages").is_none()),
        "lean snapshot must omit context message bodies: {lean_rounds:?}"
    );
    assert!(
        lean["repl"].get("cells").is_none(),
        "lean snapshot must not duplicate REPL cells"
    );
    assert!(
        lean["instructions"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item.get("text").is_none())),
        "lean snapshot must omit full instruction text"
    );
    let full_rounds = state.context_rounds();
    assert!(
        full_rounds
            .iter()
            .any(|item| item.get("messages").is_some()),
        "the context endpoint still returns the full rounds"
    );
    let turn = round["turn"].as_u64().expect("turn");
    let number = round["round"].as_u64().expect("round number");
    let one = state
        .context_round(turn, number)
        .expect("one context round");
    assert!(one["messages"].is_array(), "single round keeps messages");
    let _ = handle.join();
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_runs_real_repl_kernel_and_replay() {
    let ws = workspace("repl");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        format!(
            "version = \"1.0\"\n[workspace]\nname = \"automata-web-test\"\nstate_dir = \"{}\"\n",
            state_dir.display()
        ),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    assert!(state.is_daemon());
    let initial = state.snapshot();
    assert_eq!(initial["status"], "idle");
    assert_eq!(initial["sessions"].as_array().map(Vec::len), Some(1));
    assert!(state.daemon_info().is_some());
    let rt = runtime();
    let accepted = rt
        .block_on(state.apply(&json!({"type": "repl", "code": "40 + 2"})))
        .expect("repl accepted");
    assert_eq!(accepted["status"], "streaming");
    let done = wait_state(&state, |snapshot| snapshot["status"] == "complete");
    let cell = done["transcript"]
        .as_array()
        .and_then(|blocks| blocks.iter().find(|block| block["type"] == "cell"))
        .expect("cell block projected from daemon");
    assert_eq!(cell["state"], "ok");
    assert_eq!(cell["result"], "42");
    let replay = rt
        .block_on(state.apply(&json!({"type": "replay"})))
        .expect("replay action");
    assert_eq!(replay["replay"]["identical"], true, "{replay}");
    assert!(replay["replay"]["events"].as_u64().unwrap_or(0) >= 3);

    let created = rt
        .block_on(state.apply(&json!({"type": "new_session"})))
        .expect("new session");
    assert_eq!(created["sessions"].as_array().map(Vec::len), Some(2));
    let first = created["session"]["id"]
        .as_str()
        .expect("active id")
        .to_owned();
    let other = done["session"]["id"].as_str().expect("first id").to_owned();
    assert_ne!(first, other);
    let selected = rt
        .block_on(state.apply(&json!({"type": "select_session", "session": other})))
        .expect("select session");
    assert_eq!(selected["session"]["id"], other);
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_prompt_runs_provider_fixture_cell_and_final_answer() {
    let (port, stop, handle) = serve_fixture(4);
    let ws = workspace("prompt");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        provider_config(port, false, &state_dir),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let rt = runtime();
    rt.block_on(state.apply(&json!({"type": "submit", "text": "Compute with the fixture"})))
        .expect("prompt accepted");
    let done = wait_state(&state, |snapshot| snapshot["status"] == "complete");
    let blocks = done["transcript"].as_array().expect("transcript");
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "user" && block["text"] == "Compute with the fixture"),
        "{blocks:?}"
    );
    let cell = blocks
        .iter()
        .find(|block| block["type"] == "cell")
        .expect("cell block");
    assert_eq!(cell["state"], "ok");
    assert_eq!(cell["result"], "42");
    let shown = blocks
        .iter()
        .find(|block| block["type"] == "show")
        .expect("show block projected from display event");
    assert_eq!(shown["show_kind"], "code");
    assert_eq!(shown["value"], "21 * 2 =");
    assert_eq!(shown["targets"], json!(["user"]));
    assert!(
        blocks.iter().any(|block| block["type"] == "say"
            && block["text"]
                .as_str()
                .unwrap_or("")
                .contains("Fixture done")),
        "{blocks:?}"
    );
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_permission_ask_is_projected_and_answered() {
    let (port, stop, handle) = serve_fixture(4);
    let ws = workspace("permission");
    let state_dir = state_dir_for(&ws);
    let config = provider_config(port, true, &state_dir).replace("21 * 2", "ok");
    fs::write(ws.join(".automata/config.toml"), config).expect("config");
    // Use a dedicated fixture with a permission-requiring cell.
    drop(handle);
    stop.store(true, Ordering::Relaxed);
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let perm_port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop2 = Arc::new(AtomicBool::new(false));
    let stop2_clone = Arc::clone(&stop2);
    let handle2 = thread::spawn(move || {
        let mut served = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        while served < 4 && Instant::now() < deadline && !stop2_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    handle_permission_fixture(stream, served);
                    served += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(_) => break,
            }
        }
    });
    let ws = workspace("permission2");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        provider_config(perm_port, true, &state_dir),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let rt = runtime();
    rt.block_on(state.apply(&json!({"type": "submit", "text": "Write with permission"})))
        .expect("prompt accepted");
    let waiting = wait_state(&state, |snapshot| snapshot["status"] == "permission");
    let permission = waiting["transcript"]
        .as_array()
        .and_then(|blocks| blocks.iter().find(|block| block["type"] == "permission"))
        .expect("permission block");
    assert_eq!(permission["state"], "pending");
    assert_eq!(permission["action"], "fs.write");
    assert_eq!(permission["pattern"], "*");
    assert_eq!(permission["ask"], "Allow fs.write on *?");
    let id = permission["id"].as_str().expect("permission id").to_owned();
    rt.block_on(
        state.apply(&json!({"type": "permission_answer", "permission": id, "decision": "approve"})),
    )
    .expect("answer accepted");
    let done = wait_state(&state, |snapshot| snapshot["status"] == "complete");
    let blocks = done["transcript"].as_array().expect("transcript");
    assert!(
        !blocks.iter().any(|block| block["type"] == "permission"),
        "an answered permission is not left in the transcript"
    );
    let cell = blocks
        .iter()
        .find(|block| block["type"] == "cell")
        .expect("cell");
    assert_eq!(cell["state"], "ok");
    assert!(
        ws.join("allowed.txt").exists(),
        "approved write created the file"
    );
    stop2.store(true, Ordering::Relaxed);
    let _ = handle2.join();
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

fn handle_permission_fixture(mut stream: TcpStream, index: usize) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&buffer);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("Content-Length: ")
                                .or_else(|| line.strip_prefix("content-length: "))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    if is_title_request(&buffer) {
        write_sse(&mut stream, &title_sse("Fixture topic"));
        return;
    }
    let has_tool_result = body_is_tool_result(&buffer);
    let body = if !has_tool_result {
        let args = json!({"code": "result = ai.fs.write(path='allowed.txt', text='ok')\nresult.get('bytes')"}).to_string();
        let escaped_args = serde_json::to_string(&args).unwrap_or_default();
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_permission_{index}\",\"type\":\"function\",\"function\":{{\"name\":\"repl\",\"arguments\":\"\"}}}}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":{escaped_args}}}}}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":24,\"total_tokens\":144}}}}\n\n\
             data: [DONE]\n\n"
        )
    } else {
        let chunk = json!({"choices":[{"delta":{"content":"## Written\n\nThe file write completed.\n\nSTOP"}}]});
        let finish = json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":140,"completion_tokens":18,"total_tokens":158}});
        format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[test]
fn daemon_session_tabs_append_preserve_order_and_restore_reopen_position() {
    let ws = workspace("tab-order");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        format!(
            "version = \"1.0\"\n[workspace]\nname = \"automata-web-test\"\nstate_dir = \"{}\"\n",
            state_dir.display()
        ),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let initial = wait_state(&state, |snapshot| {
        snapshot["open_sessions"]
            .as_array()
            .is_some_and(|items| items.len() == 1)
    });
    let initial_ids: Vec<String> = initial["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    let rt = runtime();
    rt.block_on(state.apply(&json!({"type": "new_session", "title": "First appended"})))
        .expect("first new session");
    let after_first = state.snapshot();
    let first_ids: Vec<String> = after_first["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(&first_ids[..initial_ids.len()], initial_ids.as_slice());
    assert_eq!(first_ids.len(), initial_ids.len() + 1);
    assert_eq!(
        after_first["open_sessions"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["title"],
        "First appended"
    );
    let first_id = first_ids.last().unwrap().clone();
    assert_eq!(after_first["session"]["id"], first_id);
    let last_tab = after_first["open_sessions"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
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
            !last_tab[field].is_null() || field == "context",
            "tab lacks {field}: {last_tab}"
        );
    }
    assert!(last_tab["context"]["window"].is_number(), "{last_tab}");

    rt.block_on(state.apply(&json!({"type": "new_session", "title": "Second appended"})))
        .expect("second new session");
    let after_second = state.snapshot();
    let second_ids: Vec<String> = after_second["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(&second_ids[..first_ids.len()], first_ids.as_slice());
    let second_id = second_ids.last().unwrap().clone();

    rt.block_on(state.apply(&json!({"type": "select_session", "session": first_id})))
        .expect("select existing tab");
    let selected = state.snapshot();
    let selected_ids: Vec<String> = selected["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        selected_ids, second_ids,
        "selecting an open tab must not reorder"
    );
    assert_eq!(selected["session"]["id"], first_id);

    let removed_position = second_ids.iter().position(|id| id == &first_id).unwrap();
    rt.block_on(state.apply(&json!({"type": "close_session_tab", "session": first_id})))
        .expect("close active tab");
    let closed = state.snapshot();
    let closed_ids: Vec<String> = closed["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!closed_ids.contains(&first_id));
    assert!(
        closed_ids.contains(&second_id),
        "living session remains open"
    );
    let expected_neighbor = closed_ids.get(removed_position).or_else(|| {
        removed_position
            .checked_sub(1)
            .and_then(|previous| closed_ids.get(previous))
    });
    assert_eq!(
        closed["session"]["id"].as_str(),
        expected_neighbor.map(String::as_str)
    );

    rt.block_on(state.apply(&json!({
        "type": "select_session",
        "session": first_id,
        "position": removed_position
    })))
    .expect("reopen at stored position");
    let restored = state.snapshot();
    let restored_ids: Vec<String> = restored["open_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        restored_ids, second_ids,
        "reopen restores the previous index"
    );

    let invalid = rt.block_on(state.apply(&json!({
        "type": "select_session",
        "session": first_id,
        "position": "left"
    })));
    assert!(
        invalid.is_err(),
        "non-numeric reopen position must be refused"
    );

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn daemon_mode_tui_stress_repl_burst_stays_responsive() {
    let cells: usize = std::env::var("AUTOMATA_STRESS_CELLS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8);
    let output: usize = std::env::var("AUTOMATA_STRESS_OUTPUT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4096);
    let ws = workspace("tui-stress");
    let state_dir = state_dir_for(&ws);
    fs::write(
        ws.join(".automata/config.toml"),
        format!(
            "version = \"1.0\"\n[workspace]\nname = \"automata-web-stress\"\nstate_dir = \"{}\"\n",
            state_dir.display()
        ),
    )
    .expect("config");
    let state = start_daemon(&ws).expect("daemon starts");
    let rt = runtime();
    for index in 0..cells {
        let code = format!("buf = 'x' * {output}\nprint({index}, len(buf))\nbuf");
        loop {
            if rt
                .block_on(state.apply(&json!({"type": "repl", "code": code})))
                .is_ok()
            {
                break;
            }
            let _ = wait_state(&state, |snapshot| snapshot["status"] == "complete");
        }
    }
    let done = wait_state(&state, |snapshot| {
        snapshot["status"] == "complete"
            && snapshot["transcript"].as_array().map_or(0, |blocks| {
                blocks
                    .iter()
                    .filter(|block| block["type"] == "cell")
                    .count()
            }) >= cells
    });
    let transcript_blocks = done["transcript"].as_array().map_or(0, Vec::len);
    let mut lean_samples = Vec::new();
    let mut full_samples = Vec::new();
    let mut lean_bytes = 0usize;
    let mut full_bytes = 0usize;
    for _ in 0..7 {
        let started = Instant::now();
        let lean = state.snapshot_tui();
        lean_samples.push(started.elapsed().as_secs_f64() * 1000.0);
        lean_bytes = serde_json::to_string(&lean).map_or(0, |text| text.len());
        let started = Instant::now();
        let full = state.snapshot();
        full_samples.push(started.elapsed().as_secs_f64() * 1000.0);
        full_bytes = serde_json::to_string(&full).map_or(0, |text| text.len());
    }
    lean_samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    full_samples.sort_by(|left, right| left.partial_cmp(right).expect("finite"));
    let lean_p95 = lean_samples[lean_samples.len() - 1];
    let full_p95 = full_samples[full_samples.len() - 1];
    println!(
        "tui_stress cells={cells} output={output} transcript_blocks={transcript_blocks} lean_bytes={lean_bytes} full_bytes={full_bytes} lean_p95_ms={lean_p95:.2} full_p95_ms={full_p95:.2}"
    );
    assert!(lean_bytes < full_bytes, "lean snapshot should be smaller");
    assert!(
        lean_p95 < 500.0,
        "lean snapshot p95 {lean_p95:.2}ms exceeded 500ms"
    );
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&state_dir);
}
