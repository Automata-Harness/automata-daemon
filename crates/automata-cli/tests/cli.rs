//! The command line, exercised through the binary it installs.
//!
//! Every test runs `env!("CARGO_BIN_EXE_automata")`, so what is asserted is the exit
//! code an operator sees and not a library call that might disagree with it.
//! That distinction is the point of F0.8: the previous `main` exited 0 for any
//! argv, and a unit test of a helper would not have noticed.
//!
//! The tests build their own workspaces under `/tmp/opencode` and point
//! `XDG_CONFIG_HOME` and `HOME` at them, so a global configuration layer on
//! the machine running them cannot change a result. See [`common`] for why that
//! directory and not the process temporary directory, and for the cleanup that
//! raises.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use automata_core::WORKSPACE_MARKER;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// A command for the binary, with the configuration pointed at `config_home`.
fn command(args: &[&str], config_home: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home);
    command
}

/// Run the binary with a scratch configuration home.
fn run_in(config_home: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(command(args, config_home).output()?)
}

/// The exit code, which a signal-terminated process does not have.
fn code(output: &Output) -> Result<i32, Box<dyn std::error::Error>> {
    output
        .status
        .code()
        .ok_or_else(|| "the command was killed by a signal".into())
}

/// stdout as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// stderr as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The root of a workspace the checks should call healthy, and its config home.
///
/// The guard is returned rather than the path so the fixture lives as long as
/// the caller's binding: dropping it deletes the directory, and a bare
/// `healthy_workspace("x")?.0` would delete it at the end of the statement that
/// made it.
fn healthy_workspace(name: &str) -> Result<(TempDir, PathBuf), Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("vault"))?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("records").join("adr"))?;
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("tools.toml"),
        "version = \"1.0\"\n\n[tools.backends]\nsearch = \"ripgrep\"\n",
    )?;
    Ok((root, config_home))
}

/// An inline YAML list, as the record format writes it.
fn inline(items: &[&str]) -> String {
    format!("[{}]", items.join(", "))
}

/// One decision record, complete and valid unless the caller says otherwise.
fn record(id: &str, status: &str, supersedes: &[&str], superseded_by: &[&str]) -> String {
    format!(
        "---\n\
         id: {id}\n\
         title: A record\n\
         status: {status}\n\
         date: 2026-11-20\n\
         supersedes: {}\n\
         superseded_by: {}\n\
         ---\n\
         \n\
         # {id}: A record\n\
         \n\
         ## Context\n\
         \n\
         Because.\n\
         \n\
         ## Decision\n\
         \n\
         This.\n\
         \n\
         ## Consequences\n\
         \n\
         That.\n\
         \n\
         ## Alternatives considered\n\
         \n\
         Nothing.\n",
        inline(supersedes),
        inline(superseded_by)
    )
}

/// Write one record into a workspace's record directory.
fn write_record(root: &Path, file: &str, text: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("records")
            .join("adr")
            .join(file),
        text,
    )?;
    Ok(())
}

#[test]
fn help_exits_zero_and_names_every_verb() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("help")?;
    let output = run_in(&config_home, &["--help"])?;
    assert_eq!(code(&output)?, 0);
    let text = stdout(&output);
    for verb in [
        "doctor", "config", "records", "init", "serve", "run", "auth", "skills", "plan", "vault",
        "graph", "addons", "replay",
    ] {
        assert!(text.contains(verb), "the help text omits `{verb}`:\n{text}");
    }
    assert!(
        text.contains("not implemented"),
        "the help must mark the verbs this build does not implement:\n{text}"
    );
    Ok(())
}

#[test]
fn version_exits_zero() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("version")?;
    let output = run_in(&config_home, &["--version"])?;
    assert_eq!(code(&output)?, 0);
    assert!(
        stdout(&output).starts_with("automata "),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn doctor_does_not_panic_on_a_closed_pipe() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("pipe")?;
    let mut child = command(
        &["doctor", "--json", "--root", &root.to_string_lossy()],
        &config_home,
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;

    // Close the read end before the child writes: every write it makes then
    // fails with `Broken pipe`, which `println!` would turn into a panic.
    drop(child.stdout.take());

    let output = child.wait_with_output()?;
    let text = stderr(&output);
    assert!(
        !text.contains("panicked"),
        "a closed pipe must not panic: {text}"
    );
    // `code` answers an error when the process died from a signal, which is the
    // other way a broken pipe can end a program.
    code(&output)?;
    Ok(())
}

#[test]
fn records_check_passes_a_valid_directory() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("records-ok")?;
    write_record(
        &root,
        "0001-first.md",
        &record("ADR-0001", "accepted", &[], &["ADR-0002"]),
    )?;
    write_record(
        &root,
        "0002-second.md",
        &record("ADR-0002", "proposed", &["ADR-0001"], &[]),
    )?;

    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("2 records valid"),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn records_check_says_which_directory_is_missing() -> Result<(), Box<dyn std::error::Error>> {
    // `automata init` creates the marker and the vault and nothing else, so a fresh
    // workspace has no `records/adr`. A workspace with no records and a path
    // that is not a workspace at all are different problems with different
    // fixes, so the two are answered differently and neither is silent.
    //
    // A workspace with no records is a valid state with zero records, so it is
    // exit 0 and says so. It used to be exit 2 - "the command could not run" -
    // while the message beside it called the state valid, which is a refusal
    // and an assurance in the same breath.
    let (root, config_home) = healthy_workspace("records-none")?;
    std::fs::remove_dir_all(root.join(WORKSPACE_MARKER).join("records"))?;

    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(
        code(&output)?,
        0,
        "a workspace with zero records is a valid state, not a failure: {}",
        stderr(&output)
    );
    let said = stdout(&output);
    assert!(
        said.contains("0 records valid"),
        "the run does not say the workspace has zero records:\n{said}"
    );

    // And a path that really is not a workspace is still exit 2, because there
    // the reader is in the wrong place and no edit to this tree fixes it.
    let empty = TempDir::new("records-not-a-workspace")?;
    let output = run_in(
        &config_home,
        &["records", "check", "--root", &empty.to_string_lossy()],
    )?;
    assert_eq!(
        code(&output)?,
        2,
        "a path that is not a workspace is a command that could not run"
    );
    let said = stderr(&output);
    assert!(
        said.contains("is not a workspace root"),
        "the message does not blame the root when the root is the problem:\n{said}"
    );
    Ok(())
}
#[test]
fn records_check_names_the_file_and_the_field() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("records-bad-status")?;
    write_record(
        &root,
        "0001-first.md",
        &record("ADR-0001", "draft", &[], &[]),
    )?;

    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("0001-first.md"), "{text}");
    assert!(text.contains("status"), "{text}");
    assert!(text.contains("draft"), "{text}");
    Ok(())
}

#[test]
fn records_check_refuses_a_dangling_link() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("records-dangling")?;
    write_record(
        &root,
        "0001-first.md",
        &record("ADR-0001", "accepted", &["ADR-0099"], &[]),
    )?;

    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("supersedes"), "{text}");
    assert!(text.contains("ADR-0099"), "{text}");
    Ok(())
}

#[test]
fn a_broken_record_does_not_cascade_into_its_referrers() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("records-cascade")?;
    // ADR-0001's frontmatter never closes, so it cannot be parsed at all; its
    // `id:` line is still there, so the record that supersedes it is not also
    // reported as dangling.
    write_record(
        &root,
        "0001-broken.md",
        "---\nid: ADR-0001\ntitle: Broken\nstatus: accepted\n",
    )?;
    write_record(
        &root,
        "0002-referrer.md",
        &record("ADR-0002", "accepted", &["ADR-0001"], &[]),
    )?;

    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 1);
    let text = stderr(&output);
    assert_eq!(
        text.matches("0001-broken.md").count(),
        1,
        "the broken record must be reported once:\n{text}"
    );
    assert!(
        !text.contains("0002-referrer.md"),
        "the referrer must not be blamed for the broken record:\n{text}"
    );
    Ok(())
}

#[test]
fn records_check_cannot_run_without_a_directory() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("records-absent")?;
    let config_home = TempDir::new("records-absent-config")?;
    let output = run_in(
        &config_home,
        &["records", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    assert!(
        stderr(&output).contains("cannot read"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn a_bare_records_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("records-bare")?;
    let output = run_in(&config_home, &["records"])?;
    assert_eq!(
        code(&output)?,
        2,
        "a verb without its subcommand did nothing and must not exit 0"
    );
    assert!(
        stderr(&output).contains("verb is required"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn a_bare_config_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("config-bare")?;
    let output = run_in(&config_home, &["config"])?;
    assert_eq!(
        code(&output)?,
        2,
        "a verb without its subcommand did nothing and must not exit 0"
    );
    assert!(
        stderr(&output).contains("needs a verb"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn config_check_still_runs() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("config")?;
    let output = run_in(
        &config_home,
        &["config", "check", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("configuration is valid"),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn an_unknown_verb_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("unknown")?;
    let output = run_in(&config_home, &["frobnicate"])?;
    assert_eq!(code(&output)?, 2);
    assert!(
        stderr(&output).contains("unknown verb"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

/// One `SKILL.toml` that validates, with the description the test chose.
fn skill(name: &str, description: &str) -> String {
    format!(
        "[skill]\n\
         name = \"{name}\"\n\
         version = \"0.1.0\"\n\
         description = \"{description}\"\n\
         category = \"build\"\n\
         visibility = \"internal\"\n\
         activation = \"manual\"\n\
         instructions = \"\"\"\n\
         Read the log and report the first actionable error.\n\
         \"\"\"\n"
    )
}

/// Write one skill into a workspace's skills layer.
fn write_skill(root: &Path, name: &str, body: &str) -> Result<(), Box<dyn std::error::Error>> {
    let directory = root.join(WORKSPACE_MARKER).join("skills").join(name);
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("SKILL.toml"), body)?;
    Ok(())
}

#[test]
fn skills_list_prints_a_table() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-list")?;
    write_skill(
        &root,
        "build-log-triage",
        &skill(
            "build-log-triage",
            "Triage a failing build log and name the first actionable error.",
        ),
    )?;
    activate_package(
        &root,
        &root.join(WORKSPACE_MARKER).join("skills/build-log-triage"),
        "build-log-triage",
    )?;

    let output = run_in(
        &config_home,
        &["skills", "list", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("build-log-triage"), "{text}");
    assert!(
        text.contains("Triage a failing build log"),
        "the table carries the description: {text}"
    );
    assert!(text.contains("1 active"), "{text}");
    Ok(())
}

#[test]
fn skills_list_hides_a_skill_the_lifecycle_has_not_activated()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-list-inactive")?;
    write_skill(
        &root,
        "build-log-triage",
        &skill("build-log-triage", "Triage a failing build log."),
    )?;

    let output = run_in(
        &config_home,
        &["skills", "list", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(!text.contains("build-log-triage"), "{text}");
    assert!(text.contains("0 active"), "{text}");
    Ok(())
}

#[test]
fn skills_show_prints_the_instructions() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-show")?;
    write_skill(
        &root,
        "build-log-triage",
        &skill("build-log-triage", "Triage a failing build log."),
    )?;
    activate_package(
        &root,
        &root.join(WORKSPACE_MARKER).join("skills/build-log-triage"),
        "build-log-triage",
    )?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "show",
            "build-log-triage",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with("build-log-triage 0.1.0"), "{text}");
    assert!(text.contains("SKILL.toml"), "{text}");
    assert!(
        text.contains("Read the log and report the first actionable error."),
        "the instructions are part of the answer: {text}"
    );
    Ok(())
}

#[test]
fn skills_show_of_an_unknown_name_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-show-absent")?;
    let output = run_in(
        &config_home,
        &[
            "skills",
            "show",
            "nowhere",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2);
    assert!(
        stderr(&output).contains("no skill named `nowhere`"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn skills_validate_passes_a_valid_layer() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-validate")?;
    write_skill(
        &root,
        "build-log-triage",
        &skill("build-log-triage", "Triage a failing build log."),
    )?;

    let output = run_in(
        &config_home,
        &["skills", "validate", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("every declaration valid"),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn skills_validate_names_the_file_and_the_key() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-validate-broken")?;
    let mut body = skill("broken", "A skill with a mistyped key.");
    body.push_str("categry = \"build\"\n");
    write_skill(&root, "broken", &body)?;

    let output = run_in(
        &config_home,
        &["skills", "validate", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("broken"), "{text}");
    assert!(text.contains("SKILL.toml"), "{text}");
    assert!(text.contains("`skill.categry`"), "{text}");
    Ok(())
}

/// Drive a package's lifecycle record to `reviewed`, the state `install` needs.
///
/// The clean room and the reviewer are fixtures here: this file proves the
/// CLI's promotion door, not the room (which `automata-skills` tests). The record is
/// built from the same bytes `install` later copies, so the trust material still
/// matches the copy.
fn review_package(
    root: &Path,
    source: &Path,
    name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let skill = automata_skills::parse(
        &source.join(automata_skills::MANIFEST),
        automata_skills::Layer::Workspace,
    )?;
    let at = automata_events::Timestamp::from_millis(1_700_000_000_000);
    let actor = automata_events::Actor::User;
    let reviewer = automata_events::Actor::Model {
        model: String::from("reviewer"),
    };
    let mut life = automata_skills::Lifecycle::open(root)?;
    life.observe(&skill, at, actor.clone())?;
    for stage in [
        automata_skills::Stage::Candidate,
        automata_skills::Stage::Distilling,
        automata_skills::Stage::Draft,
    ] {
        life.advance(name, stage, at, actor.clone())?;
    }
    life.record_test(name, automata_skills::CleanRoom::Passed, at, actor.clone())?;
    life.review(
        name,
        automata_skills::Approval::reviewer(reviewer),
        None,
        at,
        actor,
    )?;
    Ok(())
}

/// Drive a package's lifecycle record to `active`, the state `list`/`show` read.
fn activate_package(
    root: &Path,
    source: &Path,
    name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    review_package(root, source, name)?;
    let skill = automata_skills::parse(
        &source.join(automata_skills::MANIFEST),
        automata_skills::Layer::Workspace,
    )?;
    let at = automata_events::Timestamp::from_millis(1_700_000_000_000);
    let mut life = automata_skills::Lifecycle::open(root)?;
    life.promote(
        &skill,
        &automata_skills::PromotionRequest::new(automata_skills::Target::Project)
            .approved(automata_skills::Approval::User),
        at,
        automata_events::Actor::User,
    )?;
    Ok(())
}

#[test]
fn skills_install_promotes_a_reviewed_package() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-install")?;
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    std::fs::write(
        source.join("SKILL.toml"),
        skill("build-log-triage", "Triage a failing build log."),
    )?;
    review_package(&root, &source, "build-log-triage")?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("installed build-log-triage"),
        "{}",
        stdout(&output)
    );
    assert!(
        root.join(WORKSPACE_MARKER)
            .join("skills/build-log-triage/SKILL.toml")
            .is_file(),
        "the package was copied into the layer"
    );

    let life = automata_skills::Lifecycle::open(root.path())?;
    assert_eq!(
        life.stage("build-log-triage")?,
        Some(automata_skills::Stage::Active),
        "the install promoted the reviewed record"
    );
    Ok(())
}

/// A reviewed package installed through the CLI, returning its source directory.
fn installed_package(
    root: &Path,
    config_home: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    std::fs::write(
        source.join("SKILL.toml"),
        skill("build-log-triage", "Triage a failing build log."),
    )?;
    review_package(root, &source, "build-log-triage")?;
    let output = run_in(
        config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    Ok(source)
}

/// Remove `build-log-triage` through the CLI.
fn remove_package(root: &Path, config_home: &Path) -> Result<Output, Box<dyn std::error::Error>> {
    run_in(
        config_home,
        &[
            "skills",
            "remove",
            "build-log-triage",
            "--root",
            &root.to_string_lossy(),
        ],
    )
}

#[test]
fn skills_remove_deprecates_and_keeps_the_history() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-remove")?;
    installed_package(&root, &config_home)?;
    let lines = automata_skills::Lifecycle::open(root.path())?
        .history("build-log-triage")?
        .map_or(0, |history| history.transitions().len());

    let output = remove_package(&root, &config_home)?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("removed build-log-triage"),
        "{}",
        stdout(&output)
    );

    let life = automata_skills::Lifecycle::open(root.path())?;
    assert_eq!(
        life.stage("build-log-triage")?,
        Some(automata_skills::Stage::Deprecated)
    );
    let history = life
        .history("build-log-triage")?
        .ok_or("the removal must keep the history")?;
    assert_eq!(
        history.transitions().len(),
        lines + 1,
        "the journal keeps the install lines and adds the removal"
    );
    assert!(
        matches!(
            history
                .transitions()
                .last()
                .map(automata_skills::Transition::cause),
            Some(automata_skills::Cause::Deprecated {
                why: automata_skills::Deprecation::Removed
            })
        ),
        "the removal records its cause"
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("skills/build-log-triage")
            .exists(),
        "the package directory leaves the layer"
    );
    Ok(())
}

#[test]
fn skills_remove_hides_the_skill_from_list_and_show() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-remove-hidden")?;
    installed_package(&root, &config_home)?;
    let output = remove_package(&root, &config_home)?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));

    let listed = run_in(
        &config_home,
        &["skills", "list", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&listed)?, 0, "{}", stderr(&listed));
    assert!(
        !stdout(&listed).contains("build-log-triage"),
        "a removed skill is not listed:\n{}",
        stdout(&listed)
    );

    let shown = run_in(
        &config_home,
        &[
            "skills",
            "show",
            "build-log-triage",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&shown)?, 1, "{}", stderr(&shown));
    assert!(
        stderr(&shown).contains("deprecated"),
        "a removed skill is not shown:\n{}",
        stderr(&shown)
    );
    Ok(())
}

#[test]
fn skills_remove_frees_the_name_for_a_new_install() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-remove-reinstall")?;
    let source = installed_package(&root, &config_home)?;
    let first_life = automata_skills::Lifecycle::open(root.path())?
        .history("build-log-triage")?
        .map_or(0, |history| history.transitions().len());
    let output = remove_package(&root, &config_home)?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));

    // The same package, reviewed again: the observation starts a new life, the
    // install succeeds, and every line of the first life is still there.
    review_package(&root, &source, "build-log-triage")?;
    let reinstalled = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&reinstalled)?, 0, "{}", stderr(&reinstalled));
    let life = automata_skills::Lifecycle::open(root.path())?;
    assert_eq!(
        life.stage("build-log-triage")?,
        Some(automata_skills::Stage::Active)
    );
    assert!(
        life.history("build-log-triage")?
            .is_some_and(|history| history.transitions().len() > first_life + 1),
        "the second life appends to the first"
    );
    Ok(())
}

#[test]
fn skills_remove_reports_a_package_it_cannot_delete() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let (root, config_home) = healthy_workspace("skills-remove-failure")?;
    installed_package(&root, &config_home)?;
    let layer = root.join(WORKSPACE_MARKER).join("skills");
    std::fs::set_permissions(&layer, std::fs::Permissions::from_mode(0o555))?;

    let output = remove_package(&root, &config_home)?;
    // Restore before the assertions: a failed assertion must still let the
    // fixture remove its directory.
    std::fs::set_permissions(&layer, std::fs::Permissions::from_mode(0o755))?;

    assert_eq!(code(&output)?, 2, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("could not be removed"),
        "a removal that fails is reported:\n{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn skills_remove_refuses_a_name_that_is_not_a_slug() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-remove-bad-name")?;
    let output = run_in(
        &config_home,
        &[
            "skills",
            "remove",
            "../x",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stderr(&output));
    let text = stderr(&output);
    assert!(text.contains("../x"), "{text}");
    assert!(text.contains("is not a skill name"), "{text}");
    assert!(text.contains("lowercase ASCII letter"), "{text}");
    Ok(())
}

#[test]
fn skills_validate_cannot_run_when_the_layer_is_unreadable()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let (root, config_home) = healthy_workspace("skills-validate-unreadable")?;
    let layer = root.join(WORKSPACE_MARKER).join("skills");
    std::fs::create_dir_all(&layer)?;
    std::fs::set_permissions(&layer, std::fs::Permissions::from_mode(0o000))?;

    let output = run_in(
        &config_home,
        &["skills", "validate", "--root", &root.to_string_lossy()],
    )?;
    std::fs::set_permissions(&layer, std::fs::Permissions::from_mode(0o755))?;

    assert_eq!(code(&output)?, 2, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("cannot read"),
        "an unreadable layer is not a verdict about a skill:\n{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn skills_install_refuses_a_name_that_already_exists() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-install-taken")?;
    let body = skill("build-log-triage", "Triage a failing build log.");
    write_skill(&root, "build-log-triage", &body)?;
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    std::fs::write(source.join("SKILL.toml"), &body)?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("already installed"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn skills_install_refuses_a_package_with_a_symlink() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-install-symlink")?;
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    std::fs::write(
        source.join("SKILL.toml"),
        skill("build-log-triage", "Triage a failing build log."),
    )?;
    std::os::unix::fs::symlink("/etc/hostname", source.join("link.py"))?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(
        code(&output)?,
        1,
        "a symlinked package is malformed, not an I/O failure: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("symbolic link"),
        "{}",
        stderr(&output)
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("skills/build-log-triage")
            .exists(),
        "a refused package leaves no copy"
    );
    Ok(())
}

#[test]
fn skills_install_cannot_run_when_the_layer_cannot_be_created()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-install-io")?;
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    std::fs::write(
        source.join("SKILL.toml"),
        skill("build-log-triage", "Triage a failing build log."),
    )?;
    // The layer path is a regular file, so the destination's parent cannot be a
    // directory: this is I/O the command could not perform, not a refusal.
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("skills"),
        "not a directory\n",
    )?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("could not be created"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn skills_install_removes_the_copy_when_the_promotion_refuses()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("skills-install-refused")?;
    let source = root.join("vendor").join("build-log-triage");
    std::fs::create_dir_all(&source)?;
    let manifest = source.join("SKILL.toml");
    std::fs::write(
        &manifest,
        skill("build-log-triage", "Triage a failing build log."),
    )?;
    review_package(&root, &source, "build-log-triage")?;
    // The package changed after it was reviewed, so the trust material no
    // longer describes the bytes `promote` is asked to accept.
    std::fs::write(
        &manifest,
        skill("build-log-triage", "Triage a failing build log, changed."),
    )?;

    let output = run_in(
        &config_home,
        &[
            "skills",
            "install",
            &source.to_string_lossy(),
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no longer matches its trust record"),
        "{}",
        stderr(&output)
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("skills/build-log-triage")
            .exists(),
        "a refused promotion must leave no copied package behind"
    );
    Ok(())
}

#[test]
fn a_bare_skills_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("skills-bare")?;
    let output = run_in(&config_home, &["skills"])?;
    assert_eq!(
        code(&output)?,
        2,
        "a verb without its subcommand did nothing and must not exit 0"
    );
    assert!(
        stderr(&output).contains("verb is required"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

/// A verb this build implements must not be described as unimplemented.
///
/// The verb table in `main.rs` carries a `State` per verb, and `help()` renders
/// `not implemented: <owner>` from it. When `skills` was wired, its table entry
/// kept saying `State::Later { owner: "S5.1" }`, and nothing noticed: `main()`
/// dispatches `skills` before it ever consults the table, so the entry was
/// decorative and the help text lied. Restoring that `Later` left every test in
/// this file green.
#[test]
fn an_implemented_verb_is_not_described_as_unimplemented() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("help-implemented")?;
    let text = stdout(&run_in(&config_home, &["--help"])?);
    for verb in [
        "skills", "run", "replay", "records", "doctor", "config", "serve", "plan", "vault", "graph",
    ] {
        // The help lists one verb per line; find the line that starts with it.
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{verb} ")))
            .unwrap_or_else(|| panic!("no help line for `{verb}`:\n{text}"));
        assert!(
            !line.contains("not implemented"),
            "`{verb}` is implemented but the help says:\n{line}"
        );
    }
    Ok(())
}

// ------------------------------------------------------- the wired verbs

/// One exported plan in a fixture workspace, and the item it holds.
///
/// The plan is built by the plan crate's own builders and written by its own
/// `write_export`, so this fixture cannot drift from the document shape the
/// verb reads: a shape change reds the library's tests first.
fn plan_fixture(root: &Path) -> Result<String, Box<dyn std::error::Error>> {
    use automata_core::{ItemId, PlanId};
    use automata_plan::{
        Command, Creator, Effort, Glob, KnownSkills, ModelCriterion, Plan, PlanName, Role, Size,
        WorkItem,
    };

    let plan_id = PlanId::parse("plan_0000000000000000000000000a")?;
    let mut plan = Plan::new(plan_id, PlanName::parse("m6")?, 100);
    let id = ItemId::parse("item_0000000000000000000000000a")?;
    let item = WorkItem::new(id, plan_id, "the first item")
        .with_creator(Creator::Plan)
        .with_acceptance(["cargo test -p automata-plan --locked"])
        .with_scope([Glob::parse("crates/automata-plan/**")?])
        .with_criteria([ModelCriterion::Role])
        .with_size(Size::L)
        .with_effort(Effort::High)
        .with_reserve(10);
    plan.apply(
        Command::Create {
            actor: Role::Plan,
            item,
        },
        &KnownSkills::empty(),
    )?;
    plan.write_export(root)?;
    Ok(id.to_string())
}

/// A workspace with a vault of three folders and the notes the caller writes.
fn vault_fixture(name: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    for folder in ["public", "internal", "_meta"] {
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("vault").join(folder))?;
    }
    Ok(root)
}

#[test]
fn serve_help_names_the_binary_that_owns_the_socket() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("serve-help")?;
    let output = run_in(&config_home, &["serve", "--help"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("automatad"),
        "the help must name the binary that binds the socket:\n{text}"
    );
    assert!(
        text.contains("--socket"),
        "the help must name the socket option:\n{text}"
    );
    Ok(())
}

/// `automata serve` execs the daemon with its own arguments, and nothing else.
///
/// The program is a script that records its argv, named through `AUTOMATA_DAEMON`,
/// which is the seam the terminal client uses. Exec replaces this process, so
/// the recorded argv is what the daemon would have received and the exit code
/// is the script's: a forwarder that spawned a child and lost its status would
/// fail here.
#[test]
fn serve_hands_the_daemon_its_own_arguments() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("serve-argv")?;
    let report = root.join("argv.txt");
    // Installed, not written: `automata serve` execs this program, and a launcher
    // this process wrote holds a write descriptor on the executed inode that a
    // sibling test thread's `fork` inherits - the exec then fails with
    // `ETXTBSY`. See [`automata_testkit::executable`].
    let program = automata_testkit::executable::install(
        &root,
        "fake-automatad",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 7\n",
            report.display()
        ),
    )?;

    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let socket = root.join("automata.sock");
    let output = Command::new(BIN)
        .args([
            "serve",
            "--root",
            &workspace.to_string_lossy(),
            "--socket",
            &socket.to_string_lossy(),
        ])
        .env("AUTOMATA_DAEMON", &program)
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .output()?;

    assert_eq!(
        code(&output)?,
        7,
        "the daemon's own exit code must be this command's: {}",
        stderr(&output)
    );
    let recorded = std::fs::read_to_string(&report)?;
    let argv: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        argv,
        vec![
            "serve",
            "--root",
            &workspace.to_string_lossy(),
            "--socket",
            &socket.to_string_lossy(),
        ],
        "the daemon must receive this verb's own arguments"
    );
    Ok(())
}

/// The entry point `SPEC.md` section 9 documents:
/// `automata serve --protocol jsonrpc --socket <path>`.
///
/// The option is accepted and its value checked; it is not forwarded, because
/// `automatad serve` has no `--protocol` and speaks exactly one protocol. A surface
/// that refused the invocation its own specification documents is the defect
/// this test locks out.
#[test]
fn serve_accepts_the_entry_point_spec_documents() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("serve-protocol")?;
    let report = root.join("argv.txt");
    // Installed, not written: see [`automata_testkit::executable`]. The daemon is
    // exec'd by `automata serve`, so the window `fs::write` opens is the same one.
    let program = automata_testkit::executable::install(
        &root,
        "fake-automatad",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 7\n",
            report.display()
        ),
    )?;

    let socket = root.join("automata.sock");
    let output = Command::new(BIN)
        .args([
            "serve",
            "--protocol",
            "jsonrpc",
            "--socket",
            &socket.to_string_lossy(),
        ])
        .env("AUTOMATA_DAEMON", &program)
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .output()?;

    assert_eq!(
        code(&output)?,
        7,
        "the documented entry point must reach the daemon: {}",
        stderr(&output)
    );
    let recorded = std::fs::read_to_string(&report)?;
    let argv: Vec<&str> = recorded.lines().collect();
    assert_eq!(
        argv,
        vec!["serve", "--socket", &socket.to_string_lossy()],
        "the daemon must receive only the options it has, never --protocol"
    );
    Ok(())
}

#[test]
fn serve_refuses_a_protocol_it_does_not_speak() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("serve-protocol-bad")?;
    let output = run_in(&root, &["serve", "--protocol", "http"])?;
    assert_eq!(
        code(&output)?,
        2,
        "a protocol this build does not speak is a usage error"
    );
    let text = stderr(&output);
    assert!(
        text.contains("http") && text.contains("jsonrpc"),
        "the refusal must name the value and the one this build speaks:\n{text}"
    );
    Ok(())
}

#[test]
fn serve_refuses_a_daemon_it_cannot_find() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("serve-missing")?;
    let output = Command::new(BIN)
        .args(["serve"])
        .env("AUTOMATA_DAEMON", root.join("no-such-daemon"))
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .output()?;
    assert_eq!(
        code(&output)?,
        2,
        "a missing daemon is a dependency this build does not have"
    );
    let text = stderr(&output);
    assert!(
        text.contains("cannot start"),
        "the refusal must say what failed:\n{text}"
    );
    Ok(())
}

#[test]
fn plan_list_answers_the_exported_plan() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("plan-list")?;
    let id = plan_fixture(&root)?;
    let output = run_in(&root, &["plan", "list", "--root", &root.to_string_lossy()])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&id) && text.contains("the first item") && text.contains("open"),
        "the listing must answer the item it read:\n{text}"
    );
    Ok(())
}

#[test]
fn plan_show_answers_one_item() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("plan-show")?;
    let id = plan_fixture(&root)?;
    let output = run_in(
        &root,
        &["plan", "show", &id, "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("the first item"), "{text}");
    assert!(
        text.contains("cargo test -p automata-plan --locked"),
        "{text}"
    );
    assert!(text.contains("crates/automata-plan/**"), "{text}");
    Ok(())
}

#[test]
fn plan_edit_writes_the_export_back() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("plan-edit")?;
    let id = plan_fixture(&root)?;
    let output = run_in(
        &root,
        &[
            "plan",
            "edit",
            &id,
            "--title",
            "a renamed item",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("a renamed item"),
        "{}",
        stdout(&output)
    );
    let export =
        std::fs::read_to_string(root.join(WORKSPACE_MARKER).join("plans").join("m6.toml"))?;
    assert!(
        export.contains("a renamed item"),
        "the export was not rewritten:\n{export}"
    );
    assert!(
        !export.contains("the first item"),
        "the edit left the old title behind:\n{export}"
    );
    Ok(())
}

#[test]
fn plan_refuses_an_item_the_board_does_not_hold() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("plan-unknown")?;
    plan_fixture(&root)?;
    let output = run_in(
        &root,
        &[
            "plan",
            "show",
            "item_0000000000000000000000000b",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2);
    assert!(
        stderr(&output).contains("item_0000000000000000000000000b"),
        "the refusal must name the item: {}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn vault_status_answers_the_report() -> Result<(), Box<dyn std::error::Error>> {
    let root = vault_fixture("vault-status")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("vault")
            .join("public")
            .join("a.md"),
        "---\ntitle: A note\nvisibility: public\n---\n\n# A note\n\nIt says something.\n",
    )?;
    let output = run_in(
        &root,
        &["vault", "status", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("notes: 1"), "{text}");
    assert!(text.contains("broken links: 0"), "{text}");
    Ok(())
}

#[test]
fn vault_status_exits_one_on_a_broken_link() -> Result<(), Box<dyn std::error::Error>> {
    let root = vault_fixture("vault-broken")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("vault")
            .join("public")
            .join("a.md"),
        "---\ntitle: A note\nvisibility: public\n---\n\n# A note\n\nSee [[missing]].\n",
    )?;
    let output = run_in(
        &root,
        &["vault", "status", "--root", &root.to_string_lossy()],
    )?;
    assert_eq!(
        code(&output)?,
        1,
        "a broken link is something to fix, not a success: {}",
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(text.contains("broken links: 1"), "{text}");
    assert!(
        text.contains("missing"),
        "the report must name the link:\n{text}"
    );
    Ok(())
}

#[test]
fn vault_list_answers_the_note_index() -> Result<(), Box<dyn std::error::Error>> {
    let root = vault_fixture("vault-list")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("vault")
            .join("public")
            .join("a.md"),
        "---\ntitle: A note\nvisibility: public\n---\n\n# A note\n",
    )?;
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("vault")
            .join("internal")
            .join("b.md"),
        "---\ntitle: B note\nvisibility: internal\n---\n\n# B note\n",
    )?;
    let output = run_in(&root, &["vault", "list", "--root", &root.to_string_lossy()])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("2 notes"), "{text}");
    assert!(
        text.contains("public/a.md") && text.contains("A note"),
        "{text}"
    );
    assert!(
        text.contains("internal/b.md") && text.contains("B note"),
        "{text}"
    );
    Ok(())
}

#[test]
fn vault_show_prints_the_note_as_written() -> Result<(), Box<dyn std::error::Error>> {
    let root = vault_fixture("vault-show")?;
    let note = "---\ntitle: A note\nvisibility: public\n---\n\n# A note\n\nSee [[b]].\n";
    std::fs::write(
        root.join(WORKSPACE_MARKER)
            .join("vault")
            .join("public")
            .join("a.md"),
        note,
    )?;
    let output = run_in(
        &root,
        &[
            "vault",
            "show",
            "public/a.md",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        note,
        "the verb is a reader: it prints the bytes it read"
    );
    Ok(())
}

#[test]
fn plugins_validate_cli_accepts_v2_manifest_and_refuses_unknown_capability()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("plugins-cli")?;
    let root = dir.path().join("repo");
    let home = dir.path().join("config-home");
    let bundled = dir.path().join("bundled-empty");
    std::fs::create_dir_all(root.join(".automata/plugins/valid"))?;
    std::fs::create_dir_all(root.join(".automata/plugins/bad"))?;
    std::fs::create_dir_all(home.join(".automata"))?;
    std::fs::create_dir_all(&bundled)?;
    std::fs::write(
        root.join(".automata/plugins/valid/plugin.toml"),
        "manifest_version = 2\nname = \"valid\"\nversion = \"0.1.0\"\nentry = \"valid\"\n\n[runtime]\ncapabilities = [\"command:register\", \"hook:observe\"]\n\n[ui.tui]\ncapabilities = [\"ui:pane\", \"ui:keys\"]\n",
    )?;
    std::fs::write(root.join(".automata/plugins/valid/valid"), "#!/bin/sh\n")?;
    std::fs::write(
        root.join(".automata/plugins/bad/plugin.toml"),
        "manifest_version = 2\nname = \"bad\"\nversion = \"0.1.0\"\nentry = \"bad\"\n\n[runtime]\ncapabilities = [\"unknown:cap\"]\n",
    )?;
    std::fs::write(root.join(".automata/plugins/bad/bad"), "#!/bin/sh\n")?;

    let run = |args: &[&str]| -> Result<Output, Box<dyn std::error::Error>> {
        Ok(Command::new(BIN)
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("AUTOMATA_BUNDLED_PLUGINS", &bundled)
            .output()?)
    };
    let root_arg = root.to_string_lossy().into_owned();
    let validate = run(&["plugins", "validate", "--root", &root_arg])?;
    assert_eq!(code(&validate)?, 1, "{}", stderr(&validate));
    let text = stdout(&validate);
    assert!(
        text.contains("ok\tvalid\tproject/plugins\ttargets=tui"),
        "{text}"
    );
    assert!(
        text.contains(
            "runtime.capabilities contains unknown runtime capability \u{0060}unknown:cap\u{0060}"
        ),
        "{text}"
    );
    assert!(text.contains("1 ok, 0 shadowed, 1 refused"), "{text}");

    let list = run(&["plugins", "list", "--root", &root_arg])?;
    assert_eq!(code(&list)?, 1, "{}", stderr(&list));
    assert!(
        stdout(&list).contains("valid\tproject\tproject/plugins"),
        "{}",
        stdout(&list)
    );
    assert!(
        stdout(&list).contains("trust=unsigned"),
        "{}",
        stdout(&list)
    );
    assert!(
        stdout(&list).contains("signature=unsigned"),
        "{}",
        stdout(&list)
    );
    assert!(stdout(&list).contains("isolation="), "{}", stdout(&list));
    assert!(stderr(&list).is_empty(), "{}", stderr(&list));

    let show = run(&[
        "plugins",
        "show",
        "valid",
        "--root",
        &root_arg,
        "--surface",
        "tui",
    ])?;
    assert_eq!(code(&show)?, 0, "{}", stderr(&show));
    assert!(
        stdout(&show).contains("capabilities: command:register, hook:observe, ui:pane, ui:keys"),
        "{}",
        stdout(&show)
    );

    let schema = run(&["plugins", "schema"])?;
    assert_eq!(code(&schema)?, 0, "{}", stderr(&schema));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&schema))?;
    assert_eq!(parsed["manifest_current"], 2);
    assert_eq!(
        parsed["runtime_capabilities"].as_array().map(Vec::len),
        Some(6)
    );

    std::fs::remove_dir_all(root.join(".automata/plugins/bad"))?;
    let clean = run(&["plugins", "validate", "--root", &root_arg])?;
    assert_eq!(code(&clean)?, 0, "{}", stdout(&clean));
    assert!(
        stdout(&clean).contains("1 ok, 0 shadowed, 0 refused"),
        "{}",
        stdout(&clean)
    );
    Ok(())
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Result<(String, String), std::io::Error> {
    use std::io::Read as _;
    use std::time::Duration;

    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut data = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof before headers",
            ));
        }
        data.extend_from_slice(&chunk[..read]);
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while data.len() < header_end + length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8_lossy(&data[header_end..]).into_owned();
    let target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned();
    Ok((target, body))
}

type OAuthRequests = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;
type FakeOAuthServer = (
    u16,
    OAuthRequests,
    std::thread::JoinHandle<Result<(), String>>,
);

fn start_fake_oauth_server() -> Result<FakeOAuthServer, Box<dyn std::error::Error>> {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let server = TcpListener::bind("127.0.0.1:0")?;
    let port = server.local_addr()?.port();
    let requests: OAuthRequests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server_thread = std::thread::spawn(move || -> Result<(), String> {
        for _ in 0..3 {
            let (mut stream, _) = server.accept().map_err(|error| error.to_string())?;
            let (target, body) =
                read_http_request(&mut stream).map_err(|error| error.to_string())?;
            recorded
                .lock()
                .map_err(|_| "requests lock poisoned".to_owned())?
                .push((target.clone(), body.clone()));
            let response_body = if target == "/token"
                && body.contains("grant_type=authorization_code")
            {
                r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600,"token_type":"Bearer","scope":"openid"}"#
            } else if target == "/token" && body.contains("grant_type=refresh_token") {
                r#"{"access_token":"access-2","refresh_token":"refresh-2","expires_in":3600,"token_type":"Bearer"}"#
            } else if target == "/revoke" {
                "{}"
            } else {
                return Err(format!("unexpected OAuth request {target}: {body}"));
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream
                .write_all(response.as_bytes())
                .map_err(|error| error.to_string())?;
            stream.flush().map_err(|error| error.to_string())?;
        }
        Ok(())
    });
    Ok((port, requests, server_thread))
}

fn oauth_login_args(port: u16) -> Vec<String> {
    vec![
        "auth".to_owned(),
        "login".to_owned(),
        "demo".to_owned(),
        "--client-id".to_owned(),
        "client-1".to_owned(),
        "--authorize-url".to_owned(),
        format!("http://127.0.0.1:{port}/authorize"),
        "--token-url".to_owned(),
        format!("http://127.0.0.1:{port}/token"),
        "--revoke-url".to_owned(),
        format!("http://127.0.0.1:{port}/revoke"),
        "--redirect-uri".to_owned(),
        "http://127.0.0.1:0/callback".to_owned(),
        "--scope".to_owned(),
        "openid".to_owned(),
        "--scope".to_owned(),
        "offline_access".to_owned(),
    ]
}

fn start_oauth_login(
    home: &Path,
    args: &[String],
) -> Result<(std::process::Child, Vec<String>, String), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader};

    let mut child = Command::new(BIN)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("child stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    let mut auth_url = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        lines.push(line.clone());
        if line.trim_start().starts_with("http://") {
            line.trim().clone_into(&mut auth_url);
            break;
        }
    }
    Ok((child, lines, auth_url))
}

fn complete_oauth_callback(
    auth_url: &str,
) -> Result<std::collections::BTreeMap<String, String>, Box<dyn std::error::Error>> {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    assert!(auth_url.contains("code_challenge="), "{auth_url}");
    assert!(
        auth_url.contains("code_challenge_method=S256"),
        "{auth_url}"
    );
    let query = auth_url.split_once('?').ok_or("authorization query")?.1;
    let mut params = std::collections::BTreeMap::new();
    for pair in query.split('&') {
        if let Some((name, value)) = pair.split_once('=') {
            params.insert(
                automata_secrets::oauth::percent_decode(name)?,
                automata_secrets::oauth::percent_decode(value)?,
            );
        }
    }
    let redirect_uri = params.get("redirect_uri").ok_or("redirect_uri")?;
    let state = params.get("state").ok_or("state")?;
    params.get("code_challenge").ok_or("challenge")?;
    let authority = redirect_uri
        .strip_prefix("http://")
        .ok_or("loopback redirect")?
        .split('/')
        .next()
        .ok_or("redirect authority")?;
    let mut callback = TcpStream::connect(authority)?;
    write!(
        callback,
        "GET /callback?code=code-123&state={state} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )?;
    callback.flush()?;
    let mut callback_reply = String::new();
    callback.read_to_string(&mut callback_reply)?;
    assert!(
        callback_reply.starts_with("HTTP/1.1 200"),
        "{callback_reply}"
    );
    Ok(params)
}

fn assert_login_completed(
    child: std::process::Child,
    lines: &[String],
    home: &Path,
    requests: &OAuthRequests,
    params: &std::collections::BTreeMap<String, String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let printed = lines.join("");
    assert!(output.status.success(), "login failed: {stderr}");
    assert!(!printed.contains("access-1") && !printed.contains("refresh-1"));
    assert!(!stderr.contains("access-1") && !stderr.contains("refresh-1"));
    let requests_snapshot = requests.lock().map_err(|_| "requests lock")?.clone();
    let (_, login_form) = &requests_snapshot[0];
    let verifier = login_form
        .split('&')
        .find_map(|pair| pair.strip_prefix("code_verifier="))
        .ok_or("code_verifier")?;
    let challenge = params.get("code_challenge").ok_or("challenge")?;
    assert_eq!(
        automata_secrets::oauth::pkce_challenge(verifier),
        challenge.to_owned()
    );
    assert!(login_form.contains("code=code-123"), "{login_form}");

    let credentials = std::fs::read_to_string(home.join(".automata/credentials.toml"))?;
    assert!(credentials.contains("access-1"), "{credentials}");
    let metadata = std::fs::read_to_string(home.join(".automata/oauth-tokens.toml"))?;
    assert!(metadata.contains("refresh-1"), "{metadata}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(home.join(".automata/oauth-tokens.toml"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    Ok(())
}

fn assert_refresh_and_logout(home: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let refresh = Command::new(BIN)
        .args(["auth", "refresh", "demo"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .output()?;
    assert!(
        refresh.status.success(),
        "refresh failed: {}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    assert!(!String::from_utf8_lossy(&refresh.stdout).contains("access-2"));
    let credentials = std::fs::read_to_string(home.join(".automata/credentials.toml"))?;
    assert!(credentials.contains("access-2"), "{credentials}");
    let metadata = std::fs::read_to_string(home.join(".automata/oauth-tokens.toml"))?;
    assert!(metadata.contains("refresh-2"), "{metadata}");

    let logout = Command::new(BIN)
        .args(["auth", "logout", "demo"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .output()?;
    assert!(
        logout.status.success(),
        "logout failed: {}",
        String::from_utf8_lossy(&logout.stderr)
    );
    let credentials = std::fs::read_to_string(home.join(".automata/credentials.toml"))?;
    assert!(!credentials.contains("access-2"), "{credentials}");
    let metadata = std::fs::read_to_string(home.join(".automata/oauth-tokens.toml"))?;
    assert!(!metadata.contains("refresh-2"), "{metadata}");
    Ok(())
}

#[test]
fn auth_login_refresh_logout_with_pkce_fake_server() -> Result<(), Box<dyn std::error::Error>> {
    let (port, requests, server_thread) = start_fake_oauth_server()?;
    let dir = TempDir::new("auth-oauth")?;
    let home = dir.path();
    std::fs::create_dir_all(home.join(".automata"))?;
    let args = oauth_login_args(port);
    let (child, lines, auth_url) = start_oauth_login(home, &args)?;
    let params = complete_oauth_callback(&auth_url)?;
    assert_login_completed(child, &lines, home, &requests, &params)?;
    assert_refresh_and_logout(home)?;
    server_thread
        .join()
        .map_err(|_| "OAuth server thread panicked")?
        .map_err(|error| format!("OAuth server failed: {error}"))?;
    let requests_snapshot = requests.lock().map_err(|_| "requests lock")?.clone();
    assert_eq!(requests_snapshot.len(), 3);
    assert!(requests_snapshot[1].1.contains("grant_type=refresh_token"));
    assert!(requests_snapshot[1].1.contains("refresh_token=refresh-1"));
    assert_eq!(requests_snapshot[2].0, "/revoke");
    assert!(requests_snapshot[2].1.contains("token=refresh-2"));
    Ok(())
}
