// SPDX-License-Identifier: MIT OR Apache-2.0
//! Workspace backup, verification and atomic restore.
//!
//! Persistent state is the workspace marker tree (.automata): layered config and
//! permissions, sessions with their event logs and WAL siblings, checkpoints,
//! plans/todo/vault files, plugin KV and durable automation state. Derived
//! directories (index, cache, http, run, plugin runtime) and nested config
//! backups are excluded. Optional operator global files can be included with
//! --include-global.
//!
//! A backup is a directory containing manifest.json, manifest.blake3 and
//! `files/<scope>/<path>`. Every copied file carries its BLAKE3 digest, size and
//! mode. Backup creation writes a temporary sibling and renames it only when
//! complete; restore verifies the manifest digest, every entry digest, missing
//! files and unsigned extra files before staging and atomically swapping the
//! marker directory, keeping the previous marker as a rollback sibling.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use automata_core::WORKSPACE_MARKER;

use crate::output;

/// Backup manifest schema version.
pub const BACKUP_SCHEMA_VERSION: u32 = 1;
/// Default output directory name under the workspace root.
pub const DEFAULT_BACKUP_DIR: &str = ".automata-backups";

const MAX_BACKUP_FILES: usize = 100_000;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Usage for automata backup.
pub const BACKUP_USAGE: &str = "\
usage: automata backup [options]

Write a verified backup of persistent workspace state.

options:
  --root <dir>       workspace root (default: current directory)
  --out <dir>        backup output directory (default: <root>/.automata-backups/backup-<stamp>)
  --include-global   also include operator global config files
  --json             print one JSON report
  -h, --help         this text
";

/// Usage for automata restore.
pub const RESTORE_USAGE: &str = "\
usage: automata restore --from <backup-dir> [options]

Verify a backup directory, then atomically restore it into the workspace marker.
The previous marker is kept as .automata.pre-restore-<stamp> for rollback.

options:
  --root <dir>       workspace root (default: current directory)
  --from <dir>       backup directory to restore
  --restore-global   also restore global files captured by --include-global
  --verify-only      verify checksums/manifest without writing anything
  --json             print one JSON report
  -h, --help         this text
";

/// One file captured in a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupEntry {
    /// workspace or global.
    pub scope: String,
    /// Relative POSIX path inside the scope.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// Original permission bits.
    pub mode: u32,
    /// BLAKE3 hex digest.
    pub blake3: String,
}

/// Backup manifest written as manifest.json.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// Manifest schema version.
    pub schema_version: u32,
    /// Creation timestamp in nanoseconds since the Unix epoch.
    pub created_ns: u64,
    /// Whether global files were captured.
    pub include_global: bool,
    /// Sorted captured entries.
    pub entries: Vec<BackupEntry>,
    /// Human-readable inventory of excluded derived paths.
    pub excluded: Vec<String>,
}

/// Result of verify-only or restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    /// Schema version verified.
    pub schema_version: u32,
    /// Number of entries verified.
    pub entries: usize,
    /// Workspace entries restored (or verified).
    pub workspace_entries: usize,
    /// Global entries restored (or verified).
    pub global_entries: usize,
    /// Whether files were written.
    pub restored: bool,
    /// Previous marker moved aside for rollback, when one existed.
    pub previous_marker: Option<String>,
    /// Previous global directory moved aside for rollback, when one existed.
    pub previous_global: Option<String>,
    /// Manifest BLAKE3 digest.
    pub manifest_digest: String,
}

/// Result of creating a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupReport {
    /// Output directory.
    pub out: String,
    /// Manifest digest.
    pub manifest_digest: String,
    /// Captured entry count.
    pub entries: usize,
    /// Workspace entry count.
    pub workspace_entries: usize,
    /// Global entry count.
    pub global_entries: usize,
    /// BLAKE3 digest of the event log, when present.
    pub event_log_digest: Option<String>,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        })
}

fn next_temp_name(base: &Path, suffix: &str) -> PathBuf {
    let parent = base.parent().unwrap_or_else(|| Path::new("."));
    let name = base
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("automata-backup")
        .trim_start_matches('.');
    parent.join(format!(
        ".{name}.{suffix}.{}.{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn set_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

fn set_file_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

fn file_mode(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0o600
    }
}

fn safe_relative(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return false;
    }
    let mut parts = path.split('/');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || first == "." || first == ".." {
        return false;
    }
    parts.all(|part| !part.is_empty() && part != "." && part != "..")
}

fn excluded_workspace_path(relative: &str) -> bool {
    let Some(inner) = relative.strip_prefix(".automata/") else {
        return true;
    };
    let first = inner.split('/').next().unwrap_or("");
    if matches!(first, "index" | "cache" | "http" | "run") {
        return true;
    }
    if inner.starts_with("state/run/")
        || inner.starts_with("state/backups/")
        || inner.starts_with("state/plugins/runtime/")
    {
        return true;
    }
    inner.rsplit('/').next().is_some_and(|name| {
        Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
            || name.to_ascii_lowercase().contains(".tmp.")
    })
}

fn collect_tree(
    root: &Path,
    base: &Path,
    scope: &str,
    out: &mut Vec<(String, String, PathBuf, u32)>,
) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(base) else {
        return Ok(());
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    for path in paths {
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink in backup tree: {}",
                path.display()
            ));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?;
        let text = relative
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 path in backup tree: {}", path.display()))?
            .replace('\\', "/");
        if metadata.is_dir() {
            if scope == "workspace" && excluded_workspace_path(&format!("{text}/x")) {
                continue;
            }
            if scope == "global" && matches!(text.as_str(), "state" | "backups") {
                continue;
            }
            collect_tree(root, &path, scope, out)?;
        } else if metadata.is_file() {
            if scope == "workspace" && excluded_workspace_path(&text) {
                continue;
            }
            if out.len() >= MAX_BACKUP_FILES {
                return Err(format!("backup exceeds {MAX_BACKUP_FILES} files"));
            }
            out.push((
                String::from(scope),
                text,
                path.clone(),
                file_mode(&metadata),
            ));
        }
    }
    Ok(())
}
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn write_file_checked(
    source: &Path,
    destination: &Path,
    mode: u32,
    written: &mut usize,
    fail_after: Option<usize>,
) -> Result<(u64, String), String> {
    if fail_after.is_some_and(|limit| *written >= limit) {
        return Err(String::from("simulated disk full while writing backup"));
    }
    *written += 1;
    let bytes =
        fs::read(source).map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    fs::write(destination, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", destination.display()))?;
    set_file_mode(destination, mode)?;
    let digest = blake3::hash(&bytes).to_hex().to_string();
    Ok((u64::try_from(bytes.len()).unwrap_or(u64::MAX), digest))
}

/// Whether a backup includes the global configuration directory.
#[derive(Clone, Copy)]
pub enum IncludeGlobal {
    /// Workspace files only.
    No,
    /// Include global configuration files.
    Yes,
}

/// Collect the workspace and, when asked, the global configuration files that
/// a backup covers.
fn collect_backup_sources(
    root: &Path,
    marker: &Path,
    include_global: IncludeGlobal,
    global_dir: Option<&Path>,
) -> Result<Vec<(String, String, PathBuf, u32)>, String> {
    let mut sources = Vec::new();
    collect_tree(root, marker, "workspace", &mut sources)?;
    if matches!(include_global, IncludeGlobal::Yes) {
        let global = global_dir.map(absolute_path).ok_or_else(|| {
            String::from("--include-global requested but no global config directory exists")
        })?;
        if !global.is_dir() {
            return Err(format!(
                "global config directory does not exist: {}",
                global.display()
            ));
        }
        collect_tree(&global, &global, "global", &mut sources)?;
    }
    Ok(sources)
}

/// Copy every collected file into the staging tree and describe what landed.
fn write_backup_entries(
    temp: &Path,
    sources: &[(String, String, PathBuf, u32)],
    fail_after: Option<usize>,
) -> Result<(Vec<BackupEntry>, Option<String>), String> {
    let mut written = 0usize;
    let mut entries = Vec::new();
    let mut event_log_digest = None;
    for (scope, path, source, mode) in sources {
        let destination = temp.join("files").join(scope).join(path);
        let (size, digest) =
            write_file_checked(source, &destination, *mode, &mut written, fail_after)?;
        if scope == "workspace" && path.ends_with("/events.sqlite") && event_log_digest.is_none() {
            event_log_digest = Some(digest.clone());
        }
        entries.push(BackupEntry {
            scope: scope.clone(),
            path: path.clone(),
            size,
            mode: *mode,
            blake3: digest,
        });
    }
    Ok((entries, event_log_digest))
}
fn create_backup_at(
    root: &Path,
    out: &Path,
    include_global: IncludeGlobal,
    global_dir: Option<&Path>,
    fail_after: Option<usize>,
) -> Result<BackupReport, String> {
    let root = absolute_path(root);
    let marker = root.join(WORKSPACE_MARKER);
    if !root.is_dir() {
        return Err(format!(
            "workspace root is not a directory: {}",
            root.display()
        ));
    }
    if !marker.is_dir() {
        return Err(format!(
            "no {} directory under {}; run automata init first",
            WORKSPACE_MARKER,
            root.display()
        ));
    }
    let out = absolute_path(out);
    if out.starts_with(&marker) {
        return Err(format!(
            "backup output cannot be inside {}: {}",
            marker.display(),
            out.display()
        ));
    }
    if out.exists() {
        return Err(format!("backup output already exists: {}", out.display()));
    }
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let temp = next_temp_name(&out, "tmp");
    fs::create_dir_all(&temp)
        .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
    set_private_dir(&temp)?;
    let result = (|| -> Result<BackupReport, String> {
        let sources = collect_backup_sources(&root, &marker, include_global, global_dir)?;
        let (mut entries, event_log_digest) = write_backup_entries(&temp, &sources, fail_after)?;
        entries.sort_by(|left, right| (&left.scope, &left.path).cmp(&(&right.scope, &right.path)));
        let manifest = BackupManifest {
            schema_version: BACKUP_SCHEMA_VERSION,
            created_ns: now_ns(),
            include_global: matches!(include_global, IncludeGlobal::Yes),
            entries: entries.clone(),
            excluded: vec![
                String::from(".automata/index"),
                String::from(".automata/cache"),
                String::from(".automata/http"),
                String::from(".automata/run"),
                String::from(".automata/state/run"),
                String::from(".automata/state/backups"),
                String::from(".automata/state/plugins/runtime"),
            ],
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("cannot encode backup manifest: {error}"))?;
        let manifest_digest = blake3::hash(&manifest_bytes).to_hex().to_string();
        let manifest_path = temp.join("manifest.json");
        fs::write(&manifest_path, &manifest_bytes)
            .map_err(|error| format!("cannot write {}: {error}", manifest_path.display()))?;
        let digest_path = temp.join("manifest.blake3");
        fs::write(&digest_path, format!("{manifest_digest}\n"))
            .map_err(|error| format!("cannot write {}: {error}", digest_path.display()))?;
        if let Ok(file) = File::open(&manifest_path) {
            let _ = file.sync_all();
        }
        fs::rename(&temp, &out)
            .map_err(|error| format!("cannot move backup into {}: {error}", out.display()))?;
        let workspace_entries = entries
            .iter()
            .filter(|entry| entry.scope == "workspace")
            .count();
        let global_entries = entries.len() - workspace_entries;
        Ok(BackupReport {
            out: out.display().to_string(),
            manifest_digest,
            entries: entries.len(),
            workspace_entries,
            global_entries,
            event_log_digest,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    result
}

/// Create a verified workspace backup.
///
/// # Errors
///
/// Returns a message when the workspace marker is missing, the output exists
/// or is inside the marker, a symlink/unreadable file is found, or a write
/// fails. A failed backup leaves no partial output directory.
pub fn create_backup(
    root: &Path,
    out: &Path,
    include_global: IncludeGlobal,
    global_dir: Option<&Path>,
) -> Result<BackupReport, String> {
    create_backup_at(root, out, include_global, global_dir, None)
}

fn collect_files_for_verify(
    base: &Path,
    current: &Path,
    found: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(current) else {
        return Ok(());
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("refusing symlink in backup: {}", path.display()));
        }
        if metadata.is_dir() {
            collect_files_for_verify(base, &path, found)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(base)
                .map_err(|_| String::from("backup file outside files root"))?
                .to_str()
                .ok_or_else(|| String::from("non-UTF-8 path in backup"))?
                .replace('\\', "/");
            found.insert(relative);
        }
    }
    Ok(())
}

/// Read and verify a backup directory without writing.
///
/// # Errors
///
/// Refuses a missing or malformed manifest, a manifest digest mismatch, an
/// unsupported/newer manifest schema, unsafe or duplicate entry paths,
/// missing/tampered files, and unsigned extra files in files/.
pub fn verify_backup(from: &Path) -> Result<(BackupManifest, String), String> {
    let from = absolute_path(from);
    if !from.is_dir() {
        return Err(format!("backup directory not found: {}", from.display()));
    }
    let manifest_path = from.join("manifest.json");
    let digest_path = from.join("manifest.blake3");
    let bytes = fs::read(&manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let expected_digest = fs::read_to_string(&digest_path)
        .map_err(|error| format!("cannot read {}: {error}", digest_path.display()))?;
    let actual_digest = blake3::hash(&bytes).to_hex().to_string();
    if expected_digest.trim() != actual_digest {
        return Err(format!(
            "manifest digest mismatch: expected {}, got {actual_digest}",
            expected_digest.trim()
        ));
    }
    let manifest: BackupManifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("backup manifest is not JSON: {error}"))?;
    if manifest.schema_version > BACKUP_SCHEMA_VERSION {
        return Err(format!(
            "backup manifest schema {} is newer than supported {}",
            manifest.schema_version, BACKUP_SCHEMA_VERSION
        ));
    }
    if manifest.schema_version != BACKUP_SCHEMA_VERSION {
        return Err(format!(
            "unsupported backup manifest schema {}",
            manifest.schema_version
        ));
    }
    let files_root = from.join("files");
    let mut expected = BTreeMap::new();
    for entry in &manifest.entries {
        if !matches!(entry.scope.as_str(), "workspace" | "global") {
            return Err(format!("unknown backup scope {}", entry.scope));
        }
        if !safe_relative(&entry.path) {
            return Err(format!("unsafe backup path {}", entry.path));
        }
        if entry.scope == "workspace" && !entry.path.starts_with(".automata/") {
            return Err(format!(
                "workspace backup entry outside marker: {}",
                entry.path
            ));
        }
        let key = format!("{}/{}", entry.scope, entry.path);
        if expected.insert(key.clone(), entry.clone()).is_some() {
            return Err(format!("duplicate backup entry {key}"));
        }
        let file = files_root.join(&entry.scope).join(&entry.path);
        let metadata = fs::metadata(&file)
            .map_err(|error| format!("missing backup file {}: {error}", file.display()))?;
        if !metadata.is_file() {
            return Err(format!("backup entry is not a file: {}", file.display()));
        }
        if metadata.len() != entry.size {
            return Err(format!(
                "backup size mismatch for {}: expected {}, got {}",
                entry.path,
                entry.size,
                metadata.len()
            ));
        }
        let actual = blake3::hash(
            &fs::read(&file).map_err(|error| format!("cannot read {}: {error}", file.display()))?,
        )
        .to_hex()
        .to_string();
        if actual != entry.blake3 {
            return Err(format!(
                "backup checksum mismatch for {}: expected {}, got {actual}",
                entry.path, entry.blake3
            ));
        }
    }
    if files_root.is_dir() {
        let mut found = BTreeSet::new();
        collect_files_for_verify(&files_root, &files_root, &mut found)?;
        let expected_keys: BTreeSet<String> = expected.keys().cloned().collect();
        if let Some(extra) = found.difference(&expected_keys).next() {
            return Err(format!("unsigned extra file in backup: {extra}"));
        }
    } else if !manifest.entries.is_empty() {
        return Err(String::from("backup files directory is missing"));
    }
    Ok((manifest, actual_digest))
}

struct StagedRestore {
    workspace_stage: PathBuf,
    global_stage: Option<PathBuf>,
}

fn stage_entries(
    manifest: &BackupManifest,
    from: &Path,
    root: &Path,
    global_dir: Option<&Path>,
    restore_global: RestoreGlobal,
    fail_after: Option<usize>,
) -> Result<StagedRestore, String> {
    let restore_global = matches!(restore_global, RestoreGlobal::Yes);
    let marker = root.join(WORKSPACE_MARKER);
    let workspace_stage = next_temp_name(&marker, "restore");
    fs::create_dir_all(&workspace_stage)
        .map_err(|error| format!("cannot create {}: {error}", workspace_stage.display()))?;
    set_private_dir(&workspace_stage)?;
    let global_stage = if restore_global {
        let global = global_dir.map(absolute_path).ok_or_else(|| {
            String::from("--restore-global requested but no global directory is known")
        })?;
        let stage = next_temp_name(&global, "restore");
        fs::create_dir_all(&stage)
            .map_err(|error| format!("cannot create {}: {error}", stage.display()))?;
        set_private_dir(&stage)?;
        Some(stage)
    } else {
        None
    };
    let result = (|| -> Result<(), String> {
        for (written, entry) in manifest.entries.iter().enumerate() {
            let source = from.join("files").join(&entry.scope).join(&entry.path);
            let bytes = fs::read(&source).map_err(|error| {
                format!("cannot read backup file {}: {error}", source.display())
            })?;
            if fail_after.is_some_and(|limit| written >= limit) {
                return Err(String::from("simulated disk full while staging restore"));
            }
            match entry.scope.as_str() {
                "workspace" => {
                    let relative = entry
                        .path
                        .strip_prefix(".automata/")
                        .ok_or_else(|| format!("unsafe marker path {}", entry.path))?;
                    let destination = workspace_stage.join(relative);
                    if let Some(parent) = destination.parent() {
                        fs::create_dir_all(parent).map_err(|error| {
                            format!("cannot create {}: {error}", parent.display())
                        })?;
                    }
                    fs::write(&destination, &bytes).map_err(|error| {
                        format!("cannot write {}: {error}", destination.display())
                    })?;
                    set_file_mode(&destination, entry.mode)?;
                }
                "global" if restore_global => {
                    let stage = global_stage
                        .as_ref()
                        .ok_or_else(|| String::from("missing global staging directory"))?;
                    let destination = stage.join(&entry.path);
                    if let Some(parent) = destination.parent() {
                        fs::create_dir_all(parent).map_err(|error| {
                            format!("cannot create {}: {error}", parent.display())
                        })?;
                    }
                    fs::write(&destination, &bytes).map_err(|error| {
                        format!("cannot write {}: {error}", destination.display())
                    })?;
                    set_file_mode(&destination, entry.mode)?;
                }
                "global" => {}
                other => return Err(format!("unknown backup scope {other}")),
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&workspace_stage);
        if let Some(stage) = &global_stage {
            let _ = fs::remove_dir_all(stage);
        }
    }
    result.map(|()| StagedRestore {
        workspace_stage,
        global_stage,
    })
}

fn swap_directory(target: &Path, stage: &Path, label: &str) -> Result<Option<PathBuf>, String> {
    let stamp = now_ns();
    let previous = next_temp_name(target, &format!("pre-{}", label.replace(' ', "-")));
    let _ = stamp;
    let had_previous = target.exists();
    if had_previous {
        fs::rename(target, &previous).map_err(|error| {
            format!(
                "cannot move existing {} aside to {}: {error}",
                target.display(),
                previous.display()
            )
        })?;
    }
    if let Err(error) = fs::rename(stage, target) {
        if had_previous {
            let _ = fs::rename(&previous, target);
        }
        return Err(format!(
            "cannot install restored {}: {error}",
            target.display()
        ));
    }
    Ok(had_previous.then_some(previous))
}

fn restore_staged(
    root: &Path,
    global_dir: Option<&Path>,
    staged: &StagedRestore,
) -> Result<(Option<String>, Option<String>), String> {
    let marker = root.join(WORKSPACE_MARKER);
    let previous = swap_directory(&marker, &staged.workspace_stage, "restore")?;
    let previous_text = previous.as_ref().map(|path| path.display().to_string());
    if let Some(stage) = &staged.global_stage {
        let global = global_dir
            .map(absolute_path)
            .ok_or_else(|| String::from("global directory unavailable for restore"))?;
        match swap_directory(&global, stage, "restore") {
            Ok(previous_global) => {
                return Ok((
                    previous_text,
                    previous_global.map(|path| path.display().to_string()),
                ));
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&marker);
                if let Some(previous) = &previous {
                    let _ = fs::rename(previous, &marker);
                }
                return Err(error);
            }
        }
    }
    Ok((previous_text, None))
}

/// Whether a restore replaces the global configuration directory.
#[derive(Clone, Copy)]
pub enum RestoreGlobal {
    /// Restore workspace files only.
    No,
    /// Restore workspace and global files.
    Yes,
}

/// Restore a verified backup into the workspace marker.
///
/// # Errors
///
/// Refuses any manifest/checksum failure before writing. A failed staging
/// write leaves the current marker untouched; staging uses a private temporary
/// directory beside the marker and swaps it into place only when complete.
pub fn restore_backup(
    root: &Path,
    from: &Path,
    global_dir: Option<&Path>,
    restore_global: RestoreGlobal,
) -> Result<RestoreReport, String> {
    restore_backup_at(root, from, global_dir, restore_global, None)
}

fn restore_backup_at(
    root: &Path,
    from: &Path,
    global_dir: Option<&Path>,
    restore_global: RestoreGlobal,
    fail_after: Option<usize>,
) -> Result<RestoreReport, String> {
    let root = absolute_path(root);
    if !root.is_dir() {
        return Err(format!(
            "workspace root is not a directory: {}",
            root.display()
        ));
    }
    let from = absolute_path(from);
    let (manifest, manifest_digest) = verify_backup(&from)?;
    let workspace_entries = manifest
        .entries
        .iter()
        .filter(|entry| entry.scope == "workspace")
        .count();
    let global_entries = manifest.entries.len() - workspace_entries;
    let staged = stage_entries(
        &manifest,
        &from,
        &root,
        global_dir,
        restore_global,
        fail_after,
    )?;
    let (previous_marker, previous_global) = restore_staged(&root, global_dir, &staged)?;
    Ok(RestoreReport {
        schema_version: manifest.schema_version,
        entries: manifest.entries.len(),
        workspace_entries,
        global_entries,
        restored: true,
        previous_marker,
        previous_global,
        manifest_digest,
    })
}

struct BackupOptions {
    root: Option<PathBuf>,
    out: Option<PathBuf>,
    include_global: bool,
    output: output::OutputFormat,
    help: bool,
}

fn parse_backup(args: &[String]) -> Result<BackupOptions, String> {
    let mut options = BackupOptions {
        root: None,
        out: None,
        include_global: false,
        output: output::OutputFormat::Text,
        help: false,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => options.help = true,
            "--include-global" => options.include_global = true,
            "--json" => options.output = output::OutputFormat::Json,
            "--root" | "--out" => {
                let flag = args[index].clone();
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{flag} needs a value"))?;
                if flag == "--root" {
                    options.root = Some(PathBuf::from(value));
                } else {
                    options.out = Some(PathBuf::from(value));
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

/// CLI entry for automata backup.
pub fn backup_main(args: &[String]) -> std::process::ExitCode {
    let options = match parse_backup(args) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("automata backup: {error}\n\n{BACKUP_USAGE}"));
            return std::process::ExitCode::from(2);
        }
    };
    if options.help {
        output::out(BACKUP_USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    let root = absolute_path(options.root.as_deref().unwrap_or_else(|| Path::new(".")));
    let out = options.out.unwrap_or_else(|| {
        root.join(DEFAULT_BACKUP_DIR)
            .join(format!("backup-{}", now_ns()))
    });
    let global = automata_config::global_config_dir();
    let include_global = if options.include_global {
        IncludeGlobal::Yes
    } else {
        IncludeGlobal::No
    };
    match create_backup(&root, &out, include_global, global.as_deref()) {
        Ok(report) => {
            if options.output == output::OutputFormat::Json {
                match serde_json::to_string(&report) {
                    Ok(text) => output::out(&format!("{text}\n")),
                    Err(error) => {
                        output::err(&format!("automata backup: {error}\n"));
                        return std::process::ExitCode::from(1);
                    }
                }
            } else {
                output::out(&format!(
                    "backup: {} entries ({} workspace, {} global)\nmanifest {}\nout {}\n",
                    report.entries,
                    report.workspace_entries,
                    report.global_entries,
                    report.manifest_digest,
                    report.out
                ));
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata backup: {error}\n"));
            std::process::ExitCode::from(1)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreMode {
    Apply,
    VerifyOnly,
}

struct RestoreOptions {
    root: Option<PathBuf>,
    from: Option<PathBuf>,
    restore_global: RestoreGlobal,
    mode: RestoreMode,
    output: output::OutputFormat,
    help: bool,
}

fn parse_restore(args: &[String]) -> Result<RestoreOptions, String> {
    let mut options = RestoreOptions {
        root: None,
        from: None,
        restore_global: RestoreGlobal::No,
        mode: RestoreMode::Apply,
        output: output::OutputFormat::Text,
        help: false,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => options.help = true,
            "--restore-global" => options.restore_global = RestoreGlobal::Yes,
            "--verify-only" => options.mode = RestoreMode::VerifyOnly,
            "--json" => options.output = output::OutputFormat::Json,
            "--root" | "--from" => {
                let flag = args[index].clone();
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{flag} needs a value"))?;
                if flag == "--root" {
                    options.root = Some(PathBuf::from(value));
                } else {
                    options.from = Some(PathBuf::from(value));
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

/// CLI entry for automata restore.
pub fn restore_main(args: &[String]) -> std::process::ExitCode {
    let options = match parse_restore(args) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("automata restore: {error}\n\n{RESTORE_USAGE}"));
            return std::process::ExitCode::from(2);
        }
    };
    if options.help {
        output::out(RESTORE_USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    let Some(from) = options.from else {
        output::err(&format!(
            "automata restore: --from <backup-dir> is required\n\n{RESTORE_USAGE}"
        ));
        return std::process::ExitCode::from(2);
    };
    let root = absolute_path(options.root.as_deref().unwrap_or_else(|| Path::new(".")));
    if options.mode == RestoreMode::VerifyOnly {
        match verify_backup(&from) {
            Ok((manifest, digest)) => {
                let workspace_entries = manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.scope == "workspace")
                    .count();
                let report = RestoreReport {
                    schema_version: manifest.schema_version,
                    entries: manifest.entries.len(),
                    workspace_entries,
                    global_entries: manifest.entries.len() - workspace_entries,
                    restored: false,
                    previous_marker: None,
                    previous_global: None,
                    manifest_digest: digest,
                };
                if options.output == output::OutputFormat::Json {
                    match serde_json::to_string(&report) {
                        Ok(text) => output::out(&format!("{text}\n")),
                        Err(error) => {
                            output::err(&format!("automata restore: {error}\n"));
                            return std::process::ExitCode::from(1);
                        }
                    }
                } else {
                    output::out(&format!(
                        "restore: backup verified ({} entries, manifest {})\n",
                        report.entries, report.manifest_digest
                    ));
                }
                return std::process::ExitCode::SUCCESS;
            }
            Err(error) => {
                output::err(&format!("automata restore: {error}\n"));
                return std::process::ExitCode::from(1);
            }
        }
    }
    let global = automata_config::global_config_dir();
    match restore_backup(&root, &from, global.as_deref(), options.restore_global) {
        Ok(report) => {
            if options.output == output::OutputFormat::Json {
                match serde_json::to_string(&report) {
                    Ok(text) => output::out(&format!("{text}\n")),
                    Err(error) => {
                        output::err(&format!("automata restore: {error}\n"));
                        return std::process::ExitCode::from(1);
                    }
                }
            } else {
                output::out(&format!(
                    "restore: restored {} entries ({} workspace, {} global, manifest {})\n",
                    report.entries,
                    report.workspace_entries,
                    report.global_entries,
                    report.manifest_digest
                ));
                if let Some(previous) = report.previous_marker {
                    output::out(&format!("previous marker kept at {previous}\n"));
                }
                if let Some(previous) = report.previous_global {
                    output::out(&format!("previous global directory kept at {previous}\n"));
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata restore: {error}\n"));
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)?;
        Ok(())
    }

    fn make_workspace(root: &Path, global: &Path) -> Result<(), Box<dyn std::error::Error>> {
        write(
            &root.join(".automata/config.toml"),
            b"schema_version = 1\n[git]\nhistory = \"rebase\"\n",
        )?;
        write(
            &root.join(".automata/permissions.toml"),
            b"schema_version = 1\n[permissions]\nmode = \"ask\"\n",
        )?;
        write(
            &root.join(".automata/sessions/sess_1/events.sqlite"),
            b"SQLite format 3\0event-log-bytes",
        )?;
        write(
            &root.join(".automata/sessions/sess_1/events.sqlite-wal"),
            b"wal-bytes",
        )?;
        write(
            &root.join(".automata/state/plugins/kv/probe/profile.json"),
            b"{\"count\":2}",
        )?;
        write(
            &root.join(".automata/state/automations/state.json"),
            b"{\"automations\":[]}",
        )?;
        write(&root.join(".automata/checkpoints/cp1.toml"), b"checkpoint")?;
        write(&root.join(".automata/plans/board.toml"), b"plan")?;
        for derived in [
            ".automata/index/walk.bin",
            ".automata/cache/compiled.bin",
            ".automata/http/cache.bin",
            ".automata/run/socket",
            ".automata/state/run/stale",
            ".automata/state/backups/old.bak",
            ".automata/state/plugins/runtime/probe/tmp",
        ] {
            write(&root.join(derived), b"derived")?;
        }
        write(
            &global.join("config.toml"),
            b"schema_version = 1\n[providers.default]\nkind = \"mock\"\n",
        )?;
        write(&global.join("credentials.toml"), b"secret-placeholder")?;
        write(&global.join("trust.toml"), b"schema_version = 1\n")?;
        Ok(())
    }

    fn copy_dir(source: &Path, destination: &Path) -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            if entry.path().is_dir() {
                copy_dir(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    #[test]
    fn backup_restore_roundtrip_verifies_checksums_and_keeps_previous_marker()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("backup-roundtrip")?;
        let root = fixture.join("workspace");
        fs::create_dir_all(&root)?;
        let global = fixture.join("global");
        fs::create_dir_all(&global)?;
        make_workspace(&root, &global)?;
        let backup = fixture.join("backup");
        let report = create_backup(&root, &backup, IncludeGlobal::Yes, Some(&global))?;
        assert_eq!(report.workspace_entries, 8);
        assert_eq!(report.global_entries, 3);
        assert!(report.event_log_digest.is_some());
        let manifest_text = fs::read_to_string(backup.join("manifest.json"))?;
        for excluded in [
            "index",
            "cache",
            "http",
            "state/run",
            "state/backups",
            "runtime",
        ] {
            assert!(
                !manifest_text.contains(&format!("\"path\": \".automata/{excluded}")),
                "derived path leaked into backup: {excluded}\n{manifest_text}"
            );
        }
        let (manifest, digest) = verify_backup(&backup)?;
        assert_eq!(manifest.schema_version, BACKUP_SCHEMA_VERSION);
        assert_eq!(digest, report.manifest_digest);

        write(&root.join(".automata/config.toml"), b"mutated")?;
        write(
            &root.join(".automata/sessions/sess_1/events.sqlite"),
            b"mutated-db",
        )?;
        write(&global.join("config.toml"), b"mutated-global")?;
        let restored = restore_backup(&root, &backup, Some(&global), RestoreGlobal::Yes)?;
        assert!(restored.restored);
        assert_eq!(
            fs::read(root.join(".automata/config.toml"))?,
            b"schema_version = 1\n[git]\nhistory = \"rebase\"\n"
        );
        assert_eq!(
            fs::read(root.join(".automata/sessions/sess_1/events.sqlite"))?,
            b"SQLite format 3\0event-log-bytes"
        );
        assert_eq!(
            fs::read(root.join(".automata/sessions/sess_1/events.sqlite-wal"))?,
            b"wal-bytes"
        );
        assert_eq!(
            fs::read(global.join("credentials.toml"))?,
            b"secret-placeholder"
        );
        let previous = restored.previous_marker.ok_or("previous marker")?;
        assert_eq!(
            fs::read(Path::new(&previous).join("config.toml"))?,
            b"mutated"
        );
        assert!(restored.previous_global.is_some());
        assert!(!root.join(".automata/index/walk.bin").exists());
        Ok(())
    }

    #[test]
    fn tampered_missing_extra_and_newer_manifest_backups_are_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("backup-tamper")?;
        let root = fixture.join("workspace");
        fs::create_dir_all(&root)?;
        let global = fixture.join("global");
        fs::create_dir_all(&global)?;
        make_workspace(&root, &global)?;
        let good = fixture.join("good");
        create_backup(&root, &good, IncludeGlobal::No, None)?;
        let before = fs::read(root.join(".automata/config.toml"))?;

        let tampered = fixture.join("tampered");
        copy_dir(&good, &tampered)?;
        let file = tampered.join("files/workspace/.automata/config.toml");
        let mut bytes = fs::read(&file)?;
        bytes.push(b'x');
        fs::write(&file, bytes)?;
        let error = restore_backup(&root, &tampered, None, RestoreGlobal::No)
            .err()
            .ok_or("tamper refused")?;
        assert!(
            error.contains("size mismatch") || error.contains("checksum"),
            "{error}"
        );
        assert_eq!(fs::read(root.join(".automata/config.toml"))?, before);

        let missing = fixture.join("missing");
        copy_dir(&good, &missing)?;
        fs::remove_file(missing.join("files/workspace/.automata/permissions.toml"))?;
        assert!(verify_backup(&missing).is_err());

        let extra = fixture.join("extra");
        copy_dir(&good, &extra)?;
        write(
            &extra.join("files/workspace/.automata/unsigned.txt"),
            b"unsigned",
        )?;
        let error = verify_backup(&extra).err().ok_or("extra refused")?;
        assert!(error.contains("unsigned extra file"), "{error}");

        let corrupt = fixture.join("corrupt");
        copy_dir(&good, &corrupt)?;
        write(&corrupt.join("manifest.json"), b"{}")?;
        assert!(verify_backup(&corrupt).is_err());

        let newer = fixture.join("newer");
        copy_dir(&good, &newer)?;
        let mut manifest: BackupManifest =
            serde_json::from_slice(&fs::read(newer.join("manifest.json"))?)?;
        manifest.schema_version = BACKUP_SCHEMA_VERSION + 1;
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        fs::write(newer.join("manifest.json"), &bytes)?;
        fs::write(
            newer.join("manifest.blake3"),
            format!("{}\n", blake3::hash(&bytes).to_hex()),
        )?;
        let error = verify_backup(&newer).err().ok_or("newer schema refused")?;
        assert!(error.contains("newer than supported"), "{error}");
        Ok(())
    }

    #[test]
    fn simulated_disk_full_leaves_no_partial_backup_or_restore()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("backup-disk-full")?;
        let root = fixture.join("workspace");
        fs::create_dir_all(&root)?;
        let global = fixture.join("global");
        fs::create_dir_all(&global)?;
        make_workspace(&root, &global)?;
        let failed = fixture.join("failed-backup");
        let error = create_backup_at(&root, &failed, IncludeGlobal::No, None, Some(1))
            .err()
            .ok_or("simulated disk full")?;
        assert!(error.contains("simulated disk full"), "{error}");
        assert!(!failed.exists(), "no partial backup output");
        let leftovers: Vec<_> = fs::read_dir(fixture.path())?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".failed-backup.")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary backup directory cleaned: {leftovers:?}"
        );

        let good = fixture.join("good");
        create_backup(&root, &good, IncludeGlobal::No, None)?;
        let before = fs::read(root.join(".automata/config.toml"))?;
        let error = restore_backup_at(&root, &good, None, RestoreGlobal::No, Some(1))
            .err()
            .ok_or("simulated disk full")?;
        assert!(error.contains("simulated disk full"), "{error}");
        assert_eq!(fs::read(root.join(".automata/config.toml"))?, before);
        let restore_leftovers: Vec<_> = fs::read_dir(&root)?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".automata.restore")
            })
            .collect();
        assert!(
            restore_leftovers.is_empty(),
            "restore staging cleaned after failure: {restore_leftovers:?}"
        );
        Ok(())
    }

    #[test]
    fn verify_only_and_existing_output_refusal() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("backup-verify-only")?;
        let root = fixture.join("workspace");
        fs::create_dir_all(&root)?;
        let global = fixture.join("global");
        fs::create_dir_all(&global)?;
        make_workspace(&root, &global)?;
        let backup = fixture.join("backup");
        create_backup(&root, &backup, IncludeGlobal::No, None)?;
        let error = create_backup(&root, &backup, IncludeGlobal::No, None)
            .err()
            .ok_or("existing refused")?;
        assert!(error.contains("already exists"), "{error}");
        write(&root.join(".automata/config.toml"), b"changed")?;
        let (manifest, _) = verify_backup(&backup)?;
        assert_ne!(manifest.entries.len(), 0);
        assert_eq!(fs::read(root.join(".automata/config.toml"))?, b"changed");
        Ok(())
    }
}
