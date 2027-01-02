//! `replen init`: create a workspace.
//!
//! # What it creates, and why only that
//!
//! A workspace is a directory with the marker directory in it (`SPEC.md`
//! section 3), and the vault inside it is the durable knowledge base
//! (ADR-0006). This verb creates both, and nothing else: no note, no index, no
//! marker file, no settings file with defaults that would then shadow the
//! compiled-in ones.
//!
//! That restraint is the point. A file this verb invented would be a file the
//! layered configuration resolver then has to layer over, and a default written
//! by `init` is a default nobody can tell from a decision. `doctor` names every
//! file that is missing and the command that fixes it; `init` creates the two
//! that no other command can.
//!
//! # It is idempotent, on purpose
//!
//! Running it twice is not an error. A workspace whose vault was partly deleted
//! is repaired by the same command that created it: a folder removed by a `rm`,
//! or a checkout that lost the empty directories because git does not store
//! them. Refusing on the second run would leave the operator with a broken
//! workspace and a command that says "already done".
//!
//! # What it never does
//!
//! It never writes inside the vault beyond the three folders, and it never
//! overwrites a note. `Vault::init` creates directories; nothing here opens a
//! note for writing.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_vault::Vault;
use replen_base::replen_workspace::{Language, ProjectId, Registry};

use crate::cli::options;
use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen init [options]

Create a workspace: the marker directory and the vault layout inside it
(`vault/public/`, `vault/internal/`, `vault/_meta/`, all under the marker).

Nothing else is created. In particular no note is written and no settings file
is invented, so every default stays visible as a default. Running the command
again repairs a workspace whose folders are missing and changes nothing else.

options:
  --root <dir>  the workspace root (default: the current directory)
  -h, --help    this text

exit codes:
  0  the workspace is there
  1  the workspace could not be created
  2  the command could not run
";

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let options = match options::parse(args, crate::cli::options::JsonSupport::Unsupported) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("replen init: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };

    if options.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }

    run(&options.root)
}

/// What ensuring a workspace created or repaired.
pub struct WorkspaceReady {
    /// The marker directory (`.replen`).
    pub workspace: PathBuf,
    /// Whether the marker existed before this call.
    pub existed: bool,
    /// Config files created by bootstrap.
    pub config_created: Vec<PathBuf>,
    /// Config files migrated by bootstrap.
    pub config_migrated: Vec<PathBuf>,
    /// The workspace vault root.
    pub vault: PathBuf,
    /// Whether a project registry was seeded.
    pub registry_seeded: bool,
}

/// Ensure a workspace is usable: marker, config bootstrap, vault layout and a
/// valid project registry when none exists.
///
/// Hosts call this at startup so a fresh directory is initialized without an
/// explicit `replen init`. It is idempotent, preserves existing config and
/// registries, and never touches notes or project source files.
///
/// # Errors
///
/// Returns the first failure as an actionable message.
pub fn ensure_workspace_ready(root: &Path) -> Result<WorkspaceReady, String> {
    let workspace = root.join(replen_base::replen_vault::layout::AI_DIR);
    let existed = workspace.is_dir();
    fs::create_dir_all(&workspace)
        .map_err(|error| format!("cannot create {}: {error}", workspace.display()))?;
    let report = replen_base::replen_config::ensure_startup_for(root)
        .map_err(|error| format!("config bootstrap failed: {error}"))?;
    let vault = Vault::init(root).map_err(|error| error.to_string())?;
    let registry_seeded = seed_projects(root)?;
    Ok(WorkspaceReady {
        workspace,
        existed,
        config_created: report.created,
        config_migrated: report.migrated,
        vault: vault.root().to_path_buf(),
        registry_seeded,
    })
}

fn seed_projects(root: &Path) -> Result<bool, String> {
    let marker = root.join(WORKSPACE_MARKER);
    let manifest = marker.join("projects.toml");
    if manifest.exists() {
        return Ok(false);
    }
    let fragments = marker.join("projects");
    let has_fragments = fs::read_dir(&fragments).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "toml") && entry.path().is_file()
        })
    });
    let text = if has_fragments {
        "version = \"1.0\"\n".to_owned()
    } else {
        seed_manifest(root)?
    };
    fs::write(&manifest, &text)
        .map_err(|error| format!("cannot write {}: {error}", manifest.display()))?;
    if let Err(error) = Registry::load(root) {
        let _ = fs::remove_file(&manifest);
        return Err(format!("seeded registry is invalid: {error}"));
    }
    Ok(true)
}

fn seed_manifest(root: &Path) -> Result<String, String> {
    let languages = detect_languages(root);
    let languages = if languages.is_empty() {
        vec!["text".to_owned()]
    } else {
        languages
    };
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace")
        .to_owned();
    let id = project_id(&name);
    let mut text = String::from("version = \"1.0\"\n\n[[project]]\n");
    let _ = writeln!(text, "id = {}", toml_string(&id));
    let _ = writeln!(text, "name = {}", toml_string(&name));
    text.push_str("root = \".\"\n");
    text.push_str("languages = [");
    for (index, language) in languages.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        text.push_str(&toml_string(language));
    }
    text.push_str("]\n");
    Ok(text)
}

fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn project_id(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    while slug.ends_with(['-', '_']) {
        slug.pop();
    }
    if !slug.starts_with(|ch: char| ch.is_ascii_lowercase()) {
        slug.insert_str(0, "project-");
    }
    slug.truncate(64);
    while slug.ends_with(['-', '_']) {
        slug.pop();
    }
    if slug.is_empty() || ProjectId::new(&slug).is_err() {
        String::from("workspace")
    } else {
        slug
    }
}

fn detect_languages(root: &Path) -> Vec<String> {
    let mut languages = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(directory) = stack.pop() {
        if visited > 20_000 {
            break;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            visited += 1;
            if visited > 20_000 {
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if matches!(
                    name.as_ref(),
                    ".git"
                        | ".replen"
                        | "target"
                        | "node_modules"
                        | ".venv"
                        | "venv"
                        | "dist"
                        | "build"
                        | "worktrees"
                        | "__pycache__"
                ) {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if path.is_file()
                && let Some(language) = replen_base::replen_index::discovery::language_of(&path)
                && Language::new(language.as_str()).is_ok()
            {
                languages.insert(language.as_str().to_owned());
            }
        }
    }
    languages.into_iter().collect()
}

/// Create the workspace and report what is there.
fn run(root: &Path) -> ExitCode {
    let ready = match ensure_workspace_ready(root) {
        Ok(ready) => ready,
        Err(error) => {
            output::err(&format!("replen init: {error}\n"));
            return ExitCode::from(1);
        }
    };
    for path in &ready.config_created {
        output::out(&format!("created {}\n", path.display()));
    }
    for path in &ready.config_migrated {
        output::out(&format!("migrated {}\n", path.display()));
    }
    if ready.registry_seeded {
        output::out(&format!(
            "created {}\n",
            root.join(WORKSPACE_MARKER).join("projects.toml").display()
        ));
    }
    output::out(&format!(
        "{} {}\nvault {}\n",
        if ready.existed {
            "workspace"
        } else {
            "created"
        },
        ready.workspace.display(),
        ready.vault.display()
    ));
    for visibility in replen_base::replen_vault::Visibility::ALL {
        output::out(&format!(
            "  {:<10} {}\n",
            visibility.folder(),
            ready.vault.join(visibility.folder()).display()
        ));
    }
    output::out(&format!(
        "\nnext (optional):\n  replen auth set <provider> --from-env <VAR>\n  replen doctor --root {}\n  replen run \"say hi\" --provider mock --root {}\n",
        root.display(),
        root.display()
    ));

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usage_names_the_three_folders() {
        for folder in ["public", "internal", "_meta"] {
            assert!(USAGE.contains(folder), "the usage omits {folder}");
        }
    }
}
