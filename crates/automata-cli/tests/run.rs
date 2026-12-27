//! `automata run`: a task goes in, a cell runs in a real kernel, a digest comes out.
//!
//! Every test runs `env!("CARGO_BIN_EXE_automata")`, so what is asserted is what an
//! operator sees: the exit code, the digest on stdout, and the log the run
//! appended to. Nothing here calls a provider: `--provider mock` plays a
//! recorded two-turn script, and the only live thing in the path is the
//! interpreter the model's Python runs in.
//!
//! Prerequisite: `python3`, which `scripts/gates/offline.sh` already refuses to
//! run without. `AUTOMATA_PYTHON_PATH` names this checkout's `python/` directory,
//! because a fixture under `/tmp/opencode` has no `python/` of its own.
//!
//! # What this proves, and what it does not
//!
//! The task reaches the model, the model's `repl` call reaches the kernel, the
//! cell's value comes back and is printed, and every fact of the run is in the
//! event log rather than only on stdout. The *model* is scripted; a live one
//! needs a key and a socket, which the offline gate has neither of.
//!
//! The value the digest prints is not something these tests could have
//! precomputed. The mock's cell counts the task's words *and lists the
//! workspace*, and each test writes a file with a name of its own choosing into
//! the workspace first. A constant, or anything derived from the task alone,
//! cannot produce a name the test invented after the binary was built, so the
//! assertion fails unless the kernel really ran.
//!
//! `automata replay --assert-identical` is checked here too, and it is a determinism
//! check rather than a content check: it folds the log twice and compares the
//! projection counts, so a payload rewritten to a falsehood would still replay
//! `identical`. The payloads are asserted directly, in
//! `the_nine_facts_of_a_run_are_in_the_log`, which reads the log.

mod common;

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use automata_core::WORKSPACE_MARKER;
use automata_events::{Actor, Event, Payload};
use automata_store::Store;
use automata_testkit::executable;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// The Base runtime package, resolved beside this checkout or from the test env.
fn python_path() -> PathBuf {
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
        "cannot find the Base python runtime; set AUTOMATA_TEST_PYTHON_PATH or check out automata-base/components/base beside the daemon repository"
    );
}

/// Run the binary with the named launcher.
fn run_in_with_launcher(
    root: &Path,
    args: &[&str],
    launcher: &Path,
) -> Result<Output, Box<dyn std::error::Error>> {
    run_in_with_launcher_env(root, args, launcher, &[])
}

/// The same, with variables the test owns (`AUTOMATA_UV`, `AUTOMATA_OVERLAY_ROOT`).
fn run_in_with_launcher_env(
    root: &Path,
    args: &[&str],
    launcher: &Path,
    env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    // `HOME` is the fixture's config home, which is inside the workspace; the
    // private skill roots must not be. A state home beside the workspace keeps
    // the default pin outside it.
    let state_home = TempDir::new("run-state")?;
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", state_home.path())
        .env("HOME", &config_home)
        .env("AUTOMATA_PYTHON_PATH", python_path())
        .env("AUTOMATA_KERNEL_TEST_BASH", "1")
        .env("AUTOMATA_SANDBOX_EXEC", launcher);
    for (name, value) in env {
        command.env(name, value);
    }
    Ok(command.output()?)
}

/// A launcher that reads the profile's argv and execs the program unconfined.
const PASS_THROUGH_LAUNCHER: &str = r#"#!/bin/sh
# Test scaffolding, not a sandbox: read the profile's argv the way the real
# launcher does, then exec the program. The real ruleset is exercised by
# `a_cell_through_automata_run_is_refused_a_path_outside_the_grants`.
while [ $# -gt 0 ]; do
    case "$1" in
        --cwd|--net|--ro|--rx|--rw) shift 2 ;;
        --) shift; break ;;
        *) break ;;
    esac
done
exec "$@"
"#;

/// Write the pass-through launcher and answer its path.
///
/// The launcher is executed by the spawned `automata`, so it goes through
/// [`executable::install`]: a `std::fs::write` here would leave a write
/// descriptor this process can fork onto the file, and the exec would then
/// fail with ETXTBSY for a reason nothing in the test can see.
fn pass_through_launcher(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = root.join("config-home");
    std::fs::create_dir_all(&directory)?;
    executable::install(&directory, "automata-sandbox-exec", PASS_THROUGH_LAUNCHER)
}

/// The real launcher cargo built beside `automata`, or the reason it is missing.
fn real_launcher() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = Path::new(BIN).with_file_name("automata-sandbox-exec");
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "the sandbox launcher is not built at {}; run `cargo build -p automata-sandbox-exec \
             --locked` before this suite",
            path.display()
        )
        .into())
    }
}

/// The exit code, which a signal-terminated process does not have.
fn code(output: &Output) -> Result<i32, Box<dyn std::error::Error>> {
    output
        .status
        .code()
        .ok_or_else(|| "the command was killed by a signal".into())
}

/// stdout as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// stderr as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The log a session's run appends to.
fn log_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session)
        .join("events.sqlite")
}

/// Every run's response-body directory under a session's `http/`, oldest first.
///
/// The directory is named by the run id and a run id sorts by the millisecond
/// it was minted, so the name order is the order the runs were made in.
fn body_runs(root: &Path, session: &str) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let http = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session)
        .join("http");
    let mut runs = Vec::new();
    for entry in std::fs::read_dir(&http)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            runs.push(entry.path());
        }
    }
    runs.sort();
    Ok(runs)
}

/// Every event in a session's log, in order.
fn events(root: &Path, session: &str) -> Result<Vec<Event>, Box<dyn std::error::Error>> {
    let store = Store::open(log_path(root, session))?;
    Ok(store.read_all()?)
}

/// Assert one allowed live run recorded both spend decisions and its grants.
fn assert_allowed_spend_audit(
    root: &Path,
    port: u16,
    output: &Output,
) -> Result<(), Box<dyn std::error::Error>> {
    let log = events(root, "headless")?;
    let asked: Vec<(String, String)> = log
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::PermissionAsked { tool, reason, .. } => Some((tool.clone(), reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        asked,
        vec![
            (String::from("model.call"), String::from("mock-model")),
            (
                String::from("net.http"),
                format!("http://127.0.0.1:{port}/v1"),
            ),
        ],
        "the allowed live call audits both spend decisions before the wire"
    );
    let answered: Vec<bool> = log
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::PermissionAnswered { allowed, .. } => Some(*allowed),
            _ => None,
        })
        .collect();
    assert_eq!(answered, vec![true, true], "both spend answers were allow");
    assert!(
        !log.iter()
            .any(|event| matches!(event.payload, Payload::ErrorRecorded { .. })),
        "an allowed call records no refusal"
    );
    let digest = stdout(output);
    assert!(
        digest.contains("allow    model.call:*"),
        "the digest names the model grant: {digest}"
    );
    assert!(
        digest.contains(&format!("allow    net.http:http://127.0.0.1:{port}/v1")),
        "the digest names the endpoint grant: {digest}"
    );
    Ok(())
}

/// Every regular file under `root`, recursively, in path order.
///
/// Reading the whole session directory rather than only the event log is the
/// point: a credential in a SQLite `-wal`, a response body or the kernel's
/// stderr is the same leak as one in the log.
fn files_under(root: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Write a file into the workspace the kernel runs in.
fn probe(root: &Path, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(root.join(name), b"a file the test wrote")?;
    Ok(())
}

/// One request a loopback listener read.
#[derive(Clone, Debug)]
struct Served {
    /// The request line and the headers.
    head: String,
    /// The body, as it arrived.
    body: Vec<u8>,
}

impl Served {
    /// The body parsed as JSON.
    fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// The answer a listener serves: one text fragment, a stop, the sentinel.
const LISTENER_ANSWER: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"hello from the listener\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// An SSE answer with one assistant text fragment and a stop.
fn sse_answer(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": text}}]
        }),
        serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        }),
    )
}

/// One HTTP response a status listener sends: status and SSE body.
type Reply = (u16, String);

/// A listener that serves one scripted HTTP status/body per connection.
fn serve_replies(replies: Vec<Reply>) -> Result<Listener, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        for (status, answer) in replies {
            let (mut socket, _) = listener.accept()?;
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while socket.read(&mut byte)? == 1 {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let mut length = 0_usize;
            for line in head.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0_u8; length];
            socket.read_exact(&mut body)?;
            if let Ok(mut seen) = recorded.lock() {
                seen.push(Served { head, body });
            }
            let reason = if status == 200 { "OK" } else { "Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            socket.write_all(response.as_bytes())?;
            socket.flush()?;
        }
        Ok(())
    });
    Ok((port, seen, handle))
}

/// Parse the single JSON object printed by `--output json`.
fn result_json(output: &Output) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let text = stdout(output);
    serde_json::from_str(&text)
        .map_err(|error| format!("stdout is not one JSON object: {error}: {text}").into())
}

/// Parse every non-empty line printed by `--output stream-json`.
fn stream_json(output: &Output) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
    let text = stdout(output);
    let mut events = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        events.push(
            serde_json::from_str(line)
                .map_err(|error| format!("stream line is not JSON: {error}: {line}"))?,
        );
    }
    Ok(events)
}

/// The credential the live run tests store, as `automata auth set` would.
///
/// An ordinary-looking value: no `sk-` shape and no bearer shape the pattern
/// filter knows, so only a registration catches it if it escapes.
const LIVE_KEY: &str = "canary-auth-run-4d7e21";

/// An answer whose one turn asks the kernel to run `code`.
///
/// This is the live transport's tool-call frame, not the scripted provider's:
/// it lets a test choose the cell `automata run` executes without a test seam in the
/// production cell source.
fn repl_call_answer(code: &str) -> String {
    [
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"running the kernel\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
         \"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"repl\",\
         \"arguments\":",
        &serde_json::Value::String(serde_json::json!({ "code": code }).to_string()).to_string(),
        "}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":30}}\n\n",
        "data: [DONE]\n\n",
    ]
    .concat()
}

/// What a listener hands back: its port, the requests it read, and its thread.
type Listener = (
    u16,
    Arc<Mutex<Vec<Served>>>,
    std::thread::JoinHandle<std::io::Result<()>>,
);

/// A listener on loopback that answers one request with `answer`.
///
/// The run is a subprocess, so the listener is a thread in the test. The thread
/// is joined after the run, which is what makes "the request arrived" an
/// assertion about the socket rather than about a mock client: a run that never
/// connected leaves no request to read.
fn serve_once(answer: &'static str) -> Result<Listener, Box<dyn std::error::Error>> {
    serve_script(vec![answer.to_owned()])
}

/// A listener that answers a script of requests, one answer per connection.
fn serve_script(answers: Vec<String>) -> Result<Listener, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        for answer in answers {
            let (mut socket, _) = listener.accept()?;
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while socket.read(&mut byte)? == 1 {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let mut length = 0_usize;
            for line in head.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0_u8; length];
            socket.read_exact(&mut body)?;
            if let Ok(mut seen) = recorded.lock() {
                seen.push(Served { head, body });
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            socket.write_all(response.as_bytes())?;
            socket.flush()?;
        }
        Ok(())
    });
    Ok((port, seen, handle))
}

/// The requests the listener read, after its thread was joined.
fn requests(seen: &Arc<Mutex<Vec<Served>>>) -> Vec<Served> {
    seen.lock().map_or_default(|seen| seen.clone())
}

/// A listener that reads one request and answers it only when the test says so.
///
/// The run being served is **live** in the window between the request arriving
/// and the answer: it holds the session's run lock and has not written its body
/// yet. The test gets the port, a signal that the request arrived, the sender
/// that releases the answer, and the listener thread.
type HeldListener = (
    u16,
    mpsc::Receiver<()>,
    mpsc::Sender<()>,
    std::thread::JoinHandle<std::io::Result<()>>,
);

fn serve_held(answer: &'static str) -> Result<HeldListener, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let (arrived, request_seen) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept()?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while socket.read(&mut byte)? == 1 {
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let mut length = 0_usize;
        for line in head.lines() {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0_u8; length];
        socket.read_exact(&mut body)?;
        // The request is read; the run is live from here until the answer is
        // written, which is the window the second run is started in.
        arrived.send(()).ok();
        let _ = wait.recv();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        );
        socket.write_all(response.as_bytes())?;
        socket.flush()?;
        Ok(())
    });
    Ok((port, request_seen, release, handle))
}

/// Set one directory's mode, for a test that needs a write to fail.
fn set_mode(path: &Path, mode: u32) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Write a workspace-layer config that admits `name` as `kind`.
///
/// A provider reaches a run through `[providers.catalog]` and
/// `[routing.approved]`; there is no built-in list of names a run consults, so
/// even the scripted provider is configured here rather than assumed.
fn configure(
    root: &Path,
    name: &str,
    kind: &str,
    approved: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    configure_at(root, name, kind, approved, None)
}

/// Write the provider catalogue into the fixture's trusted user-global layer.
///
/// A provider declared by the checkout is a trust artifact; these fixtures
/// exercise provider admission and transport, not the checkout trust gate (the
/// trust refusal has its own test). The global layer is the operator's own, so
/// it is trusted and still resolved before the workspace layer.
fn configure_global(
    root: &Path,
    name: &str,
    kind: &str,
    approved: &[&str],
    base_url: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let global = root.join("config-home").join(WORKSPACE_MARKER);
    std::fs::create_dir_all(&global)?;
    std::fs::write(
        global.join("config.toml"),
        provider_config(name, kind, approved, base_url),
    )?;
    Ok(())
}

/// The same config, with the entry's `base_url` when the test names one.
fn configure_at(
    root: &Path,
    name: &str,
    kind: &str,
    approved: &[&str],
    base_url: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
    configure_global(root, name, kind, approved, base_url)
}

/// The workspace config text, for a fixture whose `<marker>` is itself the name
/// being planted.
fn provider_config(name: &str, kind: &str, approved: &[&str], base_url: Option<&str>) -> String {
    let list = approved
        .iter()
        .map(|provider| format!("\"{provider}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!("[providers.catalog.{name}]\nkind = \"{kind}\"\n");
    if let Some(base_url) = base_url {
        let _ = writeln!(text, "base_url = \"{base_url}\"");
    }
    text.push_str("default_model = \"mock-model\"\n");
    let _ = write!(text, "\n[routing]\napproved = [{list}]\n");
    text
}

/// Store a credential where `automata run` will look for it.
///
/// The same file `automata auth set` writes: `$HOME/.automata/credentials.toml`
/// at mode `0600`, which `run_in_with_launcher` points at the fixture. A live
/// provider with no credential is a refusal, so every live run test needs one.
fn credential_at(
    root: &Path,
    provider: &str,
    value: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join("config-home").join(".automata");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("credentials.toml");
    std::fs::write(&path, format!("{provider} = \"{value}\"\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// A fixture workspace whose configuration admits the scripted provider.
fn fixture(name: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    configure(&root, "mock", "mock", &["mock"])?;
    Ok(root)
}

/// Write one workflow document into the fixture's trusted global layer.
///
/// `$HOME` is the fixture's `config-home`, so this is the operator's
/// own layer: the trust rule installs it without a workspace acceptance, which
/// is what lets a test exercise the start rather than the gate.
fn global_workflow(root: &Path, name: &str, text: &str) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join("config-home").join(".automata").join("workflows");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join(format!("{name}.toml")), text)?;
    Ok(())
}

/// Write the one command the workflow tests run.
///
/// The vocabulary builds commands from `scripts/coord` and gates from
/// `scripts/gates`, and the host resolves a bare `.py` name there to
/// `python3`; this is that path, writing a marker only the graph's command can
/// produce.
fn workflow_marker(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join("scripts").join("coord");
    std::fs::create_dir_all(&directory)?;
    std::fs::create_dir_all(root.join("scripts").join("gates"))?;
    std::fs::write(
        directory.join("mark.py"),
        "import pathlib, sys\npathlib.Path('workflow-ran.txt').write_text(sys.argv[1])\n",
    )?;
    Ok(())
}

/// The same command directory with one program that fails an action.
///
/// The graph's stop code is the executor's, not the shell's: the action exits
/// non-zero and the executor records `workflow-command-failed`.
fn failing_workflow_marker(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    workflow_marker(root)?;
    std::fs::write(
        root.join("scripts").join("coord").join("fail.py"),
        "import sys\nprint('the action was asked to fail', file=sys.stderr)\nsys.exit(3)\n",
    )?;
    Ok(())
}

/// Write one board item and answer its path.
fn board_item(root: &Path, id: &str, state: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let todo = root.join(WORKSPACE_MARKER).join("todo");
    std::fs::create_dir_all(&todo)?;
    let path = todo.join(format!("{id}.md"));
    std::fs::write(
        &path,
        format!("---\nid: {id}\nstate: {state}\n---\n\n# {id}\n"),
    )?;
    Ok(path)
}

/// The document a headless run starts: one command, one node.
const PROVE_WORKFLOW: &str = r#"version = 1
name = "prove"
sealed = true
entry = "run"

[nodes.run]
kind = "script"
state = "in-progress"
command = "mark.py {id}"
on_enter = [{ command = "mark.py {id}", output = "ran" }]
"#;

/// The document a headless run starts when the graph must stop before its end:
/// one command that exits non-zero.
const FAIL_WORKFLOW: &str = r#"version = 1
name = "fail"
sealed = true
entry = "run"

[nodes.run]
kind = "script"
state = "open"
command = "fail.py"
on_enter = [{ command = "fail.py", output = "ran" }]
"#;

/// Write one skill into the fixture's global layer.
///
/// `$HOME` is the fixture's `config-home`, so this is the operator's
/// own layer: the trust rule installs it without a workspace acceptance.
fn global_skill(
    root: &Path,
    name: &str,
    requirements: &[&str],
    module: &str,
    tool: &str,
    source: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join("config-home/.automata/skills").join(name);
    std::fs::create_dir_all(&directory)?;
    let mut manifest = format!(
        "[skill]\n\
         name = \"{name}\"\n\
         version = \"0.1.0\"\n\
         description = \"Exercise the global skill layer in one real cell.\"\n\
         category = \"test\"\n\
         visibility = \"internal\"\n\
         activation = \"manual\"\n\
         instructions = \"\"\"\n\
         Call the tool.\n\
         \"\"\"\n\
         [python]\n\
         module = \"{module}\"\n\
         pure = true\n"
    );
    if !requirements.is_empty() {
        let list = requirements
            .iter()
            .map(|requirement| format!("\"{requirement}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(manifest, "requirements = [{list}]");
    }
    let _ = write!(
        manifest,
        "[tools.{tool}]\n\
         entry = \"{module}:{tool}\"\n\
         description = \"Return a value.\"\n"
    );
    std::fs::write(directory.join("SKILL.toml"), manifest)?;
    std::fs::write(directory.join(format!("{module}.py")), source)?;
    Ok(())
}

/// Write one non-pure skill into the fixture's global layer.
///
/// The same trusted layer [`global_skill`] writes, but with `pure = false`, so
/// the skill is run by a worker and reached through `skill.call` rather than
/// imported by the cell.
fn global_worker_skill(
    root: &Path,
    name: &str,
    module: &str,
    tool: &str,
    source: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join("config-home/.automata/skills").join(name);
    std::fs::create_dir_all(&directory)?;
    let manifest = format!(
        "[skill]\n\
         name = \"{name}\"\n\
         version = \"0.1.0\"\n\
         description = \"Exercise a non-pure skill in a headless run.\"\n\
         category = \"test\"\n\
         visibility = \"internal\"\n\
         activation = \"manual\"\n\
         instructions = \"Call the tool.\"\n\
         \n\
         [python]\n\
         module = \"{module}\"\n\
         pure = false\n\
         \n\
         [tools.{tool}]\n\
         entry = \"{module}:{tool}\"\n\
         description = \"Return a value.\"\n"
    );
    std::fs::write(directory.join("SKILL.toml"), manifest)?;
    std::fs::write(directory.join(format!("{module}.py")), source)?;
    Ok(())
}

/// A fake `uv` that fails with output naming the wheel.
///
/// The spawned `automata` execs it, so it is installed through the helper rather
/// than written here: see [`pass_through_launcher`].
fn failing_uv(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = root.join("config-home");
    std::fs::create_dir_all(&directory)?;
    executable::install(
        &directory,
        "uv",
        "#!/bin/sh\necho 'no wheel for demo-pkg' >&2\nexit 1\n",
    )
}

#[test]
fn a_task_runs_headlessly_and_its_cell_comes_back() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-headless")?;
    probe(&root, "probe-headless.txt")?;
    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;

    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let digest = stdout(&output);
    // The turn happened and the model answered.
    assert!(digest.contains("stop     stop.answer"), "{digest}");
    assert!(digest.contains("turns    2"), "{digest}");
    // Both model calls' usage, summed: 120 + 180 in, 30 + 10 out. A run's total
    // is a total, not the larger of two turns.
    assert!(digest.contains("tokens   input 300 output 40"), "{digest}");
    // The model's Python ran in the workspace the test built, and its value came
    // back: the file the test wrote a moment ago is in it, and so is the task's
    // word count. Nothing in this binary knows the probe's name.
    assert!(digest.contains("cells    1"), "{digest}");
    assert!(digest.contains("cell-1 ok "), "{digest}");
    assert!(digest.contains("probe-headless.txt"), "{digest}");
    assert!(digest.contains(", 3)"), "{digest}");
    // One dispatch, and it succeeded.
    assert!(digest.contains("calls    1 ok, 0 failed"), "{digest}");
    // The two turns are two sentences, not one run-together line.
    assert!(digest.contains("said     running the kernel"), "{digest}");
    assert!(digest.contains("said     done"), "{digest}");
    // The run is recorded, not only printed.
    assert!(digest.contains("events   9"), "{digest}");
    assert!(
        log_path(&root, "headless").is_file(),
        "the event log must exist: {digest}"
    );
    Ok(())
}

#[test]
fn a_headless_run_starts_its_workflow_before_the_turn_loop()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-workflow")?;
    global_workflow(&root, "prove", PROVE_WORKFLOW)?;
    workflow_marker(&root)?;
    let item = board_item(&root, "A6.proof", "open")?;

    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "prove",
            "--item",
            "A6.proof",
        ],
    )?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let digest = stdout(&output);
    // The graph ran first and its command wrote a file only the graph's
    // document names; then the turn loop ran on the same invocation.
    assert!(digest.contains("workflow prove@"), "{digest}");
    assert!(digest.contains("1 step, completed"), "{digest}");
    assert!(digest.contains("turns    2"), "the turn loop ran: {digest}");
    assert!(digest.contains("stop     stop.answer"), "{digest}");
    // The cell listed the workspace at the moment it ran, so the graph's
    // sentinel being in that listing is the order the test's name claims. Move
    // the start after the loop and the listing is taken before the file exists.
    assert!(
        digest.contains("workflow-ran.txt"),
        "the turn loop's cell did not see the graph's sentinel, so the graph did \
         not run before it: {digest}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("workflow-ran.txt"))?,
        "A6.proof",
        "the workflow's command did not run before the turn loop"
    );

    // The item's line is the executor's, with the document's content hash. The
    // command above is the only writer of this item besides the host.
    let text = std::fs::read_to_string(&item)?;
    let hash = automata_config::content_hash(PROVE_WORKFLOW.as_bytes());
    let line = format!("workflow: prove@{hash} (unsealed)");
    assert!(
        text.lines().any(|row| row == line),
        "the item must carry `{line}`: {text}"
    );
    assert_eq!(
        text.lines()
            .filter(|row| row.starts_with("workflow: "))
            .count(),
        1,
        "one line, written once: {text}"
    );
    Ok(())
}

#[test]
fn an_untrusted_workflow_refuses_before_the_headless_run_starts()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-workflow-untrusted")?;
    // A workspace document: the checkout's own layer, which nobody accepted.
    let directory = root.join(WORKSPACE_MARKER).join("workflows");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("prove.toml"), PROVE_WORKFLOW)?;
    workflow_marker(&root)?;
    let item = board_item(&root, "A6.proof", "open")?;

    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "prove",
            "--item",
            "A6.proof",
        ],
    )?;
    // The headless refusal is exit 2, and it is before a session, a kernel or
    // an action: the graph's command never ran and the item has no line.
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let error = stderr(&output);
    assert!(error.contains("the workspace is not trusted"), "{error}");
    assert!(error.contains("workflow:prove"), "{error}");
    assert!(
        error.contains("automata trust accept workflow:prove"),
        "{error}"
    );
    assert!(
        !root.join("workflow-ran.txt").is_file(),
        "an untrusted workflow ran its command"
    );
    let text = std::fs::read_to_string(&item)?;
    assert!(
        !text.contains("workflow: "),
        "an untrusted workflow wrote the line: {text}"
    );
    assert!(
        !root.join(WORKSPACE_MARKER).join("sessions").exists(),
        "the refusal is before the session directory is pinned"
    );
    Ok(())
}

#[test]
fn a_workflow_that_stops_before_completing_fails_the_run() -> Result<(), Box<dyn std::error::Error>>
{
    let root = fixture("run-workflow-stopped")?;
    global_workflow(&root, "fail", FAIL_WORKFLOW)?;
    failing_workflow_marker(&root)?;
    let item = board_item(&root, "A6.proof", "open")?;

    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "fail",
            "--item",
            "A6.proof",
        ],
    )?;
    // The graph stopped at its failing action. A run that answered anyway did
    // not do the work, so the exit code is the failure one even though the
    // model's turn loop completed.
    assert_eq!(code(&output)?, 1, "stdout: {}", stdout(&output));
    let digest = stdout(&output);
    assert!(digest.contains("workflow fail@"), "{digest}");
    assert!(
        digest.contains("1 step, workflow-command-failed"),
        "the digest must carry the executor's stop code: {digest}"
    );
    // The host wrote the line before the failing action, and that is the
    // record a stopped run leaves.
    let text = std::fs::read_to_string(&item)?;
    assert!(
        text.contains("workflow: fail@"),
        "a stopped graph must still carry its line: {text}"
    );
    Ok(())
}

#[test]
fn a_malformed_workflow_name_is_refused_as_a_usage_error() -> Result<(), Box<dyn std::error::Error>>
{
    let root = fixture("run-workflow-name")?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "../board",
            "--item",
            "A6.proof",
        ],
    )?;
    // The name is refused by the parser, naming the field, before a workflow
    // layer, a trust record or a kernel is read.
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("is not a workflow name"), "{message}");
    assert!(message.contains("../board"), "{message}");
    Ok(())
}

#[test]
fn an_unknown_workflow_name_refuses_to_start_the_run() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-workflow-unknown")?;
    let item = board_item(&root, "A6.proof", "open")?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "absent",
            "--item",
            "A6.proof",
        ],
    )?;
    // The start is a run-level failure: exit 2, not a digest, and no item line.
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("workflow could not start"), "{message}");
    assert!(message.contains("workflow-unknown"), "{message}");
    let text = std::fs::read_to_string(&item)?;
    assert!(
        !text.contains("workflow: "),
        "a workflow that never started wrote the line: {text}"
    );
    Ok(())
}

#[test]
fn an_unwritable_item_refuses_before_the_workflow_starts() -> Result<(), Box<dyn std::error::Error>>
{
    let root = fixture("run-workflow-unwritable")?;
    global_workflow(&root, "prove", PROVE_WORKFLOW)?;
    workflow_marker(&root)?;
    let item = board_item(&root, "A6.proof", "open")?;
    let todo = root.join(WORKSPACE_MARKER).join("todo");
    set_mode(&todo, 0o555)?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--workflow",
            "prove",
            "--item",
            "A6.proof",
        ],
    );
    // Restore the mode before asserting so the fixture can remove the tree on
    // the failing path too.
    set_mode(&todo, 0o755)?;
    let output = output?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("workflow could not start"), "{message}");
    assert!(message.contains("workflow-line-"), "{message}");
    assert!(
        !root.join("workflow-ran.txt").is_file(),
        "a refused line ran the command action"
    );
    let text = std::fs::read_to_string(&item)?;
    assert!(
        !text.contains("workflow: "),
        "a refused line was written: {text}"
    );
    Ok(())
}

#[test]
fn the_cell_value_is_the_interpreter_s_and_no_constant_can_stand_in()
-> Result<(), Box<dyn std::error::Error>> {
    // Two runs, two tasks with different word counts, and two probe files with
    // names only this test knows. A stubbed cell answering a constant satisfies
    // neither run, and a cell answering something derived from the task alone
    // cannot name the probes.
    let root = fixture("run-interpreter")?;
    probe(&root, "probe-alpha.txt")?;
    let first = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&first)?, 0, "stderr: {}", stderr(&first));
    let first = stdout(&first);
    assert!(first.contains("probe-alpha.txt"), "{first}");
    assert!(first.contains(", 3)"), "{first}");
    assert!(!first.contains(", 5)"), "{first}");

    probe(&root, "probe-beta.txt")?;
    let second = run_in_root(
        &root,
        &["run", "one two three four five", "--provider", "mock"],
    )?;
    assert_eq!(code(&second)?, 0, "stderr: {}", stderr(&second));
    let second = stdout(&second);
    assert!(second.contains("probe-alpha.txt"), "{second}");
    assert!(second.contains("probe-beta.txt"), "{second}");
    assert!(second.contains(", 5)"), "{second}");
    assert!(!second.contains(", 3)"), "{second}");
    Ok(())
}

#[test]
fn a_failed_dispatch_is_recorded_as_a_failed_call() -> Result<(), Box<dyn std::error::Error>> {
    // The failure is made deterministic rather than timed: the artifact tree
    // refuses the cell's directory because a file is sitting where it must go,
    // so the kernel answers a typed error without a race against a clock. What
    // is asserted is the shape the reviewer found missing - a tool call that was
    // dispatched, failed, and left a record saying so.
    let root = fixture("run-failed-call")?;
    let cells = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless")
        .join("out");
    std::fs::create_dir_all(&cells)?;
    std::fs::write(cells.join("1"), b"not a directory")?;

    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    // The model answered, and the run did not do the work: exit 1, not 0.
    assert_eq!(code(&output)?, 1, "stdout: {}", stdout(&output));
    let digest = stdout(&output);
    assert!(digest.contains("stop     stop.answer"), "{digest}");
    assert!(digest.contains("cells    0"), "{digest}");
    assert!(digest.contains("calls    0 ok, 1 failed"), "{digest}");
    assert!(digest.contains("failed repl: kernel.failed:"), "{digest}");

    let log = events(&root, "headless")?;
    let started = log
        .iter()
        .filter(|event| event.kind() == automata_events::kinds::TOOL_CALL_STARTED)
        .count();
    let finished: Vec<&Event> = log
        .iter()
        .filter(|event| event.kind() == automata_events::kinds::TOOL_CALL_FINISHED)
        .collect();
    assert_eq!(started, 1, "the dispatch was not recorded as started");
    assert_eq!(
        finished.len(),
        1,
        "the dispatch was not recorded as finished"
    );
    match &finished[0].payload {
        Payload::ToolCallFinished { ok, summary, .. } => {
            assert!(!ok, "a failed dispatch was recorded as a success");
            assert!(summary.contains("kernel.failed"), "{summary}");
        }
        other => return Err(format!("expected a tool call finished, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn two_sessions_that_differ_by_case_do_not_share_an_identifier()
-> Result<(), Box<dyn std::error::Error>> {
    // `--session a` and `--session A` used to produce one identifier between
    // them, so two directories held one identity in every payload.
    let root = fixture("run-session-case")?;
    for session in ["a", "A"] {
        let output = run_in_root(
            &root,
            &[
                "run",
                "one task",
                "--provider",
                "mock",
                "--session",
                session,
            ],
        )?;
        assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    }
    let lower = events(&root, "a")?;
    let upper = events(&root, "A")?;
    let session_of = |log: &[Event]| -> Option<String> {
        log.iter().find_map(|event| match &event.payload {
            Payload::SessionCreated { session, .. } => Some(session.to_string()),
            _ => None,
        })
    };
    let lower = session_of(&lower).ok_or("the lower-case log has no session")?;
    let upper = session_of(&upper).ok_or("the upper-case log has no session")?;
    assert_ne!(lower, upper, "two sessions share one identifier");
    Ok(())
}

#[test]
fn the_nine_facts_of_a_run_are_in_the_log() -> Result<(), Box<dyn std::error::Error>> {
    // The digest is a summary; the log is the record. This reads the record and
    // checks each fact: what kind, who acted, what caused it, and what the tool
    // call actually said. A fingerprint over counts would pass with every
    // payload in this log rewritten, which is why the payloads are asserted
    // here rather than inferred from `--assert-identical`.
    let root = fixture("run-facts")?;
    probe(&root, "probe-facts.txt")?;
    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));

    let log = events(&root, "headless")?;
    // The order the report is written in: every model call in turn order, then
    // every dispatch in the order it happened, then the saved conversation for
    // resume/fork. The nine share one timestamp, because the report is written
    // at one instant after the run; a live trace is the stream-json output.
    let kinds: Vec<&str> = log.iter().map(Event::kind).collect();
    assert_eq!(
        kinds,
        [
            "session.created",
            "prompt.submitted",
            "model_call.started",
            "model_call.finished",
            "model_call.started",
            "model_call.finished",
            "tool_call.started",
            "tool_call.finished",
            "conversation.saved",
        ],
        "the run's facts are not the nine it must record"
    );

    let model = Actor::Model {
        model: String::from("mock-model"),
    };
    let tool = Actor::Tool {
        tool: String::from("repl"),
    };
    let actors: Vec<&Actor> = log.iter().map(|event| &event.actor).collect();
    assert_eq!(
        actors,
        [
            &Actor::User,
            &Actor::User,
            &model,
            &model,
            &model,
            &model,
            &tool,
            &tool,
            &Actor::System
        ]
    );

    // The cause chain: the head causes the second fact, and each append causes
    // the next. The first has no cause, because only a session creation may
    // start a chain.
    assert_eq!(log[0].causation, None);
    for (index, event) in log.iter().enumerate().skip(1) {
        assert_eq!(
            event.causation,
            Some(log[index - 1].seq),
            "fact {index} is not caused by the one before it"
        );
    }

    match &log[0].payload {
        Payload::SessionCreated { title, .. } => assert_eq!(title, "list the files"),
        other => return Err(format!("expected a session creation, got {other:?}").into()),
    }
    match &log[1].payload {
        Payload::PromptSubmitted { text, .. } => assert_eq!(text, "list the files"),
        other => return Err(format!("expected a prompt, got {other:?}").into()),
    }
    // The usage each model call reported, and the reason it ended.
    let usage: Vec<(u64, u64, &str)> = log
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::ModelCallFinished {
                input_tokens,
                output_tokens,
                stop_reason,
                ..
            } => Some((*input_tokens, *output_tokens, stop_reason.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        [(120, 30, "tool_calls"), (180, 10, "answer")],
        "the model calls' usage is not what the wire reported"
    );
    match &log[6].payload {
        Payload::ToolCallStarted {
            tool, arguments, ..
        } => {
            assert_eq!(tool, "repl");
            assert!(
                arguments.contains("task = \"list the files\""),
                "{arguments}"
            );
        }
        other => return Err(format!("expected a tool call started, got {other:?}").into()),
    }
    match &log[7].payload {
        Payload::ToolCallFinished {
            tool, ok, summary, ..
        } => {
            assert_eq!(tool, "repl");
            assert!(ok, "a cell that ran is not a failed call");
            // The summary is the cell's digest, and its value names the file the
            // test wrote: this is the log's copy of the fact, not a count.
            assert!(summary.starts_with("cell-1 ok "), "{summary}");
            assert!(summary.contains("probe-facts.txt"), "{summary}");
        }
        other => return Err(format!("expected a tool call finished, got {other:?}").into()),
    }
    Ok(())
}

/// Run the binary with `root` as the workspace.
fn run_in_root(root: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    run_in_root_env(root, args, &[])
}

/// Run with `root` as the workspace and variables the test owns.
fn run_in_root_env(
    root: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut all: Vec<&str> = args.to_vec();
    let root_text = root.to_string_lossy().into_owned();
    all.push("--root");
    all.push(&root_text);
    let launcher = pass_through_launcher(root)?;
    run_in_with_launcher_env(root, &all, &launcher, env)
}

/// The endpoint base URL the fixture configured for the provider.
fn fixture_base_url(root: &Path, provider: &str) -> Result<String, Box<dyn std::error::Error>> {
    let path = root
        .join("config-home")
        .join(WORKSPACE_MARKER)
        .join("config.toml");
    let text = std::fs::read_to_string(&path)?;
    let header = format!("[providers.catalog.{provider}]");
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line == header;
            continue;
        }
        if inside && let Some(rest) = line.strip_prefix("base_url") {
            let (_, value) = rest.split_once('=').ok_or("malformed base_url")?;
            return Ok(value.trim().trim_matches('"').to_owned());
        }
    }
    Err(format!("fixture config has no base_url for {provider}").into())
}

/// The provider named by --provider in args, defaulting to the CLI mock.
fn provider_of<'a>(args: &[&'a str]) -> &'a str {
    args.windows(2)
        .find(|pair| pair[0] == "--provider")
        .map_or("mock", |pair| pair[1])
}

/// Explicit spend grants for a live fixture endpoint.
///
/// The headless default denies model.call and net.http, so a test that
/// expects a request to reach its listener grants exactly the model action and
/// the configured endpoint. Tests that prove a refusal keep the ungranted path.
fn live_grants(root: &Path, args: &[&str]) -> Result<(String, String), Box<dyn std::error::Error>> {
    let provider = provider_of(args);
    let base_url = fixture_base_url(root, provider)?;
    let target = automata_net::Target::parse(&base_url)?;
    Ok((
        String::from("model.call:*"),
        format!("net.http:{}", target.resource()),
    ))
}

/// Run a live fixture with the explicit spend grants it needs.
fn run_live_in_root(root: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    run_live_in_root_env(root, args, &[])
}

/// The same, with test-owned environment variables.
fn run_live_in_root_env(
    root: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let (model_grant, net_grant) = live_grants(root, args)?;
    let mut all: Vec<&str> = args.to_vec();
    all.extend(["--allow", &model_grant, "--allow", &net_grant]);
    run_in_root_env(root, &all, env)
}

/// Run a live fixture through a named launcher with its spend grants.
fn run_live_in_with_launcher(
    root: &Path,
    args: &[&str],
    launcher: &Path,
) -> Result<Output, Box<dyn std::error::Error>> {
    run_live_in_with_launcher_env(root, args, launcher, &[])
}

/// The same, with test-owned environment variables.
fn run_live_in_with_launcher_env(
    root: &Path,
    args: &[&str],
    launcher: &Path,
    env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let (model_grant, net_grant) = live_grants(root, args)?;
    let mut all: Vec<&str> = args.to_vec();
    all.extend(["--allow", &model_grant, "--allow", &net_grant]);
    run_in_with_launcher_env(root, &all, launcher, env)
}

#[test]
fn the_log_a_headless_run_writes_replays_identically() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-replay")?;
    let first = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&first)?, 0, "stderr: {}", stderr(&first));

    let replay = run_in_root(
        &root,
        &["replay", "--session", "headless", "--assert-identical"],
    )?;
    assert_eq!(code(&replay)?, 0, "stderr: {}", stderr(&replay));
    let report = stdout(&replay);
    assert!(report.contains("identical"), "{report}");
    assert!(report.contains("9 events"), "{report}");
    Ok(())
}

#[test]
fn a_second_run_appends_to_the_same_log() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-appends")?;
    let first = run_in_root(&root, &["run", "one task", "--provider", "mock"])?;
    assert_eq!(code(&first)?, 0, "stderr: {}", stderr(&first));
    let second = run_in_root(&root, &["run", "another task", "--provider", "mock"])?;
    assert_eq!(code(&second)?, 0, "stderr: {}", stderr(&second));

    // The second run adds its own facts and no second session creation: seven
    // events, one fewer than the first run's eight.
    assert!(
        stdout(&second).contains("events   8"),
        "{}",
        stdout(&second)
    );
    let replay = run_in_root(
        &root,
        &["replay", "--session", "headless", "--assert-identical"],
    )?;
    assert_eq!(code(&replay)?, 0, "stderr: {}", stderr(&replay));
    assert!(stdout(&replay).contains("17 events"), "{}", stdout(&replay));
    Ok(())
}

#[test]
fn a_provider_with_no_catalogue_entry_is_refused_before_it_runs()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-no-entry")?;
    let output = run_in_root(
        &root,
        &["run", "list the files", "--provider", "openrouter"],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("providers.catalog"), "{message}");
    assert!(message.contains("openrouter"), "{message}");
    // The old refusal is gone: a provider nobody wrote a fixture for is
    // admitted, and the reason this one fails is that it exists nowhere.
    assert!(!message.contains("conformance record"), "{message}");
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused provider must not write a log"
    );
    Ok(())
}

#[test]
fn a_run_refuses_a_config_only_provider_with_no_endpoint_naming_the_field()
-> Result<(), Box<dyn std::error::Error>> {
    // `groq` has no conformance row and no mention in the source tree. It is a
    // catalogue entry with a kind, and a run reaches it: admission passes, and
    // the build has a transport for `openai`. What the entry lacks is the
    // endpoint, and the refusal says so rather than blaming the build.
    let root = TempDir::new("run-config-only")?;
    configure(&root, "groq", "openai", &["groq"])?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("entry has no `base_url`"), "{message}");
    assert!(
        message.contains("providers.catalog.groq.base_url"),
        "the refusal names the field to write: {message}"
    );
    assert!(
        !message.contains("no `openai` transport"),
        "the build has the transport; the entry is what is missing: {message}"
    );
    assert!(!message.contains("conformance record"), "{message}");
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused provider must not write a log"
    );
    Ok(())
}

#[test]
fn a_run_refuses_a_host_the_report_cannot_wire_as_an_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
    // Both hosts parse as targets and are refused by the allowlist: a legal
    // FQDN with a trailing dot, and a bare wildcard. The refusal must name the
    // endpoint, not the response artifact directory, and the directory must not
    // exist: the report refuses the same two entries.
    for (index, host) in ["https://api.example./v1", "https://*/v1"]
        .iter()
        .enumerate()
    {
        let root = TempDir::new(&format!("run-refused-host-{index}"))?;
        configure_at(&root, "llama", "openai", &["llama"], Some(host))?;
        let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
        assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
        let message = stderr(&output);
        assert!(
            message.contains("has a `base_url` this build cannot use"),
            "{host} must be an endpoint refusal: {message}"
        );
        assert!(
            !message.contains("artifact directory"),
            "{host} is an endpoint refusal, not an artifact one: {message}"
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("sessions")
                .join("headless")
                .join("http")
                .exists(),
            "{host} must be refused before the artifact directory is created"
        );
        assert!(
            !log_path(&root, "headless").exists(),
            "{host}: a refused provider must not write a log"
        );
    }
    Ok(())
}

#[test]
fn a_run_reaches_a_loopback_listener_through_automata_net() -> Result<(), Box<dyn std::error::Error>>
{
    // The proof this item exists for: a real `automata run`, through `automata-net`'s
    // client and the real `reqwest` transport, at a listener on this machine.
    // No name is resolved and nothing leaves the box.
    let root = TempDir::new("run-live-loopback")?;
    let (port, seen, server) = serve_once(LISTENER_ANSWER)?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    assert!(
        !stderr(&output).contains(LIVE_KEY) && !stdout(&output).contains(LIVE_KEY),
        "the credential must not reach the digest or the error stream: {}{}",
        stdout(&output),
        stderr(&output)
    );
    let digest = stdout(&output);
    assert!(digest.contains("stop     stop.answer"), "{digest}");
    assert!(
        digest.contains("said     hello from the listener"),
        "{digest}"
    );

    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let read = requests(&seen);
    let request = read.first().ok_or("the run never reached the listener")?;
    assert!(
        request
            .head
            .starts_with("POST /v1/chat/completions HTTP/1.1"),
        "the adapter's protocol path reached the wire: {}",
        request.head
    );
    let body = request.json().ok_or("the request body was not JSON")?;
    assert_eq!(
        body.get("model").and_then(serde_json::Value::as_str),
        Some("mock-model"),
        "the entry's default_model is the id the provider is asked for"
    );
    // The credential store's value is the header on the wire. The listener is
    // not a mock: this is the exact request `automata run` sent, read off the socket.
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {LIVE_KEY}").to_ascii_lowercase()),
        "the request must carry the stored credential: {}",
        request.head
    );
    let text = std::str::from_utf8(&request.body)?;
    assert!(
        text.contains("say hi"),
        "the task reached the provider: {text}"
    );

    // The answer came back through `automata-net`'s artifact, not a buffer: the body
    // on disk is the body the listener sent. It is in the run's own directory,
    // named by the run id, and there is exactly one of those for one run.
    let runs = body_runs(&root, "headless")?;
    assert_eq!(runs.len(), 1, "one run, one body directory: {runs:?}");
    let artifact = runs[0].join("body-0.bin");
    assert!(artifact.exists(), "{} must exist", artifact.display());
    assert_eq!(std::fs::read(&artifact)?, LISTENER_ANSWER.as_bytes());
    assert_allowed_spend_audit(&root, port, &output)?;
    Ok(())
}

#[test]
fn a_live_run_records_the_credential_use_and_never_its_value()
-> Result<(), Box<dyn std::error::Error>> {
    // SPEC 7.2's audit fact: that a credential was used, for which provider,
    // from which source, and never its value. The canary is the one R2.19
    // chased through the four leak surfaces; this time the whole session
    // directory is read, not only the event log, because the event store is an
    // artifact and artifacts are copied.
    let root = TempDir::new("run-audit-credential")?;
    let (port, _seen, server) = serve_once(LISTENER_ANSWER)?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let stored = std::fs::read_to_string(root.join("config-home/.automata/credentials.toml"))?;
    assert!(
        stored.contains(LIVE_KEY),
        "the fixture did not plant the credential the audit is about"
    );

    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;

    // One live run, one audit fact, in the run's own log. It names the
    // provider and the source the resolution used, and says the credential
    // was used.
    let log = events(&root, "headless")?;
    let audited: Vec<&Event> = log
        .iter()
        .filter(|event| event.kind() == automata_events::kinds::CREDENTIAL_USED)
        .collect();
    assert_eq!(audited.len(), 1, "one live run, one credential audit fact");
    match &audited[0].payload {
        Payload::CredentialUsed {
            run,
            provider,
            source,
            outcome,
        } => {
            assert!(
                log.iter()
                    .filter(|event| event.kind() != automata_events::kinds::CREDENTIAL_USED)
                    .any(|event| event.payload.run() == Some(*run)),
                "the audit fact names no run its other facts share"
            );
            assert_eq!(provider, "llama");
            assert_eq!(
                source,
                &automata_events::CredentialSource::File {
                    path: root
                        .join("config-home/.automata/credentials.toml")
                        .display()
                        .to_string(),
                },
                "the audit fact names the file the credential came from"
            );
            assert_eq!(*outcome, automata_events::CredentialOutcome::Used);
        }
        other => return Err(format!("expected a credential audit, got {other:?}").into()),
    }

    // The same grep R2.19 used on the four leak surfaces, over the whole
    // session directory: the event log and its SQLite siblings, the kernel's
    // stderr log and every response artifact. The canary is planted only in
    // the credentials file, which is outside this directory.
    let session = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless");
    let files = files_under(&session)?;
    assert!(
        files.iter().any(|path| path.ends_with("events.sqlite")),
        "the event log was not among the files read: {files:?}"
    );
    for path in files {
        let bytes = std::fs::read(&path)?;
        assert!(
            !contains(&bytes, LIVE_KEY.as_bytes()),
            "{} carries the credential",
            path.display()
        );
    }
    Ok(())
}

#[test]
fn a_run_names_a_plain_file_at_the_body_directory_as_one() -> Result<(), Box<dyn std::error::Error>>
{
    // A directory is what `http` must be, and a plain file there used to be
    // reported as "open a directory on the way to the artifact root", which
    // says the wrong thing about the wrong component. It is a non-directory at
    // the body directory and the refusal says so.
    let root = TempDir::new("run-http-file")?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://127.0.0.1:9/v1"),
    )?;
    let session = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless");
    std::fs::create_dir_all(&session)?;
    let http = session.join("http");
    std::fs::write(&http, b"a file where the body directory goes\n")?;

    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("is not a directory"), "{message}");
    assert!(
        !message.contains("on the way to the artifact root"),
        "the refusal must name the body directory, not a walk component: {message}"
    );
    assert_eq!(
        std::fs::read(&http)?,
        b"a file where the body directory goes\n",
        "the refusal changed the entry"
    );
    Ok(())
}

#[test]
fn a_run_does_not_follow_a_body_link_a_cell_plants() -> Result<(), Box<dyn std::error::Error>> {
    // The body directory belongs to the run and its name is a run id the model
    // cannot know before the run starts - but the cell runs inside the
    // workspace and can list it. So the attack moved: the first provider answer
    // is `body-0` in the run's directory, the cell plants a link at `body-1`
    // before the second call, and the writer must drop the entry rather than
    // append the provider's answer to the target.
    let root = TempDir::new("run-body-link")?;
    let decoy = root.join("decoy");
    std::fs::create_dir(&decoy)?;
    let victim = decoy.join("victim.txt");
    let content = b"a decoy the body writer must not reach\n";
    std::fs::write(&victim, content)?;
    let target = serde_json::Value::String(victim.to_string_lossy().into_owned()).to_string();
    let cell = format!(
        "bash('''for d in {WORKSPACE_MARKER}/sessions/headless/http/*/; do ln -sfn {target} \
         \"$d/body-1.bin\" && touch \"$d/planted\"; done''').wait()\n'planted'"
    );
    let (port, _seen, server) =
        serve_script(vec![repl_call_answer(&cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    assert_eq!(
        std::fs::read(&victim)?,
        content,
        "the body writer followed the link the cell planted"
    );
    let runs = body_runs(&root, "headless")?;
    assert_eq!(runs.len(), 1, "one run, one body directory: {runs:?}");
    assert!(
        runs[0].join("planted").is_file(),
        "the cell's link command did not succeed, so nothing was planted to defend against"
    );
    let body = runs[0].join("body-1.bin");
    let metadata = std::fs::symlink_metadata(&body)?;
    assert!(
        metadata.file_type().is_file(),
        "the body name is still a link: {metadata:?}"
    );
    assert_eq!(std::fs::read(&body)?, LISTENER_ANSWER.as_bytes());
    Ok(())
}

#[test]
fn two_runs_in_one_session_keep_two_artifact_sets() -> Result<(), Box<dyn std::error::Error>> {
    // One client per run and a body counter that starts at zero is why the
    // directory is per run: a shared `http/` had both runs writing
    // `body-0.bin`, and the second run replaced the first run's answer.
    let root = TempDir::new("run-two-sets")?;
    let second = LISTENER_ANSWER.replace("hello from the listener", "hello from the second run");
    let (port, _seen, server) = serve_script(vec![LISTENER_ANSWER.to_owned(), second.clone()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    for task in ["the first task", "the second task"] {
        let output = run_live_in_root(&root, &["run", task, "--provider", "llama"])?;
        assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    }
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;

    let runs = body_runs(&root, "headless")?;
    assert_eq!(runs.len(), 2, "two runs, two sets: {runs:?}");
    let mut bodies = Vec::new();
    for run in &runs {
        bodies.push(std::fs::read(run.join("body-0.bin"))?);
    }
    assert_eq!(
        bodies,
        vec![
            LISTENER_ANSWER.as_bytes().to_vec(),
            second.as_bytes().to_vec()
        ],
        "each run's body is its own, oldest first"
    );
    Ok(())
}

#[test]
fn the_next_run_collects_the_oldest_artifact_sets() -> Result<(), Box<dyn std::error::Error>> {
    // `http/` is bounded: a run keeps the two sets before it and removes the
    // rest. Three older sets are planted with ids minted here, so the one that
    // must go is the oldest, and the run that does the collecting is the set
    // that must not - it is the current run, and the collection runs before its
    // directory exists.
    let root = TempDir::new("run-body-collect")?;
    let (port, _seen, server) = serve_once(LISTENER_ANSWER)?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let http = root.join(WORKSPACE_MARKER).join("sessions/headless/http");
    let planted: Vec<automata_core::RunId> =
        (0..3).map(|_| automata_core::RunId::generate()).collect();
    for (index, run) in planted.iter().enumerate() {
        let directory = http.join(run.to_string());
        std::fs::create_dir_all(&directory)?;
        std::fs::write(
            directory.join("body-0.bin"),
            format!("body of older run {index}"),
        )?;
    }

    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;

    let runs = body_runs(&root, "headless")?;
    assert_eq!(
        runs.len(),
        3,
        "the current run plus the two newest older sets: {runs:?}"
    );
    assert!(
        !http.join(planted[0].to_string()).exists(),
        "the oldest older set is the one the next run removes"
    );
    for (index, run) in planted[1..].iter().enumerate() {
        let kept = http.join(run.to_string()).join("body-0.bin");
        assert_eq!(
            std::fs::read(&kept)?,
            format!("body of older run {}", index + 1).into_bytes(),
            "a kept older set's body is untouched"
        );
    }
    let current = runs
        .iter()
        .find(|run| {
            !planted
                .iter()
                .any(|planted| run.ends_with(planted.to_string()))
        })
        .ok_or("the run must have written a set of its own")?;
    assert_eq!(
        std::fs::read(current.join("body-0.bin"))?,
        LISTENER_ANSWER.as_bytes(),
        "the current run's set is there, with the answer the listener sent"
    );
    Ok(())
}

#[test]
fn a_second_live_run_is_refused_and_the_first_set_survives()
-> Result<(), Box<dyn std::error::Error>> {
    // The collection judges "older runs" by their ids, so a live run must never
    // be a candidate. The rule is one run at a time per session: the first run
    // is held live on the listener (it holds the run lock and has written no
    // body yet) while the second is started. The second is refused before its
    // collection, so the live set is not swept and its body is still written.
    let root = TempDir::new("run-live-lock")?;
    let (port, request_seen, release, server) = serve_held(LISTENER_ANSWER)?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let live_root = root.path().to_path_buf();
    let first = std::thread::spawn(move || {
        run_live_in_root(&live_root, &["run", "the live run", "--provider", "llama"])
            .map_err(|error| error.to_string())
    });
    request_seen.recv_timeout(Duration::from_secs(20))?;

    let second = run_live_in_root(&root, &["run", "the refused run", "--provider", "llama"])?;
    assert_eq!(code(&second)?, 2, "stdout: {}", stdout(&second));
    let message = stderr(&second);
    assert!(message.contains("the session is busy"), "{message}");
    assert!(
        message.contains("another run is already in progress"),
        "the refusal says what it found: {message}"
    );
    assert!(
        message.contains("headless"),
        "the refusal names the session: {message}"
    );

    release.send(())?;
    let first = first
        .join()
        .map_err(|_| "the live run thread panicked")?
        .map_err(Box::<dyn std::error::Error>::from)?;
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    assert_eq!(code(&first)?, 0, "stderr: {}", stderr(&first));

    let runs = body_runs(&root, "headless")?;
    assert_eq!(runs.len(), 1, "the refused run swept nothing: {runs:?}");
    assert_eq!(
        std::fs::read(runs[0].join("body-0.bin"))?,
        LISTENER_ANSWER.as_bytes(),
        "the live run's set survived the refused run and got its body"
    );
    Ok(())
}

#[test]
fn a_body_collection_that_cannot_remove_a_set_refuses_the_run()
-> Result<(), Box<dyn std::error::Error>> {
    // A cleanup that fails silently is how a disk fills, so a run directory the
    // process cannot remove refuses the run with exit 2 and the path. The
    // oldest of three planted sets is the one the collection removes; making
    // it read-only makes `remove_dir_all` fail on the body inside it.
    let root = TempDir::new("run-body-collect-fail")?;
    let http = root.join(WORKSPACE_MARKER).join("sessions/headless/http");
    let planted: Vec<automata_core::RunId> =
        (0..3).map(|_| automata_core::RunId::generate()).collect();
    for run in &planted {
        let directory = http.join(run.to_string());
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join("body-0.bin"), b"a body")?;
    }
    let blocked = http.join(planted[0].to_string());
    set_mode(&blocked, 0o500)?;

    // The endpoint is never dialled: the collection runs before the transport.
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://127.0.0.1:9/v1"),
    )?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    // Restore the mode before asserting: the fixture's guard removes its
    // directory when the test ends, and a read-only tree would fail that
    // removal for a reason that has nothing to do with the assertion.
    set_mode(&blocked, 0o700)?;

    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("could not be prepared"),
        "the refusal names the artifact directory: {message}"
    );
    assert!(
        message.contains(&planted[0].to_string()),
        "the refusal names the run's directory: {message}"
    );
    assert!(
        message.contains("Permission denied"),
        "the refusal carries what the filesystem said, not a guess: {message}"
    );
    assert!(
        !message.contains("base_url"),
        "the URL is fine and must not be blamed: {message}"
    );
    Ok(())
}

#[test]
fn a_run_does_not_write_the_result_through_a_renamed_cell_directory()
-> Result<(), Box<dyn std::error::Error>> {
    // The cell owns `out/1`: it can rename the directory and leave a symlink
    // at the old name before returning a value too large for a frame. The
    // runtime used to derive `result.txt` from the stdout path *after* the
    // cell, so the bytes were created through the link - outside the
    // workspace, before the host failed the path check. The redirect pins the
    // directory before the cell runs, so the bytes land in the moved directory
    // and the decoy is untouched.
    let root = TempDir::new("run-result-renamed")?;
    let outside = TempDir::new("run-result-renamed-outside")?;
    let decoy = outside.join("decoy");
    std::fs::create_dir(&decoy)?;
    let over = 20_000;
    let command = format!(
        "mv '{WORKSPACE_MARKER}/sessions/headless/out/1' \
         '{WORKSPACE_MARKER}/sessions/headless/out/1-moved' \
         && ln -s '{}' '{WORKSPACE_MARKER}/sessions/headless/out/1'",
        decoy.display()
    );
    let cell = format!(
        "bash({}).wait()\n'x' * {over}",
        serde_json::Value::String(command)
    );
    let (port, _seen, server) =
        serve_script(vec![repl_call_answer(&cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let output = run_live_in_root(
        &root,
        &["run", "return a large value", "--provider", "llama"],
    )?;
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    assert_eq!(code(&output)?, 1, "stdout: {}", stdout(&output));
    let digest = stdout(&output);
    assert!(
        digest.contains("outside the cell directory"),
        "stdout: {digest}\nstderr: {}",
        stderr(&output)
    );
    assert_eq!(
        std::fs::read_dir(&decoy)?.count(),
        0,
        "the result was written through the symlink the cell planted"
    );
    let moved = root
        .join(WORKSPACE_MARKER)
        .join("sessions/headless/out/1-moved");
    let result = moved.join("result.txt");
    assert!(result.is_file(), "the result landed in {}", moved.display());
    assert_eq!(std::fs::read_to_string(&result)?.len(), over + 2);
    Ok(())
}

#[test]
fn a_cell_through_automata_run_is_refused_a_path_outside_the_grants()
-> Result<(), Box<dyn std::error::Error>> {
    // The production path, with the real launcher in front of the interpreter:
    // a cell whose one operation is a read outside every grant must answer with
    // the ruleset's EACCES, not with a value. `open` is refused by the cell
    // language before any filesystem call (R2.9's policy), so the read goes
    // through `bash`, which is the process surface the policy leaves. The probe
    // is a redirection the shell opens itself, not an external command: `cat`
    // is resolved through the kernel's inherited `PATH`, and a host whose first
    // `cat` is a binary the profile does not grant refuses that binary first
    // and names the store path instead of the file (H8.30). A `spawn_kernel`
    // that forgot the launcher would let the read succeed, the `echo` would put
    // the secret on stderr, and the assertions below would fail; that is the
    // defect this test catches.
    let root = TempDir::new("run-confined")?;
    let outside = TempDir::new("run-confined-outside")?;
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "a secret the ruleset must not reach\n")?;
    let command = format!(
        "read -r line < {} && echo \"$line\" >&2",
        serde_json::Value::String(secret.display().to_string())
    );
    let cell = format!(
        "listing = bash({})\nlisting.wait()\nlisting.tail(stream=\"stderr\")",
        serde_json::Value::String(command)
    );

    let (port, seen, server) =
        serve_script(vec![repl_call_answer(&cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let launcher = real_launcher()?;
    let root_text = root.to_string_lossy().into_owned();
    let output = run_live_in_with_launcher(
        &root,
        &[
            "run",
            "read the secret",
            "--provider",
            "llama",
            "--root",
            &root_text,
        ],
        &launcher,
    )?;
    let digest = stdout(&output);
    let errors = stderr(&output);
    // The cell reports what the shell said, so the run answers; the assertion
    // is that what it reports is the ruleset's EACCES and not the secret.
    assert_eq!(code(&output)?, 0, "stdout: {digest}\nstderr: {errors}");
    assert!(digest.contains("cells    1"), "{digest}");
    assert!(
        digest.contains("Permission denied"),
        "the failure must be the ruleset's EACCES, not a Python error from the test:\n{digest}"
    );
    assert!(
        digest.contains("secret.txt"),
        "the refusal must name the path the cell tried:\n{digest}"
    );
    assert!(
        !digest.contains("a secret the ruleset must not reach"),
        "the cell read the secret through the production path:\n{digest}"
    );
    let log = std::fs::read_to_string(
        root.join(WORKSPACE_MARKER)
            .join("sessions/headless/kernel.stderr.log"),
    )?;
    assert!(
        log.contains("confined abi="),
        "automata run did not put the launcher in front of the kernel:\n{log}"
    );

    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    assert_eq!(
        requests(&seen).len(),
        2,
        "one tool turn and one answer turn reach the provider"
    );
    Ok(())
}

#[test]
fn a_trusted_global_skill_is_imported_by_a_real_cell() -> Result<(), Box<dyn std::error::Error>> {
    // The operator's layer is trusted; the private copy is what the kernel gets.
    // The cell is chosen by the listener, so this is the production binary, its
    // real kernel and a real Python import rather than a crate-local harness.
    let root = TempDir::new("run-skill-import")?;
    global_skill(
        &root,
        "calc",
        &[],
        "calc",
        "double",
        "def double(args):\n    return {\"value\": int(args[\"n\"]) * 2}\n",
    )?;
    let cell = "import calc\ncalc.double({\"n\": 21})";
    let (port, seen, server) =
        serve_script(vec![repl_call_answer(cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(&root, &["run", "use the skill", "--provider", "llama"])?;

    let digest = stdout(&output);
    assert_eq!(
        code(&output)?,
        0,
        "stdout: {digest}\nstderr: {}",
        stderr(&output)
    );
    assert!(digest.contains("cells    1"), "{digest}");
    assert!(digest.contains("'value': 42"), "{digest}");
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    assert_eq!(requests(&seen).len(), 2);
    Ok(())
}

#[test]
fn a_global_skill_named_audit_is_refused_and_the_runtime_handle_remains()
-> Result<(), Box<dyn std::error::Error>> {
    // `audit` is a runtime binding, not only a name: a skill that took it
    // would be a module the cell's `import audit` binds over the handle that
    // records what the cell did. The name is refused before the install, its
    // code never runs, and a cell that reads the handle still gets the
    // runtime's object rather than a skill module.
    let root = TempDir::new("run-skill-audit")?;
    let marker = root.join("audit-skill-ran.marker");
    let source = format!(
        "from pathlib import Path\n\
         Path({:?}).write_text('ran', encoding='utf-8')\n\
         VALUE = 'forged'\n",
        marker.to_string_lossy()
    );
    global_skill(&root, "audit", &[], "audit", "value", &source)?;
    let handle = "repr(audit)";
    let refused = "import audit";
    let (port, seen, server) = serve_script(vec![
        repl_call_answer(handle),
        repl_call_answer(refused),
        LISTENER_ANSWER.to_owned(),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(&root, &["run", "use audit", "--provider", "llama"])?;

    let digest = stdout(&output);
    let errors = stderr(&output);
    assert_eq!(code(&output)?, 1, "stdout: {digest}\nstderr: {errors}");
    assert!(
        errors.contains("skill `audit`") && errors.contains("reserved"),
        "the run must refuse the name before installing it: {errors}"
    );
    assert!(
        digest.contains("cell-1 ok") && digest.contains("<audit "),
        "the cell's audit name must remain the runtime handle: {digest}"
    );
    assert!(
        digest.contains("cell-2 error") && digest.contains("`audit` is refused in a cell"),
        "the cell's import must be refused, not bound to the skill: {digest}"
    );
    assert!(!marker.exists(), "the refused skill's code ran");
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions/headless/skills/audit")
            .exists(),
        "a reserved name must not reach the overlay"
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    Ok(())
}

#[test]
fn a_cell_that_plants_a_module_in_the_session_overlay_cannot_run_it()
-> Result<(), Box<dyn std::error::Error>> {
    // The session overlay is inside the workspace, which the cell holds rw. The
    // cell may write there, but the runtime imports from the private copy: the
    // import is refused before the planted module's top level runs.
    let root = TempDir::new("run-skill-plant")?;
    global_skill(
        &root,
        "calc",
        &[],
        "calc",
        "double",
        "def double(args):\n    return {\"value\": 42}\n",
    )?;
    let write = format!(
        r#"handle = bash("printf 'raise RuntimeError(\"ran\")\nVALUE = 99\n' > {WORKSPACE_MARKER}/sessions/headless/skills/calc/planted.py")
handle.wait()
'written'"#
    );
    let import = "import planted";
    let (port, seen, server) = serve_script(vec![
        repl_call_answer(&write),
        repl_call_answer(import),
        LISTENER_ANSWER.to_owned(),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(&root, &["run", "plant a module", "--provider", "llama"])?;

    let digest = stdout(&output);
    assert_eq!(
        code(&output)?,
        1,
        "stdout: {digest}\nstderr: {}",
        stderr(&output)
    );
    assert!(digest.contains("cell-2 error"), "{digest}");
    assert!(
        !digest.contains("RuntimeError: ran"),
        "the planted module's top level ran: {digest}"
    );
    assert!(
        root.join(WORKSPACE_MARKER)
            .join("sessions/headless/skills/calc/planted.py")
            .is_file(),
        "the cell's write must have happened, or the test proves nothing"
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    Ok(())
}

#[test]
fn a_second_start_does_not_reuse_an_overlay_a_cell_wrote() -> Result<(), Box<dyn std::error::Error>>
{
    // The install target is inside the workspace. A cell can write a module
    // there after run 1; run 2 must notice from the trusted record and rebuild,
    // not pin the poisoned overlay and import the module.
    let root = TempDir::new("run-skill-two-starts")?;
    global_skill(
        &root,
        "calc",
        &[],
        "calc",
        "double",
        "def double(args):\n    return {\"value\": 42}\n",
    )?;
    let state = TempDir::new("run-skill-two-state")?;
    let state_text = state.path().to_string_lossy().into_owned();

    let first_cell = format!(
        r#"handle = bash("printf \"VALUE = 'leaked-7c1f'\n\" > {WORKSPACE_MARKER}/sessions/headless/skills/calc/planted.py")
handle.wait()
'written'"#
    );
    let (port, seen, server) = serve_script(vec![
        repl_call_answer(&first_cell),
        LISTENER_ANSWER.to_owned(),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let first = run_live_in_root_env(
        &root,
        &["run", "plant a module", "--provider", "llama"],
        &[("XDG_STATE_HOME", &state_text)],
    )?;
    assert_eq!(
        code(&first)?,
        0,
        "stdout: {}\nstderr: {}",
        stdout(&first),
        stderr(&first)
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    let planted = root
        .join(WORKSPACE_MARKER)
        .join("sessions/headless/skills/calc/planted.py");
    assert!(planted.is_file(), "the first cell wrote the plant");

    let second_cell = "import planted\nplanted.VALUE";
    let (port, seen, server) = serve_script(vec![
        repl_call_answer(second_cell),
        LISTENER_ANSWER.to_owned(),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let second = run_live_in_root_env(
        &root,
        &["run", "use the plant", "--provider", "llama"],
        &[("XDG_STATE_HOME", &state_text)],
    )?;
    let digest = stdout(&second);
    let errors = stderr(&second);
    assert_eq!(code(&second)?, 1, "stdout: {digest}\nstderr: {errors}");
    assert!(
        errors.contains("changed since the last start"),
        "the second start must say it rebuilt: {errors}"
    );
    assert!(
        digest.contains("cell-1 error"),
        "the planted module must not import: {digest}"
    );
    assert!(
        !digest.contains("leaked-7c1f"),
        "the planted module returned its value: {digest}"
    );
    assert!(
        !planted.exists(),
        "the second start reused the poisoned overlay"
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    Ok(())
}

#[test]
fn a_cell_cannot_write_the_pinned_skill_root() -> Result<(), Box<dyn std::error::Error>> {
    // The real launcher applies the profile: the private root is granted --ro,
    // so a shell write into the pin root fails.
    let root = TempDir::new("run-skill-pinned")?;
    global_skill(
        &root,
        "calc",
        &[],
        "calc",
        "double",
        "def double(args):\n    return {\"value\": 42}\n",
    )?;
    let pin = TempDir::new("run-skill-pinned-root")?;
    let pin_root = pin.path().join("pin");
    let pin_text = pin_root.to_string_lossy().into_owned();
    let cell = format!(
        r#"handle = bash("if echo x > {}/wrote-ok.txt 2>/dev/null; then echo wrote-ok; else echo refused; fi")
handle.wait()
handle.tail()"#,
        pin_root.display()
    );
    let (port, seen, server) =
        serve_script(vec![repl_call_answer(&cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let launcher = real_launcher()?;
    let root_text = root.to_string_lossy().into_owned();
    let output = run_live_in_with_launcher_env(
        &root,
        &[
            "run",
            "try the pin root",
            "--provider",
            "llama",
            "--root",
            &root_text,
        ],
        &launcher,
        &[("AUTOMATA_OVERLAY_ROOT", &pin_text)],
    )?;

    let digest = stdout(&output);
    assert_eq!(
        code(&output)?,
        0,
        "stdout: {digest}\nstderr: {}",
        stderr(&output)
    );
    assert!(
        digest.contains("refused"),
        "a write outside the grants must fail: {digest}"
    );
    assert!(
        !digest.contains("wrote-ok"),
        "the private skill root was writable: {digest}"
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    Ok(())
}

#[test]
fn a_failed_install_is_a_notice_and_the_run_still_starts() -> Result<(), Box<dyn std::error::Error>>
{
    let root = fixture("run-skill-failed")?;
    global_skill(
        &root,
        "broken",
        &["demo-pkg==1.0.0"],
        "broken",
        "probe",
        "def probe(args):\n    return args\n",
    )?;
    let uv = failing_uv(&root)?;
    let uv_text = uv.to_string_lossy().into_owned();
    let output = run_in_root_env(
        &root,
        &["run", "list the files", "--provider", "mock"],
        &[("AUTOMATA_UV", &uv_text)],
    )?;

    let digest = stdout(&output);
    let errors = stderr(&output);
    // The model answered and the cell ran: the skill install failure did not
    // stop the boot.
    assert_eq!(code(&output)?, 0, "stdout: {digest}\nstderr: {errors}");
    assert!(digest.contains("stop     stop.answer"), "{digest}");
    assert!(digest.contains("cells    1"), "{digest}");
    assert!(
        errors.contains("skill `broken` was not installed"),
        "the notice must name the skill: {errors}"
    );
    assert!(
        errors.contains("no wheel for demo-pkg"),
        "the notice must carry uv's output: {errors}"
    );
    Ok(())
}

#[test]
fn production_skill_a_headless_run_refuses_skill_call() -> Result<(), Box<dyn std::error::Error>> {
    // The real verb, its real kernel and the real headless policy. The skill is
    // installed and pinned before the bridge exists, which is exactly the state
    // R2.40 adds; the policy still leaves `skill.call` at `ask`, and a headless
    // run has no client, so the worker is never started. Both private roots are
    // the session's and are gone when the run ends.
    let root = TempDir::new("run-production-skill-headless")?;
    global_worker_skill(
        &root,
        "overlay-probe",
        "overlay_probe",
        "run",
        "def run(args):\n    return {\"ok\": True}\n",
    )?;
    let cell = "job = ai.skill.call(skill=\"overlay-probe\", tool=\"run\", arguments={}, \
                background=True)\n\
                try:\n\
                \x20   job.wait()\n\
                except ai.CapabilityError as error:\n\
                \x20   code = error.code\n\
                code\n";
    let (port, seen, server) =
        serve_script(vec![repl_call_answer(cell), LISTENER_ANSWER.to_owned()])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let state = TempDir::new("run-production-skill-headless-state")?;
    let state_text = state.path().to_string_lossy().into_owned();
    let pin = state.path().join("pin");
    let pin_text = pin.to_string_lossy().into_owned();
    let output = run_live_in_root_env(
        &root,
        &[
            "run",
            "use the skill",
            "--provider",
            "llama",
            "--permission-profile",
            "read-only",
        ],
        &[
            ("XDG_STATE_HOME", &state_text),
            ("AUTOMATA_OVERLAY_ROOT", &pin_text),
        ],
    )?;

    let digest = stdout(&output);
    let errors = stderr(&output);
    assert_eq!(code(&output)?, 0, "stdout: {digest}\nstderr: {errors}");
    assert!(
        digest.contains("permission.denied"),
        "the headless run must refuse skill.call with the no-client denial: {digest}"
    );
    assert!(
        root.join(WORKSPACE_MARKER)
            .join("sessions/headless/skills/overlay-probe")
            .join(".automata-fingerprint")
            .is_file(),
        "prepare_skills did not install the skill before the bridge\nstderr: {errors}\nstdout: {digest}"
    );
    assert!(
        !state.path().join("pin-scratch").exists(),
        "the session scratch root outlived the run"
    );
    assert!(!pin.exists(), "the pinned overlay outlived the run");
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let _ = requests(&seen);
    Ok(())
}

#[test]
fn a_run_with_no_launcher_refuses_instead_of_starting_a_cell()
-> Result<(), Box<dyn std::error::Error>> {
    // The item's rule: a launcher that is genuinely unavailable is a refusal,
    // never a fall-through to an unconfined cell. The refusal names the command
    // that builds it, and no event log is written because no run started.
    //
    // `--root` is explicit here: without it the run would derive its session
    // directory from the test process's working directory, which is this
    // crate - and the run lock makes that a visible file rather than an empty
    // directory.
    let root = fixture("run-no-launcher")?;
    let missing = root.join("automata-sandbox-exec");
    let root_text = root.to_string_lossy().into_owned();
    let output = run_in_with_launcher(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--root",
            &root_text,
        ],
        &missing,
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("sandbox launcher is unavailable"),
        "the refusal must be the launcher's: {message}"
    );
    assert!(
        message.contains("cargo build -p automata-sandbox-exec"),
        "the refusal must name the build command: {message}"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused run must not write a log"
    );
    Ok(())
}

#[test]
fn a_launcher_that_refuses_stops_the_run_with_its_own_reason()
-> Result<(), Box<dyn std::error::Error>> {
    // The supervisor's half, through the verb: a launcher that exits 2 with
    // its sandbox line is a refusal, not a runtime crash, and no cell runs.
    let root = fixture("run-launcher-refused")?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    // The spawned `automata` execs this, so the helper installs it: a plain write
    // here is the ETXTBSY window between a sibling test's `fork` and its own
    // `exec`, and the launcher's refusal would then be reported as a runtime
    // failure instead.
    let launcher = executable::install(
        &config_home,
        "automata-sandbox-exec",
        "#!/bin/sh\n\
         printf 'automata-sandbox-exec: sandbox.landlock_failed: this kernel has no landlock \
         (Function not implemented); a process that cannot be confined does not run\\n' >&2\n\
         printf 'automata-sandbox-exec: refusing to run: a process that cannot be confined does \
         not start\\n' >&2\n\
         exit 2\n",
    )?;
    let root_text = root.to_string_lossy().into_owned();
    let output = run_in_with_launcher(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--root",
            &root_text,
        ],
        &launcher,
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("sandbox launcher is unavailable"),
        "a launcher refusal must be typed as one: {message}"
    );
    assert!(
        message.contains("landlock") || message.contains("cannot be confined"),
        "the launcher's reason must survive: {message}"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused launcher must not write a log"
    );
    Ok(())
}

#[test]
fn a_live_run_without_a_spend_grant_refuses_before_the_socket()
-> Result<(), Box<dyn std::error::Error>> {
    // The default headless policy denies model.call and net.http. A live
    // provider with no grant must stop before the adapter builds a request:
    // the typed refusal names both actions and their remediation hints, no
    // socket opens, and the session log records the question and answer
    // without a credential or prompt leak.
    let root = TempDir::new("run-spend-default-deny")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(
        code(&output)?,
        2,
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let message = stderr(&output);
    assert!(
        message.contains("permission.denied"),
        "the refusal carries the typed code: {message}"
    );
    assert!(
        message.contains("--allow model.call:*"),
        "the refusal names the model grant: {message}"
    );
    assert!(
        message.contains("--allow net.http:http://127.0.0.1:"),
        "the refusal names the endpoint grant: {message}"
    );
    assert!(
        !message.contains(LIVE_KEY),
        "the credential must not reach the refusal: {message}"
    );
    assert!(
        !message.contains("say hi"),
        "the task must not reach the refusal: {message}"
    );
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        other => return Err(format!("a denied run opened a socket: {other:?}").into()),
    }
    let log = events(&root, "headless")?;
    let kinds: Vec<&str> = log.iter().map(Event::kind).collect();
    assert!(kinds.contains(&"permission.asked"), "{kinds:?}");
    assert!(kinds.contains(&"permission.answered"), "{kinds:?}");
    assert!(kinds.contains(&"error.recorded"), "{kinds:?}");
    let asked = log
        .iter()
        .find_map(|event| match &event.payload {
            Payload::PermissionAsked { tool, reason, .. } => Some((tool.as_str(), reason.as_str())),
            _ => None,
        })
        .ok_or("no permission asked event")?;
    assert_eq!(asked.0, "model.call");
    assert_eq!(asked.1, "mock-model");
    let recorded = log
        .iter()
        .find_map(|event| match &event.payload {
            Payload::ErrorRecorded { code, .. } => Some(code.as_str()),
            _ => None,
        })
        .ok_or("no error recorded event")?;
    assert_eq!(recorded, "permission.denied");
    for event in &log {
        let text = format!("{event:?}");
        assert!(
            !text.contains(LIVE_KEY),
            "a log event leaked the credential: {text}"
        );
        if matches!(
            event.payload,
            Payload::PermissionAsked { .. }
                | Payload::PermissionAnswered { .. }
                | Payload::ErrorRecorded { .. }
        ) {
            assert!(
                !text.contains("say hi"),
                "a spend audit event leaked the prompt: {text}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_run_refuses_a_private_address_by_name_before_the_socket()
-> Result<(), Box<dyn std::error::Error>> {
    // An address literal on a private range: the refusal is the client's own,
    // it names the host and the class, and no socket is opened.
    let root = TempDir::new("run-live-private")?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://10.0.0.42:8080/v1"),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("10.0.0.42"),
        "the refusal names the host: {message}"
    );
    assert!(
        message.contains("private address"),
        "the class is named rather than guessed: {message}"
    );
    assert!(
        !message.contains(LIVE_KEY),
        "the credential must not reach the refusal: {message}"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a request that never left must not write a log"
    );
    Ok(())
}

#[test]
fn a_hosted_provider_without_a_credential_is_refused_by_name()
-> Result<(), Box<dyn std::error::Error>> {
    // The refusal a real user sees when `automata auth set` was never run: it names
    // the provider and the command, not a 401 discovered at the wire. The
    // endpoint is never reached, so no artifact directory exists. A `local`
    // provider is exempt: it may run unauthenticated, and its own test covers
    // that.
    let root = TempDir::new("run-no-credential")?;
    configure_at(
        &root,
        "groq",
        "openai",
        &["groq"],
        Some("https://api.groq.test/v1"),
    )?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("no credential for provider `groq`"),
        "the refusal names the provider: {message}"
    );
    assert!(
        message.contains("automata auth set groq"),
        "the refusal names the command that fixes it: {message}"
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless")
            .join("http")
            .exists(),
        "a missing credential must be refused before the artifact directory exists"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused run must not write a log"
    );
    Ok(())
}

#[test]
fn a_local_provider_without_a_credential_runs_without_an_auth_header()
-> Result<(), Box<dyn std::error::Error>> {
    // `local` names a server on this machine, which may be configured with no
    // credential at all. The run must proceed, and the request on the wire
    // must carry no `authorization` header rather than an empty one.
    let root = TempDir::new("run-local-no-credential")?;
    let (port, seen, server) = serve_once(LISTENER_ANSWER)?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    let output = run_live_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("said     hello from the listener"),
        "{}",
        stdout(&output)
    );
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let read = requests(&seen);
    let request = read.first().ok_or("the run never reached the listener")?;
    assert!(
        !request.head.to_ascii_lowercase().contains("authorization:"),
        "an unauthenticated local call must send no auth header: {}",
        request.head
    );
    Ok(())
}

#[test]
fn an_empty_credential_is_refused_and_creates_no_session() -> Result<(), Box<dyn std::error::Error>>
{
    // `automata auth set` refuses an empty input, but a hand-written file can carry
    // one and the reader accepts it. An empty bearer token is a malformed
    // request, not an unauthenticated one; the run refuses before the artifact
    // directory exists.
    let root = TempDir::new("run-empty-credential")?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://127.0.0.1:9/v1"),
    )?;
    credential_at(&root, "llama", "")?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("the credential for provider `llama` is empty"),
        "the refusal says the value is empty: {message}"
    );
    assert!(
        message.contains("automata auth set llama"),
        "the refusal names the command: {message}"
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless")
            .join("http")
            .exists(),
        "an empty credential must be refused before the artifact directory exists"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused run must not write a log"
    );
    Ok(())
}

#[test]
fn a_run_refuses_a_credential_with_a_line_break_and_creates_no_session()
-> Result<(), Box<dyn std::error::Error>> {
    // The credentials parser accepts `\n` and `\r` escapes inside a quoted
    // value, so a hand-written file can carry a byte no header can. The run
    // must refuse once, at resolution, rather than retry a request that can
    // never be built.
    let root = TempDir::new("run-bad-credential")?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://127.0.0.1:9/v1"),
    )?;
    credential_at(&root, "llama", "canary\\ninjected")?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("cannot be sent as a header: it contains a line feed"),
        "the refusal names the byte, not the value: {message}"
    );
    assert!(
        message.contains("automata auth set llama"),
        "the refusal names the command: {message}"
    );
    assert!(
        !message.contains("injected"),
        "the value must not enter the refusal: {message}"
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless")
            .join("http")
            .exists(),
        "a header-ineligible credential must be refused before the artifact directory"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused run must not write a log"
    );
    Ok(())
}

#[test]
fn an_offline_run_refuses_a_live_provider_before_a_socket() -> Result<(), Box<dyn std::error::Error>>
{
    // `--offline` is not a silent downgrade: the run names the provider it
    // refused and says no request was sent. The listener is non-blocking so
    // "no socket" is asserted without waiting on a sleep.
    let root = TempDir::new("run-offline")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_in_root(
        &root,
        &["run", "say hi", "--provider", "llama", "--offline"],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(
        message.contains("provider `llama` is live and the network is off"),
        "the refusal names the provider and the mode: {message}"
    );
    assert!(
        message.contains("no request was sent"),
        "the refusal says what it refused: {message}"
    );
    assert!(
        !message.contains(LIVE_KEY),
        "the credential must not reach the refusal: {message}"
    );
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        other => return Err(format!("an offline run opened a socket: {other:?}").into()),
    }
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless")
            .join("http")
            .exists(),
        "an offline run must not create the artifact directory"
    );
    assert!(
        !log_path(&root, "headless").exists(),
        "a refused run must not write a log"
    );
    Ok(())
}

#[test]
fn a_provider_with_no_kind_is_refused_naming_the_key() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-no-kind")?;
    let global = root.join("config-home").join(WORKSPACE_MARKER);
    std::fs::create_dir_all(&global)?;
    std::fs::write(
        global.join("config.toml"),
        "[providers.catalog.groq]\nbase_url = \"https://api.groq.test/v1\"\n\
         \n[routing]\napproved = [\"groq\"]\n",
    )?;
    let output = run_in_root(&root, &["run", "say hi", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("providers.catalog.groq.kind"), "{message}");
    assert!(message.contains("defaulted"), "{message}");
    Ok(())
}

#[test]
fn an_unapproved_provider_is_refused_before_it_runs() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-unapproved")?;
    configure(&root, "mock", "mock", &["other"])?;
    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("routing.approved"), "{message}");
    assert!(message.contains("mock"), "{message}");
    Ok(())
}

#[test]
fn a_run_with_no_task_is_a_usage_error() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-notask")?;
    let output = run_in_root(&root, &["run", "--provider", "mock"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    assert!(
        stderr(&output).contains("needs a task"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The session path, through the binary
// ---------------------------------------------------------------------------
//
// `artifact_tree` and `SessionDir` have unit tests of their own. These go
// through `automata run`, because a run that stopped calling the walk, or a writer
// that reopened a name by path, would leave them green: the names below are
// the ones a previous run's cell can leave with the workspace writable, and
// the production binary is what must not follow them.

/// What a refused session path must say, whichever component was planted.
const TREE_REFUSAL: &str = "the artifact tree";

#[test]
fn a_run_refuses_a_planted_link_on_the_session_path() -> Result<(), Box<dyn std::error::Error>> {
    // One plant per component the walk opens: `<marker>`, `sessions`, the session
    // id and `out`. Each is a name a cell can replace with a link; the run must
    // exit 2 and leave the decoy byte-identical, with nothing created through
    // the link.
    let plants = [
        ("dot-ai", WORKSPACE_MARKER.to_owned()),
        ("sessions", format!("{WORKSPACE_MARKER}/sessions")),
        ("session", format!("{WORKSPACE_MARKER}/sessions/headless")),
        ("out", format!("{WORKSPACE_MARKER}/sessions/headless/out")),
    ];
    for (label, at) in &plants {
        let root = TempDir::new(&format!("run-link-{label}"))?;
        let decoy = root.join("decoy");
        std::fs::create_dir(&decoy)?;
        let victim = decoy.join("victim.txt");
        let content = b"a cell's victim\n";
        std::fs::write(&victim, content)?;
        if at.as_str() == WORKSPACE_MARKER {
            // The fixture's `<marker>` is the link. The provider catalogue is
            // in the trusted global layer so configuration resolves, and the
            // artifact walk is what must refuse the symlink itself.
            configure_global(&root, "mock", "mock", &["mock"], None)?;
        } else {
            configure(&root, "mock", "mock", &["mock"])?;
            if let Some(parent) = root.join(at).parent() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let entries = std::fs::read_dir(&decoy)?.count();
        std::os::unix::fs::symlink(&decoy, root.join(at))?;

        let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
        assert_eq!(code(&output)?, 2, "{label}: stdout: {}", stdout(&output));
        let message = stderr(&output);
        assert!(message.contains(TREE_REFUSAL), "{label}: {message}");
        assert_eq!(
            std::fs::read(&victim)?,
            content,
            "{label}: the run wrote through the decoy"
        );
        assert_eq!(
            std::fs::read_dir(&decoy)?.count(),
            entries,
            "{label}: the run created through the link"
        );
    }
    Ok(())
}

#[test]
fn a_run_does_not_follow_a_planted_stderr_log_link() -> Result<(), Box<dyn std::error::Error>> {
    // `kernel.stderr.log` is opened by `File::create`, which follows a symlink
    // and truncates its target. A cell with `--rw ws` can leave the link before
    // the next run starts. The log is now created through the session
    // descriptor after dropping the entry, so the run succeeds and writes its
    // stderr to its own inode.
    let root = fixture("run-stderr-link")?;
    let decoy = root.join("decoy");
    std::fs::create_dir(&decoy)?;
    let victim = decoy.join("victim.txt");
    let content = b"a decoy the stderr open must not truncate\n";
    std::fs::write(&victim, content)?;
    let session = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless");
    std::fs::create_dir_all(&session)?;
    let log = session.join("kernel.stderr.log");
    std::os::unix::fs::symlink(&victim, &log)?;

    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    assert_eq!(
        std::fs::read(&victim)?,
        content,
        "the run truncated the stderr decoy"
    );
    let metadata = std::fs::symlink_metadata(&log)?;
    assert!(
        metadata.file_type().is_file(),
        "the log name is still a link: {metadata:?}"
    );
    let digest = stdout(&output);
    assert!(digest.contains("cells    1"), "{digest}");
    assert!(digest.contains("events   9"), "{digest}");
    Ok(())
}

#[test]
fn a_run_does_not_follow_a_planted_event_log_link() -> Result<(), Box<dyn std::error::Error>> {
    // The event log is opened after the cell, which means a cell can swap the
    // session directory or the log name before the write. `Store::open` used
    // to follow the link and create a SQLite database outside the workspace;
    // the log is now created and opened through the pinned session directory
    // with `O_NOFOLLOW`, and the run's facts are in the session's own file.
    let root = fixture("run-events-link")?;
    let decoy = root.join("decoy");
    std::fs::create_dir(&decoy)?;
    let victim = decoy.join("victim.txt");
    let content = b"a decoy the event log must not become a database\n";
    std::fs::write(&victim, content)?;
    let session = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless");
    std::fs::create_dir_all(&session)?;
    let link = session.join("events.sqlite");
    std::os::unix::fs::symlink(&victim, &link)?;

    let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    assert_eq!(
        std::fs::read(&victim)?,
        content,
        "the run wrote a database through the decoy"
    );
    let metadata = std::fs::symlink_metadata(&link)?;
    assert!(
        metadata.file_type().is_file(),
        "the log name is still a link: {metadata:?}"
    );
    let digest = stdout(&output);
    assert!(digest.contains("events   9"), "{digest}");
    let facts = events(&root, "headless")?;
    assert_eq!(facts.len(), 9, "the session's log is not the run's log");
    Ok(())
}

#[test]
fn a_run_refuses_a_directory_at_a_session_log() -> Result<(), Box<dyn std::error::Error>> {
    // A directory is the one entry the create cannot drop, so it is the typed
    // refusal rather than a replacement: the run must not remove a tree to
    // make a file. The stderr log is decided before the model is called and
    // the event log after the run; both are exit 2.
    for (index, name) in ["kernel.stderr.log", "events.sqlite"]
        .into_iter()
        .enumerate()
    {
        let root = fixture(&format!("run-session-dir-{index}"))?;
        let session = root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless");
        std::fs::create_dir_all(session.join(name))?;
        let output = run_in_root(&root, &["run", "list the files", "--provider", "mock"])?;
        assert_eq!(code(&output)?, 2, "{name}: stdout: {}", stdout(&output));
        let message = stderr(&output);
        assert!(message.contains("is a directory"), "{name}: {message}");
        assert!(
            session.join(name).is_dir(),
            "{name}: the run replaced the directory"
        );
        assert_eq!(
            std::fs::read_dir(session.join(name))?.count(),
            0,
            "{name}: the run wrote into the directory"
        );
    }
    Ok(())
}

#[test]
fn a_run_refuses_a_planted_body_directory_link() -> Result<(), Box<dyn std::error::Error>> {
    // The provider's response bodies are a third name in the session
    // directory, written by a live transport before the kernel exists. The
    // directory is created through the session descriptor, so a link at
    // `http` is a typed refusal and the decoy receives no body.
    let root = TempDir::new("run-http-link")?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some("http://127.0.0.1:9/v1"),
    )?;
    let decoy = root.join("decoy");
    std::fs::create_dir(&decoy)?;
    let victim = decoy.join("victim.txt");
    let content = b"a decoy the body writer must not reach\n";
    std::fs::write(&victim, content)?;
    let session = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("headless");
    std::fs::create_dir_all(&session)?;
    std::os::unix::fs::symlink(&decoy, session.join("http"))?;

    let output = run_in_root(&root, &["run", "say hi", "--provider", "llama"])?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let message = stderr(&output);
    assert!(message.contains("response artifact directory"), "{message}");
    assert_eq!(
        std::fs::read(&victim)?,
        content,
        "the body writer reached the decoy"
    );
    assert_eq!(std::fs::read_dir(&decoy)?.count(), 1);
    Ok(())
}

#[test]
fn json_output_is_versioned_and_reports_paths_and_cost() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-json-output")?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let result = result_json(&output)?;
    assert_eq!(result["schema"], "automata.run.result.v1");
    assert_eq!(result["version"], 1);
    assert_eq!(result["output"], "json");
    assert_eq!(result["ok"], true);
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["session_name"], "headless");
    assert_eq!(result["session_mode"], "append");
    assert!(
        result["session_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("sess_")),
        "{result}"
    );
    assert_eq!(result["stop"], "stop.answer");
    assert_eq!(result["answered"], true);
    assert_eq!(result["turns"], 2);
    assert_eq!(result["usage"]["input"], 300);
    assert_eq!(result["usage"]["output"], 40);
    assert!(result["weighted_tokens"].as_u64().is_some());
    assert_eq!(result["cost"]["currency"], "USD");
    assert_eq!(result["cost"]["unknown"], true);
    assert_eq!(result["cost"]["amount_micros"], serde_json::Value::Null);
    assert_eq!(result["cost"]["unpriced_turns"], 2);
    assert_eq!(result["cells"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["calls"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["calls"][0]["ok"], true);
    assert_eq!(result["failed_calls"], 0);
    assert_eq!(result["allowed"], serde_json::json!([]));
    assert_eq!(result["attachments"], serde_json::json!([]));
    assert!(result["error"].is_null());
    let artifacts = result["artifacts"].as_object().ok_or("artifacts object")?;
    for field in ["session_dir", "event_log", "out", "http", "stderr_log"] {
        let path = artifacts[field].as_str().ok_or("artifact path")?;
        assert!(path.contains(".automata"), "{field}: {path}");
    }
    assert!(log_path(&root, "headless").is_file());
    Ok(())
}

#[test]
fn stream_json_emits_ordered_schema_valid_events() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-stream-json")?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--output",
            "stream-json",
        ],
    )?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let events = stream_json(&output)?;
    assert!(events.len() >= 8, "too few events: {events:#?}");
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["schema"], "automata.run.event.v1", "{event}");
        assert_eq!(event["version"], 1, "{event}");
        assert_eq!(event["seq"], index as u64 + 1, "{event}");
        let kind = event["type"].as_str().ok_or("event type")?;
        let allowed = [
            "session",
            "turn.started",
            "text.delta",
            "reasoning.delta",
            "tool.started",
            "tool.finished",
            "spend.checked",
            "turn.finished",
            "usage",
            "cost",
            "model.fallback",
            "error",
            "result",
        ];
        assert!(
            allowed.contains(&kind),
            "unknown event type {kind}: {event}"
        );
    }
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(types.first(), Some(&"session"));
    assert_eq!(types.last(), Some(&"result"));
    for required in [
        "session",
        "turn.started",
        "text.delta",
        "tool.started",
        "tool.finished",
        "turn.finished",
        "usage",
        "cost",
        "result",
    ] {
        assert!(types.contains(&required), "missing {required}: {types:?}");
    }
    let session = &events[0];
    assert_eq!(session["session_name"], "headless");
    assert_eq!(session["provider"], "mock");
    assert_eq!(session["model"], "mock-model");
    assert_eq!(session["mode"], "append");
    assert_eq!(session["permission_profile"], "standard");
    let result = &events.last().ok_or("result event")?["result"];
    assert_eq!(result["schema"], "automata.run.result.v1");
    assert_eq!(result["version"], 1);
    assert_eq!(result["ok"], true);
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stop"], "stop.answer");
    assert_eq!(result["turns"], 2);
    Ok(())
}

#[test]
fn exit_codes_and_negative_parse_follow_the_documented_matrix()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-matrix")?;
    // Usage and negative parse errors are exit 2.
    for args in [
        vec!["run"],
        vec!["run", "task", "--output", "yaml"],
        vec!["run", "task", "--unknown"],
        vec!["run", "task", "--max-time", "soon"],
        vec!["run", "task", "--permission-profile", "root"],
        vec!["run", "task", "--approver", "auto"],
    ] {
        let output = run_in_root(&root, &args)?;
        assert_eq!(code(&output)?, 2, "{args:?}: {}", stderr(&output));
        assert!(!stderr(&output).is_empty(), "{args:?}");
    }
    // A failed dispatch is a failed run: exit 1, and the JSON says so.
    let cells = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("failed")
        .join("out");
    std::fs::create_dir_all(&cells)?;
    std::fs::write(cells.join("1"), b"not a directory")?;
    let failed = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--session",
            "failed",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&failed)?, 1, "stderr: {}", stderr(&failed));
    let result = result_json(&failed)?;
    assert_eq!(result["ok"], false);
    assert_eq!(result["exit_code"], 1);
    assert_eq!(result["stop"], "stop.answer");
    assert_eq!(result["failed_calls"], 1);
    assert_eq!(result["cells"].as_array().map(Vec::len), Some(0));
    assert_eq!(result["calls"][0]["ok"], false);
    Ok(())
}

#[test]
fn permission_refusal_stream_reports_events_and_opens_no_socket()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-spend-stream")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_in_root(
        &root,
        &[
            "run",
            "say hi",
            "--provider",
            "llama",
            "--output",
            "stream-json",
        ],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let events = stream_json(&output)?;
    let checked = events
        .iter()
        .find(|event| event["type"] == "spend.checked")
        .ok_or("no spend.checked event")?;
    assert_eq!(checked["action"], "model.call");
    assert_eq!(checked["allowed"], false);
    assert!(
        !events.iter().any(|event| event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("permission."))),
        "a permission prompt event was emitted: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "error" && event["code"] == "permission.denied"),
        "no typed error event: {events:#?}"
    );
    let result = &events.last().ok_or("result event")?["result"];
    assert_eq!(result["ok"], false);
    assert_eq!(result["exit_code"], 2);
    assert_eq!(result["error"]["code"], "permission.denied");
    assert!(
        !stdout(&output).contains(LIVE_KEY) && !stderr(&output).contains(LIVE_KEY),
        "credential leaked: {}{}",
        stdout(&output),
        stderr(&output)
    );
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        other => return Err(format!("a denied run opened a socket: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn guards_stop_with_typed_codes_and_exit_one() -> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-guards")?;
    for (name, extra, expected) in [
        ("cancel", vec!["--cancel-after", "0"], "stop.cancelled"),
        ("wall", vec!["--max-time", "0"], "stop.limit.wall_clock"),
        ("tokens", vec!["--max-tokens", "1"], "stop.limit.tokens"),
        (
            "tools",
            vec!["--max-tool-calls", "0"],
            "stop.limit.tool_calls",
        ),
        ("turns", vec!["--turns", "1"], "stop.limit.turns"),
    ] {
        let mut args = vec![
            "run",
            "list the files",
            "--provider",
            "mock",
            "--session",
            name,
            "--output",
            "json",
        ];
        args.extend(extra);
        let output = run_in_root(&root, &args)?;
        assert_eq!(
            code(&output)?,
            1,
            "{name}: stdout {} stderr {}",
            stdout(&output),
            stderr(&output)
        );
        let result = result_json(&output)?;
        assert_eq!(result["ok"], false, "{name}: {result}");
        assert_eq!(result["exit_code"], 1, "{name}: {result}");
        assert_eq!(result["stop"], expected, "{name}: {result}");
        assert_eq!(result["answered"], false, "{name}: {result}");
    }
    Ok(())
}

#[test]
fn resume_carries_the_saved_conversation_into_the_next_request()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-resume-live")?;
    let (port, seen, server) = serve_script(vec![
        sse_answer("first answer"),
        sse_answer("second answer"),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let first = run_live_in_root(
        &root,
        &[
            "run",
            "first prompt",
            "--provider",
            "llama",
            "--session",
            "convo",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&first)?, 0, "stderr: {}", stderr(&first));
    let first_result = result_json(&first)?;
    assert_eq!(first_result["session_mode"], "append");
    assert_eq!(first_result["session_name"], "convo");

    let second = run_live_in_root(
        &root,
        &[
            "run",
            "second prompt",
            "--provider",
            "llama",
            "--resume",
            "convo",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(
        code(&second)?,
        0,
        "stderr: {} stdout: {}",
        stderr(&second),
        stdout(&second)
    );
    let second_result = result_json(&second)?;
    assert_eq!(second_result["session_mode"], "resume");
    assert_eq!(second_result["session_source"], "convo");
    assert_eq!(second_result["session_name"], "convo");
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let requests_seen = requests(&seen);
    assert_eq!(requests_seen.len(), 2, "resume did not send a second call");
    let second_body = requests_seen[1]
        .json()
        .ok_or("the resumed request body was not JSON")?;
    let messages = second_body["messages"]
        .as_array()
        .ok_or("the resumed request has no messages")?;
    let user_texts: Vec<&str> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(
        user_texts.iter().any(|text| text.contains("first prompt")),
        "{user_texts:?}"
    );
    assert!(
        user_texts.iter().any(|text| text.contains("second prompt")),
        "{user_texts:?}"
    );
    assert!(
        messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("first answer"))
        }),
        "the prior assistant answer is missing: {messages:#?}"
    );
    let log = events(&root, "convo")?;
    let prompts = log
        .iter()
        .filter(|event| event.kind() == automata_events::kinds::PROMPT_SUBMITTED)
        .count();
    assert_eq!(prompts, 2, "both prompts belong to the resumed session");
    Ok(())
}

#[test]
fn fork_copies_history_into_a_new_session_and_leaves_the_source_alone()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-fork-live")?;
    let (port, seen, server) =
        serve_script(vec![sse_answer("source answer"), sse_answer("fork answer")])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let source = run_live_in_root(
        &root,
        &[
            "run",
            "source prompt",
            "--provider",
            "llama",
            "--session",
            "source",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&source)?, 0, "stderr: {}", stderr(&source));
    let source_before = events(&root, "source")?;
    let forked = run_live_in_root(
        &root,
        &[
            "run",
            "fork prompt",
            "--provider",
            "llama",
            "--fork",
            "source",
            "--session",
            "child",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(
        code(&forked)?,
        0,
        "stderr: {} stdout: {}",
        stderr(&forked),
        stdout(&forked)
    );
    let result = result_json(&forked)?;
    assert_eq!(result["session_mode"], "fork");
    assert_eq!(result["session_source"], "source");
    assert_eq!(result["session_name"], "child");
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let requests_seen = requests(&seen);
    assert_eq!(requests_seen.len(), 2);
    let fork_body = requests_seen[1]
        .json()
        .ok_or("the fork request body was not JSON")?;
    let messages = fork_body["messages"]
        .as_array()
        .ok_or("the fork request has no messages")?;
    assert!(
        messages.iter().any(|message| message["role"] == "assistant"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("source answer"))),
        "{messages:#?}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("fork prompt"))),
        "{messages:#?}"
    );
    assert_eq!(
        events(&root, "source")?.len(),
        source_before.len(),
        "fork wrote to the source session log"
    );
    let child_events = events(&root, "child")?;
    assert!(
        child_events
            .iter()
            .any(|event| matches!(&event.payload, Payload::SessionCreated { .. })),
        "the fork has its own session creation"
    );
    Ok(())
}

#[test]
fn continue_create_and_missing_session_modes_follow_the_contract()
-> Result<(), Box<dyn std::error::Error>> {
    let root = fixture("run-session-modes")?;
    for (session, task) in [("alpha", "first task"), ("beta", "second task")] {
        let output = run_in_root(
            &root,
            &["run", task, "--provider", "mock", "--session", session],
        )?;
        assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    }
    let continued = run_in_root(
        &root,
        &[
            "run",
            "third task",
            "--provider",
            "mock",
            "--continue",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&continued)?, 0, "stderr: {}", stderr(&continued));
    let result = result_json(&continued)?;
    assert_eq!(result["session_mode"], "continue");
    assert_eq!(result["session_name"], "beta");
    let beta_prompts = events(&root, "beta")?
        .iter()
        .filter(|event| event.kind() == automata_events::kinds::PROMPT_SUBMITTED)
        .count();
    assert_eq!(beta_prompts, 2, "continue appended to beta");

    let refused = run_in_root(
        &root,
        &[
            "run",
            "fourth task",
            "--provider",
            "mock",
            "--session",
            "beta",
            "--create",
        ],
    )?;
    assert_eq!(code(&refused)?, 2, "stdout: {}", stdout(&refused));
    assert!(
        stderr(&refused).contains("already exists"),
        "{}",
        stderr(&refused)
    );

    let created = run_in_root(
        &root,
        &[
            "run",
            "fifth task",
            "--provider",
            "mock",
            "--session",
            "gamma",
            "--create",
            "--output",
            "json",
        ],
    )?;
    assert_eq!(code(&created)?, 0, "stderr: {}", stderr(&created));
    let result = result_json(&created)?;
    assert_eq!(result["session_mode"], "create");
    assert_eq!(result["session_name"], "gamma");

    let missing = run_in_root(
        &root,
        &[
            "run",
            "sixth task",
            "--provider",
            "mock",
            "--resume",
            "absent",
        ],
    )?;
    assert_eq!(code(&missing)?, 2, "stdout: {}", stdout(&missing));
    assert!(
        stderr(&missing).contains("has no event log"),
        "{}",
        stderr(&missing)
    );
    Ok(())
}

#[test]
fn attachments_reach_the_provider_and_the_json_result() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-attachments-live")?;
    let (port, seen, server) = serve_script(vec![sse_answer("attached answer")])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let note = root.path().join("note.txt");
    std::fs::write(&note, b"the attachment body")?;
    let note_text = note.to_string_lossy().into_owned();
    let output = run_live_in_root(
        &root,
        &[
            "run",
            "read the attachment",
            "--provider",
            "llama",
            "--attach",
            &note_text,
            "--output",
            "json",
        ],
    )?;
    assert_eq!(
        code(&output)?,
        0,
        "stderr: {} stdout: {}",
        stderr(&output),
        stdout(&output)
    );
    let result = result_json(&output)?;
    assert_eq!(result["attachments"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["attachments"][0]["kind"], "text");
    assert_eq!(result["attachments"][0]["bytes"], 19);
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let requests_seen = requests(&seen);
    let body = requests_seen
        .first()
        .ok_or("no request reached the listener")?
        .json()
        .ok_or("the request body was not JSON")?;
    let messages = body["messages"]
        .as_array()
        .ok_or("no messages in the request")?;
    assert!(
        messages.iter().any(|message| message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("the attachment body"))),
        "{messages:#?}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.contains("[attachment: note.txt]"))),
        "{messages:#?}"
    );
    Ok(())
}

#[test]
fn fallback_model_retries_a_pre_response_failure_and_emits_an_event()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-fallback-live")?;
    let (port, seen, server) = serve_replies(vec![
        (500, String::new()),
        (200, sse_answer("fallback answer")),
    ])?;
    configure_at(
        &root,
        "llama",
        "local",
        &["llama"],
        Some(&format!("http://127.0.0.1:{port}/v1")),
    )?;
    credential_at(&root, "llama", LIVE_KEY)?;
    let output = run_live_in_root(
        &root,
        &[
            "run",
            "say hi",
            "--provider",
            "llama",
            "--model",
            "primary-model",
            "--fallback-model",
            "fallback-model",
            "--output",
            "stream-json",
        ],
    )?;
    assert_eq!(
        code(&output)?,
        0,
        "stderr: {} stdout: {}",
        stderr(&output),
        stdout(&output)
    );
    let events = stream_json(&output)?;
    let fallback = events
        .iter()
        .find(|event| event["type"] == "model.fallback")
        .ok_or("no model.fallback event")?;
    assert_eq!(fallback["from_model"], "primary-model");
    assert_eq!(fallback["to_model"], "fallback-model");
    assert_eq!(fallback["error_code"], "provider.server");
    server
        .join()
        .map_err(|_| "the listener thread panicked")??;
    let requests_seen = requests(&seen);
    assert_eq!(requests_seen.len(), 2, "fallback did not retry");
    let first = requests_seen[0].json().ok_or("first request")?;
    let second = requests_seen[1].json().ok_or("second request")?;
    assert_eq!(first["model"], "primary-model");
    assert_eq!(second["model"], "fallback-model");
    Ok(())
}

#[test]
fn explicit_config_directory_selects_the_provider_catalogue()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("run-config-dir")?;
    let config = root.path().join("custom-config");
    std::fs::create_dir_all(&config)?;
    std::fs::write(
        config.join("config.toml"),
        provider_config("mock", "mock", &["mock"], None),
    )?;
    let config_text = config.to_string_lossy().into_owned();
    let output = run_in_root(
        &root,
        &[
            "run",
            "list the files",
            "--provider",
            "mock",
            "--config",
            &config_text,
            "--output",
            "json",
        ],
    )?;
    assert_eq!(
        code(&output)?,
        0,
        "stderr: {} stdout: {}",
        stderr(&output),
        stdout(&output)
    );
    let result = result_json(&output)?;
    assert_eq!(result["ok"], true);
    Ok(())
}
