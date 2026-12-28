//! `automata replay` and `automata auth list`, against a real store and a real file.
//!
//! Both verbs were named by earlier items (F0.5 and F0.11) as evidence they
//! could not run, because `automata-cli` was a stub. These tests are the contract
//! that replaces the stub: exit codes for each outcome, and a planted canary
//! that proves no secret reaches the output.
//!
//! # Why the replay fixture is an empty log
//!
//! Building a log with events needs `automata-events`, which `crates/automata-cli` does
//! not declare and which a test cannot add without editing a census-owned
//! manifest. `automata_store::Store::open` creates the schema, so the test can still
//! exercise the whole path - resolve the session directory, open the log, fold
//! it twice, compare the fingerprints, print them, exit 0 - over a log that
//! holds no events. The non-empty fold is `automata-store`'s own property
//! (`replay_is_deterministic`), and the divergent branch is a unit test in
//! `src/replay.rs`, because a projection that folds one log two ways cannot be
//! manufactured from outside the crate.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use automata_core::WORKSPACE_MARKER;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// A value planted in a credentials file. It must never appear in any output.
const CANARY: &str = "sk-live-CANARY-0123456789abcdef";

/// Run the binary with a scratch configuration home.
fn run_in(config_home: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .output()?)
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

/// Write a credentials file at the documented path, with the documented mode.
fn write_credentials(
    config_home: &Path,
    body: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = config_home.join(".automata");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("credentials.toml");
    std::fs::write(&path, body)?;
    set_mode(&path, 0o600)?;
    Ok(path)
}

/// Set a file's mode, which is a unix concept.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Setting a mode is a no-op where the platform has none.
#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
}

/// A workspace holding one session log, created empty by the store itself.
fn workspace_with_session(
    name: &str,
    session: &str,
) -> Result<(TempDir, PathBuf), Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;

    let directory = root.join(WORKSPACE_MARKER).join("sessions").join(session);
    std::fs::create_dir_all(&directory)?;
    // Opening the store applies the schema, so the file this leaves behind is a
    // real log that a real `Store::open` in the child process can read.
    let store = automata_store::Store::open(directory.join("events.sqlite"))?;
    drop(store);
    Ok((root, config_home))
}

#[test]
fn replay_reports_an_identical_log() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_session("replay-ok", "fixture")?;
    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "fixture",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;

    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("fixture"), "{text}");
    assert!(text.contains("identical"), "{text}");

    // Both fingerprints are printed, and they agree.
    let fingerprints: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            line.strip_prefix("replay 1  ")
                .or_else(|| line.strip_prefix("replay 2  "))
        })
        .collect();
    assert_eq!(
        fingerprints.len(),
        2,
        "both replays must be printed:\n{text}"
    );
    assert_eq!(
        fingerprints[0], fingerprints[1],
        "the two replays printed different fingerprints:\n{text}"
    );
    assert!(
        fingerprints[0].chars().all(|c| c.is_ascii_hexdigit()),
        "a fingerprint is sixteen hex digits: {text}"
    );
    Ok(())
}

#[test]
fn replay_without_the_flag_still_replays() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_session("replay-plain", "fixture")?;
    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "fixture",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fingerprint"),
        "{}",
        stdout(&output)
    );
    Ok(())
}

#[test]
fn replay_refuses_an_unknown_session() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_session("replay-unknown", "fixture")?;
    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "no-such-session",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("no session"), "{text}");
    assert!(text.contains("no-such-session"), "{text}");
    Ok(())
}

#[test]
fn replay_refuses_an_unknown_canonical_session() -> Result<(), Box<dyn std::error::Error>> {
    // Canonicalization must not weaken the refusal: an identifier that names
    // no log is still a session that does not exist, with the same message.
    let (root, config_home) = workspace_with_session("replay-unknown-id", "fixture")?;
    let unknown = "sess_0000000000000000000000000b";
    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            unknown,
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("no session"), "{text}");
    assert!(text.contains(unknown), "{text}");
    Ok(())
}

#[test]
fn replay_an_identifier_alias_reads_the_canonical_log() -> Result<(), Box<dyn std::error::Error>> {
    // The daemon spells its directory with `SessionId::to_string`; an id
    // copied out of a log in uppercase is the same session, not a second one.
    // A replay that joined the raw argument looked for `SESS_...` under the
    // marker's sessions directory, and refused a log that exists under the
    // canonical name.
    let session = automata_core::SessionId::parse("sess_0000000000000000000000000a")?;
    let canonical = session.to_string();
    let aliased = canonical.to_uppercase();
    assert_ne!(aliased, canonical, "the alias spelling must differ");
    assert_eq!(
        automata_core::SessionId::parse(&aliased)?,
        session,
        "the alias must parse to the same identifier"
    );

    let (root, config_home) = workspace_with_session("replay-alias", &canonical)?;
    let replay = |name: &str| {
        run_in(
            &config_home,
            &[
                "replay",
                "--session",
                name,
                "--assert-identical",
                "--root",
                &root.to_string_lossy(),
            ],
        )
    };

    let aliased_output = replay(&aliased)?;
    assert_eq!(
        code(&aliased_output)?,
        0,
        "the alias must read the canonical log: {}",
        stderr(&aliased_output)
    );
    let canonical_output = replay(&canonical)?;
    assert_eq!(code(&canonical_output)?, 0, "{}", stderr(&canonical_output));
    assert_eq!(
        stdout(&aliased_output),
        stdout(&canonical_output),
        "both spellings must replay the one events.sqlite"
    );
    assert!(
        stdout(&aliased_output).contains(&canonical),
        "the report names the identifier it read: {}",
        stdout(&aliased_output)
    );
    assert!(
        !root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(&aliased)
            .exists(),
        "the alias must not name a second session directory"
    );
    Ok(())
}

#[test]
fn replay_refuses_a_session_name_that_is_a_path() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_session("replay-traverse", "fixture")?;
    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "../../etc",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    assert!(
        stderr(&output).contains("not a session id"),
        "{}",
        stderr(&output)
    );
    Ok(())
}

#[test]
fn replay_without_a_session_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("replay-bare")?;
    let output = run_in(&config_home, &["replay", "--assert-identical"])?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    assert!(stderr(&output).contains("--session"), "{}", stderr(&output));
    Ok(())
}

#[test]
fn replay_refuses_a_symlink_at_the_log() -> Result<(), Box<dyn std::error::Error>> {
    // The session directory is cell-writable, so the log's name can be a link
    // to an inode the host did not create. The decoy is a valid log, so the
    // old by-name open would have replayed it successfully.
    let (root, config_home) = workspace_with_session("replay-symlink", "fixture")?;
    let log = root
        .join(WORKSPACE_MARKER)
        .join("sessions")
        .join("fixture")
        .join("events.sqlite");
    let decoy = root.join("decoy.sqlite");
    seed_decoy(&decoy)?;
    let before = std::fs::read(&decoy)?;
    std::fs::remove_file(&log)?;
    std::os::unix::fs::symlink(&decoy, &log)?;

    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "fixture",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let text = stderr(&output);
    assert!(
        text.contains(&log.display().to_string()),
        "the refusal names the log: {text}"
    );
    assert!(
        text.contains("symlink"),
        "the refusal names the plant: {text}"
    );
    assert_eq!(
        std::fs::read(&decoy)?,
        before,
        "the decoy was written through"
    );
    Ok(())
}

#[test]
fn replay_refuses_a_hardlink_at_the_wal() -> Result<(), Box<dyn std::error::Error>> {
    // The main name is the host's own log; the plant is at the sibling SQLite
    // derives from it. A reader that verified only the log would follow this.
    let (root, config_home) = workspace_with_session("replay-hardlink-wal", "fixture")?;
    let directory = root.join(WORKSPACE_MARKER).join("sessions").join("fixture");
    let wal = directory.join("events.sqlite-wal");
    let decoy = root.join("decoy.sqlite");
    seed_decoy(&decoy)?;
    let before = std::fs::read(&decoy)?;
    std::fs::hard_link(&decoy, &wal)?;

    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "fixture",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let text = stderr(&output);
    assert!(
        text.contains(&wal.display().to_string()),
        "the refusal names the sibling: {text}"
    );
    assert_eq!(std::fs::read(&decoy)?, before, "the decoy was written");
    Ok(())
}

#[test]
fn replay_refuses_a_fifo_at_the_shm() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_session("replay-fifo-shm", "fixture")?;
    let directory = root.join(WORKSPACE_MARKER).join("sessions").join("fixture");
    let shm = directory.join("events.sqlite-shm");
    let status = Command::new("mkfifo").arg(&shm).status()?;
    assert!(status.success(), "mkfifo is coreutils");

    let output = run_in(
        &config_home,
        &[
            "replay",
            "--session",
            "fixture",
            "--assert-identical",
            "--root",
            &root.to_string_lossy(),
        ],
    )?;
    assert_eq!(code(&output)?, 2, "stdout: {}", stdout(&output));
    let text = stderr(&output);
    assert!(
        text.contains(&shm.display().to_string()),
        "the refusal names the sibling: {text}"
    );
    Ok(())
}

/// A valid log holding one session creation, for a probe to aim at.
fn seed_decoy(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use automata_events::{Actor, EventDraft, Payload, Timestamp};
    let mut store = automata_store::Store::open(path)?;
    let session = automata_core::SessionId::parse("sess_0000000000000000000000000a")?;
    let draft = EventDraft::new(
        Timestamp::from_millis(1_700_000_000_000),
        Actor::User,
        Payload::SessionCreated {
            session,
            title: String::from("the decoy"),
        },
    );
    store.append(&draft)?;
    Ok(())
}

#[test]
fn auth_list_is_empty_without_a_file() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-empty")?;
    let output = run_in(&config_home, &["auth", "list"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("no credentials"), "{text}");
    assert!(text.contains("credentials.toml"), "{text}");
    Ok(())
}

#[test]
fn auth_list_prints_the_tail_and_never_the_value() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-canary")?;
    write_credentials(
        &config_home,
        &format!("openai = \"{CANARY}\"\nanthropic = \"sk-ant-CANARY-99887766\"\n"),
    )?;

    let output = run_in(&config_home, &["auth", "list"])?;
    assert_eq!(code(&output)?, 0, "{}", stderr(&output));

    let text = stdout(&output);
    assert!(text.contains("openai"), "{text}");
    assert!(text.contains("anthropic"), "{text}");
    // The last four characters are the point of the command.
    assert!(text.contains("cdef"), "the tail is missing:\n{text}");
    // The value is not, in whole or in part.
    assert!(
        !text.contains("CANARY"),
        "the output leaked the value:\n{text}"
    );
    assert!(
        !text.contains("sk-live-0123456789"),
        "the output leaked the value:\n{text}"
    );
    assert!(
        !stderr(&output).contains("CANARY"),
        "stderr leaked the value"
    );
    Ok(())
}

#[test]
fn auth_list_refuses_a_world_readable_file() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-mode")?;
    let path = write_credentials(&config_home, &format!("openai = \"{CANARY}\"\n"))?;
    set_mode(&path, 0o644)?;

    let output = run_in(&config_home, &["auth", "list"])?;
    assert_eq!(
        code(&output)?,
        2,
        "a store that cannot be read must exit 2:\n{}",
        stdout(&output)
    );
    let text = stderr(&output);
    assert!(text.contains("cannot read"), "{text}");
    assert!(
        !text.contains("CANARY"),
        "the refusal leaked the value:\n{text}"
    );
    Ok(())
}

#[test]
fn a_bare_auth_exits_two() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-bare")?;
    let output = run_in(&config_home, &["auth"])?;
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
fn auth_set_without_a_provider_is_a_usage_error() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = TempDir::new("auth-set-usage")?;
    let output = run_in(&config_home, &["auth", "set"])?;
    assert_eq!(code(&output)?, 2, "{}", stdout(&output));
    let text = stderr(&output);
    assert!(text.contains("provider is required"), "{text}");
    assert!(
        !config_home.join(".automata").exists(),
        "nothing must be written"
    );
    Ok(())
}
