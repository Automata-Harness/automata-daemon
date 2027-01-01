//! `replen improve analyse`: read the four records and write the defect ledger.
//!
//! The classification is [`replen_base::replen_evals::analyst`]'s. This module only answers
//! where each source lives and how the result is reported: the session stores
//! under the marker's `sessions/`, the board under its `todo/`, the logs under
//! `target/gates`, and each item's diff against the commit the board records.
//! Keeping the reader here is what lets the analyst crate stay independent of
//! the store and the command line.
//!
//! # The dry run
//!
//! `--dry-run` reads every source and prints the ledger as JSON, and writes
//! nothing. That is the evidence line the item names: a dry run that created
//! the ledger under the marker would be a command that changed the tree it was
//! asked to inspect.
//!
//! # The four sources are not optional
//!
//! A source that is absent contributes no entries, never an invented one. The
//! board is required because it names the items and their scopes; a missing
//! `todo/` under the marker is a workspace that cannot be analysed, not a clean
//! ledger. The
//! session directory and `target/gates` are allowed to be absent: a fresh
//! checkout has neither, and an empty source is a fact.
//!
//! # The model is not called
//!
//! [`replen_base::replen_evals::analyst::analyse`] uses rules only. The `Judge` seam exists for
//! a caller that wants a model where no rule classifies; this verb does not pass
//! one, so `replen improve analyse` cannot make a model call.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use replen_base::replen_core::WORKSPACE_MARKER;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;

use replen_base::replen_evals::analyst::{
    AnalystError, Board, BoardFinding, BoardItem, GateLog, ItemDiff, Scope, Sources, TraceEvent,
    analyse,
};
use replen_base::replen_events::Payload;
use replen_base::replen_store::{Store, StoreError};

use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen improve analyse [options]

Read the session logs, the board's findings, the gate logs and each item's
diff, and write the defect ledger into the marker's improve directory. The
ledger is
data: one entry per recurring defect, with its class, source, evidence, count,
cost and first/last position.

options:
  --dry-run        print the ledger and write nothing
  --root <dir>     the workspace root (default: the current directory)
  -h, --help       this text

exit codes:
  0  the ledger was printed or written
  2  the command could not run
";

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    root: PathBuf,
    dry_run: bool,
}

/// Run the verb and return the process exit code.
pub fn main(args: &[String]) -> ExitCode {
    let invocation = match parse(args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => {
            output::out(USAGE);
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            output::err(&format!("replen improve: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    run(&invocation)
}

/// Parse the arguments after `replen improve`.
///
/// `Ok(None)` is `--help`; a missing `analyse` is an error rather than a help
/// screen, because a verb that was named without its subverb did nothing.
fn parse<S: AsRef<str>>(args: &[S]) -> Result<Option<Invocation>, String> {
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut dry_run = false;
    let mut analyse_seen = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_ref();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--dry-run" => dry_run = true,
            "--root" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--root needs a directory".to_owned())?;
                root = PathBuf::from(value.as_ref());
            }
            "analyse" if !analyse_seen => analyse_seen = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => return Err(format!("unexpected argument `{other}`")),
        }
        index += 1;
    }
    if !analyse_seen {
        return Err("improve needs the `analyse` subverb".to_owned());
    }
    Ok(Some(Invocation { root, dry_run }))
}

/// The file `replen improve analyse` writes and the daemon's `improve` method
/// writes: the defect ledger's one path, derived from the workspace root.
#[must_use]
pub fn ledger_path(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("improve/ledger.json")
}

/// Report the ledger, writing it only when this is not a dry run.
fn run(invocation: &Invocation) -> ExitCode {
    let ledger = match analyse_workspace(&invocation.root) {
        Ok(ledger) => ledger,
        Err(error) => {
            output::err(&format!("replen improve analyse: {error}\n"));
            return ExitCode::from(2);
        }
    };
    let text = match ledger.render_json() {
        Ok(text) => text,
        Err(error) => {
            output::err(&format!(
                "replen improve analyse: cannot render the ledger: {error}\n"
            ));
            return ExitCode::from(2);
        }
    };
    if invocation.dry_run {
        output::out(&text);
        return ExitCode::SUCCESS;
    }
    let path = ledger_path(&invocation.root);
    if let Err(error) = ledger.write(&path) {
        output::err(&format!("replen improve analyse: {error}\n"));
        return ExitCode::from(2);
    }
    output::out(&format!(
        "wrote {} entries to {}\n",
        ledger.len(),
        path.display()
    ));
    ExitCode::SUCCESS
}

/// Read the four sources under `root` and classify them.
///
/// This is the shared function the daemon's `improve` method answers from, so
/// the client and `replen improve analyse` classify the same four records through
/// the same code.
///
/// # Errors
///
/// Returns [`ImproveError`] when the board cannot be parsed, the integration
/// branch exists but cannot be read, a session log or gate log cannot be read,
/// or an item's diff cannot be taken.
pub fn analyse_workspace(
    root: &Path,
) -> Result<replen_base::replen_evals::analyst::Ledger, ImproveError> {
    let board_dir = root.join(WORKSPACE_MARKER).join("todo");
    let board = Board::read(root, &board_dir)?;
    let mut findings = board.findings();
    let mut seen: BTreeSet<(String, String)> = findings
        .iter()
        .map(|finding| (finding.item.clone(), finding.text.clone()))
        .collect();
    findings.extend(historical_findings(root, board.items(), &mut seen)?);
    let diffs = item_diffs(root, board.items())?;
    let events = session_events(root)?;
    let gates = gate_logs(root)?;
    let sources = Sources {
        board: findings,
        diffs,
        events,
        gates,
    };
    Ok(analyse(&sources, &PlanScope))
}

/// The board's scope language, resolved by the one matcher the plan owns.
struct PlanScope;

impl Scope for PlanScope {
    fn outside(&self, scope: &[String], changed: &[String]) -> Vec<String> {
        changed
            .iter()
            .filter(|path| {
                !scope
                    .iter()
                    .any(|glob| replen_base::replen_plan::matches(glob, path))
            })
            .cloned()
            .collect()
    }
}

/// Findings that a closed item carried in an earlier committed version.
///
/// The board keeps the current `findings` field, and a rework clears it. The
/// audits are still in the item's history, so the analyst reads the versions
/// where `findings:` changed instead of pretending a cleared field never held
/// a finding. The current text wins when both versions say the same thing.
fn historical_findings(
    root: &Path,
    items: &[BoardItem],
    seen: &mut BTreeSet<(String, String)>,
) -> Result<Vec<BoardFinding>, ImproveError> {
    let mut findings = Vec::new();
    for item in items {
        if item.state != "closed" {
            continue;
        }
        let commits = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["log", "--format=%H", "-Sfindings:", "--", &item.path])
            .output()
            .map_err(|source| ImproveError::Io {
                path: root.to_path_buf(),
                source,
            })?;
        if !commits.status.success() {
            continue;
        }
        for commit in String::from_utf8_lossy(&commits.stdout).lines() {
            let commit = commit.trim();
            if commit.is_empty() {
                continue;
            }
            let object = format!("{commit}:{}", item.path);
            let output = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["show", &object])
                .output()
                .map_err(|source| ImproveError::Io {
                    path: root.to_path_buf(),
                    source,
                })?;
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let Some(historical) = BoardItem::parse(&item.path, &text)? else {
                continue;
            };
            for finding in historical.findings {
                if seen.insert((finding.item.clone(), finding.text.clone())) {
                    findings.push(finding);
                }
            }
        }
    }
    Ok(findings)
}

/// Each item's frozen commit against the parent on the integration branch.
fn item_diffs(root: &Path, items: &[BoardItem]) -> Result<Vec<ItemDiff>, ImproveError> {
    let integration = integration_history(root)?;
    let mut diffs = Vec::new();
    for item in items {
        let Some(commit) = &item.commit else {
            continue;
        };
        let changed = git_changed_paths(root, commit, &integration)?;
        if changed.is_empty() {
            continue;
        }
        diffs.push(ItemDiff {
            item: item.id.clone(),
            scope: item.scope.clone(),
            changed,
            commit: Some(commit.clone()),
        });
    }
    Ok(diffs)
}

/// The namespace every branch the harness writes lives under.
///
/// `replen-git`'s `BRANCH_NAMESPACE` and the board's `BRANCH_NAMESPACE` in
/// `scripts/coord/dispatch.py` carry the same value. This crate cannot import
/// either: a dependency on `replen-git` is a manifest change, and the shared home
/// (`replen-core`) is not this item's to edit. The value is therefore spelled here
/// a third time, and this note is the record - a flip moves all three, and
/// [`integration_branch`] is the only place in this crate that reads it.
const BRANCH_NAMESPACE: &str = "replen";

/// The integration branch: the one `replen-git`'s `integration_branch()` names.
///
/// A function, not a literal at the call site, because the call site and the
/// fixtures below have to name the same branch. When they each spelled it, the
/// tool read a branch that did not exist and the suite stayed green: the tests
/// made their own branch, so they proved nothing about the branch the product
/// asks git for. Reading one value is what makes a flip move both.
fn integration_branch() -> String {
    format!("{BRANCH_NAMESPACE}/dev")
}

/// The commits on the integration branch's first-parent history.
///
/// A merge parent on this set is the integration parent. The lane is not on
/// it. This is the topology rule: the subject cannot be trusted, because a
/// lane merge may be named `fix(merge)` and a landing merge may be named
/// anything at all.
///
/// # A branch that cannot be read is a refusal, not an empty set
///
/// The answer here decides which parent a diff is taken against, so an empty
/// set is not neutral: it makes [`integration_parent`] fall through to the
/// first parent and attribute a lane merge to the wrong side. A wrong answer
/// is worse than a refusal, and silence is what let exactly that survive a
/// green gate for a whole round.
///
/// So a `rev-list` that fails while the branch exists is
/// [`ImproveError::IntegrationUnreadable`]. The one case that still answers an
/// empty set is a checkout with **no such ref at all** - no integration branch,
/// or not a repository - because there the module's own contract applies: an
/// absent source contributes no entries and never an invented one, and a fresh
/// checkout has no topology to read.
///
/// The two are told apart by asking git whether the ref exists, not by reading
/// `rev-list`'s stderr: a corrupt ref still resolves to a sha
/// (`rev-parse --verify` exits 0) while `rev-list` fails on the bad object,
/// and an absent ref fails both. That distinction is what keeps this from
/// becoming a second guess at git's error text.
fn integration_history(root: &Path) -> Result<BTreeSet<String>, ImproveError> {
    let branch = integration_branch();
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-list", "--first-parent", &branch])
        .output()
        .map_err(|source| ImproveError::Io {
            path: root.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        if !ref_exists(root, &branch) {
            return Ok(BTreeSet::new());
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(ImproveError::IntegrationUnreadable {
            branch,
            detail: if detail.is_empty() {
                String::from("git rev-list failed with no diagnostic")
            } else {
                detail
            },
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Whether `branch` exists as a local branch, without resolving its object.
///
/// `rev-parse --verify` answers a sha for a ref whose object is missing, which
/// is exactly the corrupt case [`integration_history`] has to tell from an
/// absent one. A directory that is not a repository answers nothing, and its
/// diagnostic is suppressed: the caller treats both as "no branch".
fn ref_exists(root: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success())
}

/// The parent a merge should be compared against: integration when it has one.
fn integration_parent<'a>(
    first: Option<&'a str>,
    second: Option<&'a str>,
    integration: &BTreeSet<String>,
) -> Option<&'a str> {
    match (first, second) {
        (Some(first), Some(second)) => {
            let first_on_integration = integration.contains(first);
            let second_on_integration = integration.contains(second);
            if second_on_integration && !first_on_integration {
                Some(second)
            } else {
                Some(first)
            }
        }
        (Some(first), None) => Some(first),
        (None, Some(second)) => Some(second),
        (None, None) => None,
    }
}

/// The paths a commit changed against its integration parent.
///
/// A commit the local clone does not have is skipped rather than fatal: the
/// board can name a commit from a worktree this checkout never fetched, and a
/// dry run over the board should still report the sources it can read. A git
/// process that cannot start is a cannot-run, not an empty diff.
fn git_changed_paths(
    root: &Path,
    commit: &str,
    integration: &BTreeSet<String>,
) -> Result<Vec<String>, ImproveError> {
    let parents = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["show", "-s", "--format=%P", commit])
        .output()
        .map_err(|source| ImproveError::Io {
            path: root.to_path_buf(),
            source,
        })?;
    if !parents.status.success() {
        return Ok(Vec::new());
    }
    let parents = String::from_utf8_lossy(&parents.stdout);
    let mut fields = parents.split_whitespace();
    let first = fields.next();
    let second = fields.next();
    let Some(base) = integration_parent(first, second, integration) else {
        return Ok(Vec::new());
    };
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--name-only", base, commit])
        .output()
        .map_err(|source| ImproveError::Io {
            path: root.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| {
            !line.starts_with(&format!("{WORKSPACE_MARKER}/"))
                && !line.starts_with(".replen/")
                && !line.starts_with("target/")
        })
        .map(str::to_owned)
        .collect())
}

/// Tool-call facts from every session store under the marker's `sessions/`.
fn session_events(root: &Path) -> Result<Vec<TraceEvent>, ImproveError> {
    let directory = root.join(WORKSPACE_MARKER).join("sessions");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ImproveError::Io {
                path: directory,
                source,
            });
        }
    };
    let mut events = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ImproveError::Io {
            path: directory.clone(),
            source,
        })?;
        let session_dir = entry.path();
        if !session_dir.is_dir() {
            continue;
        }
        let log = session_dir.join("events.sqlite");
        match fs::symlink_metadata(&log) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(ImproveError::Io { path: log, source });
            }
        }
        let store = Store::open_verified_read_only(&log, &directory).map_err(|source| {
            ImproveError::Store {
                path: log.clone(),
                source,
            }
        })?;
        let rows = store.read_all().map_err(|source| ImproveError::Store {
            path: log.clone(),
            source,
        })?;
        store.close().map_err(|source| ImproveError::Store {
            path: log.clone(),
            source,
        })?;
        let session = entry.file_name().to_string_lossy().into_owned();
        let relative = log.strip_prefix(root).unwrap_or(&log).to_string_lossy();
        events.extend(trace_events(&session, &relative, &rows));
    }
    Ok(events)
}

/// A timestamp as the analyst's unsigned millisecond position.
fn millis(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Turn stored events into the two call facts the analyst groups.
///
/// A started row opens a call; the matching finished row supplies its outcome.
/// An error row is its own fact, with `tool = "error"`, because the event
/// vocabulary records the code and not the tool that failed.
fn trace_events(
    session: &str,
    path: &str,
    rows: &[replen_base::replen_events::Event],
) -> Vec<TraceEvent> {
    let mut pending: BTreeMap<(String, String), VecDeque<TraceEvent>> = BTreeMap::new();
    let mut events = Vec::new();
    for row in rows {
        match &row.payload {
            Payload::ToolCallStarted {
                run,
                tool,
                arguments,
            } => {
                pending
                    .entry((run.to_string(), tool.clone()))
                    .or_default()
                    .push_back(TraceEvent {
                        session: session.to_owned(),
                        seq: row.seq.get(),
                        at: millis(row.ts.millis()),
                        tool: tool.clone(),
                        arguments: arguments.clone(),
                        ok: true,
                        code: None,
                        path: path.to_owned(),
                    });
            }
            Payload::ToolCallFinished { run, tool, ok, .. } => {
                let key = (run.to_string(), tool.clone());
                if let Some(mut call) = pending.get_mut(&key).and_then(VecDeque::pop_front) {
                    call.ok = *ok;
                    events.push(call);
                } else {
                    events.push(TraceEvent {
                        session: session.to_owned(),
                        seq: row.seq.get(),
                        at: millis(row.ts.millis()),
                        tool: tool.clone(),
                        arguments: String::new(),
                        ok: *ok,
                        code: None,
                        path: path.to_owned(),
                    });
                }
            }
            Payload::ErrorRecorded { code, .. } => {
                events.push(TraceEvent {
                    session: session.to_owned(),
                    seq: row.seq.get(),
                    at: millis(row.ts.millis()),
                    tool: String::from("error"),
                    arguments: code.clone(),
                    ok: false,
                    code: Some(code.clone()),
                    path: path.to_owned(),
                });
            }
            _ => {}
        }
    }
    for queue in pending.values_mut() {
        events.extend(queue.drain(..));
    }
    events
}

/// The gate logs under `target/gates`, with the failure the log shows.
fn gate_logs(root: &Path) -> Result<Vec<GateLog>, ImproveError> {
    let directory = root.join("target/gates");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ImproveError::Io {
                path: directory,
                source,
            });
        }
    };
    let mut logs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ImproveError::Io {
            path: directory.clone(),
            source,
        })?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "log") {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|source| ImproveError::Io {
            path: path.clone(),
            source,
        })?;
        let step = path.file_stem().map_or_else(
            || String::from("gate"),
            |stem| stem.to_string_lossy().into_owned(),
        );
        let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
        logs.push(GateLog {
            path: relative.into_owned(),
            step,
            exit: i32::from(gate_failed(&text)),
            text,
        });
    }
    logs.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(logs)
}

/// Whether a gate step's log records a failure.
fn gate_failed(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_end();
        line.starts_with("error:")
            || line.starts_with("error[")
            || line.trim() == "failures:"
            || line.starts_with("FAIL ")
            || line.contains("test result: FAILED")
            || line.contains("assertion failed")
    })
}

/// What the command could not read.
#[derive(Debug)]
pub enum ImproveError {
    /// The board or a record could not be parsed.
    Analyst(AnalystError),
    /// A path could not be read.
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A session log could not be opened or read.
    Store {
        /// The log path.
        path: PathBuf,
        /// The store's refusal.
        source: StoreError,
    },
    /// The integration branch exists but its history could not be read.
    ///
    /// A refusal rather than an empty set because the history decides which
    /// parent each item's diff is taken against: answering "nothing" would
    /// attribute a lane merge to the wrong side without a word. The
    /// integration history reader states the one case that legitimately
    /// answers nothing.
    IntegrationUnreadable {
        /// The branch the board names.
        branch: String,
        /// What git said.
        detail: String,
    },
}

impl fmt::Display for ImproveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Analyst(error) => write!(formatter, "{error}"),
            Self::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
            Self::Store { path, source } => write!(formatter, "{}: {source}", path.display()),
            Self::IntegrationUnreadable { branch, detail } => write!(
                formatter,
                "cannot read the integration branch `{branch}`, so no item's diff can be \
                 attributed: {detail}"
            ),
        }
    }
}

impl Error for ImproveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Analyst(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::Store { source, .. } => Some(source),
            Self::IntegrationUnreadable { .. } => None,
        }
    }
}

impl From<AnalystError> for ImproveError {
    fn from(error: AnalystError) -> Self {
        Self::Analyst(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replen_base::replen_core::{RunId, SessionId};
    use replen_base::replen_evals::analyst::{DefectClass, Source};
    use replen_base::replen_events::{Actor, EventDraft, Payload, Seq, Timestamp};
    use replen_base::replen_store::Store;
    use replen_base::replen_testkit::TempDir;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn git(root: &Path, args: &[&str]) -> Fallible {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(
                format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        Ok(())
    }

    fn git_output(root: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(
                format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into(),
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn git_repo(root: &Path) -> Fallible {
        git(root, &["init", "-q"])?;
        git(root, &["config", "user.email", "analyst@example.invalid"])?;
        git(root, &["config", "user.name", "analyst test"])?;
        Ok(())
    }

    fn board(root: &Path) -> Fallible {
        let todo = root.join(WORKSPACE_MARKER).join("todo");
        fs::create_dir_all(&todo)?;
        fs::write(
            todo.join("K3.9b.md"),
            "---\nid: K3.9b\nstate: closed\nscope: [\"crates/replen-knowledge/tests/golden.rs\"]\nfindings:\n  - \"the guard is untested; mutating it leaves 7/7 green\"\n---\n\n# K3.9b\n",
        )?;
        Ok(())
    }

    #[test]
    fn improve_parse_accepts_analyse_and_dry_run() -> Fallible {
        let invocation = parse(&["analyse", "--dry-run"])?.ok_or("help was not requested")?;
        assert!(invocation.dry_run);
        assert!(!parse(&["analyse"])?.ok_or("help")?.dry_run);
        assert!(parse::<&str>(&[]).is_err());
        assert!(parse(&["draw"]).is_err());
        Ok(())
    }

    #[test]
    fn improve_dry_run_writes_nothing() -> Fallible {
        let root = TempDir::new("improve-dry-run")?;
        board(root.path())?;
        let invocation = Invocation {
            root: root.path().to_path_buf(),
            dry_run: true,
        };
        assert_eq!(run(&invocation), ExitCode::SUCCESS);
        assert!(
            !root
                .path()
                .join(WORKSPACE_MARKER)
                .join("improve/ledger.json")
                .exists(),
            "the dry run wrote a ledger"
        );
        Ok(())
    }

    #[test]
    fn improve_without_dry_run_writes_the_ledger() -> Fallible {
        let root = TempDir::new("improve-write")?;
        board(root.path())?;
        let invocation = Invocation {
            root: root.path().to_path_buf(),
            dry_run: false,
        };
        assert_eq!(run(&invocation), ExitCode::SUCCESS);
        let path = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("improve/ledger.json");
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("claim-without-test"), "{text}");
        Ok(())
    }

    #[test]
    fn improve_reads_the_board_without_a_session_or_gate_directory() -> Fallible {
        let root = TempDir::new("improve-sources")?;
        board(root.path())?;
        let ledger = analyse_workspace(root.path())?;
        assert_eq!(
            ledger.count_of(replen_base::replen_evals::analyst::DefectClass::ClaimWithoutTest),
            1
        );
        Ok(())
    }

    #[test]
    fn improve_item_diffs_read_the_commit_against_its_parent() -> Fallible {
        let root = TempDir::new("improve-diffs")?;
        git_repo(root.path())?;
        fs::create_dir_all(root.path().join("src"))?;
        fs::write(root.path().join("base.txt"), "base\n")?;
        git(root.path(), &["add", "base.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "base"])?;
        fs::write(root.path().join("src/out.txt"), "item\n")?;
        git(root.path(), &["add", "src/out.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "item"])?;
        let commit = git_output(root.path(), &["rev-parse", "HEAD"])?;
        let item = BoardItem {
            id: String::from("A6.16"),
            path: format!("{WORKSPACE_MARKER}/todo/A6.16.md"),
            state: String::from("closed"),
            commit: Some(commit),
            scope: vec![String::from("src/**")],
            findings: Vec::new(),
        };
        let diffs = item_diffs(root.path(), &[item])?;
        assert_eq!(diffs.len(), 1, "{diffs:?}");
        assert_eq!(diffs[0].changed, vec![String::from("src/out.txt")]);
        Ok(())
    }

    #[test]
    fn improve_item_diffs_use_the_landing_merges_integration_parent() -> Fallible {
        let root = TempDir::new("improve-landing")?;
        git_repo(root.path())?;
        fs::write(root.path().join("base.txt"), "base\n")?;
        git(root.path(), &["add", "base.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "base"])?;
        let integration = integration_branch();
        git(root.path(), &["checkout", "-q", "-b", &integration])?;
        git(root.path(), &["checkout", "-q", "-b", "lane"])?;
        fs::write(root.path().join("item.txt"), "item\n")?;
        git(root.path(), &["add", "item.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "item"])?;
        git(root.path(), &["checkout", "-q", &integration])?;
        fs::write(root.path().join("other.txt"), "other lane\n")?;
        git(root.path(), &["add", "other.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "other lane"])?;
        git(
            root.path(),
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "feat(merge): land item",
                "lane",
            ],
        )?;
        let merge = git_output(root.path(), &["rev-parse", "HEAD"])?;
        let integration = integration_history(root.path())?;
        // Without this the case passes for the wrong reason: a landing merge's
        // first parent *is* the integration parent, so an empty history picks
        // the right side by accident and a wrong branch name stays green.
        // This assertion is what makes the history non-optional here.
        assert!(
            !integration.is_empty(),
            "the tool read no integration history, so the assertion below would \
             pass for the wrong reason"
        );
        let changed = git_changed_paths(root.path(), &merge, &integration)?;
        assert_eq!(changed, vec![String::from("item.txt")]);
        Ok(())
    }

    #[test]
    fn improve_item_diffs_use_the_lane_parent_for_a_fix_merge() -> Fallible {
        let root = TempDir::new("improve-lane-merge")?;
        git_repo(root.path())?;
        fs::write(root.path().join("base.txt"), "base\n")?;
        git(root.path(), &["add", "base.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "base"])?;
        let integration = integration_branch();
        git(root.path(), &["checkout", "-q", "-b", &integration])?;
        git(root.path(), &["checkout", "-q", "-b", "lane"])?;
        fs::write(root.path().join("item.txt"), "item\n")?;
        git(root.path(), &["add", "item.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "item"])?;
        git(root.path(), &["checkout", "-q", &integration])?;
        fs::write(root.path().join("other.txt"), "other lane\n")?;
        git(root.path(), &["add", "other.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "other lane"])?;
        git(root.path(), &["checkout", "-q", "lane"])?;
        git(
            root.path(),
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "fix(merge): keep the lane work",
                &integration,
            ],
        )?;
        let merge = git_output(root.path(), &["rev-parse", "HEAD"])?;
        let integration = integration_history(root.path())?;
        assert!(
            !integration.is_empty(),
            "the tool read no integration history, so the topology rule had \
             nothing to compare against"
        );
        let changed = git_changed_paths(root.path(), &merge, &integration)?;
        assert_eq!(changed, vec![String::from("item.txt")]);
        Ok(())
    }

    #[test]
    fn improve_reads_the_integration_branch_the_board_names() -> Fallible {
        // The defect this test exists for is not "the name is wrong". It is
        // that the name was wrong in production and every fixture built its
        // own `ai/dev`, so the suite proved nothing about the branch the tool
        // asks git for: `replen improve` read a branch that did not exist, got an
        // empty history, and attributed every lane merge to its first parent
        // without a word.
        //
        // So the fixture below builds the branch the product reads, and then
        // asserts the product found it. Revert the production call site to a
        // literal and the first assertion reds; leave the fixture building a
        // literal of its own and the second reds. The two values are one value
        // or this test does not pass.
        assert_eq!(integration_branch(), "replen/dev", "the namespace moved");

        let root = TempDir::new("improve-integration-name")?;
        git_repo(root.path())?;
        fs::write(root.path().join("base.txt"), "base\n")?;
        git(root.path(), &["add", "base.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "base"])?;
        let integration = integration_branch();
        git(root.path(), &["checkout", "-q", "-b", &integration])?;
        let tip = git_output(root.path(), &["rev-parse", "HEAD"])?;

        let history = integration_history(root.path())?;
        assert!(
            history.contains(&tip),
            "the tool read no history from `{integration}`, which the fixture \
             created: production and this fixture disagree about the branch. \
             history was {history:?}"
        );

        // And the old name answers nothing, which is what the tool did before
        // the rename and why it was silent.
        let old = root.path().join("old");
        fs::create_dir_all(&old)?;
        git_repo(&old)?;
        fs::write(old.join("base.txt"), "base\n")?;
        git(&old, &["add", "base.txt"])?;
        git(&old, &["commit", "-q", "-m", "base"])?;
        git(&old, &["checkout", "-q", "-b", "ai/dev"])?;
        assert!(
            integration_history(&old)?.is_empty(),
            "the tool answered for `ai/dev`, the branch it must no longer read"
        );
        Ok(())
    }

    #[test]
    fn improve_refuses_an_integration_branch_it_cannot_read() -> Fallible {
        // The residual silence this closes: `integration_history` used to
        // answer an empty set for *any* failed `rev-list`, so a corrupt
        // object store read as "no integration history" and every merge was
        // attributed to its first parent without a word. A wrong answer where
        // a refusal is available is the defect this whole item is about, so a
        // branch that exists and cannot be read now refuses.
        //
        // The branch is made to exist with a ref that resolves to a sha whose
        // object is absent - the shape `dispatch_test.py` uses for the same
        // reason. `rev-parse --verify` still answers the sha, so the case is
        // distinguishable from a branch that is simply not there, which is the
        // one case that still answers nothing.
        let root = TempDir::new("improve-unreadable")?;
        git_repo(root.path())?;
        fs::write(root.path().join("base.txt"), "base\n")?;
        git(root.path(), &["add", "base.txt"])?;
        git(root.path(), &["commit", "-q", "-m", "base"])?;

        let integration = integration_branch();
        let refs = root.path().join(".git/refs/heads").join(&integration);
        let parent = refs.parent().ok_or("the ref path has no parent")?;
        fs::create_dir_all(parent)?;
        fs::write(&refs, "1111111111111111111111111111111111111111\n")?;

        let refused = integration_history(root.path())
            .err()
            .ok_or("a branch that exists and cannot be read answered a history")?;
        let ImproveError::IntegrationUnreadable { branch, detail } = &refused else {
            return Err(format!("unexpected refusal: {refused}").into());
        };
        assert_eq!(branch, &integration);
        assert!(
            detail.contains("bad object"),
            "the refusal does not carry git's diagnostic: {detail}"
        );

        // And the item diffs built on it refuse too, rather than attributing a
        // merge to the wrong parent.
        let item = BoardItem {
            id: String::from("A6.16"),
            path: format!("{WORKSPACE_MARKER}/todo/A6.16.md"),
            state: String::from("closed"),
            commit: Some(git_output(root.path(), &["rev-parse", "HEAD"])?),
            scope: vec![String::from("src/**")],
            findings: Vec::new(),
        };
        assert!(
            item_diffs(root.path(), &[item]).is_err(),
            "the unreadable branch reached the diff and answered a parent"
        );
        Ok(())
    }

    #[test]
    fn improve_gate_logs_read_a_failed_step() -> Fallible {
        let root = TempDir::new("improve-gates")?;
        let gates = root.path().join("target/gates");
        fs::create_dir_all(&gates)?;
        fs::write(gates.join("check.log"), "running 1 test\nfailures:\n")?;
        let logs = gate_logs(root.path())?;
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].step, "check");
        assert_eq!(logs[0].exit, 1);
        let ledger = analyse(
            &Sources {
                gates: logs,
                ..Sources::default()
            },
            &PlanScope,
        );
        assert_eq!(ledger.count_of(DefectClass::ErrorInCommand), 1);
        Ok(())
    }

    #[test]
    fn improve_session_events_read_a_store_and_count_an_error_once() -> Fallible {
        let root = TempDir::new("improve-events")?;
        let session = SessionId::parse("sess_0000000000000000000000000a")?;
        let run = RunId::parse("run_0000000000000000000000000a")?;
        let directory = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions/sess_0000000000000000000000000a");
        fs::create_dir_all(&directory)?;
        let mut store = Store::open(directory.join("events.sqlite"))?;
        let rows = [
            EventDraft::new(
                Timestamp::from_millis(1),
                Actor::User,
                Payload::SessionCreated {
                    session,
                    title: String::from("analyst"),
                },
            ),
            EventDraft::new(
                Timestamp::from_millis(2),
                Actor::Tool {
                    tool: String::from("repl"),
                },
                Payload::ToolCallStarted {
                    run,
                    tool: String::from("repl"),
                    arguments: String::from("{}"),
                },
            ),
            EventDraft::new(
                Timestamp::from_millis(3),
                Actor::Tool {
                    tool: String::from("repl"),
                },
                Payload::ToolCallFinished {
                    run,
                    tool: String::from("repl"),
                    ok: true,
                    summary: String::from("ok"),
                },
            ),
            EventDraft::new(
                Timestamp::from_millis(4),
                Actor::System,
                Payload::ErrorRecorded {
                    session,
                    run: Some(run),
                    code: String::from("tool.failed"),
                    message: String::from("one"),
                },
            ),
            EventDraft::new(
                Timestamp::from_millis(5),
                Actor::System,
                Payload::ErrorRecorded {
                    session,
                    run: Some(run),
                    code: String::from("tool.failed"),
                    message: String::from("two"),
                },
            ),
        ];
        for (index, draft) in rows.iter().enumerate() {
            let draft = if index == 0 {
                draft.clone()
            } else {
                draft.clone().caused_by(Seq::new(u64::try_from(index)?)?)
            };
            store.append(&draft)?;
        }
        store.close()?;
        let events = session_events(root.path())?;
        assert_eq!(events.len(), 3, "{events:?}");
        let ledger = analyse(
            &Sources {
                events,
                ..Sources::default()
            },
            &PlanScope,
        );
        assert_eq!(ledger.count_of(DefectClass::RepeatedToolCall), 0);
        assert_eq!(ledger.count_of(DefectClass::ErrorInCommand), 2);
        Ok(())
    }

    #[test]
    fn improve_recovers_a_finding_the_board_cleared() -> Fallible {
        let root = TempDir::new("improve-history")?;
        git_repo(root.path())?;
        let todo = root.path().join(WORKSPACE_MARKER).join("todo");
        fs::create_dir_all(&todo)?;
        let path = todo.join("H8.3.md");
        fs::write(
            &path,
            "---\nid: H8.3\nstate: closed\nscope: [\"crates/replen-telemetry/**\"]\nfindings:\n  - \"spend.rs says the cache column is not drawn when model_lines already draws cached\"\n---\n",
        )?;
        git(
            root.path(),
            &["add", &format!("{WORKSPACE_MARKER}/todo/H8.3.md")],
        )?;
        git(root.path(), &["commit", "-q", "-m", "finding"])?;
        fs::write(
            &path,
            "---\nid: H8.3\nstate: closed\nscope: [\"crates/replen-telemetry/**\"]\nfindings: []\n---\n",
        )?;
        git(
            root.path(),
            &["add", &format!("{WORKSPACE_MARKER}/todo/H8.3.md")],
        )?;
        git(root.path(), &["commit", "-q", "-m", "cleared"])?;
        let ledger = analyse_workspace(root.path())?;
        let entry = ledger
            .entries()
            .iter()
            .find(|entry| entry.class == DefectClass::DocContradictsCode)
            .ok_or("the cleared finding was not recovered")?;
        assert_eq!(entry.source, Source::BoardFindings);
        let board = Board::read(root.path(), &todo)?;
        let mut seen = BTreeSet::new();
        let recovered = historical_findings(root.path(), board.items(), &mut seen)?;
        assert!(
            recovered
                .iter()
                .any(|finding| finding.text.contains("says the")),
            "{recovered:?}"
        );
        Ok(())
    }
}
