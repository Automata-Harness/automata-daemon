//! `automata cost`: a log goes in, what it cost comes out, and nothing else does.
//!
//! Every test runs `env!("CARGO_BIN_EXE_automata")`, so what is asserted is what an
//! operator sees. Two of them read a log this test built through
//! [`automata_store::Store`] - the same writer `automata run` uses - so the verb's real
//! path (`<root>/<marker>/sessions/<id>/events.sqlite`) is exercised rather
//! than only the fixture.
//!
//! The two tests that matter most are about absence. A prompt body and a tool
//! argument are in the log and must not be in the report, and a cache hit rate
//! the log cannot compute is the word `unknown` rather than a percentage.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use automata_core::{RunId, SessionId, WORKSPACE_MARKER};
use automata_events::{Actor, EventDraft, Payload, Seq, Timestamp};
use automata_store::Store;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

const SESSION: &str = "sess_0000000000000000000000000a";
const RUN: &str = "run_0000000000000000000000000a";
const PROMPT: &str = "a prompt body that must never reach a report";

fn session() -> SessionId {
    SessionId::parse(SESSION).unwrap_or_else(|error| panic!("{SESSION} should parse: {error}"))
}

fn run() -> RunId {
    RunId::parse(RUN).unwrap_or_else(|error| panic!("{RUN} should parse: {error}"))
}

/// The path a session's log lives at, spelled once.
fn log_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session)
        .join("events.sqlite")
}

/// Run `automata cost` with the named arguments.
fn cost(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("cost")
        .args(args)
        .arg("--root")
        .arg(root)
        .output()
        .unwrap_or_else(|error| panic!("cannot run {BIN}: {error}"))
}

/// A workspace root with one session log holding a prompt, a call and a
/// settlement.
fn workspace(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join(WORKSPACE_MARKER).join("sessions").join(SESSION);
    std::fs::create_dir_all(&directory)?;
    let mut store = Store::open(directory.join("events.sqlite"))?;

    let rows = [
        EventDraft::new(
            Timestamp::from_millis(500),
            Actor::User,
            Payload::SessionCreated {
                session: session(),
                title: String::from("a cost report"),
            },
        ),
        EventDraft::new(
            Timestamp::from_millis(600),
            Actor::User,
            Payload::PromptSubmitted {
                session: session(),
                run: run(),
                text: PROMPT.to_owned(),
            },
        ),
        EventDraft::new(
            Timestamp::from_millis(1_000),
            Actor::Model {
                model: String::from("deepseek-v4.1-flash"),
            },
            Payload::ModelCallStarted {
                run: run(),
                provider: String::from("synthetic"),
                model: String::from("deepseek-v4.1-flash"),
            },
        ),
        EventDraft::new(
            Timestamp::from_millis(1_250),
            Actor::Model {
                model: String::from("deepseek-v4.1-flash"),
            },
            Payload::ModelCallFinished {
                run: run(),
                provider: String::from("synthetic"),
                model: String::from("deepseek-v4.1-flash"),
                input_tokens: 1_200,
                output_tokens: 40,
                stop_reason: String::from("stop"),
            },
        ),
        EventDraft::new(
            Timestamp::from_millis(1_300),
            Actor::Tool {
                tool: String::from("repl"),
            },
            Payload::ToolCallStarted {
                run: run(),
                tool: String::from("repl"),
                arguments: String::from("{\"code\":\"open('/etc/shadow')\"}"),
            },
        ),
        EventDraft::new(
            Timestamp::from_millis(1_500),
            Actor::System,
            Payload::BudgetSettled {
                session: session(),
                run: run(),
                reserved: 4_096,
                actual: 4_500,
            },
        ),
    ];
    // The store refuses a row with no cause that is not a session creation, so
    // the fixture is a chain: each row is caused by the one before it, which is
    // also how `automata run` writes its log.
    for (index, draft) in rows.iter().enumerate() {
        let draft = match index {
            0 => draft.clone(),
            _ => draft.clone().caused_by(Seq::new(u64::try_from(index)?)?),
        };
        store.append(&draft)?;
    }
    store.close()?;
    Ok(())
}

#[test]
fn the_verb_reports_the_fixture_session() {
    let root = TempDir::new("automata-cost-fixture").unwrap_or_else(|error| panic!("{error}"));
    let output = cost(root.path(), &["--session", "fixture"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("session fixture: 15 events"),
        "the fixture is what was read: {stdout}"
    );
    assert!(stdout.contains("deepseek-v4.1-flash"), "{stdout}");
    assert!(
        stdout.contains("run_0000000000000000000000000b"),
        "{stdout}"
    );
    assert!(
        stdout.contains("not recorded by the log:"),
        "an absence is named rather than printed as a zero: {stdout}"
    );
    assert!(
        stdout.contains("cache") && stdout.contains("unknown"),
        "the cache hit rate is unknown: {stdout}"
    );
    assert!(
        stdout.contains("2 interventions (1 denied), 1 failures"),
        "the report says what the runs took as well as what they cost: {stdout}"
    );
}

#[test]
fn the_verb_reads_a_session_log_from_the_workspace() {
    let root = TempDir::new("automata-cost-log").unwrap_or_else(|error| panic!("{error}"));
    workspace(root.path()).unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", SESSION]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("read from the session log"),
        "the report names where the rows came from: {stdout}"
    );
    assert!(stdout.contains("1200"), "the input tokens: {stdout}");
    assert!(stdout.contains("250 ms"), "the measured latency: {stdout}");
    assert!(stdout.contains("4500"), "the settled charge: {stdout}");
}

#[test]
fn the_report_carries_no_prompt_body_and_no_tool_argument() {
    let root = TempDir::new("automata-cost-content").unwrap_or_else(|error| panic!("{error}"));
    workspace(root.path()).unwrap_or_else(|error| panic!("{error}"));

    for args in [
        vec!["--session", SESSION],
        vec!["--session", SESSION, "--json"],
        vec!["--session", "fixture"],
        vec!["--session", "fixture", "--json"],
    ] {
        let output = cost(root.path(), &args);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(
            !stdout.contains(PROMPT),
            "{args:?} printed a prompt body: {stdout}"
        );
        assert!(
            !stdout.contains("shadow"),
            "{args:?} printed a tool argument: {stdout}"
        );
        assert!(
            !stdout.contains("/etc"),
            "{args:?} printed a path from a tool argument: {stdout}"
        );
    }
}

#[test]
fn the_json_document_names_its_schema_and_parses() {
    let root = TempDir::new("automata-cost-json").unwrap_or_else(|error| panic!("{error}"));
    workspace(root.path()).unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", SESSION, "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let document: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("not JSON: {error}"));

    assert_eq!(document["schema"], "automata.cost/1");
    assert_eq!(document["session"], SESSION);
    assert_eq!(document["totals"]["input"], 1_200);
    assert_eq!(document["totals"]["settled"], 4_500);
    assert_eq!(document["totals"]["latency_ms"], 250);
    assert_eq!(document["models"][0]["model"], "deepseek-v4.1-flash");
    assert_eq!(
        document["models"][0]["cache_hit_rate"],
        serde_json::Value::Null,
        "the log records no cached tokens, so the rate is null and not zero"
    );
    assert!(
        document["not_recorded"]
            .as_array()
            .is_some_and(|lines| lines.len() == 6),
        "the six absences are in the document: {stdout}"
    );
    let absences = document["not_recorded"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for named in ["retries", "reviews"] {
        assert!(
            absences
                .iter()
                .any(|line| line.as_str().is_some_and(|line| line.starts_with(named))),
            "the document names `{named}` as an absence rather than leaving it out: {stdout}"
        );
    }
    assert_eq!(document["totals"]["interventions"], 0);
    assert_eq!(document["totals"]["failures"], 0);
}

#[test]
fn a_planted_symlink_at_the_log_name_is_refused_rather_than_followed() {
    let root = TempDir::new("automata-cost-symlink").unwrap_or_else(|error| panic!("{error}"));
    workspace(root.path()).unwrap_or_else(|error| panic!("{error}"));

    // Move the real log aside and put a link where the verb looks. The store's
    // verified open refuses it by name, which is what `automata replay` relies on;
    // the point here is that this verb asks the same reader.
    let log = log_path(root.path(), SESSION);
    let elsewhere = root.path().join("elsewhere.sqlite");
    std::fs::rename(&log, &elsewhere).unwrap_or_else(|error| panic!("{error}"));
    std::os::unix::fs::symlink(&elsewhere, &log).unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", SESSION]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("symlink") || stderr.contains("link"),
        "the refusal names the link: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "a refused read prints no report: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn a_missing_session_is_a_refusal_and_not_an_empty_report() {
    let root = TempDir::new("automata-cost-missing").unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", "no-such-session"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("no session"), "{stderr}");
    assert!(
        output.stdout.is_empty(),
        "a refusal prints no report: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn a_log_path_under_something_that_is_not_a_directory_is_unreadable_not_absent() {
    let root = TempDir::new("automata-cost-notdir").unwrap_or_else(|error| panic!("{error}"));

    // A file where the session directory belongs. Looking up the log under it
    // fails with ENOTDIR, which is not "there is no log": folding it into
    // absence would print the built-in fixture for a workspace that has a
    // `fixture` name of its own and cannot read it.
    let session_directory = root
        .path()
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("fixture");
    std::fs::create_dir_all(
        session_directory
            .parent()
            .unwrap_or_else(|| panic!("the session directory has a parent")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    std::fs::write(&session_directory, b"not a directory")
        .unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", "fixture"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(2), "stdout: {stdout}");
    assert!(
        stderr.contains("cannot read"),
        "the refusal says why: {stderr}"
    );
    assert!(
        !stderr.contains("does not exist"),
        "an unreadable path is not an absent one: {stderr}"
    );
    assert!(
        stdout.is_empty(),
        "the built-in fixture must not answer for a log that is there: {stdout}"
    );
}

#[test]
fn a_session_directory_that_may_not_be_read_is_unreadable_not_absent() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = TempDir::new("automata-cost-eacces").unwrap_or_else(|error| panic!("{error}"));
    let session_directory = root
        .path()
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join(SESSION);
    std::fs::create_dir_all(&session_directory).unwrap_or_else(|error| panic!("{error}"));
    let directory = session_directory
        .parent()
        .unwrap_or_else(|| panic!("the session directory has a parent"));
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o000))
        .unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &["--session", SESSION]);

    // Restore the mode before asserting, so a failing assertion cannot leave a
    // directory the guard cannot remove.
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("{error}"));

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("cannot read"),
        "a permission failure is not an absence: {stderr}"
    );
    assert!(!stderr.contains("does not exist"), "{stderr}");
}

#[test]
fn a_name_that_is_not_a_path_component_is_refused() {
    let root = TempDir::new("automata-cost-path").unwrap_or_else(|error| panic!("{error}"));

    for bad in ["../etc", "a/b"] {
        let output = cost(root.path(), &["--session", bad]);
        assert_eq!(output.status.code(), Some(2), "`{bad}` must be refused");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(stderr.contains("not a session id"), "{stderr}");
    }
}

#[test]
fn a_session_needs_its_option() {
    let root = TempDir::new("automata-cost-usage").unwrap_or_else(|error| panic!("{error}"));

    let output = cost(root.path(), &[]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a report of nothing must not exit 0"
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("--session"), "{stderr}");
}
