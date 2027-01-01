//! `replen addons`: install, list, remove and check the addons of a workspace.
//!
//! The verb is the operator's half of `crates/replen-addons`. It does four things
//! and refuses everything else, because a verb that answers `0` while doing
//! nothing manufactures evidence for a command that did not run:
//!
//! | verb | what it does |
//! |---|---|
//! | `install <path>` | copies a vendored addon into the addons directory and pins it |
//! | `list` | every installed addon, its state, its digest and its load order |
//! | `remove <id>` | unpins an addon and deletes its files |
//! | `doctor` | loads the registry and reports one finding per addon |
//!
//! # There is no `install` from a URL
//!
//! `install` takes a directory on this machine, and that is the whole of the
//! remote story: no layer fetches code at run time (ADR-0003 rule 3). The
//! argument is a checkout of the addon, or a directory a human vendored; the
//! verb copies it into the tree, pins the bytes, and re-reads the copy so the
//! pin vouches for what is in the tree rather than for what was offered.
//!
//! # Exit codes
//!
//! `0` success, `1` the registry refused or `doctor` found something to fix,
//! `2` the command could not run. A refusal from the registry is `1` because the
//! check ran and failed; a missing argument is `2` because nothing ran. The two
//! are different sentences and an operator branches on them differently.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_addons::{AddonName, Registry, State, registry_file};

use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen addons <verb> [options]

verbs:
  install <path>       copy a vendored addon into the workspace's addons
                       directory and pin it. <path> holds an addon.toml and the
                       entry it names
  list                 every installed addon: its state, its digest and its
                       place in the load order
  remove <id>          unpin an addon and delete its files; refused while
                       another active addon requires it
  doctor               load the registry and report one finding per addon

options:
  --root <dir>         the workspace root (default: the current directory)
  --json               one JSON object per line (list, doctor)
  -h, --help           this text

An addon declares itself in the workspace's addons/<id>/addon.toml and is
pinned by version and content hash in the addon registry file. Nothing is
fetched: an addon is
vendored in git, and a copy whose bytes changed after it was pinned is refused
at load. A capability the harness does not know is a load failure, not a
first-use surprise.

exit codes:
  0  success, or a clean check
  1  the registry refused, or doctor found something to fix
  2  the command could not run: a usage error
";

/// What the operator asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Invocation {
    /// Copy a vendored addon into the workspace and pin it.
    Install(PathBuf),
    /// Print every installed addon.
    List,
    /// Unpin an addon and delete its files.
    Remove(String),
    /// Load the registry and report one finding per addon.
    Doctor,
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parsed = match parse(args) {
        Ok(Some((invocation, root, json))) => (invocation, root, json),
        Ok(None) => {
            output::out(USAGE);
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            output::err(&format!("replen addons: {message}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    let (invocation, root, json) = parsed;

    match invocation {
        Invocation::List => list(&root, json),
        Invocation::Doctor => doctor(&root, json),
        Invocation::Install(source) => install(&root, &source),
        Invocation::Remove(id) => remove(&root, &id),
    }
}

/// Read the command line.
///
/// `Ok(None)` means the operator asked for help, which is not an error: a
/// refusal is `Err`, and it becomes exit 2.
fn parse<I, S>(args: I) -> Result<Option<(Invocation, PathBuf, output::OutputFormat)>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut root: Option<PathBuf> = None;
    let mut json = output::OutputFormat::Text;
    let mut positional: Vec<String> = Vec::new();
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--json" => json = output::OutputFormat::Json,
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| String::from("--root needs a directory"))?;
                root = Some(PathBuf::from(value.as_ref()));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => positional.push(other.to_owned()),
        }
    }

    let root =
        root.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let Some(verb) = positional.first().cloned() else {
        return Err(String::from(
            "no verb; try `install`, `list`, `remove` or `doctor`",
        ));
    };
    let rest = &positional[1..];
    let invocation = match verb.as_str() {
        "list" => {
            refuse_extra(rest, "list")?;
            Invocation::List
        }
        "doctor" => {
            refuse_extra(rest, "doctor")?;
            Invocation::Doctor
        }
        "install" => match rest {
            [path] => Invocation::Install(PathBuf::from(path)),
            [] => return Err(String::from("install needs the directory of an addon")),
            _ => return Err(String::from("install takes one directory")),
        },
        "remove" => match rest {
            [id] => Invocation::Remove(id.clone()),
            [] => return Err(String::from("remove needs an addon id")),
            _ => return Err(String::from("remove takes one addon id")),
        },
        other => {
            return Err(format!(
                "unknown verb `{other}`; the verbs are install, list, remove and doctor"
            ));
        }
    };
    Ok(Some((invocation, root, json)))
}

/// Refuse a positional argument a verb does not take.
fn refuse_extra(rest: &[String], verb: &str) -> Result<(), String> {
    rest.first().map_or(Ok(()), |extra| {
        Err(format!(
            "`{verb}` takes no argument, and `{extra}` was given"
        ))
    })
}

/// Print every installed addon.
fn list(root: &Path, json: output::OutputFormat) -> ExitCode {
    let rows = match list_workspace(root) {
        Ok(rows) => rows,
        Err(failure) => {
            output::err(&format!("replen addons list: {}\n", failure.message));
            return ExitCode::from(failure.code);
        }
    };

    if rows.is_empty() {
        if json == output::OutputFormat::Json {
            return ExitCode::SUCCESS;
        }
        output::out(&format!(
            "no addons installed; `replen addons install <path>` adds one, and the pin lands in \
             {}\n",
            root.join(registry_file()).display()
        ));
        return ExitCode::SUCCESS;
    }

    if json == output::OutputFormat::Json {
        let mut text = String::new();
        for row in &rows {
            let object = serde_json::json!({
                "id": row.id,
                "version": row.version,
                "kind": row.kind,
                "state": row.state,
                "order": row.order,
                "digest": row.digest,
                "capabilities": row.capabilities,
                "requires": row.requires,
            });
            text.push_str(&object.to_string());
            text.push('\n');
        }
        output::out(&text);
        return ExitCode::SUCCESS;
    }

    let mut text = String::from("order  state     id                   version  kind    digest\n");
    for row in &rows {
        let order = row
            .order
            .map_or_else(|| String::from("-"), |order| order.to_string());
        let _ = writeln!(
            text,
            "{order:<6} {:<9} {:<20} {:<8} {:<7} {}",
            row.state, row.id, row.version, row.kind, row.digest
        );
    }
    output::out(&text);
    ExitCode::SUCCESS
}

/// Load the registry and report one finding per addon.
///
/// The load is the check: it is where an unpinned addon, a changed byte, a
/// missing directory, an unknown capability and a requirement cycle are all
/// refused. What `doctor` adds is the per-addon line and the exit code that
/// separates "the registry is fine" from "an addon is in `failed`".
fn doctor(root: &Path, json: output::OutputFormat) -> ExitCode {
    let report = match doctor_workspace(root) {
        Ok(report) => report,
        Err(failure) => {
            if json == output::OutputFormat::Json {
                let object = serde_json::json!({
                    "check": "addons",
                    "status": "fail",
                    "detail": failure.message,
                });
                output::out(&format!("{object}\n"));
            } else {
                output::err(&format!("replen addons doctor: {}\n", failure.message));
            }
            return ExitCode::from(failure.code);
        }
    };

    if report.findings.is_empty() {
        if json == output::OutputFormat::Text {
            output::out("ok  no addons installed\n");
        }
        return ExitCode::SUCCESS;
    }

    let mut text = String::new();
    for finding in &report.findings {
        if json == output::OutputFormat::Json {
            let object = serde_json::json!({
                "check": format!("addon {}", finding.id),
                "status": finding.status,
                "detail": finding.detail,
                "version": finding.version,
                "digest": finding.digest,
            });
            text.push_str(&object.to_string());
            text.push('\n');
            continue;
        }
        let _ = writeln!(
            text,
            "{:<4} {} {} ({}): {}",
            finding.status, finding.id, finding.version, finding.state, finding.detail
        );
    }
    output::out(&text);

    if report.failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Copy a vendored addon into the workspace and pin it.
fn install(root: &Path, source: &Path) -> ExitCode {
    match install_workspace(root, source) {
        Ok(installed) => {
            output::out(&format!(
                "installed {} {} ({}) {}\n",
                installed.id, installed.version, installed.state, installed.digest
            ));
            ExitCode::SUCCESS
        }
        Err(failure) => {
            output::err(&format!("replen addons install: {}\n", failure.message));
            ExitCode::from(failure.code)
        }
    }
}

/// Unpin an addon and delete its files.
fn remove(root: &Path, id: &str) -> ExitCode {
    match remove_workspace(root, id) {
        Ok(removed) => {
            output::out(&format!(
                "removed {}; {} addon(s) remain\n",
                removed.id, removed.remaining
            ));
            ExitCode::SUCCESS
        }
        Err(failure) => {
            output::err(&format!("replen addons remove: {}\n", failure.message));
            ExitCode::from(failure.code)
        }
    }
}

/// A refused addon verb and the exit code it earns.
///
/// The code is the CLI's own (`1` a registry decision, `2` the command could
/// not run), so the daemon's methods answer with the same verdict the verb
/// prints. `message` is the sentence without the verb's prefix, so a caller
/// can add its own.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AddonFailure {
    /// The CLI exit code this refusal earns.
    pub code: u8,
    /// The refusal in one sentence.
    pub message: String,
}

impl std::fmt::Display for AddonFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AddonFailure {}

/// One addon as `list` reports it: its state, its digest and its place in the
/// load order, plus the declaration a focused row shows in detail.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AddonRow {
    /// The addon's id.
    pub id: String,
    /// The pinned version.
    pub version: String,
    /// How it is loaded.
    pub kind: String,
    /// Its state: `enabled`, `disabled` or `failed`.
    pub state: String,
    /// Its position in the load order, when it is loaded.
    pub order: Option<usize>,
    /// The content hash the pin vouches for.
    pub digest: String,
    /// The capabilities it may ask the harness for.
    pub capabilities: Vec<String>,
    /// The addons that must load before it.
    pub requires: Vec<String>,
}

/// Every installed addon, in id order.
///
/// # Errors
///
/// Returns [`AddonFailure`] when the registry cannot be loaded at all: that is
/// the check failing to run, not an addon being bad.
pub fn list_workspace(root: &Path) -> Result<Vec<AddonRow>, AddonFailure> {
    let registry = Registry::load(root).map_err(|error| AddonFailure {
        code: 1,
        message: error.to_string(),
    })?;
    Ok(registry
        .entries()
        .map(|addon| AddonRow {
            id: addon.id().to_string(),
            version: addon.version().to_owned(),
            kind: addon.kind().tag().to_owned(),
            state: addon.state().tag().to_owned(),
            order: addon.order(),
            digest: addon.digest().to_string(),
            capabilities: addon
                .capabilities()
                .iter()
                .map(|capability| capability.tag().to_owned())
                .collect(),
            requires: addon
                .requires()
                .iter()
                .map(AddonName::as_str)
                .map(str::to_owned)
                .collect(),
        })
        .collect())
}

/// One line `doctor` prints for one addon.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AddonFinding {
    /// The addon's id.
    pub id: String,
    /// The CLI's verdict word: `ok`, `skip` or `fail`.
    pub status: String,
    /// One sentence, the CLI's detail column.
    pub detail: String,
    /// The addon's version.
    pub version: String,
    /// The addon's state: `enabled`, `disabled` or `failed`.
    pub state: String,
    /// The content hash the pin vouches for.
    pub digest: String,
}

/// The `doctor` report: one finding per addon.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DoctorReport {
    /// One finding per installed addon, in id order.
    pub findings: Vec<AddonFinding>,
    /// Whether any addon is `failed`.
    pub failed: bool,
}

/// Load the registry and report one finding per addon.
///
/// # Errors
///
/// Returns [`AddonFailure`] when the registry cannot be loaded: a registry that
/// does not load has no per-addon line to print, only the refusal.
pub fn doctor_workspace(root: &Path) -> Result<DoctorReport, AddonFailure> {
    let registry = Registry::load(root).map_err(|error| AddonFailure {
        code: 1,
        message: error.to_string(),
    })?;
    let mut findings = Vec::new();
    let mut failed = false;
    for addon in registry.entries() {
        let (status, detail) = match addon.state() {
            State::Enabled => ("ok", format!("loaded at {}", addon.order().unwrap_or(0))),
            State::Disabled => ("skip", String::from("disabled by the operator")),
            State::Failed => {
                failed = true;
                (
                    "fail",
                    addon
                        .reason()
                        .unwrap_or("failed, with no reason recorded")
                        .to_owned(),
                )
            }
        };
        findings.push(AddonFinding {
            id: addon.id().to_string(),
            status: status.to_owned(),
            detail,
            version: addon.version().to_owned(),
            state: addon.state().tag().to_owned(),
            digest: addon.digest().to_string(),
        });
    }
    Ok(DoctorReport { findings, failed })
}

/// An addon copied into a workspace and pinned.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InstalledAddon {
    /// The addon's id.
    pub id: String,
    /// The version that was pinned.
    pub version: String,
    /// The state the pin records.
    pub state: String,
    /// The content hash the pin records.
    pub digest: String,
}

/// Copy a vendored addon into `root` and pin it.
///
/// The copy and the pin are `replen-addons`' `Registry::install`, so the daemon
/// and the CLI cannot drift into two copy rules.
///
/// # Errors
///
/// Returns [`AddonFailure`] with code `2` when `source` is not a directory
/// (nothing ran), and code `1` when the manifest or the registry refuses.
pub fn install_workspace(root: &Path, source: &Path) -> Result<InstalledAddon, AddonFailure> {
    if !source.is_dir() {
        return Err(AddonFailure {
            code: 2,
            message: format!(
                "{} is not a directory; install takes the directory an addon declares itself in",
                source.display()
            ),
        });
    }
    let id = replen_base::replen_addons::Manifest::load(
        &source.join(replen_base::replen_addons::MANIFEST),
    )
    .map_err(|error| AddonFailure {
        code: 1,
        message: error.to_string(),
    })?
    .id()
    .clone();
    let registry = Registry::install(root, source).map_err(|error| AddonFailure {
        code: 1,
        message: error.to_string(),
    })?;
    let installed = registry.get(&id).ok_or_else(|| AddonFailure {
        code: 1,
        message: format!("installed `{id}` but the registry does not list it"),
    })?;
    Ok(InstalledAddon {
        id: installed.id().to_string(),
        version: installed.version().to_owned(),
        state: installed.state().tag().to_owned(),
        digest: installed.digest().to_string(),
    })
}

/// An addon removed from a workspace.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RemovedAddon {
    /// The addon's id.
    pub id: String,
    /// How many addons remain installed.
    pub remaining: usize,
}

/// Unpin an addon and delete its files.
///
/// The refusal names the addon that requires it when another active addon does,
/// because that is the fact the operator needs to act on.
///
/// # Errors
///
/// Returns [`AddonFailure`] with code `1` when the registry refuses, including
/// when another active addon requires `id`.
pub fn remove_workspace(root: &Path, id: &str) -> Result<RemovedAddon, AddonFailure> {
    let registry = Registry::remove(root, id).map_err(|error| AddonFailure {
        code: 1,
        message: error.to_string(),
    })?;
    Ok(RemovedAddon {
        id: id.to_owned(),
        remaining: registry.len(),
    })
}
#[cfg(test)]
mod tests {
    use super::{Invocation, parse};
    use std::path::PathBuf;

    fn parsed(
        args: &[&str],
    ) -> Result<Option<(Invocation, PathBuf, crate::cli::output::OutputFormat)>, String> {
        parse(args.iter().copied())
    }

    #[test]
    fn every_verb_parses() -> Result<(), String> {
        assert_eq!(
            parsed(&["list"])?.map(|(invocation, _, _)| invocation),
            Some(Invocation::List)
        );
        assert_eq!(
            parsed(&["doctor"])?.map(|(invocation, _, _)| invocation),
            Some(Invocation::Doctor)
        );
        assert_eq!(
            parsed(&["install", "/tmp/opencode/addon"])?.map(|(invocation, _, _)| invocation),
            Some(Invocation::Install(PathBuf::from("/tmp/opencode/addon")))
        );
        assert_eq!(
            parsed(&["remove", "triage"])?.map(|(invocation, _, _)| invocation),
            Some(Invocation::Remove(String::from("triage")))
        );
        Ok(())
    }

    #[test]
    fn help_is_not_an_error() -> Result<(), String> {
        assert_eq!(parsed(&["--help"])?, None);
        assert_eq!(parsed(&["-h"])?, None);
        Ok(())
    }

    #[test]
    fn a_verb_that_needs_an_argument_says_so() {
        for args in [&["install"][..], &["remove"][..], &[][..]] {
            assert!(parsed(args).is_err(), "{args:?} was accepted");
        }
        assert!(parsed(&["install", "a", "b"]).is_err());
        assert!(parsed(&["list", "extra"]).is_err());
        assert!(parsed(&["nope"]).is_err());
        assert!(parsed(&["--colour"]).is_err());
        assert!(parsed(&["--root"]).is_err());
    }

    #[test]
    fn the_root_and_json_flags_are_read_wherever_they_are() -> Result<(), String> {
        let Some((invocation, root, json)) =
            parsed(&["--json", "--root", "/tmp/opencode", "list"])?
        else {
            return Err(String::from("help was printed instead"));
        };
        assert_eq!(invocation, Invocation::List);
        assert_eq!(root, PathBuf::from("/tmp/opencode"));
        assert_eq!(json, crate::cli::output::OutputFormat::Json);

        let Some((_, root, json)) = parsed(&["list", "--root", "/tmp/opencode"])? else {
            return Err(String::from("help was printed instead"));
        };
        assert_eq!(root, PathBuf::from("/tmp/opencode"));
        assert_eq!(json, crate::cli::output::OutputFormat::Text);
        Ok(())
    }
}
