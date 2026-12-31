// SPDX-License-Identifier: MIT OR Apache-2.0
//! T-13 terminal protocol projection, delta reconnect and observer tests.

use automata_web::terminal::{
    TERMINAL_SNAPSHOT_SCHEMA, TerminalAccess, attach_terminal_projection, event_fallback_text,
    mark_observer, project_terminals, rebuild_from_snapshot, sanitize_markdown, sanitize_text,
    terminal_snapshot,
};
use automata_web::{ObserverView, WebState};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn transcript() -> Vec<Value> {
    vec![
        json!({
            "type": "cell", "id": "cell-0", "n": 0, "run_id": "main-run-1",
            "terminal_id": "main", "purpose": "primary python", "state": "ok",
            "code": "print('main')\n21 * 2", "stdout": "main\n", "result": "42",
            "annotations": [], "tools_executed": ["automata.terminal.run"]
        }),
        json!({
            "type": "cell", "id": "cell-1", "n": 1, "run_id": "main-run-2",
            "terminal_id": "main", "purpose": "primary python", "state": "ok",
            "code": "automata.fs.edit('note.py', 'old', 'new')", "stdout": "",
            "result": "edited", "annotations": [],
            "tools_executed": ["automata.terminal.run", "automata.fs.edit", "automata.knowledge.refresh"],
            "semantic_cells": [
                {"cell": "diff", "path": "note.py", "summary": "Edited note.py", "diff": "-old\n+new\n"},
                {"cell": "table", "columns": ["file", "result"], "rows": [["note.py", "ok"]]},
                {"cell": "markdown", "text": "**safe**"}
            ]
        }),
        json!({
            "type": "cell", "id": "cell-2", "n": 2, "run_id": "worker-run-1",
            "terminal_id": "worker", "purpose": "worker build", "state": "running",
            "terminal_state": "running", "code": "print('live')",
            "stdout": "live line\n", "result": "", "annotations": [],
            "tools_executed": ["automata.terminal.run", "automata.knowledge.search"]
        }),
        json!({
            "type": "cell", "id": "cell-3", "n": 3, "run_id": "build-run-1",
            "terminal_id": "build", "purpose": "build program", "terminal_kind": "program",
            "state": "ok", "terminal_state": "exited", "code": "true",
            "stdout": "", "result": "", "annotations": [],
            "tools_executed": ["automata.terminal.start", "automata.terminal.status"]
        }),
    ]
}

#[test]
fn protocol_projection_covers_snapshot_delta_run_boundary_semantic_and_unknown() -> TestResult {
    let (terminals, deltas) = project_terminals(&transcript(), "chat", TerminalAccess::Writable, 4);
    assert_eq!(terminals.len(), 3);
    let main = terminals
        .iter()
        .find(|terminal| terminal["id"] == "main")
        .ok_or("main terminal")?;
    assert_eq!(main["purpose"], "primary python");
    assert_eq!(main["state"], "idle");
    assert_eq!(
        main["tools_executed"],
        json!([
            "automata.terminal.run",
            "automata.fs.edit",
            "automata.knowledge.refresh"
        ])
    );
    let events = main["events"].as_array().ok_or("events")?;
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .collect();
    assert_eq!(kinds[0], "run_started");
    assert!(kinds.contains(&"output_delta"));
    assert!(kinds.contains(&"semantic_cell"));
    assert!(kinds.contains(&"run_finished"));
    assert_eq!(
        events[0]["payload"]["kind"], "run_boundary",
        "run_started carries run boundary metadata"
    );
    let diff = events
        .iter()
        .find(|event| event["kind"] == "semantic_cell" && event["payload"]["cell"] == "diff")
        .ok_or("diff semantic cell")?;
    assert!(
        diff["payload"]["diff"]
            .as_str()
            .unwrap_or("")
            .contains("+new")
    );
    let worker = terminals
        .iter()
        .find(|terminal| terminal["id"] == "worker")
        .ok_or("worker terminal")?;
    assert_eq!(worker["state"], "running");
    let build = terminals
        .iter()
        .find(|terminal| terminal["id"] == "build")
        .ok_or("build terminal")?;
    assert_eq!(build["state"], "exited");
    assert_eq!(build["kind"], "program");
    assert_eq!(
        build["tools_executed"],
        json!(["automata.terminal.start", "automata.terminal.status"])
    );
    let snapshot = terminal_snapshot(
        "chat",
        "chat",
        TerminalAccess::Writable,
        4000,
        &terminals,
        &deltas,
    );
    assert_eq!(snapshot["schema"], TERMINAL_SNAPSHOT_SCHEMA);
    assert_eq!(snapshot["sequence"], deltas.len());
    assert_eq!(snapshot["terminals"].as_array().map(Vec::len), Some(3));
    // Reconnect rebuild: truncate to first event per terminal and apply deltas.
    let mut base = snapshot;
    for terminal in base["terminals"].as_array_mut().ok_or("terminals")? {
        if let Some(events) = terminal["events"].as_array_mut() {
            events.truncate(1);
            terminal["cursor"] = json!("c0:1");
        }
    }
    let rebuilt = rebuild_from_snapshot(&base, &deltas);
    assert_eq!(Value::Array(rebuilt), Value::Array(terminals));
    // Unknown event kind has a bounded text fallback.
    let unknown = json!({"kind": "mystery_event", "payload": {"text": "unknown payload"}});
    let fallback = event_fallback_text(&unknown);
    assert!(fallback.contains("mystery_event"), "{fallback}");
    assert!(fallback.contains("unknown payload"), "{fallback}");
    let other = json!({"kind": "mystery_event", "payload": {"blob": "x".repeat(2000)}});
    assert!(event_fallback_text(&other).chars().count() < 600);
    Ok(())
}

#[test]
fn terminal_sanitizers_strip_ansi_html_links_images_and_cap_size() {
    let dirty =
        "\u{1b}[31mred\u{1b}[0m [click](javascript:alert(1)) ![img](data:image/png;base64,AAAA)";
    let clean = sanitize_markdown(dirty, 1000);
    assert!(!clean.contains('\u{1b}'), "{clean}");
    assert!(!clean.contains("javascript:"), "{clean}");
    assert!(!clean.contains("data:image"), "{clean}");
    assert!(clean.contains("click"), "{clean}");
    assert!(clean.contains("img"), "{clean}");
    let capped = sanitize_text(&"x".repeat(50_000), 200);
    assert!(capped.chars().count() <= 200);
    assert!(capped.contains("truncated"));
}

#[test]
fn terminal_scenario_exposes_multiple_terminals_and_observer_is_read_only() -> TestResult {
    let web = WebState::new(0);
    web.reset("terminal")?;
    let owner = web.snapshot();
    let terminals = owner["terminals"].as_array().ok_or("terminals")?;
    assert!(terminals.len() >= 4, "{terminals:?}");
    let ids: Vec<&str> = terminals
        .iter()
        .filter_map(|terminal| terminal["id"].as_str())
        .collect();
    assert!(ids.contains(&"main"));
    assert!(ids.contains(&"worker"));
    let main = terminals
        .iter()
        .find(|terminal| terminal["id"] == "main")
        .ok_or("main terminal")?;
    assert!(
        main["tools_executed"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool == "automata.fs.edit")),
        "{main}"
    );
    assert_eq!(
        owner["terminal_snapshot"]["schema"],
        TERMINAL_SNAPSHOT_SCHEMA
    );
    let observer =
        web.snapshot_for_surface_with_observer(automata_core::Surface::Web, ObserverView::Observer);
    assert_eq!(observer["read_only"], true);
    assert_eq!(observer["observer"], true);
    for terminal in observer["terminals"]
        .as_array()
        .ok_or("observer terminals")?
    {
        assert_eq!(terminal["read_only"], true);
        for event in terminal["events"].as_array().ok_or("events")? {
            assert_eq!(event["read_only"], true);
        }
    }
    assert_eq!(observer["terminal_snapshot"]["read_only"], true);
    let mut marked = owner.clone();
    mark_observer(&mut marked);
    assert_eq!(marked["read_only"], true);
    attach_terminal_projection(
        &mut marked,
        &transcript(),
        "chat",
        TerminalAccess::ReadOnly,
        9,
    );
    assert_eq!(marked["terminal_snapshot"]["read_only"], true);
    Ok(())
}

#[test]
fn multi_surface_snapshot_observer_and_reconnect_are_equivalent() -> TestResult {
    use automata_core::Surface;

    let web = WebState::new(0);
    web.reset("terminal")?;
    let web_owner = web.snapshot_for_surface_with_observer(Surface::Web, ObserverView::Owner);
    let base = web_owner["terminal_snapshot"].clone();
    let deltas = web_owner["terminal_deltas"]
        .as_array()
        .ok_or("terminal deltas")?;
    assert!(!deltas.is_empty(), "terminal scenario must carry deltas");
    let rebuilt = rebuild_from_snapshot(&base, deltas);
    assert_eq!(
        Value::Array(rebuilt),
        web_owner["terminals"],
        "reconnect from snapshot + deltas matches full terminal projection"
    );
    let owner_terminals = web_owner["terminals"].as_array().ok_or("owner terminals")?;
    let owner_unread: std::collections::BTreeMap<&str, u64> = owner_terminals
        .iter()
        .filter_map(|item| Some((item["id"].as_str()?, item["unread"].as_u64().unwrap_or(0))))
        .collect();
    assert!(
        owner_unread.values().all(|value| *value <= 1000),
        "unread counters are bounded"
    );
    for surface in [Surface::Web, Surface::Tui, Surface::Gui] {
        let owner = web.snapshot_for_surface_with_observer(surface, ObserverView::Owner);
        assert_eq!(
            owner["terminals"], web_owner["terminals"],
            "owner terminal projection parity for {surface:?}"
        );
        let observer = web.snapshot_for_surface_with_observer(surface, ObserverView::Observer);
        assert_eq!(observer["read_only"], true);
        assert_eq!(observer["observer"], true);
        let observer_terminals = observer["terminals"]
            .as_array()
            .ok_or("observer terminals")?;
        assert_eq!(observer_terminals.len(), owner_terminals.len());
        for terminal in observer_terminals {
            assert_eq!(terminal["read_only"], true);
            let id = terminal["id"].as_str().ok_or("terminal id")?;
            assert_eq!(
                terminal["unread"].as_u64().unwrap_or(0),
                owner_unread.get(id).copied().unwrap_or(0),
                "observer sees same unread marker for {id}"
            );
            for event in terminal["events"].as_array().ok_or("events")? {
                assert_eq!(event["read_only"], true);
            }
        }
        assert_eq!(observer["terminal_snapshot"]["read_only"], true);
        let observer_rebuilt = rebuild_from_snapshot(
            &observer["terminal_snapshot"],
            observer["terminal_deltas"]
                .as_array()
                .ok_or("observer deltas")?,
        );
        assert_eq!(
            Value::Array(observer_rebuilt),
            observer["terminals"],
            "observer reconnect equivalence for {surface:?}"
        );
    }
    Ok(())
}

#[test]
fn hostile_terminal_events_and_large_reconnect_stay_bounded() -> TestResult {
    let hostile = json!({
        "kind": "mystery",
        "payload": {
            "text": "\u{1b}[31m\u{1b}]8;;javascript:alert(1)\u{7}<script>alert(1)</script> [x](javascript:alert(1)) \u{0}",
            "blob": "x".repeat(10_000)
        }
    });
    let fallback = event_fallback_text(&hostile);
    assert!(!fallback.contains('\u{1b}'));
    assert!(!fallback.contains('\u{0}'));
    assert!(fallback.chars().count() < 600);
    let dirty = "[click](javascript:alert(1)) <img src=x onerror=alert(1)>";
    let clean = sanitize_markdown(dirty, 200);
    assert!(!clean.contains("javascript:"));
    assert!(clean.contains("click"));

    let started = std::time::Instant::now();
    let mut snapshot = terminal_snapshot(
        "chat",
        "chat",
        TerminalAccess::Writable,
        0,
        &[json!({"id": "main", "events": []})],
        &[],
    );
    let mut deltas = Vec::with_capacity(10_000);
    for seq in 1..=10_000u64 {
        let event = json!({
            "seq": seq,
            "cursor": format!("c0:{seq}"),
            "kind": "output_delta",
            "payload": {"text": "x"}
        });
        snapshot["terminals"][0]["events"]
            .as_array_mut()
            .ok_or("events")?
            .push(event.clone());
        deltas.push(json!({"seq": seq, "terminal_id": "main", "event": event}));
    }
    let rebuilt = rebuild_from_snapshot(&snapshot, &deltas);
    let elapsed = started.elapsed().as_millis();
    assert_eq!(
        rebuilt[0]["events"].as_array().ok_or("events")?.len(),
        10_000
    );
    assert!(
        elapsed < 2000,
        "10k reconnect rebuild took {elapsed}ms, over 2000ms budget"
    );
    Ok(())
}
