//! `automata addons`, exercised through the binary the crate installs.
//!
//! What is asserted is the exit code an operator sees and the text they read,
//! not a library call that might disagree with it. The four verbs the item names
//! each get a test, and each refusal gets one too: a verb that exited `0` while
//! doing nothing would manufacture evidence for a command that never ran, which
//! is the defect S5.1 was sent back for.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use automata_core::WORKSPACE_MARKER;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// Run `automata addons ...` against `root`, with the global configuration pointed
/// at a scratch home so a layer on this machine cannot change the answer.
fn run(root: &Path, home: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new(BIN);
    command
        .arg("addons")
        .args(args)
        .arg("--root")
        .arg(root)
        .env("XDG_CONFIG_HOME", home)
        .env("HOME", home);
    Ok(command.output()?)
}

/// The exit code, which a signal-terminated process does not have.
fn code(output: &Output) -> Result<i32, Box<dyn std::error::Error>> {
    output
        .status
        .code()
        .ok_or_else(|| "the command was killed by a signal".into())
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A workspace with an empty marker directory.
fn workspace(label: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let root = TempDir::new(label)?;
    fs::create_dir_all(root.path().join(WORKSPACE_MARKER))?;
    Ok(root)
}

/// A vendored addon offered for install.
fn offered(label: &str, capabilities: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let directory = TempDir::new(label)?;
    fs::write(
        directory.path().join("addon.toml"),
        format!(
            "id = \"triage\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"config\"\n\
             entry = \"settings.toml\"\ncapabilities = {capabilities}\n"
        ),
    )?;
    fs::write(
        directory.path().join("settings.toml"),
        b"[tool]\nbackend = \"x\"\n",
    )?;
    Ok(directory)
}

#[test]
fn a_fresh_workspace_lists_nothing_and_says_how_to_add_one()
-> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-empty")?;
    let home = TempDir::new("cli-addons-empty-home")?;
    let output = run(root.path(), home.path(), &["list"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("no addons installed"), "{text}");
    assert!(text.contains("addons install"), "{text}");
    Ok(())
}

#[test]
fn install_pins_an_addon_and_list_shows_it() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-install")?;
    let home = TempDir::new("cli-addons-install-home")?;
    let source = offered("cli-addons-offered", "[\"plan:read\"]")?;

    let output = run(
        root.path(),
        home.path(),
        &["install", &source.path().to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(stdout(&output).contains("triage"), "{}", stdout(&output));

    // The files are in the tree and the pin is in the registry file.
    assert!(
        root.path()
            .join(WORKSPACE_MARKER)
            .join("addons/triage/addon.toml")
            .is_file()
    );
    assert!(
        root.path()
            .join(WORKSPACE_MARKER)
            .join("addons/triage/settings.toml")
            .is_file()
    );
    let registry = fs::read_to_string(root.path().join(WORKSPACE_MARKER).join("addons.toml"))?;
    assert!(registry.contains("[addon.triage]"), "{registry}");
    assert!(registry.contains("digest = \"sha256:"), "{registry}");

    // `list --json` is one object per line, and the fields are the ones a
    // program branches on.
    let output = run(root.path(), home.path(), &["list", "--json"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let line = stdout(&output);
    assert!(line.contains("\"id\":\"triage\""), "{line}");
    assert!(line.contains("\"state\":\"enabled\""), "{line}");
    assert!(line.contains("\"kind\":\"config\""), "{line}");
    assert!(line.contains("\"order\":0"), "{line}");
    assert!(line.contains("sha256:"), "{line}");

    // The human table names the load order too.
    let output = run(root.path(), home.path(), &["list"])?;
    let text = stdout(&output);
    assert!(text.contains("order"), "{text}");
    assert!(text.contains("triage"), "{text}");
    Ok(())
}

#[test]
fn remove_unpins_and_deletes_the_files() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-remove")?;
    let home = TempDir::new("cli-addons-remove-home")?;
    let source = offered("cli-addons-remove-offered", "[]")?;
    let installed = run(
        root.path(),
        home.path(),
        &["install", &source.path().to_string_lossy()],
    )?;
    assert_eq!(code(&installed)?, 0, "{}", stderr(&installed));

    let output = run(root.path(), home.path(), &["remove", "triage"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("removed triage"),
        "{}",
        stdout(&output)
    );
    assert!(
        !root
            .path()
            .join(WORKSPACE_MARKER)
            .join("addons/triage")
            .exists()
    );

    let registry = fs::read_to_string(root.path().join(WORKSPACE_MARKER).join("addons.toml"))?;
    assert!(!registry.contains("[addon.triage]"), "{registry}");

    // Removing what is not there is a refusal, not a silent success.
    let output = run(root.path(), home.path(), &["remove", "triage"])?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    assert!(
        stderr(&output).contains("no installed addon"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn an_unknown_capability_fails_the_install() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-capability")?;
    let home = TempDir::new("cli-addons-capability-home")?;
    let source = offered(
        "cli-addons-capability-offered",
        "[\"plan:read\", \"net:fetch\"]",
    )?;

    let output = run(
        root.path(),
        home.path(),
        &["install", &source.path().to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("addon `triage`"), "{text}");
    assert!(text.contains("`net:fetch`"), "{text}");
    assert!(
        !root
            .path()
            .join(WORKSPACE_MARKER)
            .join("addons/triage")
            .exists(),
        "a refused install left its copy behind"
    );
    Ok(())
}

#[test]
fn doctor_names_an_addon_that_appeared_without_a_pin() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-doctor")?;
    let home = TempDir::new("cli-addons-doctor-home")?;
    let directory = root.path().join(WORKSPACE_MARKER).join("addons/triage");
    fs::create_dir_all(&directory)?;
    fs::write(
        directory.join("addon.toml"),
        "id = \"triage\"\nversion = \"0.1.0\"\napi = \"1.0\"\nkind = \"wasm\"\n\
         entry = \"component.wasm\"\n",
    )?;
    fs::write(directory.join("component.wasm"), b"bytes")?;

    let output = run(root.path(), home.path(), &["doctor"])?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("triage"), "{text}");
    assert!(text.contains("not pinned"), "{text}");

    // And the JSON form is one finding, so a program can branch on it.
    let output = run(root.path(), home.path(), &["doctor", "--json"])?;
    assert_eq!(code(&output)?, 1);
    assert!(
        stdout(&output).contains("\"status\":\"fail\""),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn doctor_is_clean_once_the_addon_is_installed() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-doctor-ok")?;
    let home = TempDir::new("cli-addons-doctor-ok-home")?;
    let source = offered("cli-addons-doctor-ok-offered", "[\"tool:register\"]")?;
    let installed = run(
        root.path(),
        home.path(),
        &["install", &source.path().to_string_lossy()],
    )?;
    assert_eq!(code(&installed)?, 0, "{}", stderr(&installed));

    let output = run(root.path(), home.path(), &["doctor"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with("ok"), "{text}");
    assert!(text.contains("triage 0.1.0 (enabled)"), "{text}");
    Ok(())
}

#[test]
fn a_usage_error_is_two_and_help_is_zero() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-usage")?;
    let home = TempDir::new("cli-addons-usage-home")?;

    for args in [&["install"][..], &["remove"][..], &["nope"][..], &[][..]] {
        let output = run(root.path(), home.path(), args)?;
        assert_eq!(code(&output)?, 2, "{args:?} gave {}", code(&output)?);
        assert!(
            stderr(&output).contains("usage: automata addons"),
            "{}",
            stderr(&output)
        );
    }

    let output = run(root.path(), home.path(), &["--help"])?;
    assert_eq!(code(&output)?, 0);
    let text = stdout(&output);
    for verb in ["install", "list", "remove", "doctor"] {
        assert!(
            text.contains(verb),
            "the usage text omits `{verb}`:\n{text}"
        );
    }
    Ok(())
}

#[test]
fn the_verb_is_wired_and_the_help_no_longer_calls_it_later()
-> Result<(), Box<dyn std::error::Error>> {
    let home = TempDir::new("cli-addons-help")?;
    let mut command = Command::new(BIN);
    command
        .arg("--help")
        .env("XDG_CONFIG_HOME", home.path())
        .env("HOME", home.path());
    let output = command.output()?;
    assert_eq!(code(&output)?, 0);
    let text = stdout(&output);
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("addons"))
        .unwrap_or_default();
    assert!(line.contains("install and inspect addons"), "{text}");
    assert!(
        !line.contains("not implemented"),
        "`addons` is still declared as a verb this build does not implement: {line}"
    );
    Ok(())
}

/// A path that is not a directory is a usage error and says what the verb takes.
#[test]
fn install_refuses_a_path_that_is_not_a_directory() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("cli-addons-notdir")?;
    let home = TempDir::new("cli-addons-notdir-home")?;
    let file = root.path().join("addon.toml");
    fs::write(&file, b"")?;
    let output = run(
        root.path(),
        home.path(),
        &["install", &file.to_string_lossy()],
    )?;
    assert_eq!(code(&output)?, 2);
    assert!(
        stderr(&output).contains("is not a directory"),
        "{}",
        stderr(&output)
    );
    Ok(())
}
