// SPDX-License-Identifier: MIT OR Apache-2.0
//! `replen automations`: manage durable automations from the CLI.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_plugins::automation::{
    Action, AttemptOutcome, Automation, AutomationContext, AutomationEngine, AutomationExecutor,
    CatchUpPolicy, Enablement, OccurrenceDecision, current_unix_ms,
};
use serde_json::{Value, json};

use crate::cli::output;

const OK: u8 = 0;
const REFUSED: u8 = 1;
const CANNOT_RUN: u8 = 2;

pub(crate) const USAGE: &str = "\
usage: replen automations <verb> [options]

verbs:
  list
  create <id> --name <name> --trigger <json> --action <json> [options]
  enable <id>
  disable <id>
  delete <id>
  run-now <id> [--now-ms N] [--budget-tokens N]
  tick [--now-ms N] [--budget-tokens N]
  fire-event <event-id> <topic> [--payload <json>] [--now-ms N]
  approve <occurrence> [--deny]
  pause | resume
  logs [id]

options:
  --root <dir>             workspace root (default: current directory)
  --json                   emit JSON
  --policy <json>          automation policy JSON
  --catch-up skip|run_once|all
  --enabled true|false
  --created-ms N
  -h, --help               this text

exit codes:
  0  success
  1  refused or not found
  2  usage error
";

struct Flags {
    root: PathBuf,
    help: bool,
    values: std::collections::BTreeMap<String, String>,
    bools: std::collections::BTreeSet<String>,
    positional: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Flags, String> {
    let mut flags = Flags {
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        help: false,
        values: std::collections::BTreeMap::new(),
        bools: std::collections::BTreeSet::new(),
        positional: Vec::new(),
    };
    let value_options = [
        "--root",
        "--name",
        "--trigger",
        "--action",
        "--policy",
        "--catch-up",
        "--enabled",
        "--created-ms",
        "--now-ms",
        "--budget-tokens",
        "--payload",
        "--occurrence",
    ];
    let bool_options = ["--json", "--deny"];
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if matches!(arg, "-h" | "--help") {
            flags.help = true;
        } else if bool_options.contains(&arg) {
            flags.bools.insert(arg.to_owned());
        } else if value_options.contains(&arg) {
            index += 1;
            let Some(value) = args.get(index) else {
                return Err(format!("{arg} needs a value"));
            };
            if arg == "--root" {
                flags.root = PathBuf::from(value);
            } else {
                flags.values.insert(arg.to_owned(), value.clone());
            }
        } else if arg.starts_with("--") {
            if let Some((key, value)) = arg.split_once('=') {
                if key == "--root" {
                    flags.root = PathBuf::from(value);
                } else if value_options.contains(&key) {
                    flags.values.insert(key.to_owned(), value.to_owned());
                } else if bool_options.contains(&key) {
                    flags.bools.insert(key.to_owned());
                } else {
                    return Err(format!("unknown option `{arg}`"));
                }
            } else {
                return Err(format!("unknown option `{arg}`"));
            }
        } else if arg.starts_with('-') {
            return Err(format!("unknown option `{arg}`"));
        } else {
            flags.positional.push(arg.to_owned());
        }
        index += 1;
    }
    Ok(flags)
}

fn state_root(root: &Path) -> PathBuf {
    root.join(".replen").join("state")
}

fn usage_error(message: &str) -> u8 {
    output::err(&format!("automations: {message}\n"));
    CANNOT_RUN
}

struct CliExecutor {
    root: PathBuf,
}

impl AutomationExecutor for CliExecutor {
    fn execute(
        &self,
        automation: &Automation,
        context: &AutomationContext,
    ) -> Result<AttemptOutcome, String> {
        let tokens_used = automation.policy.max_tokens_per_run;
        match &automation.action {
            Action::HostEffect { effect } => Ok(AttemptOutcome {
                output: json!({"effect": effect, "occurrence": context.occurrence_id}),
                tokens_used,
            }),
            Action::PluginCommand {
                id,
                context: command_context,
            } => {
                let runtime = replen_base::replen_plugins::PluginRuntime::load(&self.root);
                let (plugin, effects) = runtime
                    .invoke_command_any(
                        replen_base::replen_core::Surface::Web,
                        id,
                        command_context.clone(),
                    )
                    .map_err(|error| error.to_string())?;
                Ok(AttemptOutcome {
                    output: json!({
                      "plugin": plugin,
                      "command": id,
                      "effects": effects,
                      "occurrence": context.occurrence_id,
                    }),
                    tokens_used,
                })
            }
            Action::PluginAction {
                id,
                context: action_context,
            } => {
                let runtime = replen_base::replen_plugins::PluginRuntime::load(&self.root);
                let (plugin, effects) = runtime
                    .invoke_keybinding_any(
                        replen_base::replen_core::Surface::Web,
                        id,
                        action_context.clone(),
                    )
                    .map_err(|error| error.to_string())?;
                Ok(AttemptOutcome {
                    output: json!({
                      "plugin": plugin,
                      "action": id,
                      "effects": effects,
                      "occurrence": context.occurrence_id,
                    }),
                    tokens_used,
                })
            }
            Action::Prompt { .. } => Err(String::from(
                "prompt automation actions require a running daemon; use the web automation_run_now action",
            )),
        }
    }
}

fn parse_now(flags: &Flags) -> u64 {
    flags
        .values
        .get("--now-ms")
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(current_unix_ms)
}

fn parse_budget(flags: &Flags) -> Option<u64> {
    flags
        .values
        .get("--budget-tokens")
        .and_then(|value| value.parse().ok())
}

fn print_snapshot(
    snapshot: &Value,
    json_output: output::OutputFormat,
    id_filter: Option<&str>,
) -> u8 {
    if json_output == output::OutputFormat::Json {
        output::out(&format!("{snapshot}\n"));
        return OK;
    }
    let automations = snapshot["automations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for item in automations {
        let id = item["id"].as_str().unwrap_or("");
        if id_filter.is_some_and(|filter| filter != id) {
            continue;
        }
        let enabled = if item["enabled"].as_bool().unwrap_or(false) {
            "enabled"
        } else {
            "disabled"
        };
        let next = item["next_run_ms"]
            .as_u64()
            .map_or_else(|| String::from("-"), |ms| ms.to_string());
        let last = item["last_run"]["status"].as_str().unwrap_or("-");
        output::out(&format!(
            "{id} {enabled} next={next} last={last} name={}\n",
            item["name"].as_str().unwrap_or("")
        ));
    }
    let runs = snapshot["runs"].as_array().cloned().unwrap_or_default();
    for run in runs {
        let automation_id = run["automation_id"].as_str().unwrap_or("");
        if id_filter.is_some_and(|filter| filter != automation_id) {
            continue;
        }
        output::out(&format!(
            "run {} automation={} status={} attempts={} scheduled_ms={}\n",
            run["id"].as_str().unwrap_or(""),
            automation_id,
            run["status"].as_str().unwrap_or(""),
            run["attempts"].as_u64().unwrap_or(0),
            run["scheduled_ms"].as_u64().unwrap_or(0)
        ));
    }
    OK
}

fn run_command(args: &[String]) -> u8 {
    let Some(verb) = args.first() else {
        return usage_error("a verb is required");
    };
    if matches!(verb.as_str(), "-h" | "--help") {
        output::out(USAGE);
        return OK;
    }
    let flags = match parse_args(&args[1..]) {
        Ok(flags) => flags,
        Err(error) => return usage_error(&error),
    };
    if flags.help {
        output::out(USAGE);
        return OK;
    }
    if flags.positional.is_empty()
        && !matches!(verb.as_str(), "list" | "tick" | "pause" | "resume" | "logs")
    {
        return usage_error("a positional id/occurrence is required");
    }
    let mut engine = AutomationEngine::open_or_recover(&state_root(&flags.root));
    let executor = CliExecutor {
        root: flags.root.clone(),
    };
    let now = parse_now(&flags);
    let budget = parse_budget(&flags);
    let json_output = if flags.bools.contains("--json") {
        output::OutputFormat::Json
    } else {
        output::OutputFormat::Text
    };
    let result = dispatch_verb(&mut engine, &flags, verb, now, &executor, budget);
    match result {
        Ok(value) => {
            if matches!(verb.as_str(), "list" | "logs") {
                let filter = if verb == "logs" {
                    flags.positional.first().map(String::as_str)
                } else {
                    None
                };
                print_snapshot(&value, json_output, filter)
            } else {
                output::out(&format!("{value}\n"));
                OK
            }
        }
        Err(error) => {
            output::err(&format!("automations: {error}\n"));
            REFUSED
        }
    }
}

fn dispatch_verb(
    engine: &mut AutomationEngine,
    flags: &Flags,
    verb: &str,
    now: u64,
    executor: &CliExecutor,
    budget: Option<u64>,
) -> Result<Value, replen_base::replen_plugins::automation::AutomationError> {
    match verb {
        "list" | "logs" => Ok(engine.snapshot_json(now)),
        "create" => {
            let item = build_automation(flags, now)?;
            engine.upsert(item).map(|item| json!({"automation": item}))
        }
        "enable" => engine
            .set_enabled(&flags.positional[0], Enablement::Enabled)
            .map(|item| json!({"automation": item})),
        "disable" => engine
            .set_enabled(&flags.positional[0], Enablement::Disabled)
            .map(|item| json!({"automation": item})),
        "delete" => engine
            .remove(&flags.positional[0])
            .map(|removed| json!({"removed": removed})),
        "run-now" => engine
            .run_now(&flags.positional[0], now, executor, budget)
            .map(|report| json!({"report": report})),
        "tick" => engine
            .tick(now, executor, budget)
            .map(|report| json!({"report": report})),
        "fire-event" => {
            if flags.positional.len() < 2 {
                return Err(
                    replen_base::replen_plugins::automation::AutomationError::Invalid(
                        String::from("fire-event needs event id and topic"),
                    ),
                );
            }
            let payload: Value = match flags.values.get("--payload") {
                Some(raw) => serde_json::from_str(raw).map_err(|error| {
                    replen_base::replen_plugins::automation::AutomationError::Invalid(
                        error.to_string(),
                    )
                })?,
                None => json!({}),
            };
            engine
                .fire_event(
                    &flags.positional[0],
                    &flags.positional[1],
                    payload,
                    now,
                    executor,
                    budget,
                )
                .map(|report| json!({"report": report}))
        }
        "approve" => {
            let occurrence = flags.positional[0].clone();
            let decision = if flags.bools.contains("--deny") {
                OccurrenceDecision::Deny
            } else {
                OccurrenceDecision::Approve
            };
            engine
                .approve_occurrence(&occurrence, decision)
                .map(|occurrence| json!({"occurrence": occurrence}))
        }
        "pause" => engine.pause().map(|()| json!({"paused": true})),
        "resume" => engine.resume().map(|()| json!({"paused": false})),
        other => Err(
            replen_base::replen_plugins::automation::AutomationError::Invalid(format!(
                "unknown verb `{other}`"
            )),
        ),
    }
}

fn build_automation(
    flags: &Flags,
    now: u64,
) -> Result<Automation, replen_base::replen_plugins::automation::AutomationError> {
    let id = flags.positional[0].clone();
    let trigger_raw = flags
        .values
        .get("--trigger")
        .cloned()
        .unwrap_or_else(|| String::from("{\"type\":\"manual\"}"));
    let action_raw = flags.values.get("--action").cloned().unwrap_or_default();
    let trigger: replen_base::replen_plugins::automation::Trigger =
        serde_json::from_str(&trigger_raw).map_err(|error| {
            replen_base::replen_plugins::automation::AutomationError::Invalid(error.to_string())
        })?;
    let action: Action = serde_json::from_str(&action_raw).map_err(|error| {
        replen_base::replen_plugins::automation::AutomationError::Invalid(error.to_string())
    })?;
    let policy: replen_base::replen_plugins::automation::AutomationPolicy =
        match flags.values.get("--policy") {
            Some(raw) => serde_json::from_str(raw).map_err(|error| {
                replen_base::replen_plugins::automation::AutomationError::Invalid(error.to_string())
            })?,
            None => replen_base::replen_plugins::automation::AutomationPolicy::default(),
        };
    let catch_up = match flags.values.get("--catch-up").map(String::as_str) {
        None | Some("skip") => CatchUpPolicy::Skip,
        Some("run_once") => CatchUpPolicy::RunOnce,
        Some("all") => CatchUpPolicy::All,
        Some(other) => {
            return Err(
                replen_base::replen_plugins::automation::AutomationError::Invalid(format!(
                    "unknown catch-up `{other}`"
                )),
            );
        }
    };
    let enabled = flags
        .values
        .get("--enabled")
        .is_none_or(|value| value != "false");
    let created_ms = flags
        .values
        .get("--created-ms")
        .and_then(|value| value.parse().ok())
        .unwrap_or(now);
    let item = Automation {
        id: id.clone(),
        name: flags
            .values
            .get("--name")
            .cloned()
            .unwrap_or_else(|| id.clone()),
        description: String::new(),
        enabled,
        trigger,
        conditions: Vec::new(),
        action,
        policy,
        catch_up,
        created_ms,
        updated_ms: now,
    };
    Ok(item)
}

/// Main entry point for `replen automations`.
pub fn main(args: &[String]) -> ExitCode {
    ExitCode::from(run_command(args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_manages_lifecycle_and_logs() -> Result<(), Box<dyn std::error::Error>> {
        let dir = replen_base::replen_testkit::TempDir::new("automations-cli")?;
        let root = dir.path().to_string_lossy().to_string();
        let action =
            json!({"type":"host_effect","effect":{"type":"notify","text":"cli"}}).to_string();
        assert_eq!(
            run_command(&[
                "create".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--name".to_owned(),
                "CLI automation".to_owned(),
                "--trigger".to_owned(),
                "{\"type\":\"manual\"}".to_owned(),
                "--action".to_owned(),
                action.clone(),
                "--created-ms".to_owned(),
                "1000".to_owned(),
                "--json".to_owned(),
            ]),
            OK
        );
        assert_eq!(
            run_command(&[
                "disable".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--json".to_owned()
            ]),
            OK
        );
        assert_eq!(
            run_command(&[
                "run-now".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--now-ms".to_owned(),
                "2000".to_owned()
            ]),
            REFUSED
        );
        assert_eq!(
            run_command(&[
                "enable".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--json".to_owned()
            ]),
            OK
        );
        assert_eq!(
            run_command(&[
                "run-now".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--now-ms".to_owned(),
                "2000".to_owned(),
                "--json".to_owned()
            ]),
            OK
        );
        assert_eq!(
            run_command(&[
                "logs".to_owned(),
                "cli-auto".to_owned(),
                "--root".to_owned(),
                root.clone(),
                "--json".to_owned()
            ]),
            OK
        );
        let state =
            std::fs::read_to_string(state_root(Path::new(&root)).join("automations/state.json"))?;
        assert!(state.contains("\"status\": \"succeeded\""), "{state}");
        assert_eq!(
            run_command(&[
                "create".to_owned(),
                "bad".to_owned(),
                "--root".to_owned(),
                root,
                "--trigger".to_owned(),
                "{\"type\":\"interval\",\"seconds\":1}".to_owned(),
                "--action".to_owned(),
                action
            ]),
            REFUSED
        );
        Ok(())
    }
}
