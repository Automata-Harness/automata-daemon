//! The skills catalog as the protocol sees it: validate, install and remove.
//!
//! The three methods are answered by `crate::cli::skills`, the same functions
//! `replen skills validate`, `replen skills install` and `replen skills remove` run.
//! There is no second copy rule and no second lifecycle here: the daemon hands
//! the workspace root and the package path to the shared function, and the
//! function owns the copy, the promotion door and the half-installed cleanup.
//!
//! # The daemon writes, the client does not
//!
//! The client sends a path or a name and gets a report back. It never names a
//! destination: an install always lands under the workspace's own
//! `<marker>/skills/<name>`, and a remove always deletes that same directory. A
//! client cannot redirect either through the protocol.
//!
//! # A refusal keeps the function's sentence
//!
//! `SkillFailure` carries the verb's own message, which names the file and the
//! rule. The protocol's message is bounded, so a long path is clipped rather
//! than refused for length; the stable code follows the CLI's exit: a decision
//! about a skill is `invalid_params`, a command that could not run is
//! `tool.failed`.

use std::path::Path;

use crate::cli::skills::{SkillFailure, install_workspace, remove_workspace, validate_workspace};
use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{
    SkillsInstall, SkillsInstallResult, SkillsRemove, SkillsRemoveResult, SkillsValidateResult,
};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// Validate every skill under `root` and report every refusal.
///
/// # Errors
///
/// Returns `tool.failed` when a layer cannot be read at all: that is the check
/// failing to run, not a verdict about a skill.
pub fn validate(root: &Path) -> Result<SkillsValidateResult, Refusal> {
    let report = validate_workspace(root).map_err(|error| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!("replen skills validate: {error}")),
        )
    })?;
    let mut refusals = Vec::new();
    for line in report.text.lines() {
        if let Some(rest) = line.strip_prefix("replen skills validate: ") {
            refusals.push(rest.to_owned());
        }
    }
    Ok(SkillsValidateResult {
        clean: report.clean,
        text: report.text,
        refusals,
    })
}

/// Install the package at `params.path` into `root`'s skills layer.
///
/// # Errors
///
/// Returns the shared function's refusal, keeping its sentence and mapping the
/// CLI's exit code to the protocol's code.
pub fn install(root: &Path, params: &SkillsInstall) -> Result<SkillsInstallResult, Refusal> {
    let installed =
        install_workspace(root, Path::new(&params.path)).map_err(|error| refuse(&error))?;
    Ok(SkillsInstallResult {
        name: installed.name,
        destination: installed.destination.display().to_string(),
    })
}

/// Deprecate `params.name`, delete its package and keep its history.
///
/// # Errors
///
/// Returns the shared function's refusal, keeping its sentence and mapping the
/// CLI's exit code to the protocol's code.
pub fn remove(root: &Path, params: &SkillsRemove) -> Result<SkillsRemoveResult, Refusal> {
    let removed = remove_workspace(root, &params.name).map_err(|error| refuse(&error))?;
    Ok(SkillsRemoveResult {
        name: removed.name,
        package: removed.package.display().to_string(),
        history_kept: true,
    })
}

/// A shared-function refusal in the protocol's words.
fn refuse(failure: &SkillFailure) -> Refusal {
    let code = if failure.code == 1 {
        Code::InvalidParams
    } else {
        Code::ToolFailed
    };
    Refusal::new(code, bounded(&failure.message))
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

    use std::path::{Path, PathBuf};

    use replen_base::replen_core::WORKSPACE_MARKER;
    use replen_base::replen_events::{Actor, Timestamp};
    use replen_base::replen_skills::{Approval, CleanRoom, Lifecycle, MANIFEST, Stage};
    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const DESCRIPTION: &str = "Triage a failing build log and name the first actionable error.";

    fn temp_dir(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture directory must be creatable: {error}"),
        }
    }

    fn manifest(name: &str) -> String {
        format!(
            "[skill]\n\
             name = \"{name}\"\n\
             version = \"0.1.0\"\n\
             description = \"{DESCRIPTION}\"\n\
             category = \"build\"\n\
             visibility = \"internal\"\n\
             activation = \"manual\"\n\
             instructions = \"\"\"\n\
             Read the log and report the first actionable error.\n\
             \"\"\"\n"
        )
    }

    fn write_package(root: &Path, name: &str) -> TestResult {
        let directory = root.join("vendor").join(name);
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join(MANIFEST), manifest(name))?;
        Ok(())
    }

    /// Drive a package's lifecycle record to `reviewed`, the state install needs.
    fn review(root: &Path, name: &str) -> TestResult {
        let source = root.join("vendor").join(name);
        let skill = replen_base::replen_skills::parse(
            &source.join(MANIFEST),
            replen_base::replen_skills::Layer::Workspace,
        )?;
        let at = Timestamp::from_millis(1_700_000_000_000);
        let mut life = Lifecycle::open(root)?;
        life.observe(&skill, at, Actor::User)?;
        for stage in [Stage::Candidate, Stage::Distilling, Stage::Draft] {
            life.advance(name, stage, at, Actor::User)?;
        }
        life.record_test(name, CleanRoom::Passed, at, Actor::User)?;
        life.review(
            name,
            Approval::reviewer(Actor::Model {
                model: String::from("reviewer"),
            }),
            None,
            at,
            Actor::User,
        )?;
        Ok(())
    }

    fn installed(root: &Path, name: &str) -> PathBuf {
        root.join(WORKSPACE_MARKER).join("skills").join(name)
    }

    #[test]
    fn validate_is_clean_on_a_valid_layer() -> TestResult {
        let dir = temp_dir("daemon-skills-validate-clean");
        let root = dir.path();
        let skill = root.join(WORKSPACE_MARKER).join("skills").join("whole");
        std::fs::create_dir_all(&skill)?;
        std::fs::write(skill.join(MANIFEST), manifest("whole"))?;

        let result = validate(root)?;
        assert!(result.clean, "{}", result.text);
        assert!(result.refusals.is_empty(), "{:?}", result.refusals);
        assert!(
            result.text.contains("every declaration valid"),
            "{}",
            result.text
        );
        Ok(())
    }

    #[test]
    fn validate_names_the_file_and_the_rule() -> TestResult {
        let dir = temp_dir("daemon-skills-validate-broken");
        let root = dir.path();
        let skill = root.join(WORKSPACE_MARKER).join("skills").join("typo");
        std::fs::create_dir_all(&skill)?;
        let mut body = manifest("typo");
        body.push_str("categry = \"build\"\n");
        std::fs::write(skill.join(MANIFEST), body)?;

        let result = validate(root)?;
        assert!(!result.clean, "{}", result.text);
        assert_eq!(result.refusals.len(), 1, "{:?}", result.refusals);
        let refusal = &result.refusals[0];
        assert!(
            refusal.contains(&skill.join(MANIFEST).display().to_string()),
            "the refusal does not name the file: {refusal}"
        );
        assert!(
            refusal.contains("`skill.categry`"),
            "the refusal does not name the rule: {refusal}"
        );
        Ok(())
    }

    #[test]
    fn install_writes_the_package_and_promotes_it() -> TestResult {
        let dir = temp_dir("daemon-skills-install");
        let root = dir.path();
        write_package(root, "build-log-triage")?;
        review(root, "build-log-triage")?;

        let result = install(
            root,
            &SkillsInstall {
                path: root
                    .join("vendor")
                    .join("build-log-triage")
                    .display()
                    .to_string(),
            },
        )?;

        assert_eq!(result.name, "build-log-triage");
        let destination = installed(root, "build-log-triage");
        assert_eq!(result.destination, destination.display().to_string());
        assert!(
            destination.join(MANIFEST).is_file(),
            "the package's manifest is on disk at {}",
            destination.display()
        );
        let life = Lifecycle::open(root)?;
        assert_eq!(life.stage("build-log-triage")?, Some(Stage::Active));
        Ok(())
    }

    #[test]
    fn install_refuses_an_existing_name_and_leaves_it_alone() -> TestResult {
        let dir = temp_dir("daemon-skills-install-taken");
        let root = dir.path();
        write_package(root, "build-log-triage")?;
        review(root, "build-log-triage")?;
        let existing = installed(root, "build-log-triage");
        std::fs::create_dir_all(&existing)?;
        std::fs::write(existing.join("keep.txt"), "untouched")?;

        let error = install(
            root,
            &SkillsInstall {
                path: root
                    .join("vendor")
                    .join("build-log-triage")
                    .display()
                    .to_string(),
            },
        )
        .err()
        .ok_or("a second install must refuse")?;

        assert!(
            error.message.contains("already installed"),
            "the refusal names the rule: {}",
            error.message
        );
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt"))?,
            "untouched",
            "the existing package was overwritten"
        );
        Ok(())
    }

    #[test]
    fn install_removes_the_half_installed_directory_when_promotion_refuses() -> TestResult {
        let dir = temp_dir("daemon-skills-install-refused");
        let root = dir.path();
        write_package(root, "build-log-triage")?;
        // No `review`: the promotion door refuses because the record is not
        // reviewed, and the copy must not survive that refusal.
        let error = install(
            root,
            &SkillsInstall {
                path: root
                    .join("vendor")
                    .join("build-log-triage")
                    .display()
                    .to_string(),
            },
        )
        .err()
        .ok_or("an unreviewed package must be refused")?;

        assert!(error.code == Code::InvalidParams, "{}", error.message);
        assert!(
            !installed(root, "build-log-triage").exists(),
            "a half-installed directory was left at {}",
            installed(root, "build-log-triage").display()
        );
        Ok(())
    }

    #[test]
    fn remove_deletes_the_package_and_keeps_the_history() -> TestResult {
        let dir = temp_dir("daemon-skills-remove");
        let root = dir.path();
        write_package(root, "build-log-triage")?;
        review(root, "build-log-triage")?;
        install(
            root,
            &SkillsInstall {
                path: root
                    .join("vendor")
                    .join("build-log-triage")
                    .display()
                    .to_string(),
            },
        )?;
        let before = Lifecycle::open(root)?
            .history("build-log-triage")?
            .map_or(0, |history| history.transitions().len());

        let result = remove(
            root,
            &SkillsRemove {
                name: String::from("build-log-triage"),
            },
        )?;

        assert_eq!(result.name, "build-log-triage");
        assert!(result.history_kept);
        let package = installed(root, "build-log-triage");
        assert_eq!(result.package, package.display().to_string());
        assert!(!package.exists(), "the package directory must be gone");
        let life = Lifecycle::open(root)?;
        assert_eq!(life.stage("build-log-triage")?, Some(Stage::Deprecated));
        let history = life
            .history("build-log-triage")?
            .ok_or("the removal must keep the history")?;
        assert_eq!(
            history.transitions().len(),
            before + 1,
            "the journal keeps every earlier line and adds the removal"
        );
        Ok(())
    }

    #[test]
    fn remove_refuses_a_name_that_is_not_a_slug_and_deletes_nothing() -> TestResult {
        let dir = temp_dir("daemon-skills-remove-bad-name");
        let root = dir.path();
        let guarded = root.join("guarded");
        std::fs::create_dir_all(&guarded)?;
        std::fs::write(guarded.join("keep.txt"), "untouched")?;

        let error = remove(
            root,
            &SkillsRemove {
                name: String::from("../guarded"),
            },
        )
        .err()
        .ok_or("a traversal name must be refused")?;

        assert!(
            error.message.contains("is not a skill name"),
            "the refusal names the rule: {}",
            error.message
        );
        assert_eq!(
            std::fs::read_to_string(guarded.join("keep.txt"))?,
            "untouched",
            "a refused name deleted a directory"
        );
        Ok(())
    }

    #[test]
    fn bounded_clips_a_long_message_at_the_protocol_limit() {
        let long = "x".repeat(MAX_MESSAGE + 20);
        let clipped = bounded(&long);
        assert!(clipped.len() <= MAX_MESSAGE, "{}", clipped.len());
        assert!(clipped.ends_with("..."), "{clipped}");
        assert_eq!(bounded("short"), "short");
    }
}
