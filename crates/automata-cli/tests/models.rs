//! `automata models explain --provider`, exercised through the binary.
//!
//! ADR-0011 decision 5: the report prints the admission decision, its three
//! inputs, the conformance verdict, and one line per capability field marked
//! `measured` or `default`. A provider with no fixture must never be described
//! as proven: the one failure this report exists to prevent is an operator
//! believing a default was a measurement.
//!
//! Every test builds its own workspace under `/tmp/opencode` and points both
//! `XDG_CONFIG_HOME` and `HOME` at it, so a global layer on the machine cannot
//! change a result.

mod common;

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Output};

use automata_core::WORKSPACE_MARKER;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// Run the binary with a scratch configuration home.
fn run_in(root: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("HOME", &config_home)
        .output()?)
}

/// Run `automata models explain` with `root` as the workspace.
fn explain_in(root: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let root_text = root.to_string_lossy().into_owned();
    let mut all: Vec<&str> = args.to_vec();
    all.push("--root");
    all.push(&root_text);
    run_in(root, &all)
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

/// The offset of `needle` in `report`, or a failure naming what is missing.
fn at(report: &str, needle: &str) -> usize {
    report
        .find(needle)
        .unwrap_or_else(|| panic!("`{needle}` is missing from:\n{report}"))
}

/// Assert the needles appear in this order in `report`.
///
/// ADR-0011 decision 5 is an order, not a set: the verdict and the field lines
/// come before the refusal, and a substring assertion alone would stay green if
/// the lines were printed last. This is the assertion that makes the order a
/// fact.
fn assert_order(report: &str, needles: &[&str]) {
    for pair in needles.windows(2) {
        assert!(
            at(report, pair[0]) < at(report, pair[1]),
            "`{}` must come before `{}`:\n{report}",
            pair[0],
            pair[1]
        );
    }
}

/// The report lines of ADR-0011 decision 5, in the order the decision names.
///
/// The `note` line is printed only for `Unproven`, so a caller says whether it
/// expects it.
fn decision_order(unproven: bool) -> Vec<&'static str> {
    let mut order = vec![
        "provider        ",
        "entry           ",
        "admission       ",
        "kind            ",
        "adapter         ",
        "approved        ",
        "conformance     ",
    ];
    if unproven {
        order.push("note            ");
    }
    order.extend([
        "tools           ",
        "parallel_tools  ",
        "streaming_tools ",
        "strict_schema   ",
        "json_mode       ",
        "reasoning_field ",
        "cache_fields    ",
        "image_input     ",
        "max_output      ",
        "transport       ",
        "reason          ",
    ]);
    order
}

/// Write a workspace-layer config that admits `name` as `kind`.
fn configure(
    root: &Path,
    name: &str,
    kind: &str,
    approved: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    configure_with_endpoint(root, name, kind, approved, Some("https://example.test/v1"))
}

/// Write a workspace-layer config with the `base_url` the test names.
fn configure_with_endpoint(
    root: &Path,
    name: &str,
    kind: &str,
    approved: &[&str],
    base_url: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
    let list = approved
        .iter()
        .map(|provider| format!("\"{provider}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!("[providers.catalog.{name}]\nkind = \"{kind}\"\n");
    if let Some(base_url) = base_url {
        let _ = writeln!(text, "base_url = \"{base_url}\"");
    }
    text.push_str("default_model = \"m\"\n");
    let _ = write!(text, "\n[routing]\napproved = [{list}]\n");
    std::fs::write(root.join(WORKSPACE_MARKER).join("providers.toml"), text)?;
    Ok(())
}

#[test]
fn a_config_only_provider_shows_admission_and_default_quirks()
-> Result<(), Box<dyn std::error::Error>> {
    // `groq` exists only in this temp workspace's configuration: no row in the
    // conformance table, no mention in the source tree.
    let root = TempDir::new("models-provider-unproven")?;
    configure(&root, "groq", "openai", &["groq"])?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("provider        groq"), "{report}");
    assert!(report.contains("kind            openai"), "{report}");
    assert!(
        report.contains("adapter         this build has one"),
        "{report}"
    );
    assert!(report.contains("admission       admitted"), "{report}");
    assert!(report.contains("conformance     unproven"), "{report}");
    assert!(
        report.contains("no fixture in this build: every quirk below is a default"),
        "the absence of a measurement must be stated: {report}"
    );
    assert!(
        report.contains("max_output      4096     default"),
        "the 4096 floor is a default, not a measurement: {report}"
    );
    assert!(
        report.contains("transport       wired: `automata-net` over the entry's `base_url`"),
        "the report must say how a run would reach it: {report}"
    );
    assert!(
        !report.contains("no `openai` transport"),
        "an openai transport is wired now, and the report must not deny it: {report}"
    );
    Ok(())
}

#[test]
fn a_models_report_names_an_unusable_base_url() -> Result<(), Box<dyn std::error::Error>> {
    // A `base_url` with no scheme is an entry a run refuses at the endpoint.
    // The report must print the same refusal rather than "wired", because the
    // two read the same entry and a report that said a run would reach it
    // would be a claim nothing supports.
    let root = TempDir::new("models-bad-endpoint")?;
    configure_with_endpoint(&root, "groq", "openai", &["groq"], Some("api.example/v1"))?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("has a `base_url` this build cannot use"),
        "{report}"
    );
    assert!(
        report.contains("api.example/v1"),
        "the refusal quotes the target it refused: {report}"
    );
    Ok(())
}

#[test]
fn a_models_report_refuses_a_host_the_run_would_refuse() -> Result<(), Box<dyn std::error::Error>> {
    // `Target::parse` accepts both of these; the allowlist does not. The report
    // must reach the same refusal the run prints, not "wired": a trailing-dot
    // FQDN and a bare wildcard are endpoint failures in both commands.
    for (index, host) in ["https://api.example./v1", "https://*/v1"]
        .iter()
        .enumerate()
    {
        let root = TempDir::new(&format!("models-refused-host-{index}"))?;
        configure_with_endpoint(&root, "groq", "openai", &["groq"], Some(host))?;
        let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
        assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
        let report = stdout(&output);
        assert!(
            report
                .contains("transport       provider `groq` has a `base_url` this build cannot use"),
            "{host} must be an endpoint refusal: {report}"
        );
        assert!(
            !report.contains("wired: `automata-net`"),
            "{host} cannot be wired: {report}"
        );
        assert!(
            !report.contains("could not be created"),
            "an endpoint refusal is not an artifact failure: {host}: {report}"
        );
    }
    Ok(())
}

#[test]
fn a_models_report_of_a_live_kind_without_a_base_url_names_the_field()
-> Result<(), Box<dyn std::error::Error>> {
    // The other fact: the build has the transport, and *this entry* names no
    // endpoint. The report must not turn an entry mistake into a build
    // limitation, and it must name the field to write.
    let root = TempDir::new("models-no-endpoint")?;
    configure_with_endpoint(&root, "groq", "openai", &["groq"], None)?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("admission       admitted"), "{report}");
    assert!(
        report.contains(
            "transport       provider `groq` cannot be called: its entry has no `base_url`"
        ),
        "{report}"
    );
    assert!(
        report.contains("providers.catalog.groq.base_url"),
        "the report names the field to write: {report}"
    );
    assert!(
        !report.contains("no `openai` transport"),
        "the build fact and the entry fact are different sentences: {report}"
    );
    Ok(())
}

#[test]
fn a_proven_provider_marks_measured_and_default_fields_apart()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("models-provider-proven")?;
    configure(&root, "Anthropic", "anthropic", &["Anthropic"])?;
    let output = explain_in(&root, &["models", "explain", "--provider", "Anthropic"])?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("conformance     proven"), "{report}");
    assert!(
        report.contains("reasoning_field budget   measured"),
        "{report}"
    );
    assert!(
        report.contains("max_output      4096     default"),
        "no fixture measured a length: {report}"
    );
    Ok(())
}

#[test]
fn a_provider_with_no_entry_prints_the_refusal_verbatim() -> Result<(), Box<dyn std::error::Error>>
{
    let root = TempDir::new("models-provider-missing")?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 1, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("admission       refused"), "{report}");
    assert!(report.contains("providers.catalog"), "{report}");
    assert!(report.contains("groq"), "{report}");
    // A refusal is still a report: the verdict, the conservative record and
    // the transport fact are printed, in decision 5's order, and the refusal is
    // last rather than the only thing there.
    assert!(report.contains("conformance     unproven"), "{report}");
    assert!(
        report.contains("max_output      4096     default"),
        "{report}"
    );
    assert!(
        report.contains("transport       not asked: the entry names no kind"),
        "{report}"
    );
    assert_order(&report, &decision_order(true));
    Ok(())
}

#[test]
fn an_unapproved_provider_is_refused_in_the_report() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("models-provider-unapproved")?;
    configure(&root, "groq", "openai", &["other"])?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 1, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("approved        no"), "{report}");
    assert!(report.contains("routing.approved"), "{report}");
    Ok(())
}

#[test]
fn a_refusal_keeps_the_verdict_the_provenance_and_the_transport_before_it()
-> Result<(), Box<dyn std::error::Error>> {
    // The reviewer's counterexample: a refused provider used to print the
    // decision and its inputs, then the reason, and nothing else. ADR-0011
    // decision 5 requires the verdict, the per-field provenance and the
    // transport fact in that order, with the refusal verbatim last.
    let root = TempDir::new("models-provider-refused-order")?;
    configure(&root, "groq", "openai", &["other"])?;
    let output = explain_in(&root, &["models", "explain", "--provider", "groq"])?;
    assert_eq!(code(&output)?, 1, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("conformance     unproven"), "{report}");
    assert!(
        report.contains("no fixture in this build: every quirk below is a default"),
        "{report}"
    );
    assert!(
        report.contains("tools           yes      default"),
        "{report}"
    );
    assert!(
        report.contains("parallel_tools  no       default"),
        "{report}"
    );
    assert!(
        report.contains("max_output      4096     default"),
        "{report}"
    );
    assert!(
        report.contains("transport       wired: `automata-net` over the entry's `base_url`"),
        "{report}"
    );
    assert!(
        report.contains("reason          provider `groq` is not in `[routing.approved]`"),
        "{report}"
    );
    assert_order(&report, &decision_order(true));
    Ok(())
}

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// Read one HTTP request (head + body) from a connection.
fn read_request(stream: &mut TcpStream) -> Result<(String, Vec<u8>), Box<dyn std::error::Error>> {
    let mut buffer = Vec::new();
    let mut byte = [0_u8; 1];
    while stream.read(&mut byte)? == 1 {
        buffer.push(byte[0]);
        if buffer.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buffer).into_owned();
    let mut length = 0_usize;
    for line in head.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; length];
    if length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((head, body))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn chat_answer(content: &str) -> String {
    serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 1, "prompt_tokens_details": {"cached_tokens": 1}}
    })
    .to_string()
}

fn tool_answer(name: &str) -> String {
    serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": null,
            "tool_calls": [{"id": "c1", "type": "function",
                "function": {"name": name, "arguments": "{}"}}]}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 1}
    })
    .to_string()
}

type Seen = Arc<Mutex<Vec<String>>>;
type Server = std::thread::JoinHandle<()>;

/// A loopback endpoint that answers `requests` HTTP requests, then stops.
fn serve_model_endpoint(
    requests: usize,
    models: &'static str,
) -> Result<(u16, Seen, Server), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        for _ in 0..requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let Ok((head, body)) = read_request(&mut stream) else {
                break;
            };
            if let Ok(mut seen) = recorded.lock() {
                seen.push(head.clone());
            }
            let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let answer = if head.starts_with("GET /v1/models ") {
                (200, "application/json", models.to_owned())
            } else if body_json.get("stream").and_then(serde_json::Value::as_bool) == Some(true) {
                (200, "text/event-stream", String::from("data: [DONE]\n\n"))
            } else if body_json.get("tools").is_some() {
                let calls = body_json
                    .get("tools")
                    .and_then(serde_json::Value::as_array)
                    .map_or(1, Vec::len);
                if calls >= 2 && body_json.get("parallel_tool_calls").is_some() {
                    (
                        200,
                        "application/json",
                        serde_json::json!({
                            "choices": [{"message": {"role": "assistant", "content": null,
                                "tool_calls": [
                                    {"id": "c1", "type": "function", "function": {"name": "automata_probe_a", "arguments": "{}"}},
                                    {"id": "c2", "type": "function", "function": {"name": "automata_probe_b", "arguments": "{}"}}
                                ]}}],
                            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
                        })
                        .to_string(),
                    )
                } else {
                    (200, "application/json", tool_answer("automata_probe_ping"))
                }
            } else if body_json.get("response_format").is_some() {
                (200, "application/json", chat_answer("{\"ok\": true}"))
            } else {
                (200, "application/json", chat_answer("ok"))
            };
            let _ = write_response(&mut stream, answer.0, answer.1, &answer.2);
        }
    });
    Ok((port, seen, handle))
}

const LOCAL_MODELS: &str = r#"{"object":"list","data":[{"id":"m","vision":true,"context_length":1048576,"max_output_tokens":262144,"reasoning_efforts":["off","low","high","max"],"reasoning_default":"low"}]}"#;

fn configure_local(
    root: &Path,
    provider: &str,
    base_url: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    configure_with_endpoint(root, provider, "local", &[provider], Some(base_url))?;
    let path = root.join(WORKSPACE_MARKER).join("providers.toml");
    let mut text = std::fs::read_to_string(&path)?;
    let _ = writeln!(
        text,
        "\n[routing.models.m]\nprovider = \"{provider}\"\nmodel = \"m\"\ncontext = 128000\ncost = \"low\"\nlanguages = [\"rust\"]\nvision = false\nmax_size = 4\nefforts = [\"low\", \"default\", \"high\"]"
    );
    std::fs::write(path, text)?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("permissions.toml"),
        format!(
            "[permissions]\nallow = [\"net.http:http://127.0.0.1:{}/**\", \"model.call:*\"]\n",
            base_url
                .trim_start_matches("http://")
                .split('/')
                .next()
                .and_then(|authority| authority.rsplit_once(':').map(|(_, port)| port))
                .unwrap_or("*"),
        ),
    )?;
    Ok(())
}

#[test]
fn discover_reads_the_endpoint_and_reports_config_conflicts()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("models-discover")?;
    let state = TempDir::new("models-discover-state")?;
    let (port, seen, server) = serve_model_endpoint(1, LOCAL_MODELS)?;
    let base = format!("http://127.0.0.1:{port}/v1");
    configure_local(&root, "localmock", &base)?;
    let root_text = root.to_string_lossy().into_owned();
    let state_text = state.to_string_lossy().into_owned();
    let output = run_in(
        &root,
        &[
            "models",
            "discover",
            "localmock",
            "--root",
            &root_text,
            "--state-dir",
            &state_text,
        ],
    )?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("context         1048576      endpoint (declared) conflict config=128000 endpoint=1048576"),
        "{report}"
    );
    assert!(report.contains("max_output      262144"), "{report}");
    assert!(
        report.contains("efforts         off,low,high,max"),
        "{report}"
    );
    assert!(
        report.contains(
            "vision          true         endpoint (declared) conflict config=false endpoint=true"
        ),
        "{report}"
    );
    server.join().map_err(|_| "the listener thread panicked")?;
    let first = {
        let seen = seen.lock().map_err(|_| "the seen lock was poisoned")?;
        seen.first().cloned()
    };
    assert!(
        first
            .as_deref()
            .is_some_and(|head| head.starts_with("GET /v1/models ")),
        "{first:?}"
    );
    Ok(())
}

#[test]
fn probe_runs_the_bounded_suite_and_stores_probe_facts() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("models-probe")?;
    let state = TempDir::new("models-probe-state")?;
    // basic (usage already carries cache fields), stream, tools, parallel,
    // strict, json, and 4 effort probes.
    let (port, _seen, server) = serve_model_endpoint(10, LOCAL_MODELS)?;
    let base = format!("http://127.0.0.1:{port}/v1");
    configure_local(&root, "localmock", &base)?;
    let root_text = root.to_string_lossy().into_owned();
    let state_text = state.to_string_lossy().into_owned();
    let output = run_in(
        &root,
        &[
            "models",
            "probe",
            "localmock",
            "m",
            "--root",
            &root_text,
            "--state-dir",
            &state_text,
            "--refresh",
        ],
    )?;
    assert_eq!(code(&output)?, 0, "stderr: {}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("probed          yes (probe version 1)"),
        "{report}"
    );
    assert!(
        report.contains("tools           true         probe (observed)"),
        "{report}"
    );
    assert!(
        report.contains("parallel_tools  true         probe (observed)"),
        "{report}"
    );
    assert!(
        report.contains("streaming       true         probe (observed)"),
        "{report}"
    );
    assert!(
        report.contains("strict_schema   true         probe (accepted)"),
        "{report}"
    );
    assert!(
        report.contains("json_mode       true         probe (observed)"),
        "{report}"
    );
    assert!(report.contains("cache_fields    automatic"), "{report}");
    server.join().map_err(|_| "the listener thread panicked")?;
    Ok(())
}

#[test]
fn routing_uses_the_endpoint_context_over_configured_context()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("models-route-profile")?;
    let (port, _seen, server) = serve_model_endpoint(1, LOCAL_MODELS)?;
    let base = format!("http://127.0.0.1:{port}/v1");
    configure_local(&root, "localmock", &base)?;
    let config = root.join(WORKSPACE_MARKER).join("providers.toml");
    let mut text = std::fs::read_to_string(&config)?;
    text.push_str("\n[routing.roles]\nimplementation = [\"m\"]\n");
    std::fs::write(&config, text)?;
    let root_text = root.to_string_lossy().into_owned();
    // Discover without --state-dir: HOME/XDG_CONFIG_HOME isolate the store.
    let discover = run_in(
        &root,
        &["models", "discover", "localmock", "--root", &root_text],
    )?;
    assert_eq!(code(&discover)?, 0, "stderr: {}", stderr(&discover));
    server.join().map_err(|_| "the listener thread panicked")?;
    // Config says 128000, so 200000 needs the endpoint's 1048576.
    let explain = run_in(
        &root,
        &[
            "models",
            "explain",
            "--role",
            "implementation",
            "--context",
            "200000",
            "--root",
            &root_text,
        ],
    )?;
    assert_eq!(code(&explain)?, 0, "stderr: {}", stderr(&explain));
    let report = stdout(&explain);
    assert!(report.contains('m'), "{report}");
    Ok(())
}
