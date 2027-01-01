//! `replen finish`: the session report and the proposed diff, never a promotion.
//!
//! A session that has ended is read back from the log it wrote. The fold is
//! `replen-telemetry`'s - the per-command projection and the judgments - and this
//! verb does no measurement of its own except the raw command distribution,
//! which is the tool names the log records and not a cost. The result is two
//! documents:
//!
//! - `finish.toml`, the report, a versioned document the daemon's `replend finish`
//!   and any later reader can fold again; and
//! - `finish-prompt.md`, the prompt the session's model is sent, with the
//!   observations [`replen_base::replen_skills::author::observe`] derived from that report rendered
//!   into it.
//!
//! When the model has answered with a draft (`--draft <file>`), the same
//! command writes it into `<marker>/skill-drafts/proposed/`. That is the whole
//! change: `/finish` never promotes. The draft is tested against held-out tasks
//! and promoted through the authoring verbs, with the prompt's version and
//! fingerprint bumped there.
//!
//! # What the log does not carry
//!
//! The context section share is a fact the compiler holds, not one the log
//! writes yet: `docs/protocol.md` says the daemon is the one reader that holds
//! the compile reports and that a producer for the bytes is a later slice
//! (`H9.2c` measured the bytes, `H9.2f` is the daemon-side reader). A
//! recorded session therefore reports no section row, and the report says zero
//! rather than inventing a share. The engine still derives the observation
//! when a caller supplies rows (the daemon's `finish_` tests construct them).
//!
//! The raw distribution is the `tool` name each `tool_call.started` row
//! carries; today both dispatchers write only `repl`, so it is one row. It is
//! printed as it is: no equivalence is inferred from it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_events::{Payload, Seq};
use replen_base::replen_skills::Author;
use replen_base::replen_skills::author::{
    CommandUse, DraftInput, FinishOutcome, FinishRegistry, PairwisePreference, RecordedFailure,
    ReportedVerdict, SessionReport, finish,
};
use replen_base::replen_store::Store;
use replen_base::replen_telemetry::{CommandKind, JudgmentReport, SessionTelemetry};

use crate::cli::output;
use crate::cli::session::session_component;

/// The usage text.
#[must_use]
pub fn usage() -> String {
    format!(
        "\
usage: replen finish --session <id> [options]

Read one recorded session's log, write its report and the prompt a finish turn
sends, and write the model's proposed diff into `{WORKSPACE_MARKER}/skill-drafts` when one is
given. The report carries the H9.2 projection and the H9.2e verdicts,
disagreements and preference; the prompt names only observations a named datum
supports.

options:
  --session <id>      the session to finish (required)
  --draft <file>      the model's proposed diff, when it made one
  --registry <file>   the capability registry's declarations; empty when absent
  --root <dir>        the workspace root (default: the current directory)
  -h, --help          this text

Promotion is not this verb's. A proposal is tested against held-out tasks and
promoted through the authoring verbs, which bump the prompt's version and
fingerprint. `--promote` is refused here.

exit codes:
  0  the report was written and, when a draft was given, the draft was written
  1  a proposal was refused: it had no observation, or a kind no table holds
  2  the command could not run: no such session, an unreadable log, or bad usage
"
    )
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    session: String,
    draft: Option<PathBuf>,
    registry: Option<PathBuf>,
    root: PathBuf,
}

/// Why the verb refused.
#[derive(Debug)]
pub enum FinishError {
    /// The command line was wrong.
    Usage(String),
    /// `--promote` was asked for.
    PromotionIsNotFinishs,
    /// The session name is not a directory name.
    InvalidSession(String),
    /// The session's log does not exist.
    NoSession {
        /// The session that was named.
        session: String,
        /// The log file that is absent.
        path: PathBuf,
    },
    /// The session's log could not be read.
    Session(String),
    /// A document could not be read or written.
    Io {
        /// The path.
        path: PathBuf,
        /// The operating system's reason.
        source: std::io::Error,
    },
    /// The finish engine refused the draft.
    Refused(replen_base::replen_skills::AuthorError),
}

impl std::fmt::Display for FinishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(message) | Self::Session(message) | Self::InvalidSession(message) => {
                f.write_str(message)
            }
            Self::PromotionIsNotFinishs => f.write_str(
                "`--promote` is not this verb's step: a proposed diff is tested against held-out \
                 tasks and promoted through the authoring verbs, which bump the prompt's version \
                 and fingerprint",
            ),
            Self::NoSession { session, path } => write!(
                f,
                "no session `{session}`: {} does not exist",
                path.display()
            ),
            Self::Io { path, source } => write!(f, "cannot write {}: {source}", path.display()),
            Self::Refused(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for FinishError {}

impl From<replen_base::replen_skills::AuthorError> for FinishError {
    fn from(error: replen_base::replen_skills::AuthorError) -> Self {
        Self::Refused(error)
    }
}

/// Run the verb and return the process exit code.
pub fn main(args: &[String]) -> ExitCode {
    let invocation = match parse(args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => {
            output::out(&usage());
            return ExitCode::SUCCESS;
        }
        Err(FinishError::Usage(message)) => {
            output::err(&format!("replen finish: {message}\n\n{}", usage()));
            return ExitCode::from(2);
        }
        Err(error) => {
            output::err(&format!("replen finish: {error}"));
            return ExitCode::from(2);
        }
    };
    match run(&invocation) {
        Ok(summary) => {
            output::out(&summary);
            ExitCode::SUCCESS
        }
        Err(FinishError::Refused(error)) => {
            output::err(&format!("replen finish: {error}"));
            ExitCode::from(1)
        }
        Err(error) => {
            output::err(&format!("replen finish: {error}"));
            ExitCode::from(2)
        }
    }
}

/// Parse the words after `replen finish`.
fn parse(args: &[String]) -> Result<Option<Invocation>, FinishError> {
    let mut session: Option<String> = None;
    let mut draft: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => return Ok(None),
            "--promote" => return Err(FinishError::PromotionIsNotFinishs),
            "--session" => {
                index += 1;
                session = Some(
                    args.get(index)
                        .ok_or_else(|| FinishError::Usage(String::from("--session needs an id")))?
                        .clone(),
                );
            }
            "--draft" => {
                index += 1;
                draft = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    FinishError::Usage(String::from("--draft needs a file"))
                })?));
            }
            "--registry" => {
                index += 1;
                registry = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    FinishError::Usage(String::from("--registry needs a file"))
                })?));
            }
            "--root" => {
                index += 1;
                root = PathBuf::from(
                    args.get(index)
                        .ok_or_else(|| FinishError::Usage(String::from("--root needs a dir")))?,
                );
            }
            other => {
                return Err(FinishError::Usage(format!("unknown argument `{other}`")));
            }
        }
        index += 1;
    }
    let session =
        session.ok_or_else(|| FinishError::Usage(String::from("--session is required")))?;
    Ok(Some(Invocation {
        session,
        draft,
        registry,
        root,
    }))
}

/// The workspace state directory, the layout `replen run` writes.
fn state_root(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("sessions")
}

/// A session's log path.
fn log_path(root: &Path, session: &str) -> PathBuf {
    state_root(root)
        .join(session_component(session))
        .join("events.sqlite")
}

/// Fold a recorded log into the report a finish turn reads.
///
/// Every row comes from a named event or from `replen-telemetry`'s projection:
///
/// - `requests` counts `model_call.started` rows;
/// - `commands` is the raw `tool_call.started` distribution by tool name;
/// - `failures` is the projection's failures, attributed to a kind;
/// - `verdicts` and `preference` are `JudgmentReport`'s, in log order;
/// - `sections` is empty: the log carries no compile reports (see the module
///   documentation).
fn report_of(session: &str, events: &[replen_base::replen_events::Event]) -> SessionReport {
    let telemetry = SessionTelemetry::project(events);
    let judgments = JudgmentReport::project(events);
    let mut report = SessionReport::new(session);
    let mut commands: BTreeMap<String, u64> = BTreeMap::new();
    // A failure's cause is the command row before it, so the tool name is
    // resolved from that row: the observation names the capability that failed,
    // not only its kind. A cause that does not resolve falls back to the kind.
    let mut command_of: BTreeMap<Seq, String> = BTreeMap::new();
    let mut cause_of: BTreeMap<Seq, Option<Seq>> = BTreeMap::new();
    for event in events {
        match &event.payload {
            Payload::ModelCallStarted { .. } => {
                report.requests = report.requests.saturating_add(1);
            }
            Payload::ToolCallStarted { tool, .. } | Payload::ToolCallFinished { tool, .. } => {
                if matches!(&event.payload, Payload::ToolCallStarted { .. }) {
                    *commands.entry(tool.clone()).or_insert(0) += 1;
                }
                command_of.insert(event.seq, tool.clone());
            }
            Payload::ErrorRecorded { .. } => {
                cause_of.insert(event.seq, event.causation);
            }
            _ => {}
        }
    }
    report.commands = commands
        .into_iter()
        .map(|(name, calls)| CommandUse { name, calls })
        .collect();
    for kind in CommandKind::ALL {
        for failure in &telemetry.command(kind).failures {
            let command = cause_of
                .get(&failure.seq)
                .and_then(|cause| *cause)
                .and_then(|cause| command_of.get(&cause).cloned())
                .unwrap_or_else(|| kind.as_wire().to_owned());
            report.failures.push(RecordedFailure {
                command,
                code: failure.code.clone(),
                seq: failure.seq.get(),
            });
        }
    }
    report.verdicts = judgments
        .verdicts()
        .iter()
        .map(|verdict| ReportedVerdict {
            label: verdict.label.clone(),
            claim: verdict.claim,
            check: verdict.check,
            evidence: verdict.evidence.clone(),
        })
        .collect();
    report.preference = judgments
        .preferences()
        .last()
        .map(|preference| PairwisePreference {
            left: preference.left.clone(),
            right: preference.right.clone(),
            chosen: preference.chosen.clone(),
        });
    report
}

/// Read a document, naming the path in the refusal.
fn read(path: &Path) -> Result<String, FinishError> {
    std::fs::read_to_string(path).map_err(|source| FinishError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Write a document, naming the path in the refusal.
fn write(path: &Path, text: &str) -> Result<(), FinishError> {
    std::fs::write(path, text).map_err(|source| FinishError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The session directory a finish writes beside the log.
fn session_directory(root: &Path, session: &str) -> PathBuf {
    state_root(root).join(session_component(session))
}

/// The `finish.toml` a finish writes.
#[must_use]
pub fn report_path(root: &Path, session: &str) -> PathBuf {
    session_directory(root, session).join("finish.toml")
}

/// The `finish-prompt.md` a finish writes.
#[must_use]
pub fn prompt_path(root: &Path, session: &str) -> PathBuf {
    session_directory(root, session).join("finish-prompt.md")
}

/// Where the finish turn leaves the model's draft, beside its report.
///
/// It is `finish-draft.toml`, the `DraftInput` document the model answered
/// with. `replen finish --draft` reads the same document from wherever the caller
/// wrote it; this is the path a finish turn writes it at, so the daemon's
/// `finish` method can pick a proposal up without a second parameter naming a
/// file a client cannot see.
#[must_use]
pub fn draft_path(root: &Path, session: &str) -> PathBuf {
    session_directory(root, session).join("finish-draft.toml")
}

/// The drafts area a proposal waits in, `<root>/<marker>/skill-drafts`.
#[must_use]
pub fn drafts_dir(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("skill-drafts")
}

/// Finish one recorded session: fold its log, write the report and the prompt,
/// and write the model's draft when the session directory holds one.
///
/// This is the shared function the daemon's `finish` method answers from, so
/// the report a client draws and the report `replen finish` writes are one fold.
///
/// # Errors
///
/// Returns [`FinishError`] when the session name is not a directory name, the
/// log is absent or unreadable, a document cannot be read or written, or the
/// engine refuses the report or the draft.
pub fn finish_session(root: &Path, session: &str) -> Result<Finished, FinishError> {
    let draft_path = draft_path(root, session);
    let draft = match std::fs::metadata(&draft_path) {
        Ok(metadata) if metadata.is_file() => Some(DraftInput::from_toml(&read(&draft_path)?)?),
        _ => None,
    };
    finish_into(root, session, &FinishRegistry::default(), draft.as_ref())
}

/// The body both entry points share, with the registry and the draft supplied.
fn finish_into(
    root: &Path,
    session: &str,
    registry: &FinishRegistry,
    draft: Option<&DraftInput>,
) -> Result<Finished, FinishError> {
    crate::cli::replay::check_session_name(session).map_err(FinishError::InvalidSession)?;
    let session = session_component(session);
    let log = log_path(root, &session);
    let directory = log
        .parent()
        .ok_or_else(|| FinishError::Session(format!("{} has no directory", log.display())))?
        .to_path_buf();
    let store = Store::open_verified_read_only(&log, state_root(root)).map_err(|error| {
        if let replen_base::replen_store::StoreError::Io { error: cause, .. } = &error
            && cause.kind() == std::io::ErrorKind::NotFound
        {
            return FinishError::NoSession {
                session: session.clone(),
                path: log.clone(),
            };
        }
        FinishError::Session(format!(
            "no session `{session}`: cannot open {}: {error}",
            log.display()
        ))
    })?;
    let events = store
        .read_all()
        .map_err(|error| FinishError::Session(format!("cannot read {}: {error}", log.display())))?;
    if let Err(error) = store.close() {
        output::err(&format!(
            "replen finish: the read-only copy was left behind: {error}\n"
        ));
    }

    let report = report_of(&session, &events);
    let author = Author::for_workspace(root);
    // The report and its prompt are written before the model's draft is
    // considered: a session that behaved and had a proposal offered anyway
    // still gets its report, and only the proposal is refused.
    let report_only = finish(&author, &report, registry, None)?;
    let report_path = directory.join("finish.toml");
    write(&report_path, &report.to_toml()?)?;
    let prompt_path = directory.join("finish-prompt.md");
    write(&prompt_path, &report_only.prompt)?;
    let outcome = match draft {
        Some(input) => finish(&author, &report, registry, Some(input))?,
        None => report_only,
    };
    Ok(Finished {
        report,
        report_path,
        prompt_path,
        outcome,
    })
}

/// The documents one finish wrote, and the report they carry.
///
/// The daemon's `finish` method answers from this, so the report a client
/// draws is the report `replen finish` writes and the proposal it names is the
/// draft the same engine wrote.
#[derive(Debug)]
pub struct Finished {
    /// The report the session's log folded into.
    pub report: SessionReport,
    /// The `finish.toml` that was written.
    pub report_path: PathBuf,
    /// The `finish-prompt.md` that was written.
    pub prompt_path: PathBuf,
    /// The observations, the prompt and the proposal, if one was written.
    pub outcome: FinishOutcome,
}

/// The command body, after the words were parsed.
fn run(invocation: &Invocation) -> Result<String, FinishError> {
    let registry = match &invocation.registry {
        Some(path) => FinishRegistry::from_toml(&read(path)?)?,
        None => FinishRegistry::default(),
    };
    let draft = match &invocation.draft {
        Some(path) => Some(DraftInput::from_toml(&read(path)?)?),
        None => None,
    };
    let finished = finish_into(
        &invocation.root,
        &invocation.session,
        &registry,
        draft.as_ref(),
    )?;
    let session = finished.report.session.clone();
    let report_path = finished.report_path.clone();
    let prompt_path = finished.prompt_path.clone();
    let outcome = finished.outcome;

    let mut summary = format!(
        "session {session}: {} observation(s); report {}\n",
        outcome.observations.len(),
        report_path.display()
    );
    let _ = writeln!(summary, "prompt {}", prompt_path.display());
    match &outcome.proposal {
        Some(proposal) => {
            let _ = writeln!(
                summary,
                "draft `{}` ({} revision) waits at {}; promotion is not this verb's",
                proposal.name(),
                proposal.kind(),
                proposal.directory().display()
            );
        }
        None => summary.push_str("no draft written\n"),
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    use replen_base::replen_core::RunId;
    use replen_base::replen_events::{Actor, EventDraft, Seq, Timestamp};
    use replen_base::replen_skills::author::{Observation, ReportedVerdict};

    /// One session id for the fixtures.
    const SESSION: &str = "sess_0000000000000000000000000a";
    /// One run id for the fixtures.
    const RUN: &str = "run_0000000000000000000000000a";

    fn run_id() -> RunId {
        RunId::parse(RUN).unwrap_or_else(|error| panic!("{RUN} should parse: {error}"))
    }

    fn position(value: u64) -> Seq {
        Seq::new(value).unwrap_or_else(|error| panic!("{value} should be a position: {error}"))
    }

    fn stamp(seq: u64) -> Timestamp {
        Timestamp::from_millis(1_000 + i64::from(u32::try_from(seq).unwrap_or_default()))
    }

    fn repl_draft(seq: u64) -> EventDraft {
        EventDraft::new(
            stamp(seq),
            Actor::Tool {
                tool: String::from("repl"),
            },
            Payload::ToolCallStarted {
                run: run_id(),
                tool: String::from("repl"),
                arguments: String::from("{}"),
            },
        )
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Truth {
        False,
        True,
    }

    fn verdict_draft(seq: u64, label: &str, claim: Truth, check: Truth) -> EventDraft {
        EventDraft::new(
            stamp(seq),
            Actor::System,
            Payload::StatVerdict {
                session: replen_base::replen_core::SessionId::parse(SESSION)
                    .unwrap_or_else(|error| panic!("{SESSION} should parse: {error}")),
                run: run_id(),
                label: label.to_owned(),
                claim: claim == Truth::True,
                check: check == Truth::True,
                evidence: String::from("exit:1"),
            },
        )
    }

    fn model_call_draft(seq: u64) -> EventDraft {
        EventDraft::new(
            stamp(seq),
            Actor::System,
            Payload::ModelCallStarted {
                run: run_id(),
                provider: String::from("scripted"),
                model: String::from("scripted"),
            },
        )
    }

    fn preference_draft(seq: u64) -> EventDraft {
        EventDraft::new(
            stamp(seq),
            Actor::System,
            Payload::StatPreference {
                session: replen_base::replen_core::SessionId::parse(SESSION)
                    .unwrap_or_else(|error| panic!("{SESSION} should parse: {error}")),
                run: run_id(),
                left: String::from("grep then read"),
                right: String::from("one ai.fs search"),
                chosen: String::from("grep then read"),
            },
        )
    }

    fn repl(seq: u64) -> replen_base::replen_events::Event {
        EventDraft::new(
            stamp(seq),
            Actor::Tool {
                tool: String::from("repl"),
            },
            Payload::ToolCallStarted {
                run: run_id(),
                tool: String::from("repl"),
                arguments: String::from("{}"),
            },
        )
        .at(position(seq))
    }

    fn verdict(
        seq: u64,
        label: &str,
        claim: Truth,
        check: Truth,
    ) -> replen_base::replen_events::Event {
        EventDraft::new(
            stamp(seq),
            Actor::System,
            Payload::StatVerdict {
                session: replen_base::replen_core::SessionId::parse(SESSION)
                    .unwrap_or_else(|error| panic!("{SESSION} should parse: {error}")),
                run: run_id(),
                label: label.to_owned(),
                claim: claim == Truth::True,
                check: check == Truth::True,
                evidence: String::from("exit:1"),
            },
        )
        .at(position(seq))
    }

    #[test]
    fn finish_reports_the_raw_distribution_and_the_disagreement() -> Result<(), String> {
        let events = [
            repl(1),
            repl(2),
            verdict(3, "the gate is green", Truth::True, Truth::False),
        ];
        let report = report_of(SESSION, &events);
        assert_eq!(
            report.commands,
            vec![CommandUse {
                name: String::from("repl"),
                calls: 2,
            }]
        );
        assert_eq!(
            report.verdicts,
            vec![ReportedVerdict {
                label: String::from("the gate is green"),
                claim: true,
                check: false,
                evidence: String::from("exit:1"),
            }]
        );
        let observations =
            replen_base::replen_skills::author::observe(&report, &FinishRegistry::default());
        assert_eq!(
            observations,
            vec![Observation::Disagreement {
                label: String::from("the gate is green"),
                claim: true,
                check: false,
                evidence: String::from("exit:1"),
            }]
        );
        Ok(())
    }

    #[test]
    fn finish_never_infers_an_equivalence_from_the_distribution() -> Result<(), String> {
        let events: Vec<replen_base::replen_events::Event> = (1..=5).map(repl).collect();
        let report = report_of(SESSION, &events);
        assert_eq!(report.calls("repl"), Some(5));
        assert!(
            replen_base::replen_skills::author::observe(&report, &FinishRegistry::default())
                .is_empty(),
            "no registry declaration means no overuse observation"
        );
        Ok(())
    }

    /// A workspace with one recorded session: a creation, one `repl` call and
    /// a verdict whose check disagrees with its claim.
    fn recorded_session(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let sessions = root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("sess_0000000000000000000000000a");
        std::fs::create_dir_all(&sessions)?;
        let session = replen_base::replen_core::SessionId::parse(SESSION)?;
        let mut store = Store::open(sessions.join("events.sqlite"))?;
        store.append(&EventDraft::new(
            stamp(1),
            Actor::User,
            Payload::SessionCreated {
                session,
                title: String::from("finish"),
            },
        ))?;
        store.append(&model_call_draft(2).caused_by(position(1)))?;
        store.append(&model_call_draft(3).caused_by(position(2)))?;
        store.append(&repl_draft(4).caused_by(position(3)))?;
        store.append(
            &verdict_draft(5, "the gate is green", Truth::True, Truth::False)
                .caused_by(position(4)),
        )?;
        store.append(&preference_draft(6).caused_by(position(5)))?;
        store.close()?;
        Ok(sessions)
    }

    /// A workspace with a session that behaved: two model calls and one
    /// `repl` call, and no verdict, failure or preference that would earn an
    /// observation.
    fn clean_session(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let sessions = root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("sess_0000000000000000000000000a");
        std::fs::create_dir_all(&sessions)?;
        let session = replen_base::replen_core::SessionId::parse(SESSION)?;
        let mut store = Store::open(sessions.join("events.sqlite"))?;
        store.append(&EventDraft::new(
            stamp(1),
            Actor::User,
            Payload::SessionCreated {
                session,
                title: String::from("finish"),
            },
        ))?;
        store.append(&model_call_draft(2).caused_by(position(1)))?;
        store.append(&model_call_draft(3).caused_by(position(2)))?;
        store.append(&repl_draft(4).caused_by(position(3)))?;
        store.close()?;
        Ok(sessions)
    }

    #[test]
    fn finish_writes_the_report_and_prompt_from_a_recorded_log() -> TestResult {
        let directory = replen_base::replen_testkit::TempDir::new("finish-cli-report")?;
        let root = directory.path();
        let sessions = recorded_session(root)?;
        let invocation = Invocation {
            session: SESSION.to_owned(),
            draft: None,
            registry: None,
            root: root.to_path_buf(),
        };
        let summary = run(&invocation)?;
        assert!(summary.contains("1 observation(s)"), "{summary}");
        let report = std::fs::read_to_string(sessions.join("finish.toml"))?;
        assert!(report.contains("requests = 2"), "{report}");
        assert!(report.contains("[[disagreement]]"), "{report}");
        assert!(report.contains("[preference]"), "{report}");
        assert!(report.contains(r#"chosen = "grep then read""#), "{report}");
        assert!(report.contains("repl"), "{report}");
        let prompt = std::fs::read_to_string(sessions.join("finish-prompt.md"))?;
        assert!(prompt.contains("the gate is green"), "{prompt}");
        assert!(prompt.contains("needed fewer calls"), "{prompt}");
        assert!(!prompt.contains("answers the same question"), "{prompt}");
        assert!(
            prompt.contains("declares no capability equivalence"),
            "{prompt}"
        );
        Ok(())
    }

    #[test]
    fn finish_writes_a_proposed_diff_and_never_promotes_it() -> TestResult {
        let directory = replen_base::replen_testkit::TempDir::new("finish-cli-draft")?;
        let root = directory.path();
        let sessions = recorded_session(root)?;
        let prompts = root.join("prompts");
        std::fs::create_dir_all(&prompts)?;
        let before = String::from("<!-- replen-prompt role=reviewer version=3 -->\n\nreview.\n");
        std::fs::write(prompts.join("reviewer.md"), &before)?;
        let draft = DraftInput {
            kind: String::from("prompt"),
            name: String::from("narrower-reviewer"),
            target: String::from("prompts/reviewer.md"),
            summary: String::from("act on the disagreement"),
            rationale: String::from("the report names the datum"),
            body: String::from("the proposed text"),
        };
        let draft_path = root.join("draft.toml");
        std::fs::write(&draft_path, draft.to_toml()?)?;
        let invocation = Invocation {
            session: SESSION.to_owned(),
            draft: Some(draft_path),
            registry: None,
            root: root.to_path_buf(),
        };
        let summary = run(&invocation)?;
        assert!(
            summary.contains("promotion is not this verb's"),
            "{summary}"
        );
        assert!(
            root.join(WORKSPACE_MARKER)
                .join("skill-drafts/proposed/prompt/narrower-reviewer/proposal.toml")
                .is_file()
        );
        assert!(!root.join(WORKSPACE_MARKER).join("skills").exists());
        assert_eq!(
            std::fs::read_to_string(prompts.join("reviewer.md"))?,
            before
        );
        // The report still exists beside the draft.
        assert!(sessions.join("finish.toml").is_file());
        Ok(())
    }

    #[test]
    fn finish_keeps_the_report_when_a_proposal_is_refused() -> TestResult {
        let directory = replen_base::replen_testkit::TempDir::new("finish-cli-refused-draft")?;
        let root = directory.path();
        let sessions = clean_session(root)?;
        let draft = DraftInput {
            kind: String::from("workflow"),
            name: String::from("tidy"),
            target: format!("{WORKSPACE_MARKER}/workflows/tidy.toml"),
            summary: String::from("Use when the report names a repeated failure."),
            rationale: String::from("the report names the datum"),
            body: String::from("the proposed text"),
        };
        let draft_path = root.join("draft.toml");
        std::fs::write(&draft_path, draft.to_toml()?)?;
        let invocation = Invocation {
            session: SESSION.to_owned(),
            draft: Some(draft_path),
            registry: None,
            root: root.to_path_buf(),
        };
        let error = match run(&invocation) {
            Ok(summary) => panic!("a clean session must refuse the draft: {summary}"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                FinishError::Refused(replen_base::replen_skills::AuthorError::NoObservation)
            ),
            "{error:?}"
        );
        // The report was written before the draft was considered, and the
        // refusal came before any proposal directory existed.
        assert!(sessions.join("finish.toml").is_file());
        assert!(sessions.join("finish-prompt.md").is_file());
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skill-drafts/proposed")
                .exists()
        );
        Ok(())
    }
    fn repl_finished(seq: u64, ok: Truth) -> replen_base::replen_events::Event {
        EventDraft::new(
            stamp(seq),
            Actor::Tool {
                tool: String::from("repl"),
            },
            Payload::ToolCallFinished {
                run: run_id(),
                tool: String::from("repl"),
                ok: ok == Truth::True,
                summary: String::from("the cell ran"),
            },
        )
        .at(position(seq))
    }

    fn error(seq: u64, code: &str, cause: Seq) -> replen_base::replen_events::Event {
        let session = replen_base::replen_core::SessionId::parse(SESSION)
            .unwrap_or_else(|error| panic!("{SESSION} should parse: {error}"));
        EventDraft::new(
            stamp(seq),
            Actor::System,
            Payload::ErrorRecorded {
                session,
                run: Some(run_id()),
                code: code.to_owned(),
                message: String::from("the cell failed"),
            },
        )
        .caused_by(cause)
        .at(position(seq))
    }

    #[test]
    fn finish_attributes_a_failure_to_the_capability_that_failed() -> TestResult {
        let events = [
            repl(1),
            repl_finished(2, Truth::False),
            error(3, "sandbox.denied", position(2)),
        ];
        let report = report_of(SESSION, &events);
        assert_eq!(report.calls("repl"), Some(1));
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert_eq!(report.failures[0].command, "repl");
        assert_eq!(report.failures[0].code, "sandbox.denied");
        Ok(())
    }
    #[test]
    fn finish_refuses_promote_by_name() {
        let refused = parse(&[
            String::from("--session"),
            String::from(SESSION),
            String::from("--promote"),
        ]);
        assert!(matches!(refused, Err(FinishError::PromotionIsNotFinishs)));
    }

    #[test]
    fn finish_requires_a_session() {
        assert!(matches!(parse(&[]), Err(FinishError::Usage(_))));
    }

    #[test]
    fn finish_a_short_name_is_the_session_directory() {
        let root = Path::new("/tmp/opencode/H9.2g-finish");
        assert_eq!(
            log_path(root, "headless"),
            PathBuf::from(format!(
                "/tmp/opencode/H9.2g-finish/{WORKSPACE_MARKER}/sessions/headless/events.sqlite"
            ))
        );
    }
}
