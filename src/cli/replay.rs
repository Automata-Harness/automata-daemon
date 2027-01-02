//! `replen replay`: fold a session's log twice and compare the states.
//!
//! ADR-0002 makes reproducibility binding: the same log yields the same state,
//! twice. That is a property, and a property is checked by doing it rather than
//! by asserting it in prose. This verb is the doing.
//!
//! Two replays of one log, both from zero, both through
//! [`Store::replay`](replen_base::replen_store::Store::replay) - which takes no clock, opens no
//! socket and calls no model - and their fingerprints compared. A difference is
//! a defect in a projection, and the report prints both fingerprints so the
//! defect can be reported to whoever owns it.
//!
//! # Where the runs parted
//!
//! A mismatch that says only "different" tells a reader nothing they can act
//! on. Both states are rendered to their canonical text, and the first line
//! that differs is named with the two lines beside it: the first divergence,
//! which is where a projection defect begins. The fingerprints stay, because
//! they are what two runs of this command compare.
//!
//! # Where a session's log lives
//!
//! `<root>/<marker>/sessions/<id>/events.sqlite`, which is the layout `SPEC.md`
//! section 3 declares (`sessions/` holds "event logs and artifacts",
//! gitignored). The session id is a directory name and is validated as one: a
//! `--session ../../etc` would otherwise read a log outside the workspace, and
//! a command that can be talked into reading an arbitrary file is a command
//! that has no business being run by an agent.
//!
//! The location has a consequence that belongs where the log is read: it is
//! inside the workspace the kernel is granted read-write, so the process the
//! log records can rewrite it. This verb proves that a log replays identically;
//! it cannot prove that the log was not altered before it was read.
//! `crates/replen-cli/src/run.rs` states the same residual beside the write.
//!
//! What the verb can prove is that the read did not follow a planted name. The
//! log and the `-wal`/`-shm` siblings SQLite derives from it are resolved once
//! by [`Store::open_verified_read_only`]: a symlink, a non-regular file and a
//! file with more than one name are refused, naming the path. The read is made
//! from a private copy, because a pinned descriptor cannot see an
//! un-checkpointed WAL; the host log is not migrated, checkpointed or written.
//! The copy lives under `<root>/<marker>/sessions`, the state directory `replen run`
//! writes, and the store never picks that root from the environment. The read
//! is a snapshot as of the copy, and the WAL it recovers is the copy's.
//! `replen-session`'s resume uses the same open, so the two readers cannot
//! drift.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_store::{Fingerprint, Projections, Store, StoreError};

use crate::cli::output;
use crate::cli::session::session_component;

/// The usage text.
pub const USAGE: &str = "\
usage: replen replay --session <id> [options]

Replay one session's event log twice and compare the two projection
fingerprints. Both replays fold from zero with no clock, no socket and no
model, so a difference is a defect in a projection rather than in the log.

options:
  --session <id>       the session to replay (required)
  --assert-identical   compare the two fingerprints; exit 1 when they differ
  --root <dir>         the workspace root (default: the current directory)
  -h, --help           this text

exit codes:
  0  the log replayed, and the two fingerprints are identical
  1  the two fingerprints differ; both are printed with the first divergence
  2  the command could not run: no such session, or the log is unreadable
";

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    session: String,
    root: PathBuf,
    assert_identical: bool,
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let invocation = match parse(args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => {
            output::out(USAGE);
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            output::err(&format!("replen replay: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };

    run(&invocation)
}

/// Parse the arguments after `replen replay`.
///
/// `Ok(None)` is `--help`; a missing `--session` is an error rather than a
/// help screen, because a verb that was named without its required option did
/// nothing and must not exit 0.
fn parse<I, S>(args: I) -> Result<Option<Invocation>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let mut session: Option<String> = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut assert_identical = false;

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--assert-identical" => assert_identical = true,
            "--session" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--session needs an id".to_owned())?;
                session = Some(value.as_ref().to_owned());
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--root needs a directory".to_owned())?;
                root = PathBuf::from(value.as_ref());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }

    let session = session.ok_or_else(|| {
        "replay needs --session <id>; a replay of nothing asserts nothing".to_owned()
    })?;
    check_session_name(&session)?;
    // The writers spell the directory with `SessionId::to_string`, so an
    // identifier's alias and the identifier itself are one log. Resolve it
    // once, here, and every path and message below names the same directory.
    // A short fixture name is not an identifier and is kept as given.
    let session = session_component(&session);

    Ok(Some(Invocation {
        session,
        root,
        assert_identical,
    }))
}

/// Refuse a session name that is not a directory name.
///
/// The id becomes a path component, so the check is about paths and not about
/// the identifier vocabulary: `fixture` is a legitimate fixture name even
/// though it is not a `sess_` identifier, and `../x` is never legitimate.
pub(crate) fn check_session_name(session: &str) -> Result<(), String> {
    if session.is_empty() {
        return Err("--session needs a non-empty id".to_owned());
    }
    if session == "." || session == ".." {
        return Err(format!("`{session}` is not a session id"));
    }
    let allowed = session
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character));
    if !allowed {
        return Err(format!(
            "`{session}` is not a session id: use letters, digits, `.`, `_` and `-`"
        ));
    }
    Ok(())
}

/// The log file for a session.
///
/// Public because the client's `/replay` question names the same file, and
/// `crates/replen-daemon/src/replay.rs` holds the two derivations to one path:
/// a question that names a file the read does not open is a question about
/// nothing.
#[must_use]
pub fn log_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session)
        .join("events.sqlite")
}

/// The workspace state directory a replay's private copy lives under.
///
/// This is the same `<root>/<marker>/sessions` that `replen run` and `replen doctor`
/// call
/// the session state directory. The store is handed it rather than resolving a
/// temporary directory itself.
fn scratch_root(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("sessions")
}

/// Remove the private copy, reporting a failure without changing the verdict.
///
/// A copy that cannot be removed is left in the state directory and named on
/// stderr. The read succeeded; a full or unwritable state directory is not a
/// reason to report the log as unreadable.
fn close_read(store: Store) {
    if let Err(error) = store.close() {
        output::err(&format!(
            "replen replay: the read-only copy was left behind: {error}\n"
        ));
    }
}

/// One replayed state: its fingerprint and the text the fingerprint hashes.
///
/// The canonical text is kept beside the fingerprint because a mismatch needs
/// to name where the runs parted, and a hash cannot. The text is the ground
/// truth the fingerprint is derived from, so the two cannot disagree.
struct Folded {
    fingerprint: Fingerprint,
    canonical: String,
}

impl Folded {
    fn of(projections: &Projections) -> Self {
        Self {
            fingerprint: projections.fingerprint(),
            canonical: projections.canonical_text(),
        }
    }
}

/// The first line at which two canonical renderings differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    /// The one-based line number both replays reach before they differ.
    pub line: u64,
    /// The line the first replay rendered.
    pub first: String,
    /// The line the second replay rendered.
    pub second: String,
}

/// What two replays of one log said about each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The session whose log was replayed.
    pub session: String,
    /// How many events the log holds.
    pub events: u64,
    /// The last sequence applied, or `-` when the log is empty.
    pub head: String,
    /// The first replay's fingerprint, as sixteen hex digits.
    pub first: String,
    /// The second replay's fingerprint, as sixteen hex digits.
    pub second: String,
    /// Whether the two folds produced the same state.
    pub identical: bool,
    /// Where the two canonical renderings first differ, when they do.
    pub divergence: Option<Divergence>,
}

impl Report {
    /// The report a reader sees: both fingerprints, the verdict, and - on a
    /// mismatch - the first divergence with the two lines beside it.
    ///
    /// Both fingerprints are always printed, including when they agree, so a
    /// reader can compare two runs of this command as well as the two replays
    /// inside one.
    #[must_use]
    pub fn render(&self) -> String {
        if self.identical {
            return format!(
                "session {session}: {events} events, head {head}\n\
                 replay 1  {first}\n\
                 replay 2  {second}\n\
                 identical\n",
                session = self.session,
                events = self.events,
                head = self.head,
                first = self.first,
                second = self.second,
            );
        }
        let mut text = format!(
            "replen replay: session {session} is not reproducible\n\
             {events} events, head {head}\n\
             replay 1  {first}\n\
             replay 2  {second}\n",
            session = self.session,
            events = self.events,
            head = self.head,
            first = self.first,
            second = self.second,
        );
        if let Some(divergence) = &self.divergence {
            let _ = write!(
                text,
                "first divergence at line {line}:\n\
                 \x20 replay 1  {first}\n\
                 \x20 replay 2  {second}\n",
                line = divergence.line,
                first = divergence.first,
                second = divergence.second,
            );
        }
        text.push_str("the same log folded twice gave two states; this is a projection defect\n");
        text
    }
}

/// What the command could not do.
#[derive(Debug)]
pub enum ReplayError {
    /// The session name was not a directory name.
    InvalidSession(String),
    /// The session's log does not exist.
    NoSession {
        /// The session that was named.
        session: String,
        /// The log file that is absent.
        path: PathBuf,
    },
    /// The log could not be opened.
    Open {
        /// The log file.
        path: PathBuf,
        /// The store's refusal.
        error: StoreError,
    },
    /// The first fold refused.
    Replay {
        /// The log file.
        path: PathBuf,
        /// The store's refusal.
        error: StoreError,
    },
    /// The event count could not be read.
    Count {
        /// The log file.
        path: PathBuf,
        /// The store's refusal.
        error: StoreError,
    },
    /// The second fold refused.
    Second {
        /// The log file.
        path: PathBuf,
        /// The store's refusal.
        error: StoreError,
    },
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSession(session) => {
                write!(formatter, "`{session}` is not a session id")
            }
            Self::NoSession { session, path } => write!(
                formatter,
                "no session `{session}`: {} does not exist",
                path.display()
            ),
            Self::Open { path, error } => {
                write!(formatter, "cannot open {}: {error}", path.display())
            }
            Self::Replay { path, error } => {
                write!(formatter, "cannot replay {}: {error}", path.display())
            }
            Self::Count { path, error } => write!(
                formatter,
                "cannot count the events in {}: {error}",
                path.display()
            ),
            Self::Second { path, error } => write!(
                formatter,
                "the second replay of {} failed: {error}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ReplayError {}

/// Replay one session twice and report the two fingerprints.
///
/// This is the shared function the daemon's `replay` method answers from, so
/// the client and `replen replay` fold the same log through the same code.
///
/// # Errors
///
/// Returns [`ReplayError`] when the session is not a directory name, the log is
/// absent or unreadable, or either fold refuses.
pub fn report(root: &Path, session: &str) -> Result<Report, ReplayError> {
    check_session_name(session).map_err(ReplayError::InvalidSession)?;
    let session = session_component(session);
    report_with(root, &session, |store| {
        store.replay().map(|projections| Folded::of(&projections))
    })
}

/// The command body, with the second fold supplied.
///
/// The production caller passes the store's own `replay`; a test passes a
/// closure that answers a different state and drives the same body, the same
/// comparison and the same divergence. That is what makes the second fold
/// falsifiable: a mutation that ignores `second` and returns the first state
/// turns the test's divergent answer into `Identical`, so the test reports a
/// match where it must report a first divergence. A projection that folds one
/// log two ways cannot be manufactured from outside, so the closure is the only
/// seam that reaches the divergent branch.
fn report_with<F>(root: &Path, session: &str, second: F) -> Result<Report, ReplayError>
where
    F: FnOnce(&Store) -> Result<Folded, StoreError>,
{
    let path = log_path(root, session);

    let store = Store::open_verified_read_only(&path, scratch_root(root)).map_err(|error| {
        if let StoreError::Io { error: cause, .. } = &error
            && cause.kind() == std::io::ErrorKind::NotFound
        {
            return ReplayError::NoSession {
                session: session.to_owned(),
                path: path.clone(),
            };
        }
        ReplayError::Open {
            path: path.clone(),
            error,
        }
    })?;

    let first = store.replay().map_err(|error| ReplayError::Replay {
        path: path.clone(),
        error,
    })?;
    let events = store.len().map_err(|error| ReplayError::Count {
        path: path.clone(),
        error,
    })?;
    let head = first
        .head()
        .map_or_else(|| String::from("-"), |seq| seq.to_string());
    let first = Folded::of(&first);
    let second = second(&store).map_err(|error| ReplayError::Second {
        path: path.clone(),
        error,
    })?;
    close_read(store);
    Ok(compare(session.to_owned(), events, head, &first, &second))
}

/// Compare two folded states and build the report.
fn compare(session: String, events: u64, head: String, first: &Folded, second: &Folded) -> Report {
    let identical = first.canonical == second.canonical;
    let divergence = if identical {
        None
    } else {
        first_divergence(&first.canonical, &second.canonical)
    };
    Report {
        session,
        events,
        head,
        first: first.fingerprint.to_string(),
        second: second.fingerprint.to_string(),
        identical,
        divergence,
    }
}

/// The first line at which two canonical renderings differ.
///
/// Returns `None` when the strings are equal. A side that ended earlier
/// diverges with an empty line, so an extra trailing row is reported rather
/// than read as a match.
fn first_divergence(first: &str, second: &str) -> Option<Divergence> {
    if first == second {
        return None;
    }
    let mut left = first.lines();
    let mut right = second.lines();
    let mut line = 1;
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) => {
                if left != right {
                    return Some(Divergence {
                        line,
                        first: left.to_owned(),
                        second: right.to_owned(),
                    });
                }
            }
            (Some(left), None) => {
                return Some(Divergence {
                    line,
                    first: left.to_owned(),
                    second: String::new(),
                });
            }
            (None, Some(right)) => {
                return Some(Divergence {
                    line,
                    first: String::new(),
                    second: right.to_owned(),
                });
            }
            (None, None) => return None,
        }
        line += 1;
    }
}

/// Replay, compare and report.
fn run(invocation: &Invocation) -> ExitCode {
    let report = match report(&invocation.root, &invocation.session) {
        Ok(report) => report,
        Err(error) => {
            output::err(&format!("replen replay: {error}\n"));
            return ExitCode::from(2);
        }
    };

    if !invocation.assert_identical {
        output::out(&format!(
            "session {}: {} events, head {}, fingerprint {}\n",
            report.session, report.events, report.head, report.first
        ));
        return ExitCode::SUCCESS;
    }

    let text = report.render();
    if report.identical {
        output::out(&text);
        ExitCode::SUCCESS
    } else {
        output::err(&text);
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Option<Invocation>, String> {
        parse(args.iter().copied())
    }

    fn folded(text: &str) -> Folded {
        Folded {
            fingerprint: Fingerprint::of(text),
            canonical: text.to_owned(),
        }
    }

    #[test]
    fn a_session_and_the_flag_parse() -> Result<(), String> {
        let invocation = parse_args(&["--session", "fixture", "--assert-identical"])?
            .ok_or("the invocation must parse")?;
        assert_eq!(invocation.session, "fixture");
        assert!(invocation.assert_identical);
        Ok(())
    }

    #[test]
    fn a_missing_session_is_an_error_not_help() {
        let Err(error) = parse_args(&["--assert-identical"]) else {
            panic!("a replay with no session must be refused");
        };
        assert!(error.contains("--session"), "{error}");
    }

    #[test]
    fn a_traversing_session_name_is_refused() {
        for name in ["../etc", "a/b", "..", ".", ""] {
            let Err(error) = parse_args(&["--session", name]) else {
                panic!("`{name}` must be refused as a session id");
            };
            assert!(error.contains("session"), "{error}");
        }
    }

    #[test]
    fn a_fixture_name_is_a_legitimate_session_id() -> Result<(), String> {
        for name in ["fixture", "sess_0000000000000000000000000a", "run-2.1"] {
            parse_args(&["--session", name])?.ok_or("the invocation must parse")?;
        }
        Ok(())
    }

    #[test]
    fn two_equal_states_are_identical() {
        let report = compare(
            String::from("fixture"),
            3,
            String::from("3"),
            &folded("state"),
            &folded("state"),
        );
        assert!(report.identical);
        assert_eq!(report.divergence, None);
        let text = report.render();
        assert!(text.contains("identical"), "{text}");
        assert!(
            text.contains(&Fingerprint::of("state").to_string()),
            "{text}"
        );
    }

    #[test]
    fn two_different_states_diverge_and_name_the_first_diverging_line() {
        let first = "head=3\nsessions=1\n";
        let second = "head=3\nsessions=2\n";
        let report = compare(
            String::from("fixture"),
            3,
            String::from("3"),
            &folded(first),
            &folded(second),
        );
        assert!(!report.identical);
        let divergence = report
            .divergence
            .as_ref()
            .unwrap_or_else(|| panic!("a mismatch must name where the runs parted"));
        assert_eq!(divergence.line, 2, "the first line that differs is line 2");
        assert_eq!(divergence.first, "sessions=1");
        assert_eq!(divergence.second, "sessions=2");
        let text = report.render();
        assert!(text.contains("not reproducible"), "{text}");
        assert!(text.contains("first divergence at line 2"), "{text}");
        assert!(
            text.contains("sessions=1") && text.contains("sessions=2"),
            "{text}"
        );
        assert!(
            text.contains(&Fingerprint::of(first).to_string())
                && text.contains(&Fingerprint::of(second).to_string()),
            "{text}"
        );
    }

    #[test]
    fn a_second_fold_with_a_different_state_reports_the_divergence() -> Result<(), String> {
        // The property the verb exists for: the verdict compares the *second*
        // fold's state. Ignoring the second fold would make this test see a
        // match where it must see a divergence.
        let first = "head=1\n";
        let second = "head=2\n";
        let report = compare(
            String::from("fixture"),
            1,
            String::from("1"),
            &folded(first),
            &folded(second),
        );
        assert!(!report.identical);
        assert_eq!(report.divergence.map(|divergence| divergence.line), Some(1));
        Ok(())
    }

    #[test]
    fn the_command_body_reports_a_mismatch_when_its_second_fold_differs()
    -> Result<(), Box<dyn std::error::Error>> {
        // The previous tests pass folded states to `compare` and never reach
        // the command body. This one drives the real read-only open and the
        // real first fold, and supplies only the second fold, which answers a
        // state the log did not produce. Replacing the second fold with the
        // first (`Ok(Folded::of(&first))`) makes this assertion fail, because
        // the command would then report the log identical.
        let root = replen_base::replen_testkit::TempDir::new("replay-command-divergent")?;
        let directory = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("fixture");
        std::fs::create_dir_all(&directory)?;
        // Opening the store applies the schema, so the file is a real log the
        // command's read-only open accepts.
        let store = Store::open(directory.join("events.sqlite"))?;
        drop(store);

        let report = report_with(root.path(), "fixture", |_| {
            Ok(folded("a state this log did not fold to"))
        })?;
        assert!(
            !report.identical,
            "the command's own divergent branch must report a mismatch"
        );
        assert!(
            report.divergence.is_some(),
            "the mismatch must name the first divergence"
        );
        Ok(())
    }

    #[test]
    fn a_missing_log_names_the_session_and_the_path() {
        let error = report(Path::new("/nonexistent-u9d2"), "fixture").err();
        let Some(ReplayError::NoSession { session, path }) = error else {
            panic!("a missing log must be a NoSession refusal");
        };
        assert_eq!(session, "fixture");
        assert!(path.ends_with("sessions/fixture/events.sqlite"));
    }

    #[test]
    fn a_traversing_session_is_refused_before_a_path_is_built() {
        let error = report(Path::new("."), "../etc").err();
        assert!(
            matches!(error, Some(ReplayError::InvalidSession(_))),
            "{error:?}"
        );
    }

    #[test]
    fn the_log_path_is_the_sessions_layout() {
        let path = log_path(Path::new("/workspace"), "fixture");
        assert_eq!(
            path,
            Path::new("/workspace")
                .join(WORKSPACE_MARKER)
                .join("sessions/fixture/events.sqlite")
        );
    }
}
