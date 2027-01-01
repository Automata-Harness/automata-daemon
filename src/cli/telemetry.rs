// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opt-in telemetry status, tamper-evident audit export and redaction probes.
//!
//! Telemetry export is off by default. `audit-export` folds a session event log
//! into allowlisted, redacted audit records with a BLAKE3 hash chain, optional
//! SIEM field shape, checksum sidecar and retention metadata; prompts, model
//! text, tool arguments, secret-shaped strings and credential values never
//! enter the output.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_proto::serde_json::{self, Value, json};
use replen_base::replen_store::Store;

use crate::cli::output;
use crate::cli::replay::{check_session_name, log_path};
use crate::cli::session::session_component;

/// Usage text for `replen telemetry`.
pub const USAGE: &str = "\
usage: replen telemetry <verb> [options]

Opt-in telemetry is off by default. Audit export is local and redacted.

verbs:
  status                                 show opt-in configuration (no secrets)
  audit-export --session <id> --out <f>  write redacted hash-chained audit JSONL
    [--root <dir>] [--format jsonl|siem] [--retention-days <n>]
  -h, --help                             this text

environment:
  REPLEN_TELEMETRY=off|otlp-http       default off
  REPLEN_TELEMETRY_ENDPOINT=<url>      OTLP/HTTP collector endpoint
  REPLEN_TELEMETRY_RETENTION_DAYS=<n>  retention hint (default 30)

exit codes:
  0  success
  1  refusal (malformed log, redaction failure)
  2  usage or I/O error
";

const SAFE_FIELDS: &[&str] = &[
    "session",
    "run",
    "model",
    "provider",
    "tool",
    "kind",
    "code",
    "ok",
    "allowed",
    "decision",
    "source",
    "status",
    "reason",
    "weighted_tokens",
    "input_tokens",
    "output_tokens",
    "cache_read",
    "cache_write",
    "turn",
];

fn env_flag(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn telemetry_config() -> Value {
    let mode = env_flag("REPLEN_TELEMETRY").unwrap_or_else(|| String::from("off"));
    let enabled = mode == "otlp-http";
    let endpoint = env_flag("REPLEN_TELEMETRY_ENDPOINT");
    let retention = env_flag("REPLEN_TELEMETRY_RETENTION_DAYS")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30);
    json!({
        "mode": mode,
        "enabled": enabled,
        "endpoint_configured": endpoint.is_some(),
        "endpoint": endpoint,
        "retention_days": retention,
        "prompts_included": false,
        "secrets_included": false,
        "local_audit_export": true,
    })
}

fn clean_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => {
            let clean: String = text
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .take(512)
                .collect();
            let redacted = replen_base::replen_secrets::redact(&clean);
            if contains_secret(&redacted) {
                Some(Value::String(String::from("[REDACTED]")))
            } else {
                Some(Value::String(redacted))
            }
        }
        Value::Number(number) => Some(Value::Number(number.clone())),
        Value::Bool(flag) => Some(Value::Bool(*flag)),
        _ => None,
    }
}

fn contains_secret(text: &str) -> bool {
    ["sk-", "atm_", "pair_", "ghp_", "Bearer ", "Basic "]
        .iter()
        .any(|prefix| text.contains(prefix))
}

/// The audit export encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuditFormat {
    /// One JSON object per line.
    Jsonl,
    /// SIEM-shaped records.
    Siem,
}

fn audit_record(seq: u64, event: &replen_base::replen_events::Event, format: AuditFormat) -> Value {
    let body = serde_json::from_str::<Value>(&event.payload.body()).unwrap_or(Value::Null);
    let mut fields = serde_json::Map::new();
    if let Some(object) = body.as_object() {
        for key in SAFE_FIELDS {
            if let Some(value) = object.get(*key)
                && let Some(clean) = clean_value(value)
            {
                fields.insert((*key).to_owned(), clean);
            }
        }
    }
    let kind = event.payload.kind();
    if format == AuditFormat::Siem {
        json!({
            "@timestamp": event.ts.millis(),
            "event": {"dataset": "replen.audit", "kind": kind},
            "seq": seq,
            "actor": event.actor.as_wire(),
            "telemetry_schema": "replen.telemetry.audit.v1",
            "fields": fields,
        })
    } else {
        json!({
            "schema": "replen.audit.v1",
            "seq": seq,
            "ts_ms": event.ts.millis(),
            "actor": event.actor.as_wire(),
            "kind": kind,
            "fields": fields,
        })
    }
}

fn write_private(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }
}

fn export_audit(
    root: &Path,
    session: &str,
    out: &Path,
    format: AuditFormat,
    retention_days: u32,
) -> Result<Value, String> {
    check_session_name(session)?;
    let component = session_component(session);
    let path = log_path(root, &component);
    if !path.is_file() {
        return Err(format!("no session `{session}` in {}", root.display()));
    }
    let scratch = root.join(WORKSPACE_MARKER).join("sessions");
    let store = Store::open_verified_read_only(&path, &scratch)
        .map_err(|error| format!("cannot open session log: {error}"))?;
    let events = store
        .read_all()
        .map_err(|error| format!("cannot read session log: {error}"))?;
    let _ = store.close();
    let mut lines = String::new();
    let mut previous = String::from("genesis");
    let mut count = 0u64;
    for event in events {
        let mut record = audit_record(event.seq.get(), &event, format);
        record["prev_hash"] = json!(previous);
        let canonical = serde_json::to_string(&record).map_err(|error| error.to_string())?;
        let hash = blake3::hash(canonical.as_bytes()).to_hex().to_string();
        record["hash"] = json!(hash);
        let rendered = serde_json::to_string(&record).map_err(|error| error.to_string())?;
        if contains_secret(&rendered) {
            return Err(String::from("audit record redaction probe failed"));
        }
        lines.push_str(&rendered);
        lines.push('\n');
        previous = hash;
        count = count.saturating_add(1);
    }
    write_private(out, &lines)?;
    let checksum = blake3::hash(lines.as_bytes()).to_hex().to_string();
    let checksum_path = PathBuf::from(format!("{}.sha256", out.display()));
    write_private(&checksum_path, &format!("{checksum}  {}\n", out.display()))?;
    let retention_path = PathBuf::from(format!("{}.retention.json", out.display()));
    let retention = json!({
        "retention_days": retention_days,
        "format": if format == AuditFormat::Siem { "siem" } else { "jsonl" },
        "schema": "replen.audit.v1",
        "hash_chain": "blake3",
        "checkpoints": count,
    });
    write_private(
        &retention_path,
        &serde_json::to_string_pretty(&retention).unwrap_or_default(),
    )?;
    Ok(json!({
        "session": session,
        "records": count,
        "out": out.display().to_string(),
        "checksum": checksum,
        "checksum_path": checksum_path.display().to_string(),
        "retention_path": retention_path.display().to_string(),
        "final_hash": previous,
    }))
}

fn parse_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn main_audit(args: &[String]) -> Result<Value, (String, u8)> {
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut session = None;
    let mut out = None;
    let mut siem = false;
    let mut retention_days = 30u32;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "--root" => {
                root = PathBuf::from(parse_value(args, &mut index, flag).map_err(|e| (e, 2))?);
            }
            "--session" => session = Some(parse_value(args, &mut index, flag).map_err(|e| (e, 2))?),
            "--out" => {
                out = Some(PathBuf::from(
                    parse_value(args, &mut index, flag).map_err(|e| (e, 2))?,
                ));
            }
            "--format" => {
                let value = parse_value(args, &mut index, flag).map_err(|e| (e, 2))?;
                siem = match value.as_str() {
                    "jsonl" => false,
                    "siem" => true,
                    other => return Err((format!("unknown format {other}"), 2)),
                };
            }
            "--retention-days" => {
                let value = parse_value(args, &mut index, flag).map_err(|e| (e, 2))?;
                retention_days = value
                    .parse()
                    .map_err(|_| (format!("invalid retention {value}"), 2))?;
            }
            other => return Err((format!("unknown option {other}"), 2)),
        }
        index += 1;
    }
    let session = session.ok_or_else(|| (String::from("--session <id> is required"), 2))?;
    let out = out.ok_or_else(|| (String::from("--out <file> is required"), 2))?;
    let format = if siem {
        AuditFormat::Siem
    } else {
        AuditFormat::Jsonl
    };
    export_audit(&root, &session, &out, format, retention_days).map_err(|error| (error, 1))
}

/// Run the telemetry subcommand.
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
        output::err(&format!("replen telemetry: a verb is required\n\n{USAGE}"));
        return ExitCode::from(2);
    };
    if verb == "-h" || verb == "--help" {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    match verb.as_str() {
        "status" => {
            output::out(&serde_json::to_string_pretty(&telemetry_config()).unwrap_or_default());
            ExitCode::SUCCESS
        }
        "audit-export" => match main_audit(&words[1..]) {
            Ok(value) => {
                output::out(&serde_json::to_string_pretty(&value).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err((error, code)) => {
                output::err(&format!("replen telemetry audit-export: {error}\n"));
                ExitCode::from(code)
            }
        },
        other => {
            output::err(&format!(
                "replen telemetry: unknown verb {other}\n\n{USAGE}"
            ));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replen_base::replen_events::{Actor, EventDraft, Payload, Timestamp};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let root = PathBuf::from("/tmp/opencode").join(format!(
            "replen-telemetry-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root)?;
        Ok(root)
    }

    #[test]
    fn audit_export_is_redacted_hash_chained_and_mode_0600()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("audit")?;
        let session = "sess_0000000000000000000000000d";
        let directory = root.join(WORKSPACE_MARKER).join("sessions").join(session);
        std::fs::create_dir_all(&directory)?;
        let mut store = Store::open(directory.join("events.sqlite"))?;
        let id = replen_base::replen_core::SessionId::parse(session)?;
        let run = replen_base::replen_core::RunId::generate();
        let created = EventDraft::new(
            Timestamp::from_millis(1_700_000_000_000),
            Actor::User,
            Payload::SessionCreated {
                session: id,
                title: String::from("secret sk-canary-1111111111111111"),
            },
        );
        let first = store.append(&created)?;
        let prompt = EventDraft::new(
            Timestamp::from_millis(1_700_000_001_000),
            Actor::User,
            Payload::PromptSubmitted {
                session: id,
                run,
                text: String::from("private prompt sk-canary-2222222222222222"),
            },
        )
        .caused_by(first.seq);
        let second = store.append(&prompt)?;
        let started = EventDraft::new(
            Timestamp::from_millis(1_700_000_002_000),
            Actor::Tool {
                tool: String::from("repl"),
            },
            Payload::ToolCallStarted {
                run,
                tool: String::from("repl"),
                arguments: String::from("secret args"),
            },
        )
        .caused_by(second.seq);
        let _ = store.append(&started)?;
        store.close()?;
        let out = root.join("audit.jsonl");
        let report = export_audit(&root, session, &out, AuditFormat::Jsonl, 15)?;
        assert_eq!(report["records"], 3);
        let text = std::fs::read_to_string(&out)?;
        assert!(!text.contains("canary"), "{text}");
        assert!(!text.contains("private prompt"), "{text}");
        assert!(!text.contains("secret args"), "{text}");
        let mut previous = String::from("genesis");
        for line in text.lines() {
            let mut value: Value = serde_json::from_str(line)?;
            assert_eq!(value["prev_hash"], previous);
            let original = value.clone();
            let hash = value["hash"].as_str().ok_or("hash")?.to_owned();
            value.as_object_mut().ok_or("object")?.remove("hash");
            let canonical = serde_json::to_string(&value)?;
            assert_eq!(
                hash,
                blake3::hash(canonical.as_bytes()).to_hex().to_string()
            );
            let _ = original;
            previous = hash;
        }
        assert_eq!(report["final_hash"], previous);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&out)?.permissions().mode() & 0o777, 0o600);
        }
        let siem_out = root.join("siem.jsonl");
        export_audit(&root, session, &siem_out, AuditFormat::Siem, 7)?;
        let siem = std::fs::read_to_string(&siem_out)?;
        assert!(
            siem.contains("\"event\":{\"dataset\":\"replen.audit\""),
            "{siem}"
        );
        assert!(!siem.contains("canary"));
        let _ = std::fs::remove_dir_all(root);
        Ok(())
    }
}
