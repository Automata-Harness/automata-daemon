// SPDX-License-Identifier: MIT OR Apache-2.0
//! Session export, import and inspection with redacted archive envelopes.
//!
//! Exports read one session's durable event log read-only and its attachment
//! descriptors, redact secrets by default, seal a BLAKE3 integrity digest,
//! optionally sign with an Ed25519 seed file and optionally encrypt with a
//! passphrase file. Imports verify the envelope before creating a new session
//! directory under the workspace sessions root; an existing target is refused.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_events::{Actor, EventDraft, Payload, Seq, Timestamp};
use replen_base::replen_proto::archive::{
    ArchiveAttachment, ArchiveEvent, ArchiveFile, ArchiveMemoryEntry, RedactionPolicy,
    RedactionReport, SessionArchive,
};
use replen_base::replen_proto::serde_json::{self, Value, json};
use replen_base::replen_session::memory::{MemoryEntry, MemoryProvenance, MemoryScope};
use replen_base::replen_store::Store;

use crate::cli::output;
use crate::cli::replay::{check_session_name, log_path};
use crate::cli::session::session_component;
use crate::cli::session_memory::MemoryService;

/// Usage text for the session archive verb.
pub const USAGE: &str = "\
usage: replen session <export|import|inspect> [options]

Manage versioned, redacted session archives. Export reads the session event
log read-only; import writes a new session directory atomically.

export:
  --session <id>          session to export (required)
  --out <file>            archive file to write (default: stdout)
  --root <dir>            workspace root (default: current directory)
  --attachments           include attachment bytes (metadata is always kept)
  --no-redact             disable secret redaction (not recommended)
  --passphrase-file <p>   encrypt the archive with a passphrase read from file
  --sign-key-file <p>     sign with a 64-hex Ed25519 seed read from file
  -h, --help              this text

import:
  --in <file>             archive file to read (required)
  --root <dir>            workspace root (default: current directory)
  --passphrase-file <p>   passphrase file for an encrypted archive
  --public-key-file <p>   require the archive signature to match this base64 key
  -h, --help              this text

inspect:
  --in <file>             archive file to read (required)
  --passphrase-file <p>   passphrase file for an encrypted archive
  --public-key-file <p>   require the archive signature to match this base64 key
  -h, --help              this text

exit codes:
  0  success
  1  a refusal (integrity, passphrase, signature, existing target)
  2  usage or I/O error before the archive could be checked
";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportArgs {
    session: String,
    root: PathBuf,
    out: Option<PathBuf>,
    attachments: bool,
    redact: bool,
    passphrase_file: Option<PathBuf>,
    sign_key_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportArgs {
    input: PathBuf,
    root: PathBuf,
    passphrase_file: Option<PathBuf>,
    public_key_file: Option<PathBuf>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn sessions_root(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("sessions")
}

fn read_secret_file(path: &Path, label: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {label} file {}: {error}", path.display()))?;
    Ok(text.trim().to_owned())
}

fn parse_hex_seed(text: &str) -> Result<[u8; 32], String> {
    let bytes = text.trim().as_bytes();
    if bytes.len() != 64 {
        return Err(String::from(
            "sign key file must contain a 64-character hexadecimal Ed25519 seed",
        ));
    }
    let mut seed = [0u8; 32];
    for index in 0..32 {
        let pair = std::str::from_utf8(&bytes[index * 2..index * 2 + 2])
            .map_err(|_| String::from("sign key is not ASCII"))?;
        seed[index] = u8::from_str_radix(pair, 16)
            .map_err(|_| String::from("sign key is not hexadecimal"))?;
    }
    Ok(seed)
}

fn read_attachments(
    root: &Path,
    session: &str,
    policy: &RedactionPolicy,
    report: &mut RedactionReport,
) -> Result<Vec<ArchiveAttachment>, String> {
    let directory = sessions_root(root).join(session).join("attachments");
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "cannot read attachment directory {}: {error}",
                directory.display()
            ));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("attachment entry: {error}"))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    paths.sort();
    let mut attachments = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{} has no attachment id", path.display()))?
            .to_owned();
        let data_base64 = if policy.include_attachments {
            let blob = directory.join(format!("{id}.blob"));
            let bytes = std::fs::read(&blob).map_err(|error| {
                format!("cannot read attachment blob {}: {error}", blob.display())
            })?;
            let digest = blake3::hash(&bytes).to_hex().to_string();
            if digest != id {
                return Err(format!("attachment {id} digest mismatch in store"));
            }
            Some(B64.encode(bytes))
        } else {
            report.omitted_attachments = report.omitted_attachments.saturating_add(1);
            None
        };
        attachments.push(ArchiveAttachment {
            id,
            name: value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("attachment")
                .to_owned(),
            mime: value
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned(),
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("file")
                .to_owned(),
            bytes: value.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            width: value
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            height: value
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            duration_ms: value.get("duration_ms").and_then(Value::as_u64),
            created_at_ms: value
                .get("created_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            data_base64,
        });
    }
    Ok(attachments)
}

/// Build a sealed archive for one session in a workspace.
///
/// # Errors
///
/// Returns a message when the session is absent, unreadable, or an attachment
/// fails verification.
pub fn build_archive(
    root: &Path,
    session_name: &str,
    policy: RedactionPolicy,
    exported_at_ms: i64,
) -> Result<SessionArchive, String> {
    check_session_name(session_name)?;
    let session = session_component(session_name);
    let path = log_path(root, &session);
    if !path.is_file() {
        return Err(format!(
            "no session {session} in {}: {} is missing",
            root.display(),
            path.display()
        ));
    }
    let scratch = sessions_root(root);
    let store = Store::open_verified_read_only(&path, &scratch)
        .map_err(|error| format!("cannot open session log {}: {error}", path.display()))?;
    let events = store
        .read_all()
        .map_err(|error| format!("cannot read session log {}: {error}", path.display()))?;
    let _ = store.close();
    let mut report = RedactionReport::default();
    let mut archived_events = Vec::with_capacity(events.len());
    let mut title = String::from("Untitled session");
    for event in events {
        if let Payload::SessionCreated { title: given, .. } = &event.payload {
            title.clone_from(given);
        }
        let raw_body = event.payload.body();
        let mut event_report = RedactionReport::default();
        let body = replen_base::replen_proto::archive::redact_event_body(
            &raw_body,
            &policy,
            &mut event_report,
        );
        report.redacted_fields = report
            .redacted_fields
            .saturating_add(event_report.redacted_fields);
        archived_events.push(ArchiveEvent {
            seq: event.seq.get(),
            ts_ms: event.ts.millis(),
            actor: event.actor.as_wire(),
            kind: event.payload.kind().to_owned(),
            body,
        });
    }
    let attachments = read_attachments(root, &session, &policy, &mut report)?;
    let memory = archive_memory(root, &session, session_name, &policy, &mut report)?;
    let mut archive = SessionArchive::new(
        session,
        title,
        exported_at_ms,
        policy,
        archived_events,
        attachments,
        report,
    )
    .with_memory(memory);
    archive.seal().map_err(|error| error.to_string())?;
    Ok(archive)
}

/// Collect the session and workspace memory entries that belong in an archive.
fn archive_memory(
    root: &Path,
    session: &str,
    session_name: &str,
    policy: &RedactionPolicy,
    report: &mut RedactionReport,
) -> Result<Vec<ArchiveMemoryEntry>, String> {
    let memory_state = MemoryService::new(root)
        .load()
        .map_err(|error| format!("cannot read memory state: {error}"))?;
    let workspace_label = root.display().to_string();
    let mut memory = Vec::new();
    for entry in memory_state.store.entries() {
        let scope = match entry.scope {
            MemoryScope::Session => "session",
            MemoryScope::Workspace => "workspace",
            MemoryScope::Global => continue,
        };
        let in_scope = match entry.scope {
            MemoryScope::Session => {
                entry.workspace.as_deref() == Some(workspace_label.as_str())
                    && (entry.session_id.as_deref() == Some(session_name)
                        || entry.session_id.as_deref() == Some(session))
            }
            MemoryScope::Workspace => entry.workspace.as_deref() == Some(workspace_label.as_str()),
            MemoryScope::Global => false,
        };
        if !in_scope {
            continue;
        }
        let mut text = entry.text.clone();
        let mut redacted = entry.redacted;
        if policy.redact_secrets {
            let mut value = json!({"text": text});
            let changed = replen_base::replen_proto::archive::redact_value(&mut value, policy);
            if changed > 0 {
                report.redacted_fields = report.redacted_fields.saturating_add(changed);
                redacted = true;
            }
            text = String::from(value["text"].as_str().unwrap_or(""));
        }
        memory.push(ArchiveMemoryEntry {
            id: entry.id.clone(),
            scope: scope.to_owned(),
            workspace: entry.workspace.clone(),
            session_id: entry.session_id.clone(),
            text,
            tags: entry.tags.clone(),
            provenance_session: entry.provenance.session_id.clone(),
            provenance_seq: entry.provenance.seq,
            created_at_ms: entry.provenance.created_at_ms,
            confidence: entry.provenance.confidence,
            redacted,
        });
    }
    Ok(memory)
}

/// Summary of an imported session archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSummary {
    /// Imported session id.
    pub session: String,
    /// Number of events written.
    pub events: u64,
    /// Number of attachment blobs written.
    pub attachments: u64,
    /// Number of metadata-only attachments skipped.
    pub skipped_attachments: u64,
    /// Number of scoped memory entries imported.
    pub memory_imported: u64,
    /// Number of scoped memory entries skipped (disabled/policy scope).
    pub memory_skipped: u64,
}

/// Import one archive into a fresh session directory under the workspace.
///
/// # Errors
///
/// Returns a message when validation fails, the target exists, an event does
/// not decode, or an attachment digest does not match.
pub fn import_archive(root: &Path, archive: &SessionArchive) -> Result<ImportSummary, String> {
    archive.check_schema().map_err(|error| error.to_string())?;
    check_session_name(&archive.session.id)?;
    let session = session_component(&archive.session.id);
    let sessions = sessions_root(root);
    let target = sessions.join(&session);
    if target.exists() {
        return Err(format!(
            "session archive target exists: {}",
            target.display()
        ));
    }
    std::fs::create_dir_all(&sessions)
        .map_err(|error| format!("cannot create {}: {error}", sessions.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp = sessions.join(format!(".import-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&temp)
        .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
    let result = (|| -> Result<ImportSummary, String> {
        let events = write_imported_events(&temp.join("events.sqlite"), &archive.events)?;
        let mut attachments = 0u64;
        let mut skipped_attachments = 0u64;
        if !archive.attachments.is_empty() {
            let directory = temp.join("attachments");
            std::fs::create_dir_all(&directory)
                .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
            for attachment in &archive.attachments {
                let Some(encoded) = &attachment.data_base64 else {
                    skipped_attachments = skipped_attachments.saturating_add(1);
                    continue;
                };
                write_imported_attachment(&directory, attachment, encoded)?;
                attachments = attachments.saturating_add(1);
            }
        }
        Ok(ImportSummary {
            session: session.clone(),
            events,
            attachments,
            skipped_attachments,
            memory_imported: 0,
            memory_skipped: 0,
        })
    })();
    match result {
        Ok(mut summary) => {
            std::fs::rename(&temp, &target)
                .map_err(|error| format!("cannot install imported session: {error}"))?;
            import_archive_memory(root, archive, &mut summary)?;
            Ok(summary)
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&temp);
            Err(error)
        }
    }
}

fn write_imported_events(log_path: &Path, events: &[ArchiveEvent]) -> Result<u64, String> {
    let mut store =
        Store::open(log_path).map_err(|error| format!("cannot create import log: {error}"))?;
    let mut previous: Option<Seq> = None;
    let mut written = 0u64;
    for event in events {
        let actor = Actor::parse(&event.actor).map_err(|error| format!("event actor: {error}"))?;
        let payload = Payload::decode(&event.kind, &event.body)
            .map_err(|error| format!("event {} {}: {error}", event.seq, event.kind))?;
        let mut draft = EventDraft::new(Timestamp::from_millis(event.ts_ms), actor, payload);
        if let Some(previous) = previous {
            draft = draft.caused_by(previous);
        }
        let receipt = store
            .append(&draft)
            .map_err(|error| format!("event {} append: {error}", event.seq))?;
        previous = Some(receipt.seq);
        written = written.saturating_add(1);
    }
    store
        .close()
        .map_err(|error| format!("cannot close import log: {error}"))?;
    Ok(written)
}

fn write_imported_attachment(
    directory: &Path,
    attachment: &ArchiveAttachment,
    encoded: &str,
) -> Result<(), String> {
    let bytes = B64
        .decode(encoded.as_bytes())
        .map_err(|error| format!("attachment {} data: {error}", attachment.id))?;
    let digest = blake3::hash(&bytes).to_hex().to_string();
    if digest != attachment.id {
        return Err(format!(
            "attachment {} digest does not match archived bytes",
            attachment.id
        ));
    }
    if bytes.len() as u64 != attachment.bytes {
        return Err(format!(
            "attachment {} length {} does not match declared {}",
            attachment.id,
            bytes.len(),
            attachment.bytes
        ));
    }
    let blob = directory.join(format!("{}.blob", attachment.id));
    std::fs::write(&blob, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", blob.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&blob, std::fs::Permissions::from_mode(0o444));
    }
    let mut meta = json!({
        "version": 1,
        "id": attachment.id,
        "name": attachment.name,
        "mime": attachment.mime,
        "kind": attachment.kind,
        "bytes": attachment.bytes,
        "created_at_ms": attachment.created_at_ms,
    });
    if let Some(width) = attachment.width {
        meta["width"] = json!(width);
    }
    if let Some(height) = attachment.height {
        meta["height"] = json!(height);
    }
    if let Some(duration_ms) = attachment.duration_ms {
        meta["duration_ms"] = json!(duration_ms);
    }
    let meta_path = directory.join(format!("{}.json", attachment.id));
    std::fs::write(&meta_path, meta.to_string())
        .map_err(|error| format!("cannot write {}: {error}", meta_path.display()))?;
    Ok(())
}

fn import_archive_memory(
    root: &Path,
    archive: &SessionArchive,
    summary: &mut ImportSummary,
) -> Result<(), String> {
    if archive.memory.is_empty() {
        return Ok(());
    }
    let service = MemoryService::new(root);
    let state = service
        .load()
        .map_err(|error| format!("cannot read target memory state: {error}"))?;
    if !state.policy.enabled {
        summary.memory_skipped = archive.memory.len() as u64;
        return Ok(());
    }
    let workspace = root.display().to_string();
    let now = u64::try_from(now_ms().max(0)).unwrap_or(0);
    for archived in &archive.memory {
        let scope = match archived.scope.as_str() {
            "session" => MemoryScope::Session,
            "workspace" => MemoryScope::Workspace,
            other => {
                return Err(format!(
                    "archive memory entry {} has invalid scope {other:?}",
                    archived.id
                ));
            }
        };
        if scope == MemoryScope::Session
            && archived.session_id.as_deref() != Some(archive.session.id.as_str())
        {
            summary.memory_skipped = summary.memory_skipped.saturating_add(1);
            continue;
        }
        if !state.policy.allowed_scopes.contains(&scope) {
            summary.memory_skipped = summary.memory_skipped.saturating_add(1);
            continue;
        }
        let entry = MemoryEntry {
            id: archived.id.clone(),
            scope,
            workspace: Some(workspace.clone()),
            session_id: (scope == MemoryScope::Session).then(|| archive.session.id.clone()),
            text: archived.text.clone(),
            tags: archived.tags.clone(),
            provenance: MemoryProvenance {
                session_id: archived.provenance_session.clone(),
                seq: archived.provenance_seq,
                created_at_ms: archived.created_at_ms,
                confidence: archived.confidence,
            },
            redacted: archived.redacted,
        };
        service.remember(entry, now).map_err(|error| {
            format!(
                "archive memory entry {} import refused: {error}",
                archived.id
            )
        })?;
        summary.memory_imported = summary.memory_imported.saturating_add(1);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliError {
    message: String,
    exit: u8,
}

impl CliError {
    fn refusal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit: 1,
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit: 2,
        }
    }
}

fn read_passphrase(path: Option<&Path>) -> Result<Option<String>, CliError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let passphrase = read_secret_file(path, "passphrase").map_err(CliError::usage)?;
    if passphrase.is_empty() {
        return Err(CliError::refusal("passphrase file is empty"));
    }
    Ok(Some(passphrase))
}

fn load_verified(
    input: &Path,
    passphrase_file: Option<&Path>,
    public_key_file: Option<&Path>,
) -> Result<SessionArchive, CliError> {
    let bytes = std::fs::read(input)
        .map_err(|error| CliError::usage(format!("cannot read {}: {error}", input.display())))?;
    let file = ArchiveFile::from_bytes(&bytes)
        .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?;
    let passphrase = read_passphrase(passphrase_file)?;
    let archive = file
        .open(passphrase.as_deref())
        .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?;
    if let Some(path) = public_key_file {
        let text = read_secret_file(path, "public key").map_err(CliError::usage)?;
        let key = B64.decode(text.as_bytes()).map_err(|_| {
            CliError::refusal("archive.public_key: malformed base64 public key file")
        })?;
        archive
            .verify_with_public_key(&key)
            .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?;
    }
    Ok(archive)
}

fn write_export(path: Option<&Path>, bytes: &[u8]) -> Result<(), CliError> {
    let Some(path) = path else {
        output::out(&String::from_utf8_lossy(bytes));
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            CliError::usage(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| {
                CliError::usage(format!("cannot write {}: {error}", path.display()))
            })?;
        file.write_all(bytes).map_err(|error| {
            CliError::usage(format!("cannot write {}: {error}", path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|error| {
            CliError::usage(format!("cannot write {}: {error}", path.display()))
        })?;
    }
    Ok(())
}

fn run_export(args: &ExportArgs) -> Result<String, CliError> {
    let policy = RedactionPolicy {
        redact_secrets: args.redact,
        include_attachments: args.attachments,
    };
    let mut archive =
        build_archive(&args.root, &args.session, policy, now_ms()).map_err(CliError::usage)?;
    if let Some(path) = &args.sign_key_file {
        let seed_text = read_secret_file(path, "sign key").map_err(CliError::usage)?;
        let seed = parse_hex_seed(&seed_text).map_err(CliError::usage)?;
        archive
            .sign(&seed)
            .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?;
    }
    let passphrase = read_passphrase(args.passphrase_file.as_deref())?;
    let file = match passphrase {
        Some(passphrase) => ArchiveFile::encrypt(archive, &passphrase)
            .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?,
        None => ArchiveFile::plain(archive)
            .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?,
    };
    let bytes = file
        .to_bytes()
        .map_err(|error| CliError::refusal(format!("{}: {}", error.code(), error)))?;
    write_export(args.out.as_deref(), &bytes)?;
    let details = match &file {
        ArchiveFile::Plain { archive, .. } => json!({
            "session": archive.session.id,
            "events": archive.session.event_count,
            "attachments": archive.attachments.len(),
            "memory": archive.memory.len(),
            "redacted_fields": archive.redaction.redacted_fields,
            "omitted_attachments": archive.redaction.omitted_attachments,
            "signed": archive.signature.is_some(),
            "encrypted": false,
        }),
        ArchiveFile::Encrypted { .. } => json!({
            "encrypted": true,
            "signed": true,
        }),
    };
    Ok(format!("archive export: {details}"))
}

fn run_import(args: &ImportArgs) -> Result<String, CliError> {
    let archive = load_verified(
        &args.input,
        args.passphrase_file.as_deref(),
        args.public_key_file.as_deref(),
    )?;
    let summary = import_archive(&args.root, &archive).map_err(|error| {
        if error.contains("exists") || error.contains("integrity") || error.contains("archive.") {
            CliError::refusal(error)
        } else {
            CliError::usage(error)
        }
    })?;
    Ok(format!(
        "archive import: session={} events={} attachments={} skipped_attachments={} memory_imported={} memory_skipped={}",
        summary.session,
        summary.events,
        summary.attachments,
        summary.skipped_attachments,
        summary.memory_imported,
        summary.memory_skipped
    ))
}

fn run_inspect(args: &ImportArgs) -> Result<String, CliError> {
    let archive = load_verified(
        &args.input,
        args.passphrase_file.as_deref(),
        args.public_key_file.as_deref(),
    )?;
    let summary = json!({
        "schema_version": archive.schema_version,
        "exported_at_ms": archive.exported_at_ms,
        "session": archive.session,
        "policy": archive.policy,
        "redaction": archive.redaction,
        "events": archive.events.len(),
        "attachments": archive.attachments.len(),
        "memory": archive.memory.len(),
        "attachments_with_bytes": archive.attachments.iter().filter(|a| a.data_base64.is_some()).count(),
        "integrity": archive.integrity,
        "signed": archive.signature.is_some(),
        "signature_key": archive.signature.as_ref().map(|signature| signature.public_key.clone()),
    });
    serde_json::to_string_pretty(&summary)
        .map_err(|error| CliError::usage(format!("cannot render inspection: {error}")))
}

fn parse_export(args: &[String]) -> Result<Option<ExportArgs>, String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(None);
    }
    let mut session = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut out = None;
    let mut attachments = false;
    let mut redact = true;
    let mut passphrase_file = None;
    let mut sign_key_file = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let mut next = || -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg {
            "--session" => session = Some(next()?),
            "--root" => root = PathBuf::from(next()?),
            "--out" => out = Some(PathBuf::from(next()?)),
            "--attachments" => attachments = true,
            "--no-redact" => redact = false,
            "--passphrase-file" => passphrase_file = Some(PathBuf::from(next()?)),
            "--sign-key-file" => sign_key_file = Some(PathBuf::from(next()?)),
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    let session = session.ok_or_else(|| String::from("--session <id> is required"))?;
    Ok(Some(ExportArgs {
        session,
        root,
        out,
        attachments,
        redact,
        passphrase_file,
        sign_key_file,
    }))
}

fn parse_import_kind(args: &[String], kind: &str) -> Result<Option<ImportArgs>, String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(None);
    }
    let mut input = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut passphrase_file = None;
    let mut public_key_file = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let mut next = || -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg {
            "--in" => input = Some(PathBuf::from(next()?)),
            "--root" if kind == "import" => root = PathBuf::from(next()?),
            "--passphrase-file" => passphrase_file = Some(PathBuf::from(next()?)),
            "--public-key-file" => public_key_file = Some(PathBuf::from(next()?)),
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    let input = input.ok_or_else(|| String::from("--in <file> is required"))?;
    Ok(Some(ImportArgs {
        input,
        root,
        passphrase_file,
        public_key_file,
    }))
}

fn exit_for(result: Result<String, CliError>) -> ExitCode {
    match result {
        Ok(summary) => {
            output::out(&summary);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("replen session: {}", error.message));
            ExitCode::from(error.exit)
        }
    }
}

/// Run the session export, import or inspect subcommand.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let words: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    let Some(subcommand) = words.first() else {
        output::err(&format!(
            "replen session: a subcommand is required\n\n{USAGE}"
        ));
        return ExitCode::from(2);
    };
    if subcommand == "-h" || subcommand == "--help" {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    let rest = &words[1..];
    match subcommand.as_str() {
        "export" => match parse_export(rest) {
            Ok(Some(args)) => exit_for(run_export(&args)),
            Ok(None) => {
                output::out(USAGE);
                ExitCode::SUCCESS
            }
            Err(error) => {
                output::err(&format!("replen session export: {error}\n\n{USAGE}"));
                ExitCode::from(2)
            }
        },
        "import" => match parse_import_kind(rest, "import") {
            Ok(Some(args)) => exit_for(run_import(&args)),
            Ok(None) => {
                output::out(USAGE);
                ExitCode::SUCCESS
            }
            Err(error) => {
                output::err(&format!("replen session import: {error}\n\n{USAGE}"));
                ExitCode::from(2)
            }
        },
        "inspect" => match parse_import_kind(rest, "inspect") {
            Ok(Some(args)) => exit_for(run_inspect(&args)),
            Ok(None) => {
                output::out(USAGE);
                ExitCode::SUCCESS
            }
            Err(error) => {
                output::err(&format!("replen session inspect: {error}\n\n{USAGE}"));
                ExitCode::from(2)
            }
        },
        other => {
            output::err(&format!(
                "replen session: unknown subcommand {other}\n\n{USAGE}"
            ));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::session_memory::{MemoryService, MemoryToggle};
    use replen_base::replen_events::{EventDraft, Payload};
    use replen_base::replen_session::memory::{MemoryEntry, MemoryProvenance, MemoryScope};
    use std::fmt::Write as _;
    use std::fs;

    fn scratch(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let path = PathBuf::from("/tmp/opencode").join(format!(
            "replen-session-archive-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn fixture_session(
        root: &Path,
        session: &str,
        text: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = sessions_root(root).join(session);
        fs::create_dir_all(&directory)?;
        let mut store = Store::open(directory.join("events.sqlite"))?;
        let session_id = replen_base::replen_core::SessionId::parse(session)?;
        let run_id = replen_base::replen_core::RunId::generate();
        let created = Payload::SessionCreated {
            session: session_id,
            title: String::from("Archive fixture"),
        };
        let created = EventDraft::new(
            Timestamp::from_millis(1_700_000_000_000),
            Actor::User,
            created,
        );
        let first = store.append(&created)?;
        let prompt = EventDraft::new(
            Timestamp::from_millis(1_700_000_001_000),
            Actor::User,
            Payload::PromptSubmitted {
                session: session_id,
                run: run_id,
                text: text.to_owned(),
            },
        )
        .caused_by(first.seq);
        let _ = store.append(&prompt)?;
        store.close()?;
        let attachments = directory.join("attachments");
        fs::create_dir_all(&attachments)?;
        let bytes = b"hello attachment";
        let id = blake3::hash(bytes).to_hex().to_string();
        fs::write(attachments.join(format!("{id}.blob")), bytes)?;
        let meta = json!({
            "version": 1, "id": id, "name": "note.txt", "mime": "text/plain",
            "kind": "text", "bytes": bytes.len(), "created_at_ms": 1_700_000_000_000i64
        });
        fs::write(attachments.join(format!("{id}.json")), meta.to_string())?;
        Ok(())
    }

    #[test]
    fn export_import_fidelity_checksum_and_encryption_refusals()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("source")?;
        let session = "sess_0000000000000000000000000a";
        fixture_session(&root, session, "archive me cleanly")?;
        let policy = RedactionPolicy {
            redact_secrets: true,
            include_attachments: true,
        };
        let archive = build_archive(&root, session, policy, 1_700_000_002_000)?;
        assert_eq!(archive.session.id, session);
        assert_eq!(archive.events.len(), 2);
        assert_eq!(archive.attachments.len(), 1);
        assert!(archive.attachments[0].data_base64.is_some());
        let target = scratch("target")?;
        let summary = import_archive(&target, &archive)?;
        assert_eq!(summary.events, 2);
        assert_eq!(summary.attachments, 1);
        let imported_path = sessions_root(&target).join(session).join("events.sqlite");
        let imported = Store::open_verified_read_only(&imported_path, sessions_root(&target))?;
        let events = imported.read_all()?;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].payload.kind(), "session.created");
        assert_eq!(events[1].payload.kind(), "prompt.submitted");
        assert!(events[1].payload.body().contains("archive me cleanly"));
        let _ = imported.close();
        let imported_meta =
            fs::read_dir(sessions_root(&target).join(session).join("attachments"))?.count();
        assert_eq!(imported_meta, 2);
        let mut bytes = ArchiveFile::plain(archive.clone())?.to_bytes()?;
        let mut tampered: Value = serde_json::from_slice(&bytes)?;
        tampered["archive"]["events"][1]["body"] = json!(
            "{\"session\":\"sess_0000000000000000000000000a\",\"run\":\"run_0000000000000000000000000a\",\"text\":\"tampered\"}"
        );
        bytes = serde_json::to_vec(&tampered)?;
        let file = ArchiveFile::from_bytes(&bytes)?;
        let err = file.open(None).err().ok_or("tamper")?;
        assert_eq!(err.code(), "archive.integrity");
        let encrypted = ArchiveFile::encrypt(archive.clone(), "passphrase")?;
        let bytes = encrypted.to_bytes()?;
        let parsed = ArchiveFile::from_bytes(&bytes)?;
        let err = parsed.open(Some("wrong")).err().ok_or("wrong key")?;
        assert_eq!(err.code(), "archive.passphrase");
        assert_eq!(parsed.open(Some("passphrase"))?, archive);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(target);
        Ok(())
    }

    #[test]
    fn export_redacts_secret_canaries_from_prompt_events() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = scratch("redact")?;
        let session = "sess_0000000000000000000000000b";
        fixture_session(
            &root,
            session,
            "token sk-canary-secret-value and atm_live_secret",
        )?;
        let archive = build_archive(
            &root,
            session,
            RedactionPolicy::default(),
            1_700_000_003_000,
        )?;
        let text = serde_json::to_string(&archive)?;
        assert!(!text.contains("canary-secret"), "{text}");
        assert!(!text.contains("atm_live_secret"), "{text}");
        assert!(archive.redaction.redacted_fields >= 1);
        assert!(archive.attachments[0].data_base64.is_none());
        assert_eq!(archive.redaction.omitted_attachments, 1);
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn cli_signed_encrypted_export_refuses_wrong_passphrase_and_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = scratch("signed-cli")?;
        let root = base.join("source");
        let target = base.join("target");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&target)?;
        let session = "sess_0000000000000000000000000c";
        fixture_session(&root, session, "signed and encrypted")?;
        let seed = [7u8; 32];
        let other = [9u8; 32];
        let mut seed_hex = String::new();
        for byte in seed {
            let _ = write!(seed_hex, "{byte:02x}");
        }
        let seed_path = base.join("seed.hex");
        fs::write(&seed_path, &seed_hex)?;
        let pass_path = base.join("pass.txt");
        fs::write(&pass_path, "correct passphrase\n")?;
        let wrong_pass_path = base.join("wrong-pass.txt");
        fs::write(&wrong_pass_path, "wrong passphrase\n")?;
        let key_path = base.join("public.b64");
        fs::write(&key_path, SessionArchive::public_key_for_seed(&seed)?)?;
        let wrong_key_path = base.join("wrong-public.b64");
        fs::write(
            &wrong_key_path,
            SessionArchive::public_key_for_seed(&other)?,
        )?;
        let out = base.join("session.archive");
        let summary = run_export(&ExportArgs {
            session: session.to_owned(),
            root,
            out: Some(out.clone()),
            attachments: false,
            redact: true,
            passphrase_file: Some(pass_path.clone()),
            sign_key_file: Some(seed_path),
        })
        .map_err(|error| std::io::Error::other(error.message))?;
        assert!(summary.contains("\"encrypted\":true"), "{summary}");
        let wrong_pass = load_verified(&out, Some(&wrong_pass_path), Some(&key_path))
            .err()
            .ok_or("wrong passphrase must fail")?;
        assert_eq!(wrong_pass.exit, 1);
        assert!(
            wrong_pass.message.contains("archive.passphrase"),
            "{}",
            wrong_pass.message
        );
        let wrong_key = load_verified(&out, Some(&pass_path), Some(&wrong_key_path))
            .err()
            .ok_or("wrong public key must fail")?;
        assert_eq!(wrong_key.exit, 1);
        assert!(
            wrong_key.message.contains("archive.signature"),
            "{}",
            wrong_key.message
        );
        let imported = run_import(&ImportArgs {
            input: out,
            root: target,
            passphrase_file: Some(pass_path),
            public_key_file: Some(key_path),
        })
        .map_err(|error| std::io::Error::other(error.message))?;
        assert!(imported.contains("events=2"), "{imported}");
        assert!(imported.contains("attachments=0"), "{imported}");
        assert!(imported.contains("skipped_attachments=1"), "{imported}");
        let _ = fs::remove_dir_all(base);
        Ok(())
    }
    #[test]
    fn archive_export_import_scopes_memory_and_respects_target_opt_in()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = "sess_0000000000000000000000000a";

        let (source, archive) = scoped_memory_archive()?;
        let target = scratch("memory-target")?;
        MemoryService::new(&target)
            .configure(MemoryToggle::Enable, None)
            .map_err(std::io::Error::other)?;
        let summary = import_archive(&target, &archive)?;
        assert_eq!(summary.memory_imported, 2);
        assert_eq!(summary.memory_skipped, 0);
        let target_workspace = target.display().to_string();
        let hits = MemoryService::new(&target)
            .retrieve("memory", &target_workspace, session, 2_000)
            .map_err(std::io::Error::other)?;
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter()
                .all(|hit| hit.entry.workspace.as_deref() == Some(target_workspace.as_str()))
        );
        let other_hits = MemoryService::new(&target)
            .retrieve("memory", "other-workspace", "s2", 2_000)
            .map_err(std::io::Error::other)?;
        assert_eq!(other_hits.len(), 0);

        let (source2, archive2) = disabled_target_archive()?;
        let target2 = scratch("memory-disabled-target")?;
        let summary2 = import_archive(&target2, &archive2)?;
        assert_eq!(summary2.memory_imported, 0);
        assert_eq!(summary2.memory_skipped, 1);
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(target);
        let _ = fs::remove_dir_all(source2);
        let _ = fs::remove_dir_all(target2);
        Ok(())
    }

    fn memory_entry(
        id: &str,
        scope: MemoryScope,
        workspace: Option<&str>,
        session_id: Option<&str>,
        text: &str,
    ) -> MemoryEntry {
        MemoryEntry {
            id: id.to_owned(),
            scope,
            workspace: workspace.map(str::to_owned),
            session_id: session_id.map(str::to_owned),
            text: text.to_owned(),
            tags: vec![String::from("archive")],
            provenance: MemoryProvenance {
                session_id: session_id.unwrap_or("seed").to_owned(),
                seq: 7,
                created_at_ms: 1_000,
                confidence: 80,
            },
            redacted: false,
        }
    }

    fn seed_scoped_memory(source: &Path, session: &str) -> Result<(), Box<dyn std::error::Error>> {
        let workspace = source.display().to_string();
        let memory = MemoryService::new(source);
        memory
            .configure(MemoryToggle::Enable, None)
            .map_err(std::io::Error::other)?;
        for (id, scope, entry_workspace, entry_session, text) in [
            (
                "m1",
                MemoryScope::Session,
                Some(workspace.as_str()),
                Some(session),
                "session memory content",
            ),
            (
                "m2",
                MemoryScope::Workspace,
                Some(workspace.as_str()),
                None,
                "workspace memory content",
            ),
            (
                "m3",
                MemoryScope::Workspace,
                Some("other-workspace"),
                None,
                "other workspace memory",
            ),
            (
                "m4",
                MemoryScope::Global,
                None,
                None,
                "global memory content",
            ),
        ] {
            memory
                .remember(
                    memory_entry(id, scope, entry_workspace, entry_session, text),
                    1_000,
                )
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    fn scoped_memory_archive() -> Result<(PathBuf, SessionArchive), Box<dyn std::error::Error>> {
        let source = scratch("memory-source")?;
        let session = "sess_0000000000000000000000000a";
        fixture_session(&source, session, "archive memory cleanly")?;
        seed_scoped_memory(&source, session)?;
        let archive = build_archive(
            &source,
            session,
            RedactionPolicy {
                redact_secrets: true,
                include_attachments: false,
            },
            1_700_000_002_000,
        )?;
        assert_eq!(archive.memory.len(), 2);
        assert!(
            archive
                .memory
                .iter()
                .all(|item| item.id != "m3" && item.id != "m4")
        );
        let plain = ArchiveFile::plain(archive.clone())?;
        let bytes = plain.to_bytes()?;
        let opened = ArchiveFile::from_bytes(&bytes)?.open(None)?;
        assert_eq!(opened.memory, archive.memory);
        Ok((source, archive))
    }

    fn disabled_target_archive() -> Result<(PathBuf, SessionArchive), Box<dyn std::error::Error>> {
        let source = scratch("memory-disabled-source")?;
        let session = "sess_0000000000000000000000000a";
        fixture_session(&source, session, "disabled target source")?;
        let workspace = source.display().to_string();
        let memory = MemoryService::new(&source);
        memory
            .configure(MemoryToggle::Enable, None)
            .map_err(std::io::Error::other)?;
        memory
            .remember(
                memory_entry(
                    "m5",
                    MemoryScope::Workspace,
                    Some(&workspace),
                    None,
                    "workspace memory disabled",
                ),
                1_000,
            )
            .map_err(std::io::Error::other)?;
        let archive = build_archive(
            &source,
            session,
            RedactionPolicy {
                redact_secrets: true,
                include_attachments: false,
            },
            1_700_000_002_000,
        )?;
        Ok((source, archive))
    }
}
