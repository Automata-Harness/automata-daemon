// SPDX-License-Identifier: MIT OR Apache-2.0
//! Notification settings, credential resolution, test delivery and audit CLI.
//!
//! Settings live in `<root>/.automata/state/notifications.toml` and are opt-in;
//! this CLI and the web backend share the same schema, state path, audit log
//! and SSRF-safe dispatcher from `automata-net::notify`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use automata_core::WORKSPACE_MARKER;
use automata_net::notify::{
    Dispatcher, EventKind, NotificationEvent, NotificationSettings, QuietHours, Severity,
    load_settings, now_ms, read_audit, save_settings,
};
use automata_secrets::{Broker, ProviderEntry, Secret};
use serde_json::{Value, json};

use crate::output;

/// Usage text for the notification verb.
pub const USAGE: &str = "\
usage: automata notify <verb> [options]

Manage opt-in notification channels, routing rules, quiet hours and delivery
audit. No channel is enabled until configured explicitly.

verbs:
  show                   print effective notification settings as JSON
  validate               parse and validate a settings TOML file
  set                    write a validated settings TOML file
  enable | disable       toggle the master opt-in switch
  quiet                  set global quiet hours (UTC) or clear them
  test                   send one synthetic event through matching rules
  audit                  print recent delivery audit entries

options:
  --root <dir>           workspace root (default: current directory)
  --file <path>          settings TOML file for validate/set
  --enabled <bool>       override enabled when calling set
  --start <hour>         quiet first hour 0..23 for quiet
  --end <hour>           quiet end hour 0..23 for quiet
  --clear                clear quiet hours (quiet)
  --event <kind>         permission_asked, question_asked, turn_done, turn_error,
                         notify_raised or test (default: test)
  --severity <level>     info, warn or error (default: info)
  --session <id>         session id attached to a test event
  --title <text>         test event title
  --summary <text>       test event summary (redacted before rendering)
  --deep-link <url>      explicit deep link for a test event
  --limit <n>            audit entries to print (default: 20)
  -h, --help             this text

Credentials are resolved from the credential broker by channel reference; no
secret value appears in settings, stdout, the request body or the audit log.
";

fn state_dir(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("state")
}

fn default_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn parse_flag_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn resolve_channel_credential(name: &str, env: Option<&str>) -> Result<Secret, String> {
    let mut entry = ProviderEntry::new(name);
    if let Some(env) = env {
        entry = entry.with_env(env);
    }
    Broker::new()
        .resolve(&entry)
        .map(|resolved| Secret::new(resolved.expose().to_owned()))
        .map_err(|error| error.code().to_owned())
}

fn print_json(value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("cannot encode output: {error}"))?;
    output::out(&text);
    Ok(())
}

fn parse_event(text: &str) -> Result<EventKind, String> {
    serde_json::from_value::<EventKind>(json!(text))
        .map_err(|_| format!("unknown event kind '{text}'"))
}

fn parse_severity(text: &str) -> Result<Severity, String> {
    serde_json::from_value::<Severity>(json!(text))
        .map_err(|_| format!("unknown severity '{text}' (use info, warn or error)"))
}

#[derive(Debug, Default)]
struct Options {
    root: Option<PathBuf>,
    file: Option<PathBuf>,
    enabled: Option<bool>,
    start: Option<u8>,
    end: Option<u8>,
    clear: bool,
    event: Option<String>,
    severity: Option<String>,
    session: Option<String>,
    title: Option<String>,
    summary: Option<String>,
    deep_link: Option<String>,
    limit: Option<usize>,
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "-h" | "--help" => return Err(String::from("__help__")),
            "--root" => {
                options.root = Some(PathBuf::from(parse_flag_value(args, &mut index, flag)?));
            }
            "--file" => {
                options.file = Some(PathBuf::from(parse_flag_value(args, &mut index, flag)?));
            }
            "--enabled" => {
                let value = parse_flag_value(args, &mut index, flag)?;
                options.enabled = Some(match value.as_str() {
                    "true" | "1" | "yes" => true,
                    "false" | "0" | "no" => false,
                    other => return Err(format!("--enabled expects true or false, not {other}")),
                });
            }
            "--start" => {
                let value = parse_flag_value(args, &mut index, flag)?;
                options.start = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid --start {value}"))?,
                );
            }
            "--end" => {
                let value = parse_flag_value(args, &mut index, flag)?;
                options.end = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid --end {value}"))?,
                );
            }
            "--clear" => options.clear = true,
            "--event" => options.event = Some(parse_flag_value(args, &mut index, flag)?),
            "--severity" => options.severity = Some(parse_flag_value(args, &mut index, flag)?),
            "--session" => options.session = Some(parse_flag_value(args, &mut index, flag)?),
            "--title" => options.title = Some(parse_flag_value(args, &mut index, flag)?),
            "--summary" => options.summary = Some(parse_flag_value(args, &mut index, flag)?),
            "--deep-link" => options.deep_link = Some(parse_flag_value(args, &mut index, flag)?),
            "--limit" => {
                let value = parse_flag_value(args, &mut index, flag)?;
                options.limit = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid --limit {value}"))?,
                );
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

fn load_file(path: &Path) -> Result<NotificationSettings, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    NotificationSettings::from_toml(&text).map_err(|error| error.to_string())
}

fn run_verb(verb: &str, args: &[String]) -> Result<(String, u8), String> {
    let options = parse_options(args)?;
    let root = options.root.clone().unwrap_or_else(default_root);
    let dir = state_dir(&root);
    match verb {
        "show" => {
            let settings = load_settings(&dir).map_err(|error| error.to_string())?;
            let value = serde_json::to_value(&settings).map_err(|error| error.to_string())?;
            print_json(&value)?;
            Ok((String::from("notify show: ok"), 0))
        }
        "validate" => {
            let file = options.file.as_deref().ok_or("--file <path> is required")?;
            let settings = load_file(file)?;
            settings.validate().map_err(|error| error.to_string())?;
            Ok((
                format!(
                    "notify validate: ok ({} channels, {} rules)",
                    settings.channels.len(),
                    settings.rules.len()
                ),
                0,
            ))
        }
        "set" => {
            let file = options.file.as_deref().ok_or("--file <path> is required")?;
            let mut settings = load_file(file)?;
            if let Some(enabled) = options.enabled {
                settings.enabled = enabled;
            }
            save_settings(&dir, &settings).map_err(|error| error.to_string())?;
            let value = serde_json::to_value(&settings).map_err(|error| error.to_string())?;
            print_json(&value)?;
            Ok((String::from("notify set: saved"), 0))
        }
        "enable" | "disable" => {
            let mut settings = load_settings(&dir).map_err(|error| error.to_string())?;
            settings.enabled = verb == "enable";
            save_settings(&dir, &settings).map_err(|error| error.to_string())?;
            Ok((format!("notify {verb}: enabled={}", settings.enabled), 0))
        }
        "quiet" => {
            let mut settings = load_settings(&dir).map_err(|error| error.to_string())?;
            if options.clear {
                settings.quiet_hours = None;
            } else {
                let start = options.start.ok_or("--start <hour> is required")?;
                let end = options.end.ok_or("--end <hour> is required")?;
                settings.quiet_hours = Some(QuietHours {
                    start_hour: start,
                    end_hour: end,
                });
            }
            save_settings(&dir, &settings).map_err(|error| error.to_string())?;
            Ok((String::from("notify quiet: saved"), 0))
        }
        "test" => {
            let settings = load_settings(&dir).map_err(|error| error.to_string())?;
            let dispatcher = Dispatcher::new(settings, &dir).map_err(|error| error.to_string())?;
            let kind = match options.event.as_deref() {
                Some(value) => parse_event(value)?,
                None => EventKind::Test,
            };
            let severity = match options.severity.as_deref() {
                Some(value) => parse_severity(value)?,
                None => Severity::Info,
            };
            let session = options
                .session
                .unwrap_or_else(|| String::from("test-session"));
            let deep_link = options
                .deep_link
                .unwrap_or_else(|| format!("http://127.0.0.1:8787/?session={session}"));
            let event = NotificationEvent::new(
                kind,
                severity,
                session,
                options
                    .title
                    .unwrap_or_else(|| String::from("Automata test notification")),
                options
                    .summary
                    .unwrap_or_else(|| String::from("synthetic notification test")),
                deep_link,
                now_ms(),
            );
            let report = dispatcher.dispatch(&event, &resolve_channel_credential);
            print_json(&serde_json::to_value(&report).map_err(|error| error.to_string())?)?;
            let delivered = report.enabled
                && !report.deliveries.is_empty()
                && report
                    .deliveries
                    .iter()
                    .all(|delivery| delivery.outcome == "delivered");
            let code = u8::from(!delivered);
            let message = if !report.enabled {
                String::from("notify test: notifications are disabled")
            } else if report.deliveries.is_empty() {
                String::from("notify test: no rule matched the event")
            } else if delivered {
                format!(
                    "notify test: delivered {} notification(s)",
                    report.deliveries.len()
                )
            } else {
                String::from("notify test: one or more deliveries were refused")
            };
            Ok((message, code))
        }
        "audit" => {
            let limit = options.limit.unwrap_or(20);
            let entries = read_audit(&dir, limit).map_err(|error| error.to_string())?;
            print_json(&serde_json::to_value(&entries).map_err(|error| error.to_string())?)?;
            Ok((format!("notify audit: {} entries", entries.len()), 0))
        }
        other => Err(format!("unknown notify verb {other}")),
    }
}

/// Run the notification subcommand.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let words: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    let Some(verb) = words.first() else {
        output::err(&format!("automata notify: a verb is required\n\n{USAGE}"));
        return ExitCode::from(2);
    };
    if verb == "-h" || verb == "--help" {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    match run_verb(verb, &words[1..]) {
        Ok((summary, code)) => {
            output::out(&summary);
            ExitCode::from(code)
        }
        Err(error) if error == "__help__" => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata notify {verb}: {error}\n\n{USAGE}"));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let path = PathBuf::from("/tmp/opencode").join(format!(
            "automata-notify-cli-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[test]
    fn set_quiet_toggle_and_disabled_test_share_the_workspace_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("settings")?;
        let root_text = root.display().to_string();
        let config = r#"
schema_version = 1
enabled = false

[channels.hook]
kind = "webhook"
url = "https://hooks.example.test/automata"

[[rules]]
id = "turn"
events = ["turn_done"]
channel = "hook"
"#;
        let file = root.join("notify.toml");
        fs::write(&file, config)?;
        let file_text = file.display().to_string();
        let (_, code) = run_verb("validate", &[String::from("--file"), file_text.clone()])?;
        assert_eq!(code, 0);
        let (_, code) = run_verb(
            "set",
            &[
                String::from("--root"),
                root_text.clone(),
                String::from("--file"),
                file_text,
                String::from("--enabled"),
                String::from("true"),
            ],
        )?;
        assert_eq!(code, 0);
        let dir = state_dir(&root);
        let loaded = load_settings(&dir)?;
        assert!(loaded.enabled);
        assert_eq!(loaded.rules.len(), 1);
        run_verb(
            "quiet",
            &[
                String::from("--root"),
                root_text.clone(),
                String::from("--start"),
                String::from("22"),
                String::from("--end"),
                String::from("6"),
            ],
        )?;
        assert_eq!(
            load_settings(&dir)?.quiet_hours,
            Some(QuietHours {
                start_hour: 22,
                end_hour: 6
            })
        );
        run_verb(
            "quiet",
            &[
                String::from("--root"),
                root_text.clone(),
                String::from("--clear"),
            ],
        )?;
        assert!(load_settings(&dir)?.quiet_hours.is_none());
        run_verb("disable", &[String::from("--root"), root_text.clone()])?;
        assert!(!load_settings(&dir)?.enabled);
        let (message, code) = run_verb("test", &[String::from("--root"), root_text])?;
        assert_eq!(code, 1);
        assert!(message.contains("disabled"), "{message}");
        let _ = fs::remove_dir_all(root);
        Ok(())
    }
}
