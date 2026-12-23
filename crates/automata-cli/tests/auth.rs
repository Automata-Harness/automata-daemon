//! `automata auth set`, `remove` and `list` through the binary the operator runs.
//!
//! The canary here is planted through `auth set` and then chased through every
//! output of `set`, `list` and `remove`, including the error for a file that
//! does not parse. A test that asserted only "the command exited 0" would pass
//! if the value went straight to stdout, so every assertion about an output is
//! also an assertion that the canary is absent from it.
//!
//! The argv test is the item's sharpest claim: `automata auth set groq --key ...`
//! must exit 2 and say why. It must not echo the argument either, because the
//! argument is the secret.
//!
//! The terminal branch that turns echo off before reading is unexercised:
//! every test here pipes standard input, and a pty would need a terminal
//! dependency this crate does not declare. That stays a stated gap rather than
//! a test that proves nothing.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// A value shaped like a credential and unique enough that a false positive is
/// impossible. It is a fixture: it authenticates nothing.
const CANARY: &str = "sk-canary-9f3c2b7d4e51a608";

/// A command for the binary, with the configuration pointed at `config_home`.
///
/// `HOME` decides where `~/.automata/credentials.toml` lives, so pointing it at
/// the scratch directory keeps a machine's real credentials unread.
fn command(args: &[&str], config_home: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home);
    command
}

/// A command for the binary with no configuration home at all.
///
/// Both variables that could name the store are removed from the child's
/// environment, and the child runs in `cwd`: the state in which the store has
/// no absolute path.
fn command_without_a_home(args: &[&str], cwd: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("AUTOMATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("HOME")
        .current_dir(cwd);
    command
}

/// Run the binary with no standard input.
fn run(config_home: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(command(args, config_home).stdin(Stdio::null()).output()?)
}

/// Run the binary with `body` on standard input.
fn run_with_stdin(
    config_home: &Path,
    args: &[&str],
    body: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = command(args, config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    match child.stdin.as_mut() {
        Some(stdin) => stdin.write_all(body.as_bytes())?,
        None => return Err("the child has no stdin".into()),
    }
    drop(child.stdin.take());
    Ok(child.wait_with_output()?)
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

/// The path `auth` writes under the scratch configuration home.
fn credentials_path(config_home: &Path) -> PathBuf {
    config_home.join(".automata").join("credentials.toml")
}

/// Write a credentials file at the documented path and mode.
fn write_credentials(
    config_home: &Path,
    body: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = credentials_path(config_home);
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    std::fs::write(&path, body)?;
    set_mode(&path, 0o600)?;
    Ok(path)
}

/// Set a file's mode; a no-op where the platform has none.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Set a file's mode; a no-op where the platform has none.
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}

/// The permission bits of a file.
#[cfg(unix)]
fn mode(path: &Path) -> Result<u32, Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

#[test]
fn auth_set_reads_stdin_and_no_output_carries_the_value() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("auth-set-canary")?;
    let path = credentials_path(&config_home);

    let set = run_with_stdin(
        &config_home,
        &["auth", "set", "groq"],
        &format!("{CANARY}\n"),
    )?;
    assert_eq!(code(&set)?, 0, "{}", stderr(&set));
    let printed = stdout(&set);
    assert!(
        printed.contains("groq"),
        "the summary lost the provider: {printed}"
    );
    assert!(
        printed.contains("a608"),
        "the summary lost the last four characters: {printed}"
    );
    assert!(
        printed.contains("credentials.toml"),
        "the summary lost the source: {printed}"
    );
    // The set summary is the same `CredentialSummary` list prints, and it has
    // no field that could hold the value.
    assert!(
        !printed.contains(CANARY),
        "set printed the value: {printed}"
    );
    assert!(
        !stderr(&set).contains(CANARY),
        "set leaked the value on stderr"
    );

    // The file the CLI actually wrote, not a fixture.
    assert!(path.is_file(), "the CLI did not write the credentials file");
    let stored = std::fs::read_to_string(&path)?;
    assert!(stored.contains(CANARY), "the value did not reach the store");
    #[cfg(unix)]
    assert_eq!(
        mode(&path)?,
        0o600,
        "the CLI wrote a file whose mode grants more than 0600"
    );

    let list = run(&config_home, &["auth", "list"])?;
    assert_eq!(code(&list)?, 0, "{}", stderr(&list));
    assert!(
        !stderr(&list).contains(CANARY),
        "list leaked the value on stderr"
    );
    let listed = stdout(&list);
    assert!(
        listed.contains("groq"),
        "the list lost the provider: {listed}"
    );
    assert!(listed.contains("a608"), "the list lost the tail: {listed}");
    assert!(!listed.contains(CANARY), "list printed the value: {listed}");

    let remove = run(&config_home, &["auth", "remove", "groq"])?;
    assert_eq!(code(&remove)?, 0, "{}", stderr(&remove));
    assert!(
        !stdout(&remove).contains(CANARY),
        "remove printed the value"
    );
    assert!(
        !stderr(&remove).contains(CANARY),
        "remove leaked the value on stderr"
    );
    let after = std::fs::read_to_string(&path)?;
    assert!(
        !after.contains(CANARY),
        "remove left the value in the credentials file"
    );
    Ok(())
}

#[test]
fn auth_set_refuses_a_key_in_argv_by_name() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-argv")?;
    let output = run(&config_home, &["auth", "set", "groq", "--key", CANARY])?;
    assert_eq!(
        code(&output)?,
        2,
        "a value in argv must exit 2, not accept the value"
    );
    let text = stderr(&output);
    assert!(
        text.contains("--key"),
        "the refusal must name --key: {text}"
    );
    assert!(
        text.contains("/proc"),
        "the refusal must say where argv is visible: {text}"
    );
    assert!(
        text.contains("world-readable"),
        "the refusal must say argv is world-readable: {text}"
    );
    assert!(
        text.contains("every process list"),
        "the refusal must say which process list: {text}"
    );
    assert!(
        text.contains("shell history"),
        "the refusal must name the shell history: {text}"
    );
    assert!(
        !text.contains(CANARY),
        "the refusal echoed the value it refused"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the refusal echoed the value on stdout"
    );
    assert!(
        !config_home.join(".automata").exists(),
        "a refused set must write nothing"
    );
    Ok(())
}

#[test]
fn auth_set_refuses_the_equals_form_of_key() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-argv-equals")?;
    let output = run(
        &config_home,
        &["auth", "set", "groq", &format!("--key={CANARY}")],
    )?;
    assert_eq!(code(&output)?, 2);
    assert!(stderr(&output).contains("--key"));
    assert!(
        !stderr(&output).contains(CANARY),
        "the refusal echoed the value it refused"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the refusal echoed the value on stdout"
    );
    assert!(
        !config_home.join(".automata").exists(),
        "a refused set must write nothing"
    );
    Ok(())
}

#[test]
fn auth_set_refuses_a_bare_value_without_echoing_it() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-argv-bare")?;
    let output = run(&config_home, &["auth", "set", "groq", CANARY])?;
    assert_eq!(code(&output)?, 2);
    assert!(
        !stderr(&output).contains(CANARY),
        "the refusal echoed the value it refused"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the refusal echoed the value on stdout"
    );
    assert!(
        !config_home.join(".automata").exists(),
        "a refused set must write nothing"
    );
    Ok(())
}

#[test]
fn auth_set_reads_a_pipe_to_its_first_line() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-first-line")?;
    let path = credentials_path(&config_home);
    let body = format!("{CANARY}\nthis second line is not a credential\n");
    let output = run_with_stdin(&config_home, &["auth", "set", "groq"], &body)?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        !stdout(&output).contains(CANARY),
        "set printed the value it read from the pipe"
    );
    assert!(
        !stderr(&output).contains(CANARY),
        "set leaked the value it read from the pipe on stderr"
    );

    let stored = std::fs::read_to_string(&path)?;
    assert!(
        stored.contains(CANARY),
        "the first line did not reach the store"
    );
    assert!(
        !stored.contains("second line"),
        "the pipe was read past its first line ending: {stored}"
    );
    Ok(())
}

#[test]
fn auth_set_from_env_names_the_variable_and_not_the_value() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("auth-from-env")?;
    let path = credentials_path(&config_home);
    let output = command(
        &[
            "auth",
            "set",
            "groq",
            "--from-env",
            "AUTOMATA_TEST_GROQ_KEY",
        ],
        &config_home,
    )
    .env("AUTOMATA_TEST_GROQ_KEY", CANARY)
    .stdin(Stdio::null())
    .output()?;

    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let printed = stdout(&output);
    assert!(
        printed.contains("AUTOMATA_TEST_GROQ_KEY"),
        "the output must name the variable: {printed}"
    );
    assert!(
        !printed.contains(CANARY),
        "the output printed the variable's value"
    );
    assert!(
        !stderr(&output).contains(CANARY),
        "stderr leaked the variable's value"
    );

    let stored = std::fs::read_to_string(&path)?;
    assert!(stored.contains(CANARY), "the value did not reach the store");
    Ok(())
}

#[test]
fn auth_set_from_env_refuses_a_missing_variable_by_name() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("auth-from-env-missing")?;
    let output = command(
        &[
            "auth",
            "set",
            "groq",
            "--from-env",
            "AUTOMATA_TEST_MISSING_KEY",
        ],
        &config_home,
    )
    .env_remove("AUTOMATA_TEST_MISSING_KEY")
    .stdin(Stdio::null())
    .output()?;

    assert_eq!(code(&output)?, 2);
    let text = stderr(&output);
    assert!(
        text.contains("AUTOMATA_TEST_MISSING_KEY"),
        "the refusal must name the variable: {text}"
    );
    assert!(
        !text.contains(CANARY),
        "the refusal printed the variable's value"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the refusal printed a value on stdout"
    );
    assert!(
        !config_home.join(".automata").exists(),
        "a refused set must write nothing"
    );
    Ok(())
}

#[test]
fn auth_remove_reports_whether_anything_was_there() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-remove")?;

    // No file at all: nothing to remove, so 1 rather than 0.
    let absent = run(&config_home, &["auth", "remove", "groq"])?;
    assert_eq!(
        code(&absent)?,
        1,
        "a provider with no entry must exit 1: {}",
        stdout(&absent)
    );
    assert!(
        !stdout(&absent).contains(CANARY) && !stderr(&absent).contains(CANARY),
        "remove printed a value for a store that holds none"
    );

    let set = run_with_stdin(
        &config_home,
        &["auth", "set", "groq"],
        &format!("{CANARY}\n"),
    )?;
    assert_eq!(code(&set)?, 0, "{}", stderr(&set));
    assert!(
        !stdout(&set).contains(CANARY) && !stderr(&set).contains(CANARY),
        "set printed the value it stored"
    );

    let removed = run(&config_home, &["auth", "remove", "groq"])?;
    assert_eq!(code(&removed)?, 0, "{}", stderr(&removed));
    assert!(
        stdout(&removed).contains("removed groq"),
        "the output must say what was removed: {}",
        stdout(&removed)
    );
    assert!(
        !stdout(&removed).contains(CANARY),
        "remove printed the value it removed"
    );
    assert!(
        !stderr(&removed).contains(CANARY),
        "remove leaked the value on stderr"
    );

    let again = run(&config_home, &["auth", "remove", "groq"])?;
    assert_eq!(code(&again)?, 1, "the second removal has nothing to remove");
    assert!(
        !stdout(&again).contains(CANARY) && !stderr(&again).contains(CANARY),
        "the second remove printed a value"
    );
    Ok(())
}

#[test]
fn auth_remove_refuses_an_unreadable_store() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-remove-mode")?;
    let path = write_credentials(&config_home, &format!("groq = \"{CANARY}\"\n"))?;
    set_mode(&path, 0o644)?;

    let output = run(&config_home, &["auth", "remove", "groq"])?;
    assert_eq!(code(&output)?, 2, "a store that cannot be read must exit 2");
    let text = stderr(&output);
    assert!(
        text.contains("0600"),
        "the refusal must say the required mode: {text}"
    );
    assert!(
        !text.contains(CANARY),
        "the refusal leaked the value it refused to touch"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the refusal leaked the value on stdout"
    );
    // Refused rather than read: the entry is still there, because rewriting a
    // file whose mode is wrong would launder the wrong mode into a new one.
    let stored = std::fs::read_to_string(&path)?;
    assert!(
        stored.contains(CANARY),
        "a refused remove must not change the file"
    );
    Ok(())
}

#[test]
fn auth_list_refuses_a_malformed_file_without_echoing_it() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("auth-malformed")?;
    write_credentials(
        &config_home,
        &format!("groq = \"{CANARY}\"\ngarbage {CANARY}\n"),
    )?;

    let output = run(&config_home, &["auth", "list"])?;
    assert_eq!(code(&output)?, 2, "a store that does not parse must exit 2");
    let text = stderr(&output);
    assert!(
        text.contains("malformed"),
        "the refusal must say the file is malformed: {text}"
    );
    assert!(
        text.contains(":2"),
        "the refusal must name the line that failed: {text}"
    );
    assert!(
        !text.contains(CANARY),
        "the parse refusal echoed the content it refused"
    );
    assert!(
        !stdout(&output).contains(CANARY),
        "the parse refusal echoed the content on stdout"
    );
    Ok(())
}

#[test]
fn auth_set_writes_nothing_when_no_variable_names_the_store()
-> Result<(), Box<dyn std::error::Error>> {
    let cwd = TempDir::new("auth-no-home")?;
    let mut child = command_without_a_home(&["auth", "set", "groq"], &cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    match child.stdin.as_mut() {
        Some(stdin) => {
            if let Err(error) = stdin.write_all(format!("{CANARY}\n").as_bytes()) {
                // The refusal is decided before stdin is read, so the child
                // can exit between the spawn and this write. A closed pipe is
                // the expected form of that race, not a failure.
                if error.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(error.into());
                }
            }
        }
        None => return Err("the child has no stdin".into()),
    }
    drop(child.stdin.take());
    let output = child.wait_with_output()?;

    assert_eq!(
        code(&output)?,
        2,
        "a store with no absolute path must exit 2, not write one"
    );
    let text = stderr(&output);
    assert!(
        text.contains("AUTOMATA_HOME"),
        "the refusal must name AUTOMATA_HOME: {text}"
    );
    assert!(text.contains("HOME"), "the refusal must name HOME: {text}");
    assert!(
        !text.contains(CANARY) && !stdout(&output).contains(CANARY),
        "the refusal printed the value"
    );
    assert!(
        !cwd.join("credentials.toml").exists(),
        "the credential was written into the working directory"
    );
    assert!(
        !cwd.join(".automata").exists(),
        "the store directory was created in the working directory"
    );
    assert!(
        std::fs::read_dir(cwd.path())?.next().is_none(),
        "the refused set left something in the working directory"
    );
    Ok(())
}

#[test]
fn auth_remove_leaves_the_working_directory_alone_without_a_home()
-> Result<(), Box<dyn std::error::Error>> {
    let cwd = TempDir::new("auth-remove-no-home")?;
    // A store in the working directory is exactly what must not be touched.
    let planted = cwd.join("credentials.toml");
    std::fs::write(&planted, format!("groq = \"{CANARY}\"\n"))?;
    set_mode(&planted, 0o600)?;
    let before = std::fs::read(&planted)?;

    let output = command_without_a_home(&["auth", "remove", "groq"], &cwd)
        .stdin(Stdio::null())
        .output()?;

    assert_eq!(
        code(&output)?,
        2,
        "a store with no absolute path must exit 2"
    );
    let text = stderr(&output);
    assert!(
        text.contains("AUTOMATA_HOME") && text.contains("HOME"),
        "the refusal must name both variables: {text}"
    );
    assert!(
        !text.contains(CANARY) && !stdout(&output).contains(CANARY),
        "the refusal printed the value"
    );
    assert!(
        std::fs::read(&planted)? == before,
        "a refused remove rewrote the working directory's credentials file"
    );
    Ok(())
}

#[test]
fn auth_set_refuses_a_provider_name_the_file_cannot_parse() -> Result<(), Box<dyn std::error::Error>>
{
    let config_home = TempDir::new("auth-bad-provider")?;
    // No stdin is connected: the name is refused at parse time, before the
    // command reads a value, so there is nothing to feed it.
    let output = run(&config_home, &["auth", "set", "bad name"])?;

    assert_eq!(
        code(&output)?,
        2,
        "a name the file cannot read back must exit 2"
    );
    let text = stderr(&output);
    assert!(
        text.contains("letters, digits"),
        "the refusal must state the grammar: {text}"
    );
    assert!(
        !text.contains(CANARY) && !stdout(&output).contains(CANARY),
        "the refusal printed a value"
    );
    assert!(
        !config_home.join(".automata").exists(),
        "a refused set must write nothing"
    );
    Ok(())
}
