//! `/finish`: the session report, and a proposed diff that is never promoted.
//!
//! A session that has ended is measured twice. The first half is a **report**
//! folded from the log it wrote - the per-command distribution, the failures,
//! the context share and the verdicts - and the second is at most one
//! **proposed diff**: a skill draft, a prompt revision, or a workflow change,
//! written into the drafts area the authoring verbs already own.
//!
//! # Every observation is derived
//!
//! The prompt a finish turn sends names only observations a named datum
//! supports, and [`replen_base::replen_skills::author::observe`] is the only producer:
//!
//! - a command called `OVERUSE_MIN_CALLS` times where the registry declares
//!   another capability answers the same question and that capability was not
//!   used - **the registry's equivalence, never a table in this module**;
//! - a typed failure code seen `REPEATED_FAILURE_MIN` times;
//! - a context section that used at least `CONTEXT_SATURATION_PERCENT` of its
//!   ceiling in every request;
//! - a verdict whose claim disagreed with the harness's own check.
//!
//! When the registry declares no equivalence the report prints the raw
//! distribution and says so; it does not call a command overused.
//!
//! # Promotion is not this verb's
//!
//! [`replen_base::replen_skills::author::finish`] writes a draft; it has no promotion path. A draft is
//! tested against held-out tasks (`H9.2h`) and promoted through the authoring
//! verbs (`S5.5e`), which bump the prompt's version and fingerprint. `--promote`
//! is refused here by name, and the test
//! `finish_cannot_take_the_promotion_step` proves the target is untouched.
//!
//! # Why the daemon has a verb for it
//!
//! The engine is `replen-skills`' and the recorded-session command is `replen
//! finish`'s; this verb is the headless entry point for a report that already
//! exists as a document. It reads the report, the registry's declarations and
//! the model's draft, and writes the draft where `S5.5e` will find it. It is
//! `replend review`'s sibling: one file in, one document out, no board touched.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{
    Finish, FinishCommand, FinishFailure, FinishPreference, FinishProposal, FinishResult,
    FinishVerdict,
};
use replen_base::replen_skills::author::{
    DraftInput, FinishOutcome, FinishRegistry, Observation, Proposed, SessionReport, finish,
};
use replen_base::replen_skills::{Author, Layers};

/// The usage text.
pub fn usage() -> String {
    format!(
        "\
usage: replend finish --report <file> [options]

Derive the observations a session report supports, render the prompt the model
is sent, and write the draft the model proposed into `{WORKSPACE_MARKER}/skill-drafts`. The
report is the H9.2 projection and the H9.2e judgments as a `finish.toml`
document, which `replen finish` writes from a recorded session.

options:
  --report <file>     the finish report (required)
  --draft <file>      the model's proposed diff, when it made one
  --registry <file>   the capability registry's declarations; empty when absent
  --root <dir>        the workspace root (default: four directories above the
                      report, which is where `{WORKSPACE_MARKER}/sessions/<id>/finish.toml`
                      sits)
  --out <file>        write the rendered prompt here; stdout when absent
  -h, --help          this text

Promotion is not this verb's. `--promote` is refused: a proposed diff is tested
against held-out tasks and promoted through the authoring verbs, with the
prompt's version and fingerprint bumped there.

exit codes:
  0  the report was read and the prompt rendered
  1  a proposal was refused: it had no observation, or a kind no table holds
  2  the command could not run
"
    )
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    report: PathBuf,
    draft: Option<PathBuf>,
    registry: Option<PathBuf>,
    root: Option<PathBuf>,
    out: Option<PathBuf>,
}

/// Why the verb refused.
#[derive(Debug)]
pub enum FinishError {
    /// The command line was wrong.
    Usage(String),
    /// `--promote` was asked for, and promotion is the authoring verbs' step.
    PromotionIsNotFinishs,
    /// A document could not be read.
    Read {
        /// The path.
        path: PathBuf,
        /// The operating system's reason.
        source: io::Error,
    },
    /// A document could not be written.
    Write {
        /// The path.
        path: PathBuf,
        /// The operating system's reason.
        source: io::Error,
    },
    /// The finish engine refused the report or the draft.
    Refused(replen_base::replen_skills::AuthorError),
}

impl std::fmt::Display for FinishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::PromotionIsNotFinishs => f.write_str(
                "`--promote` is not this verb's step: a proposed diff is tested against held-out \
                 tasks and promoted through the authoring verbs, which bump the prompt's version \
                 and fingerprint",
            ),
            Self::Read { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::Write { path, source } => {
                write!(f, "cannot write {}: {source}", path.display())
            }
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

/// Run `replend finish`.
pub fn main(args: &[String]) -> ExitCode {
    let invocation = match parse(args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => {
            print!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Err(FinishError::Usage(message)) => {
            eprintln!("replend finish: {message}\n\n{}", usage());
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("replend finish: {error}");
            return ExitCode::from(2);
        }
    };
    match run(&invocation) {
        Ok(outcome) => {
            print!("{outcome}");
            ExitCode::SUCCESS
        }
        Err(FinishError::Refused(error)) => {
            eprintln!("replend finish: {error}");
            ExitCode::from(1)
        }
        Err(error) => {
            eprintln!("replend finish: {error}");
            ExitCode::from(2)
        }
    }
}

/// Parse the words after `replend finish`.
fn parse(args: &[String]) -> Result<Option<Invocation>, FinishError> {
    let mut report: Option<PathBuf> = None;
    let mut draft: Option<PathBuf> = None;
    let mut registry: Option<PathBuf> = None;
    let mut root: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => return Ok(None),
            "--promote" => return Err(FinishError::PromotionIsNotFinishs),
            "--report" => {
                index += 1;
                report = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    FinishError::Usage(String::from("--report needs a file"))
                })?));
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
                root = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    FinishError::Usage(String::from("--root needs a dir"))
                })?));
            }
            "--out" => {
                index += 1;
                out = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    FinishError::Usage(String::from("--out needs a file"))
                })?));
            }
            other => {
                return Err(FinishError::Usage(format!("unknown argument `{other}`")));
            }
        }
        index += 1;
    }
    let report = report.ok_or_else(|| FinishError::Usage(String::from("--report is required")))?;
    Ok(Some(Invocation {
        report,
        draft,
        registry,
        root,
        out,
    }))
}

/// The workspace root the report belongs to.
///
/// A report is written at `<root>/<marker>/sessions/<id>/finish.toml`, so four
/// directories above the report's own path is the workspace. A caller may say so
/// explicitly instead; guessing only when the layout holds is what keeps a
/// report passed from somewhere else from writing into the wrong tree.
fn workspace_of(report: &Path) -> Result<PathBuf, FinishError> {
    report
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            FinishError::Usage(format!(
                "cannot infer the workspace root from {}; pass --root",
                report.display()
            ))
        })
}

/// Read a document, naming the path in the refusal.
fn read(path: &Path) -> Result<String, FinishError> {
    fs::read_to_string(path).map_err(|source| FinishError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// The command body, after the words were parsed.
fn run(invocation: &Invocation) -> Result<String, FinishError> {
    let text = read(&invocation.report)?;
    let report = SessionReport::from_toml(&text)?;
    let registry = match &invocation.registry {
        Some(path) => FinishRegistry::from_toml(&read(path)?)?,
        None => FinishRegistry::default(),
    };
    let draft = match &invocation.draft {
        Some(path) => Some(DraftInput::from_toml(&read(path)?)?),
        None => None,
    };
    let root = match &invocation.root {
        Some(root) => root.clone(),
        None => workspace_of(&invocation.report)?,
    };
    let author = Author::new(
        &root,
        Layers::new().with_workspace(root.join(WORKSPACE_MARKER).join("skills")),
    );
    let outcome = finish(&author, &report, &registry, draft.as_ref())?;
    if let Some(path) = &invocation.out {
        fs::write(path, &outcome.prompt).map_err(|source| FinishError::Write {
            path: path.clone(),
            source,
        })?;
    }
    Ok(render(&outcome, invocation.out.as_deref()))
}

/// The one-line summary the verb prints, or the prompt the caller asked for.
fn render(outcome: &FinishOutcome, out: Option<&Path>) -> String {
    let mut summary = format!("{} observation(s); ", outcome.observations.len());
    match &outcome.proposal {
        Some(proposal) => {
            let _ = writeln!(
                summary,
                "draft `{}` ({} revision) waits at {}",
                proposal.name(),
                proposal.kind(),
                proposal.directory().display()
            );
        }
        None => summary.push_str("no draft written\n"),
    }
    if let Some(path) = out {
        let _ = writeln!(summary, "the prompt was written to {}", path.display());
    } else {
        summary.push('\n');
        summary.push_str(&outcome.prompt);
    }
    summary
}

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// Answer the protocol's `finish` from `replen finish`'s own function.
///
/// The daemon folds the session's log, writes `finish.toml`,
/// `finish-prompt.md` and - when the session directory holds a
/// `finish-draft.toml` - the proposed diff, all through
/// [`crate::cli::finish::finish_session`]. The answer carries the report that was
/// written and the proposal that was written beside it, so a client draws the
/// documents rather than deriving a second copy.
///
/// # Errors
///
/// `protocol.invalid_params` when `promote` is set (promotion is not this
/// verb's step) or the session name is not a directory name;
/// `protocol.unknown_session` when the session has no log; and `tool.failed`
/// when a document cannot be read or written or the engine refuses the draft.
pub fn answer(root: &Path, params: &Finish) -> Result<FinishResult, Refusal> {
    if params.promote {
        // The client asked for the one step finish does not take. The sentence
        // is the command line's, not a second one written here.
        return Err(Refusal::invalid_params(bounded(
            &FinishError::PromotionIsNotFinishs.to_string(),
        )));
    }
    let finished = crate::cli::finish::finish_session(root, &params.session)
        .map_err(|error| refusal(&error))?;
    let proposal = match &finished.outcome.proposal {
        Some(proposal) => Some(proposal_view(proposal)?),
        None => None,
    };
    Ok(FinishResult {
        session: finished.report.session.clone(),
        report_path: finished.report_path.display().to_string(),
        prompt_path: finished.prompt_path.display().to_string(),
        requests: finished.report.requests,
        commands: finished
            .report
            .commands
            .iter()
            .map(|command| FinishCommand {
                name: command.name.clone(),
                calls: command.calls,
            })
            .collect(),
        failures: finished
            .report
            .failures
            .iter()
            .map(|failure| FinishFailure {
                command: failure.command.clone(),
                code: failure.code.clone(),
                seq: failure.seq,
            })
            .collect(),
        verdicts: finished.report.verdicts.iter().map(verdict_view).collect(),
        disagreements: finished
            .outcome
            .observations
            .iter()
            .filter_map(disagreement_view)
            .collect(),
        preference: finished
            .report
            .preference
            .as_ref()
            .map(|preference| FinishPreference {
                left: preference.left.clone(),
                right: preference.right.clone(),
                chosen: preference.chosen.clone(),
            }),
        proposal,
    })
}

/// One verdict as the protocol carries it.
fn verdict_view(verdict: &replen_base::replen_skills::author::ReportedVerdict) -> FinishVerdict {
    FinishVerdict {
        label: verdict.label.clone(),
        claim: verdict.claim,
        check: verdict.check,
        evidence: verdict.evidence.clone(),
    }
}

/// The disagreement observation, when this observation is one.
///
/// The engine derives a disagreement from a verdict whose claim and check
/// differ; the answer carries the engine's list, so a client never re-derives
/// one by comparing two booleans of its own.
fn disagreement_view(observation: &Observation) -> Option<FinishVerdict> {
    match observation {
        Observation::Disagreement {
            label,
            claim,
            check,
            evidence,
        } => Some(FinishVerdict {
            label: label.clone(),
            claim: *claim,
            check: *check,
            evidence: evidence.clone(),
        }),
        _ => None,
    }
}

/// The proposal as the protocol carries it, with the text that was written.
fn proposal_view(proposal: &Proposed) -> Result<FinishProposal, Refusal> {
    let body = fs::read_to_string(proposal.body_path()).map_err(|error| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!(
                "replen finish: cannot read {}: {error}",
                proposal.body_path().display()
            )),
        )
    })?;
    Ok(FinishProposal {
        kind: proposal.kind().to_string(),
        name: proposal.name().to_owned(),
        target: proposal.target().to_owned(),
        version: proposal.before_version(),
        directory: proposal.directory().display().to_string(),
        body,
    })
}

/// Map the shared function's refusal onto the protocol's codes.
fn refusal(error: &crate::cli::finish::FinishError) -> Refusal {
    let message = error.to_string();
    match error {
        crate::cli::finish::FinishError::InvalidSession(_)
        | crate::cli::finish::FinishError::PromotionIsNotFinishs => {
            Refusal::invalid_params(bounded(&message))
        }
        crate::cli::finish::FinishError::NoSession { .. } => {
            Refusal::new(Code::UnknownSession, bounded(&message))
        }
        _ => Refusal::new(
            Code::ToolFailed,
            bounded(&format!("replen finish: {message}")),
        ),
    }
}

/// Bound a message to the protocol's maximum, on an ASCII boundary.
fn bounded(message: &str) -> String {
    if message.len() <= MAX_MESSAGE {
        return message.to_owned();
    }
    let cut = MAX_MESSAGE.saturating_sub(3);
    let mut end = cut;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &message[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    use replen_base::replen_skills::author::{
        CommandUse, Equivalence, Observation, PairwisePreference, RecordedFailure, ReportedVerdict,
        SectionShare,
    };
    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture directory must be creatable: {error}"),
        }
    }

    fn author(root: &Path) -> Author {
        Author::new(
            root,
            Layers::new().with_workspace(root.join(WORKSPACE_MARKER).join("skills")),
        )
    }

    fn equivalent() -> FinishRegistry {
        FinishRegistry::new(
            vec![String::from("repl"), String::from("ai.proc.bash")],
            vec![Equivalence {
                command: String::from("repl"),
                alternative: String::from("ai.proc.bash"),
            }],
        )
    }

    fn report_with_declaration() -> SessionReport {
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 4;
        report.commands.push(CommandUse {
            name: String::from("repl"),
            calls: 7,
        });
        report
    }

    fn draft(kind: &str, name: &str, target: &str) -> DraftInput {
        DraftInput {
            kind: kind.to_owned(),
            name: name.to_owned(),
            target: target.to_owned(),
            summary: String::from("Use when the report names a repeated failure."),
            rationale: String::from("the report names the datum"),
            body: String::from("the proposed text"),
        }
    }

    fn prompt_root(name: &str) -> TempDir {
        let directory = temp(name);
        let prompts = directory.join("prompts");
        assert!(fs::create_dir_all(&prompts).is_ok());
        assert!(
            fs::write(
                prompts.join("reviewer.md"),
                "<!-- replen-prompt role=reviewer version=3 -->\n\nreview the frozen commit.\n"
            )
            .is_ok()
        );
        directory
    }

    #[test]
    fn finish_frequency_needs_the_registrys_declared_equivalence() -> TestResult {
        let directory = temp("finish-frequency");
        let author = author(&directory);
        let report = report_with_declaration();
        let declared = finish(&author, &report, &equivalent(), None)?;
        assert_eq!(
            declared.observations,
            vec![Observation::Overused {
                command: String::from("repl"),
                calls: 7,
                alternative: String::from("ai.proc.bash"),
            }]
        );
        assert!(
            declared.prompt.contains("answers the same question"),
            "{}",
            declared.prompt
        );
        Ok(())
    }

    #[test]
    fn finish_without_a_declared_equivalence_prints_the_raw_distribution() -> TestResult {
        let directory = temp("finish-no-equivalence");
        let author = author(&directory);
        let report = report_with_declaration();
        let empty = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert!(empty.observations.is_empty(), "{:?}", empty.observations);
        assert!(empty.prompt.contains("repl 7"), "{}", empty.prompt);
        assert!(
            !empty.prompt.contains("answers the same question"),
            "{}",
            empty.prompt
        );
        assert!(
            empty.prompt.contains("declares no capability equivalence"),
            "{}",
            empty.prompt
        );
        Ok(())
    }

    #[test]
    fn finish_three_identical_failures_are_one_observation() -> TestResult {
        let directory = temp("finish-failures");
        let author = author(&directory);
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        for seq in 1..=3 {
            report.failures.push(RecordedFailure {
                command: String::from("cell_statement"),
                code: String::from("sandbox.denied"),
                seq,
            });
        }
        let three = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert_eq!(
            three.observations,
            vec![Observation::RepeatedFailure {
                command: String::from("cell_statement"),
                code: String::from("sandbox.denied"),
                count: 3,
            }]
        );
        // Two of the same code are not a pattern.
        report.failures.pop();
        let two = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert!(two.observations.is_empty(), "{:?}", two.observations);
        Ok(())
    }

    #[test]
    fn finish_a_saturated_context_section_is_an_observation() -> TestResult {
        let directory = temp("finish-context");
        let author = author(&directory);
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 4;
        report.sections.push(SectionShare {
            section: String::from("skills"),
            used: 900,
            share: 1000,
            requests: 4,
        });
        let saturated = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert_eq!(
            saturated.observations,
            vec![Observation::ContextSection {
                section: String::from("skills"),
                used: 900,
                share: 1000,
                requests: 4,
            }]
        );
        // The same section in half the requests did not eat its share every
        // turn, and a section under three quarters of its ceiling did not eat
        // it at all.
        report.sections[0].requests = 2;
        assert_eq!(
            finish(&author, &report, &FinishRegistry::default(), None)?.observations,
            Vec::new()
        );
        report.sections[0].requests = 4;
        report.sections[0].used = 500;
        assert_eq!(
            finish(&author, &report, &FinishRegistry::default(), None)?.observations,
            Vec::new()
        );
        Ok(())
    }

    #[test]
    fn finish_a_disagreeing_verdict_is_the_models_blind_spot() -> TestResult {
        let directory = temp("finish-disagreement");
        let author = author(&directory);
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        report.verdicts.push(ReportedVerdict {
            label: String::from("the gate is green"),
            claim: true,
            check: false,
            evidence: String::from("exit:1"),
        });
        let disagreements = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert_eq!(
            disagreements.observations,
            vec![Observation::Disagreement {
                label: String::from("the gate is green"),
                claim: true,
                check: false,
                evidence: String::from("exit:1"),
            }]
        );
        assert!(
            disagreements.prompt.contains("the gate is green"),
            "{}",
            disagreements.prompt
        );
        // An agreed verdict is not an observation.
        report.verdicts[0].check = true;
        assert_eq!(
            finish(&author, &report, &FinishRegistry::default(), None)?.observations,
            Vec::new()
        );
        // The reverse disagreement is the same blind spot: the check passed
        // and the model said it had not.
        report.verdicts[0].claim = false;
        report.verdicts[0].check = true;
        assert_eq!(
            finish(&author, &report, &FinishRegistry::default(), None)?.observations,
            vec![Observation::Disagreement {
                label: String::from("the gate is green"),
                claim: false,
                check: true,
                evidence: String::from("exit:1"),
            }]
        );
        Ok(())
    }

    #[test]
    fn finish_a_clean_session_writes_no_draft_and_refuses_a_proposal() -> TestResult {
        let directory = temp("finish-clean");
        let author = author(&directory);
        let clean = SessionReport::new("sess_0000000000000000000000000a");
        let outcome = finish(&author, &clean, &FinishRegistry::default(), None)?;
        assert!(outcome.proposal.is_none());
        assert!(outcome.prompt.contains("none."), "{}", outcome.prompt);
        let error = match finish(
            &author,
            &clean,
            &FinishRegistry::default(),
            Some(&draft(
                "workflow",
                "tidy",
                &format!("{WORKSPACE_MARKER}/workflows/tidy.toml"),
            )),
        ) {
            Ok(outcome) => panic!("a clean session must refuse a proposal: {outcome:?}"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                replen_base::replen_skills::AuthorError::NoObservation
            ),
            "{error:?}"
        );
        assert!(
            !author.drafts_root().join("proposed").exists(),
            "the refusal must come before a draft directory exists"
        );
        Ok(())
    }

    #[test]
    fn finish_accepts_each_draft_kind_and_refuses_an_unknown_one() -> TestResult {
        let directory = prompt_root("finish-kinds");
        let author = author(&directory);
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        report.verdicts.push(ReportedVerdict {
            label: String::from("the gate is green"),
            claim: true,
            check: false,
            evidence: String::from("exit:1"),
        });
        let workflow_target = format!("{WORKSPACE_MARKER}/workflows/tidy.toml");
        for (kind, name, target) in [
            ("skill", "build-triage", "build-triage"),
            ("prompt", "narrower-reviewer", "prompts/reviewer.md"),
            ("workflow", "tidy", workflow_target.as_str()),
        ] {
            let outcome = finish(
                &author,
                &report,
                &FinishRegistry::default(),
                Some(&draft(kind, name, target)),
            )?;
            let proposal = outcome
                .proposal
                .ok_or_else(|| format!("the {kind} proposal must be written"))?;
            if kind == "skill" {
                assert_eq!(proposal.directory(), author.drafts_root().join(name));
            } else {
                assert!(
                    proposal
                        .directory()
                        .starts_with(author.drafts_root().join("proposed").join(kind))
                );
            }
        }
        let error = match finish(
            &author,
            &report,
            &FinishRegistry::default(),
            Some(&draft("gate", "edit-the-gate", "scripts/gates/offline.sh")),
        ) {
            Ok(outcome) => panic!("an unknown kind must be refused: {outcome:?}"),
            Err(error) => error,
        };
        match error {
            replen_base::replen_skills::AuthorError::UnknownProposalKind { kind } => {
                assert_eq!(kind, "gate");
            }
            other => panic!("the refusal must name the kind: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn finish_cannot_take_the_promotion_step() -> TestResult {
        let directory = prompt_root("finish-no-promotion");
        let author = author(&directory);
        let before = fs::read(directory.join("prompts/reviewer.md"))?;
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        report.verdicts.push(ReportedVerdict {
            label: String::from("the gate is green"),
            claim: true,
            check: false,
            evidence: String::from("exit:1"),
        });
        let outcome = finish(
            &author,
            &report,
            &FinishRegistry::default(),
            Some(&draft("prompt", "narrower-reviewer", "prompts/reviewer.md")),
        )?;
        assert!(outcome.proposal.is_some());
        // The prompt's version and fingerprint are untouched, and nothing was
        // moved into the catalog.
        assert_eq!(fs::read(directory.join("prompts/reviewer.md"))?, before);
        assert!(!author.skills_root().exists());
        // The command line cannot ask for the step at all.
        let refused = parse(&[
            String::from("--report"),
            String::from("report.toml"),
            String::from("--promote"),
        ]);
        assert!(
            matches!(refused, Err(FinishError::PromotionIsNotFinishs)),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn finish_the_registry_document_reaches_the_engine() -> TestResult {
        let directory = temp("finish-registry-document");
        let root = directory.path();
        let sessions = root
            .join(WORKSPACE_MARKER)
            .join("sessions/sess_0000000000000000000000000a");
        assert!(fs::create_dir_all(&sessions).is_ok());
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        report.commands.push(CommandUse {
            name: String::from("repl"),
            calls: 7,
        });
        let report_path = sessions.join("finish.toml");
        assert!(fs::write(&report_path, report.to_toml()?).is_ok());
        let registry = FinishRegistry::new(
            vec![String::from("repl"), String::from("ai.proc.bash")],
            vec![Equivalence {
                command: String::from("repl"),
                alternative: String::from("ai.proc.bash"),
            }],
        );
        let registry_path = root.join("registry.toml");
        assert!(fs::write(&registry_path, registry.to_toml()).is_ok());
        let out = sessions.join("finish-prompt.md");
        let invocation = parse(&[
            String::from("--report"),
            report_path.display().to_string(),
            String::from("--registry"),
            registry_path.display().to_string(),
            String::from("--out"),
            out.display().to_string(),
        ])?
        .ok_or("the invocation must parse")?;
        let summary = run(&invocation)?;
        assert!(summary.contains("1 observation(s)"), "{summary}");
        let prompt = fs::read_to_string(out)?;
        assert!(prompt.contains("answers the same question"), "{prompt}");
        Ok(())
    }
    #[test]
    fn finish_reads_a_report_document_and_renders_its_prompt() -> TestResult {
        let directory = temp("finish-document");
        let root = directory.path();
        let sessions = root
            .join(WORKSPACE_MARKER)
            .join("sessions/sess_0000000000000000000000000a");
        assert!(fs::create_dir_all(&sessions).is_ok());
        let mut report = SessionReport::new("sess_0000000000000000000000000a");
        report.requests = 1;
        report.commands.push(CommandUse {
            name: String::from("repl"),
            calls: 5,
        });
        let path = sessions.join("finish.toml");
        assert!(fs::write(&path, report.to_toml()?).is_ok());
        let invocation = parse(&[
            String::from("--report"),
            path.display().to_string(),
            String::from("--out"),
            sessions.join("finish-prompt.md").display().to_string(),
        ]);
        let invocation = invocation?.ok_or("the invocation must parse")?;
        let summary = run(&invocation)?;
        assert!(summary.contains("0 observation(s)"), "{summary}");
        let prompt = fs::read_to_string(sessions.join("finish-prompt.md"))?;
        assert!(prompt.contains("repl 5"), "{prompt}");
        assert!(
            prompt.contains("declares no capability equivalence"),
            "{prompt}"
        );
        Ok(())
    }

    #[test]
    fn bounded_clips_a_long_finish_message_at_the_protocol_limit() {
        // Every refusal this method answers goes through `bounded`, and the
        // protocol's maximum is what keeps a sentence inside one frame. A
        // helper that stopped clipping would leave every finish refusal
        // unbounded with no test to notice.
        let long = "x".repeat(MAX_MESSAGE + 20);
        let clipped = bounded(&long);
        assert!(clipped.len() <= MAX_MESSAGE, "{}", clipped.len());
        assert!(clipped.ends_with("..."), "{clipped}");
        assert_eq!(bounded("short"), "short");
    }

    #[test]
    fn finish_preference_reaches_the_prompt() -> TestResult {
        let directory = temp("finish-preference");
        let author = author(&directory);
        let mut report = report_with_declaration();
        report.preference = Some(PairwisePreference {
            left: String::from("grep then read"),
            right: String::from("one ai.fs search"),
            chosen: String::from("grep then read"),
        });
        let outcome = finish(&author, &report, &FinishRegistry::default(), None)?;
        assert!(
            outcome.prompt.contains("needed fewer calls"),
            "{}",
            outcome.prompt
        );
        Ok(())
    }

    // ------------------------------------------ the protocol's finish method

    use replen_base::replen_core::{SessionId, WORKSPACE_MARKER};
    use replen_base::replen_events::{Actor, EventDraft, Payload, Timestamp};
    use replen_base::replen_store::Store;

    /// The session every protocol fixture records.
    const RECORDED: &str = "sess_0000000000000000000000000a";

    fn recorded_session(root: &Path) -> Result<SessionId, Box<dyn std::error::Error>> {
        let session = SessionId::parse(RECORDED)?;
        let directory = root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(session.to_string());
        fs::create_dir_all(&directory)?;
        let mut store = Store::open(directory.join("events.sqlite"))?;
        let mut seq = 0_u64;
        // Every row is caused by the one before it, the chain a recorded
        // session writes: a row with no cause is refused by the store.
        let mut append = |payload: Payload| -> Result<(), Box<dyn std::error::Error>> {
            seq += 1;
            let mut draft = EventDraft::new(
                Timestamp::from_millis(1_000 + i64::try_from(seq).unwrap_or_default()),
                if matches!(payload, Payload::SessionCreated { .. }) {
                    Actor::User
                } else {
                    Actor::System
                },
                payload,
            );
            if seq > 1 {
                draft = draft.caused_by(replen_base::replen_events::Seq::new(seq - 1)?);
            }
            store.append(&draft)?;
            Ok(())
        };
        let run = replen_base::replen_core::RunId::parse("run_0000000000000000000000000a")?;
        append(Payload::SessionCreated {
            session,
            title: String::from("finish fixture"),
        })?;
        append(Payload::ModelCallStarted {
            run,
            provider: String::from("scripted"),
            model: String::from("scripted"),
        })?;
        append(Payload::ModelCallStarted {
            run,
            provider: String::from("scripted"),
            model: String::from("scripted"),
        })?;
        append(Payload::ToolCallStarted {
            run,
            tool: String::from("repl"),
            arguments: String::from("{}"),
        })?;
        append(Payload::StatVerdict {
            session,
            run,
            label: String::from("the gate is green"),
            claim: true,
            check: false,
            evidence: String::from("exit:1"),
        })?;
        append(Payload::StatPreference {
            session,
            run,
            left: String::from("grep then read"),
            right: String::from("one ai.fs search"),
            chosen: String::from("grep then read"),
        })?;
        store.close()?;
        Ok(session)
    }

    /// The event sink a `CallContext` needs, which this method never uses.
    struct NoEvents;

    impl replen_base::replen_proto::server::Publisher for NoEvents {
        fn publish(&self, _event: replen_base::replen_proto::PendingEvent) -> Result<u64, Refusal> {
            Ok(0)
        }

        fn head(&self) -> u64 {
            0
        }
    }

    fn context() -> replen_base::replen_proto::server::CallContext<'static> {
        replen_base::replen_proto::server::CallContext {
            events: std::sync::Arc::new(NoEvents),
            client: None,
        }
    }

    /// The production adapter over a temporary workspace.
    fn registry(root: &Path) -> crate::server::turn::Registry {
        crate::server::turn::Registry::with_layers(
            std::sync::Arc::new(crate::server::test_support::NoKernels),
            root,
            replen_base::replen_config::Layers::new(),
        )
    }

    #[test]
    fn finish_answers_the_report_the_log_folded() -> TestResult {
        let directory = temp("finish-answer");
        recorded_session(&directory)?;
        let answer = answer(
            &directory,
            &Finish {
                session: String::from(RECORDED),
                promote: false,
            },
        )?;
        assert_eq!(answer.session, RECORDED);
        assert_eq!(answer.requests, 2);
        assert_eq!(answer.commands.len(), 1);
        assert_eq!(answer.commands[0].name, "repl");
        assert_eq!(answer.commands[0].calls, 1);
        assert_eq!(answer.verdicts.len(), 1);
        assert_eq!(answer.verdicts[0].label, "the gate is green");
        // The disagreement is the engine's, not the client's: one verdict whose
        // claim and check differ is one disagreement.
        assert_eq!(answer.disagreements.len(), 1);
        assert_eq!(answer.disagreements[0].label, "the gate is green");
        assert!(answer.disagreements[0].claim);
        assert!(!answer.disagreements[0].check);
        let preference = answer.preference.as_ref().ok_or("no preference")?;
        assert_eq!(preference.chosen, "grep then read");
        assert!(answer.proposal.is_none(), "a clean session proposed one");
        assert_eq!(
            answer.report_path,
            crate::cli::finish::report_path(&directory, RECORDED)
                .display()
                .to_string()
        );
        Ok(())
    }

    #[test]
    fn finish_answers_the_proposal_with_its_target_and_version() -> TestResult {
        let directory = temp("finish-proposal");
        recorded_session(&directory)?;
        let prompts = directory.join("prompts");
        fs::create_dir_all(&prompts)?;
        fs::write(
            prompts.join("reviewer.md"),
            "<!-- replen-prompt role=reviewer version=3 -->

review the frozen commit.
",
        )?;
        let proposal = draft("prompt", "narrower-reviewer", "prompts/reviewer.md");
        let draft_path = crate::cli::finish::draft_path(&directory, RECORDED);
        fs::write(&draft_path, proposal.to_toml()?)?;

        let answer = answer(
            &directory,
            &Finish {
                session: String::from(RECORDED),
                promote: false,
            },
        )?;
        let proposal = answer.proposal.ok_or("the draft was not answered")?;
        assert_eq!(proposal.kind, "prompt");
        assert_eq!(proposal.name, "narrower-reviewer");
        assert_eq!(proposal.target, "prompts/reviewer.md");
        assert_eq!(
            proposal.version,
            Some(3),
            "the target's version was dropped"
        );
        assert_eq!(proposal.body, "the proposed text");
        assert!(
            proposal.directory.contains("skill-drafts/proposed/prompt"),
            "{}",
            proposal.directory
        );
        // The proposal waits; it was not promoted.
        assert!(!directory.join(WORKSPACE_MARKER).join("skills").exists());
        Ok(())
    }

    #[test]
    fn finish_refuses_promote_with_the_verbs_sentence() -> TestResult {
        let directory = temp("finish-promote");
        recorded_session(&directory)?;
        let refused = answer(
            &directory,
            &Finish {
                session: String::from(RECORDED),
                promote: true,
            },
        );
        let Err(refusal) = refused else {
            panic!("a promotion request must be refused: {refused:?}");
        };
        assert_eq!(refusal.code, Code::InvalidParams);
        assert!(
            refusal.message.contains("not this verb's step"),
            "{}",
            refusal.message
        );
        assert!(
            refusal
                .message
                .contains("promoted through the authoring verbs"),
            "{}",
            refusal.message
        );
        // Nothing was written by the refused call.
        assert!(!crate::cli::finish::report_path(&directory, RECORDED).exists());
        Ok(())
    }

    #[test]
    fn finish_names_an_unknown_session_rather_than_an_empty_report() -> TestResult {
        let directory = temp("finish-absent");
        let refused = answer(
            &directory,
            &Finish {
                session: String::from("fixture"),
                promote: false,
            },
        );
        assert!(
            matches!(refused, Err(ref refusal) if refusal.code == Code::UnknownSession),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn finish_refuses_a_traversing_session_as_invalid_params() -> TestResult {
        let directory = temp("finish-traverse");
        let refused = answer(
            &directory,
            &Finish {
                session: String::from("../etc"),
                promote: false,
            },
        );
        assert!(
            matches!(refused, Err(ref refusal) if refusal.code == Code::InvalidParams),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn the_registry_adapter_answers_finish_from_the_shared_function() -> TestResult {
        // Every other test here calls the free function, and the client's test
        // supplies a scripted backend: a `Refusal::unsupported` in the adapter
        // would leave them all green while `/finish` shipped unanswered. This
        // one goes through the production adapter, so it reds when the arm is
        // missing or answers something else.
        use replen_base::replen_proto::server::Backend;
        let directory = temp("finish-adapter");
        recorded_session(&directory)?;
        let answer = registry(&directory).finish(
            &context(),
            Finish {
                session: String::from(RECORDED),
                promote: false,
            },
        )?;
        assert_eq!(answer.requests, 2);
        assert_eq!(answer.disagreements.len(), 1);
        Ok(())
    }
}
