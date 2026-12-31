// SPDX-License-Identifier: MIT OR Apache-2.0
use std::fs;
use std::path::Path;
use std::process::Command;

use automata_core::{RunId, SessionId};
use automata_events::{Actor, EventDraft, Payload, Timestamp};
use automata_store::Store;

const fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_automata")
}

fn invoke(
    root: &Path,
    args: &[&str],
) -> Result<(bool, String, String), Box<dyn std::error::Error>> {
    let mut command = Command::new(bin());
    command
        .arg(args[0])
        .args(&args[1..])
        .arg("--root")
        .arg(root);
    let output = command.output()?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[test]
fn cli_search_backfills_event_log_and_memory_commands_work()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = automata_testkit::TempDir::new("cli-session-memory")?;
    let root = temp.path();
    seed_session_log(root)?;
    assert_search(root)?;
    assert_memory_lifecycle(root)?;
    Ok(())
}

fn seed_session_log(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let session = SessionId::parse("sess_0000000000000000000000000d")?;
    let run = RunId::generate();
    let session_dir = root.join(".automata/sessions").join(session.to_string());
    fs::create_dir_all(&session_dir)?;
    let mut store = Store::open(session_dir.join("events.sqlite"))?;
    let created = EventDraft::new(
        Timestamp::from_millis(1_000),
        Actor::User,
        Payload::SessionCreated {
            session,
            title: String::from("CLI parser investigation"),
        },
    );
    let first = store.append(&created)?;
    let prompt = EventDraft::new(
        Timestamp::from_millis(2_000),
        Actor::User,
        Payload::PromptSubmitted {
            session,
            run,
            text: String::from("fix parser streaming bug"),
        },
    )
    .caused_by(first.seq);
    let second = store.append(&prompt)?;
    let tool = EventDraft::new(
        Timestamp::from_millis(3_000),
        Actor::Tool {
            tool: String::from("cargo"),
        },
        Payload::ToolCallFinished {
            run,
            tool: String::from("cargo"),
            ok: true,
            summary: String::from("cargo test parser passed"),
        },
    )
    .caused_by(second.seq);
    let _ = store.append(&tool)?;
    store.close()?;
    Ok(())
}

fn assert_search(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let (ok, stdout, stderr) = invoke(root, &["search", "parser", "--rebuild", "--json"])?;
    assert!(ok, "{stderr}");
    let hits: serde_json::Value = serde_json::from_str(&stdout)?;
    assert!(hits.as_array().is_some_and(|items| items.len() >= 3));
    assert!(stdout.contains("session://"));
    assert!(stdout.contains("tool_call"));

    let (ok, stdout, stderr) = invoke(
        root,
        &[
            "search",
            "parser",
            "--retention-days",
            "1",
            "--now-ms",
            "100000000",
            "--json",
        ],
    )?;
    assert!(ok, "{stderr}");
    let hits: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(hits.as_array().map(Vec::len), Some(0));

    Ok(())
}

fn assert_memory_lifecycle(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let (ok, stdout, stderr) = invoke(root, &["memory", "state", "--json"])?;
    assert!(ok, "{stderr}");
    let state: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(state["policy"]["enabled"], false);
    let (ok, stdout, stderr) = invoke(
        root,
        &["memory", "remember", "release", "--id", "m0", "--json"],
    )?;
    assert!(!ok, "disabled memory accepted: {stdout}");
    assert!(stderr.contains("disabled"), "{stderr}");

    let (ok, stdout, stderr) = invoke(
        root,
        &["memory", "enable", "--scope", "workspace", "--json"],
    )?;
    assert!(ok, "{stderr}");
    let state: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(state["policy"]["enabled"], true);

    let (ok, _, stderr) = invoke(
        root,
        &[
            "memory",
            "remember",
            "release retry policy",
            "--id",
            "m1",
            "--scope",
            "workspace",
            "--tags",
            "deploy",
            "--json",
        ],
    )?;
    assert!(ok, "{stderr}");
    let (ok, _, stderr) = invoke(
        root,
        &[
            "memory",
            "remember",
            "release token sk-cli-secret",
            "--id",
            "m2",
            "--scope",
            "workspace",
            "--json",
        ],
    )?;
    assert!(ok, "{stderr}");
    let (ok, stdout, stderr) = invoke(root, &["memory", "state", "--json"])?;
    assert!(ok, "{stderr}");
    assert!(!stdout.contains("sk-cli-secret"));
    assert!(stdout.contains("[REDACTED]"));

    let (ok, stdout, stderr) = invoke(root, &["memory", "retrieve", "release", "--json"])?;
    assert!(ok, "{stderr}");
    let hits: serde_json::Value = serde_json::from_str(&stdout)?;
    assert!(
        hits.as_array()
            .is_some_and(|items| items.iter().any(|item| item["entry"]["id"] == "m1"))
    );
    let (ok, stdout, stderr) =
        invoke(root, &["memory", "clear", "--scope", "workspace", "--json"])?;
    assert!(ok, "{stderr}");
    let removed: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(removed["removed"], 2);
    let (ok, stdout, stderr) = invoke(root, &["memory", "retrieve", "release", "--json"])?;
    assert!(ok, "{stderr}");
    let hits: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(hits.as_array().map(Vec::len), Some(0));
    let (ok, _, stderr) = invoke(root, &["memory", "disable", "--json"])?;
    assert!(ok, "{stderr}");
    Ok(())
}
