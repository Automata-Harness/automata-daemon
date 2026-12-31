// SPDX-License-Identifier: MIT OR Apache-2.0
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use automata_plugins::{PluginError, PluginRuntime, PluginTarget};
use serde_json::json;

const SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

def send(value):
    print(json.dumps(value), flush=True)

def mode():
    try:
        base = os.environ.get("AUTOMATA_PLUGIN_DIR", ".")
        with open(os.path.join(base, "behavior")) as handle:
            return handle.read().strip()
    except OSError:
        return "ok"

name = os.environ.get("AUTOMATA_PLUGIN_NAME", os.path.basename(os.getcwd()))
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request = json.loads(line)
    ident = request.get("id")
    method = request.get("method")
    if method == "plugin.shutdown":
        send({"jsonrpc": "2.0", "id": ident, "result": {"bye": True}})
        break
    current = mode()
    if method in ("tool.call", "ui.control", "ui.action", "command.invoke", "hook.event"):
        if current == "hang":
            time.sleep(30)
            continue
        if current == "malformed":
            print("broken-json", flush=True)
            continue
    if method == "plugin.register":
        if current == "reject":
            send({"jsonrpc": "2.0", "id": ident, "error": {"code": -1, "message": "rejected"}})
            continue
        send({"jsonrpc": "2.0", "id": ident, "result": {
            "name": name, "version": "0.1.0",
            "tools": [{"name": "echo", "description": "Echo"}],
            "panes": [{"id": "pane", "title": "Pane"}],
            "controls": [{"id": "c", "label": "Control"}],
            "keybindings": [{"id": name + ".act", "label": "Act", "keys": ["alt+x"], "context": "global"}],
            "commands": [{
                "id": name + ".status",
                "title": "Fixture status",
                "description": "Run fixture status",
                "contexts": ["global", "palette", "slash"],
                "surfaces": ["web"],
                "palette": True,
                "slash": "/status",
                "keys": ["alt+y"]
            }],
            "event_subscriptions": [{
                "topic": "session.finished",
                "filters": {},
                "delivery": "ordered"
            }]
        }})
    elif method == "tool.call":
        send({"jsonrpc": "2.0", "id": ident, "result": {
            "output": "echo:" + str(request.get("params", {}).get("arguments", {}).get("text", ""))
        }})
    elif method == "ui.control":
        send({"jsonrpc": "2.0", "id": ident, "result": {"version": 2, "label": name + " control", "styles": [], "themes": []}})
    elif method == "ui.action":
        send({"jsonrpc": "2.0", "id": ident, "result": {"ok": True, "effects": [{"type": "notify", "text": "acted"}]}})
    elif method == "command.invoke":
        send({"jsonrpc": "2.0", "id": ident, "result": {"ok": True, "effects": [{"type": "notify", "text": "command acted"}]}})
    elif method == "hook.event":
        send({"jsonrpc": "2.0", "id": ident, "result": {"observed": "session.finished", "accepted": True}})
    else:
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -1, "message": "unknown"}})
"#;

fn install_fixture(workspace: &std::path::Path) {
    let directory = workspace.join(".automata/plugins/fixture");
    fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("plugin dir: {error}"));
    let script = directory.join("fixture");
    fs::write(&script, SCRIPT).unwrap_or_else(|error| panic!("script: {error}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|error| panic!("chmod: {error}"));
    }
    fs::write(
        directory.join("plugin.toml"),
        "name = \"fixture\"\nversion = \"0.1.0\"\nentry = \"fixture\"\nmanifest_version = 2\n\n[runtime]\ncapabilities = [\"tool:register\", \"command:register\", \"hook:observe\"]\n\n[ui.web]\ncapabilities = [\"ui:pane\", \"ui:control\", \"ui:keys\"]\n",
    )
    .unwrap_or_else(|error| panic!("manifest: {error}"));
}

fn status(runtime: &PluginRuntime, name: &str) -> String {
    runtime.projection_json()["plugins"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == name))
        .and_then(|item| item["status"].as_str())
        .unwrap_or("")
        .to_owned()
}

#[test]
fn hung_command_and_event_keep_snapshots_bounded_and_audit_hides_secrets() {
    let dir = automata_testkit::TempDir::new("web-plugin-hung-command").expect("temp dir");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    install_fixture(&workspace);
    let state_root = workspace.join(".automata/state");
    let runtime = Arc::new(PluginRuntime::load_with_options(
        &workspace,
        Some(&state_root),
        500,
        None,
    ));
    let commands = runtime.command_projections(PluginTarget::Web);
    assert!(
        commands
            .iter()
            .any(|command| command["id"] == "fixture.status")
    );
    let plugin_dir = workspace.join(".automata/plugins/fixture");
    fs::write(plugin_dir.join("behavior"), "hang").expect("hang");
    let caller = Arc::clone(&runtime);
    let hanging = std::thread::spawn(move || {
        caller.invoke_command_any(
            PluginTarget::Web,
            "fixture.status",
            json!({"token": "sk-command-secret"}),
        )
    });
    let started = Instant::now();
    let mut max_read = Duration::ZERO;
    for _ in 0..12 {
        let read_start = Instant::now();
        let projection = runtime.projection_json();
        assert!(projection["plugins"].is_array());
        let _ = runtime.surface_plugins(PluginTarget::Web);
        let _ = runtime.command_projections(PluginTarget::Web);
        max_read = max_read.max(read_start.elapsed());
        std::thread::yield_now();
    }
    assert!(
        max_read < Duration::from_millis(50),
        "cached render/command reads stalled: {max_read:?}"
    );
    let error = hanging
        .join()
        .expect("caller thread")
        .expect_err("hung command times out");
    assert!(matches!(error, PluginError::Timeout(500)));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(runtime.metrics().timeouts >= 1);
    let audit = runtime.audit_records();
    assert!(audit.iter().any(|record| {
        record.kind == "action"
            && record.plugin.as_deref() == Some("fixture")
            && record.decision == "timeout"
    }));
    let audit_json = serde_json::to_string(&audit).expect("audit json");
    assert!(!audit_json.contains("sk-command-secret"));

    fs::remove_file(plugin_dir.join("behavior")).expect("clear hang");
    runtime.reload();
    let effects = runtime
        .invoke_command("fixture", PluginTarget::Web, "fixture.status", json!({}))
        .expect("recovered command");
    assert!(effects.iter().any(|effect| {
        matches!(effect, automata_plugins::HostEffect::Notify { text } if text == "command acted")
    }));
    let _ = runtime
        .dispatch_event("session.finished", json!({"status": "complete"}))
        .expect("event dispatch")
        .wait();
    let projection = runtime.projection_json();
    assert!(projection["audit"].is_array());
}

#[test]
fn runtime_keeps_snapshots_responsive_during_hang_and_recovers() {
    let dir = automata_testkit::TempDir::new("web-plugin-runtime").expect("temp dir");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    install_fixture(&workspace);
    let state_root = workspace.join(".automata/state");
    let runtime = Arc::new(PluginRuntime::load_with_options(
        &workspace,
        Some(&state_root),
        500,
        None,
    ));
    assert_eq!(status(&runtime, "fixture"), "running");
    assert!(
        runtime
            .surface_plugins(PluginTarget::Web)
            .iter()
            .any(|plugin| plugin.name == "fixture" && plugin.control.is_some())
    );

    let plugin_dir = workspace.join(".automata/plugins/fixture");
    fs::write(plugin_dir.join("behavior"), "hang").expect("hang");
    let caller = Arc::clone(&runtime);
    let hanging =
        std::thread::spawn(move || caller.call_tool("fixture", "echo", json!({"text": "slow"})));
    let started = Instant::now();
    let mut max_snapshot = Duration::ZERO;
    for _ in 0..8 {
        let read_start = Instant::now();
        let projection = runtime.projection_json();
        assert!(projection["plugins"].is_array());
        let plugins = runtime.surface_plugins(PluginTarget::Web);
        assert_ne!(
            plugins.as_slice(),
            &[] as &[automata_plugins::SurfacePlugin]
        );
        max_snapshot = max_snapshot.max(read_start.elapsed());
        std::thread::yield_now();
    }
    assert!(
        max_snapshot < Duration::from_millis(50),
        "cached render read blocked on hung plugin: {max_snapshot:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let timed_out = hanging
        .join()
        .expect("caller thread")
        .expect_err("hang timed out");
    assert!(matches!(timed_out, PluginError::Timeout(500)));
    assert_eq!(runtime.metrics().timeouts, 1);
    assert!(runtime.metrics().restarts >= 1);
    assert_eq!(status(&runtime, "fixture"), "running");
    let last_good = runtime
        .surface_plugins(PluginTarget::Web)
        .into_iter()
        .find(|plugin| plugin.name == "fixture")
        .and_then(|plugin| plugin.control);
    assert!(
        last_good.is_some(),
        "last-good control survives hang/restart"
    );

    fs::remove_file(plugin_dir.join("behavior")).expect("clear hang");
    runtime.reload();
    assert_eq!(status(&runtime, "fixture"), "running");
    fs::write(plugin_dir.join("behavior"), "malformed").expect("malformed");
    let bad = runtime
        .call_tool("fixture", "echo", json!({"text": "bad"}))
        .expect_err("malformed RPC fails");
    assert!(matches!(
        bad,
        PluginError::Protocol(_) | PluginError::Remote(_)
    ));
    assert!(
        runtime
            .surface_plugins(PluginTarget::Web)
            .iter()
            .any(|plugin| plugin.name == "fixture" && plugin.control.is_some())
    );
    fs::write(plugin_dir.join("behavior"), "reject").expect("reject");
    let pid = {
        let host = runtime.host_named("fixture").expect("host");
        let guard = host.lock().expect("host lock");
        guard.pid()
    };
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    let _ = runtime.call_tool("fixture", "echo", json!({"text": "killed"}));
    assert_eq!(status(&runtime, "fixture"), "failed");
    assert!(
        runtime
            .surface_plugins(PluginTarget::Web)
            .iter()
            .any(|plugin| plugin.name == "fixture" && plugin.control.is_some())
    );
    let encoded = serde_json::to_string(&runtime.projection_json()).expect("projection");
    assert!(encoded.len() <= automata_plugins::runtime::MAX_PROJECTION_BYTES);
}
