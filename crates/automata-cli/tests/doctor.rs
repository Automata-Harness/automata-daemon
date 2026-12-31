//! `automata doctor`, exercised through the binary it installs.
//!
//! The checks are asserted here rather than through a library call, because the
//! exit code is the contract: `doctor` is what an operator runs when something
//! is wrong, and a doctor that reports a problem while exiting 0 is a doctor
//! nobody can put in a script.
//!
//! Every workspace is built under `/tmp/opencode`, with `XDG_CONFIG_HOME` and
//! `HOME` pointed at it, so a global configuration layer or a real credential
//! on the machine running the tests cannot change a result. See [`common`] for
//! why that directory and not the process temporary directory, and for the
//! cleanup that raises. The one check that reads the host - free disk space -
//! is asserted through the rule that matters (the exit code is 1 exactly when a
//! check failed), never through a guess about how full the disk is.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use automata_core::WORKSPACE_MARKER;
use automata_testkit::executable;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// A stand-in for `automata-sandbox-exec` that echoes the profile it is given.
///
/// The real launcher's half of the contract - that `--explain` lists every
/// grant - is proved by `crates/automata-sandbox-exec/tests/confinement.rs`, which
/// runs the real binary. These tests are about doctor's half: it builds the
/// kernel profile, hands it to the launcher, and refuses a report that drops a
/// grant. A stub keeps them independent of whether `cargo test -p automata-cli`
/// happened to build the other package's binary, and the echoed argv is what
/// lets a test assert that every grant in the profile reached the launcher.
const LAUNCHER_STUB: &str = r#"#!/bin/sh
printf 'profile: stub\n'
printf 'landlock abi: 6\n'
printf 'network: off - a network namespace with no route\n'
printf 'rules:\n'
while [ $# -gt 0 ]; do
    case "$1" in
        --ro|--rx|--rw) printf '  %s %s\n' "${1#--}" "$2"; shift 2 ;;
        *) shift ;;
    esac
done
printf 'program: none (a report was asked for)\n'
printf 'nothing has been applied; this is the ruleset the profile would build\n'
"#;

/// Write an executable launcher stub and answer its path.
///
/// The stub is executed by the spawned `automata`, so it is installed through the
/// shared helper rather than written here: `automata` is the 224 MB binary and the
/// child between `fork` and `exec` is the widest window in this tree for the
/// write descriptor this process would otherwise still hold.
fn write_launcher_stub(path: &Path, body: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let directory = path.parent().ok_or_else(|| {
        format!(
            "the launcher stub {} has no parent directory",
            path.display()
        )
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("the launcher stub {} has no file name", path.display()))?;
    executable::install(directory, name, body)
}

/// The default stub, created once per config home.
fn stub_launcher(config_home: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = config_home.join("automata-sandbox-exec");
    if path.is_file() {
        Ok(path)
    } else {
        write_launcher_stub(&path, LAUNCHER_STUB)
    }
}

/// The `PATH` a spawned `automata` gets: the fixture's fake programs first, then
/// the host's.
///
/// The kernel check spawns `python3 -P -m automata_runtime`, so every full doctor
/// run needs an interpreter the test controls. `healthy_workspace` installs one
/// in `<config-home>/bin`; a test that wants the probe to fail overwrites it.
fn fixture_path(config_home: &Path) -> String {
    let bin = config_home.join("bin");
    let mut entries = Vec::new();
    if bin.is_dir() {
        entries.push(bin);
    }
    if let Some(inherited) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&inherited));
    }
    std::env::join_paths(entries).map_or_default(|path| path.to_string_lossy().into_owned())
}

/// Run the binary with a scratch configuration home and an explicit launcher.
fn run_with_launcher(
    config_home: &Path,
    args: &[&str],
    launcher: &Path,
) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .env("AUTOMATA_SANDBOX_EXEC", launcher)
        .env("PATH", fixture_path(config_home))
        // The kernel check reads this; an inherited value would point one test
        // at another checkout's runtime.
        .env_remove("AUTOMATA_PYTHON_PATH")
        .output()?)
}

/// Run the binary with a scratch configuration home.
///
/// The launcher is always named explicitly: the check runs `automata-sandbox-exec`,
/// and a test that depended on the sibling of `target/debug/automata` would pass or
/// fail according to which packages this cargo invocation built.
fn run_in(config_home: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let launcher = stub_launcher(config_home)?;
    run_with_launcher(config_home, args, &launcher)
}

/// Run the binary with a fake `df` first on `PATH`.
///
/// The disk check is the one finding that reads the host, so the thresholds are
/// driven from a stand-in rather than from how full the test machine happens to
/// be.
fn run_with_df(
    config_home: &Path,
    args: &[&str],
    df_dir: &Path,
) -> Result<Output, Box<dyn std::error::Error>> {
    let launcher = stub_launcher(config_home)?;
    let path = format!("{}:{}", df_dir.display(), fixture_path(config_home));
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .env("AUTOMATA_SANDBOX_EXEC", launcher)
        .env("PATH", path)
        .output()?)
}

/// Run the binary with `AUTOMATA_PYTHON_PATH` set, for the kernel refusal controls.
fn run_with_python_path(
    config_home: &Path,
    args: &[&str],
    runtime: &Path,
) -> Result<Output, Box<dyn std::error::Error>> {
    let launcher = stub_launcher(config_home)?;
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .env("AUTOMATA_SANDBOX_EXEC", launcher)
        .env("PATH", fixture_path(config_home))
        .env("AUTOMATA_PYTHON_PATH", runtime)
        .output()?)
}

/// Run the binary with exactly `path` as `PATH`.
///
/// The LSP and kernel checks both resolve programs on `PATH`, so a test that
/// wants to decide what exists installs its own directory and passes it here
/// instead of inheriting the machine's.
fn run_with_path(
    config_home: &Path,
    args: &[&str],
    path: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let launcher = stub_launcher(config_home)?;
    Ok(Command::new(BIN)
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("HOME", config_home)
        .env("AUTOMATA_SANDBOX_EXEC", launcher)
        .env("PATH", path)
        .env_remove("AUTOMATA_PYTHON_PATH")
        .output()?)
}

/// Install a `df` with `body` as its whole script.
fn fake_df_script(directory: &Path, body: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(directory)?;
    executable::install(directory, "df", body)?;
    Ok(())
}

/// Install a `df` that reports `available_kib` as the available column.
fn fake_df(directory: &Path, available_kib: u64) -> Result<(), Box<dyn std::error::Error>> {
    let body = format!(
        "#!/bin/sh\n         printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\\n'\n         printf '/dev/fake 1000000 900000 {available_kib} 10%% /\\n'\n"
    );
    fake_df_script(directory, &body)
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

/// The root of a workspace the checks should call healthy, plus its config
/// home, which is where the credentials file goes.
fn healthy_workspace(name: &str) -> Result<(TempDir, PathBuf), Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("vault"))?;
    std::fs::create_dir_all(root.join(".git"))?;
    // The sandbox check reads the runtime to state the writable residual, so a
    // healthy workspace keeps one where the checkout keeps it. The kernel check
    // deliberately ignores this directory - the daemon has no such fallback -
    // and is driven by the fake `python3` below instead.
    std::fs::create_dir_all(root.join("python").join("automata_runtime"))?;
    let bin = config_home.join("bin");
    std::fs::create_dir_all(&bin)?;
    executable::install(&bin, "python3", "#!/bin/sh\nexit 0\n")?;
    std::fs::write(
        root.join("python")
            .join("automata_runtime")
            .join("__main__.py"),
        "# the runtime the kernel check resolves\n",
    )?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("tools.toml"),
        "version = \"1.0\"\n\n[tools.backends]\nsearch = \"ripgrep\"\n",
    )?;
    Ok((root, config_home))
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

/// One parsed JSON doctor line.
struct Finding {
    check: String,
    status: String,
    detail: String,
}

/// The doctor findings in a `--json` report, in the order they were printed.
fn json_findings(text: &str) -> Result<Vec<Finding>, Box<dyn std::error::Error>> {
    let mut findings = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with("{\"check\":\"") || !line.ends_with('}') {
            return Err(format!("not a JSON object line: {line}").into());
        }
        let mut parts = line.split("\",\"");
        let check = parts
            .next()
            .ok_or("a line without a check")?
            .trim_start_matches("{\"check\":\"")
            .to_owned();
        let status = parts
            .next()
            .ok_or("a line without a status")?
            .trim_start_matches("status\":\"")
            .to_owned();
        let detail = parts
            .next()
            .ok_or("a line without a detail")?
            .trim_start_matches("detail\":\"")
            .trim_end_matches('}')
            .to_owned();
        findings.push(Finding {
            check,
            status,
            detail,
        });
    }
    Ok(findings)
}

/// The finding for one check.
fn finding<'a>(findings: &'a [Finding], check: &str) -> Result<&'a Finding, String> {
    findings
        .iter()
        .find(|finding| finding.check == check)
        .ok_or_else(|| format!("doctor omitted the `{check}` check"))
}

#[test]
fn doctor_reports_a_healthy_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("healthy")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    assert_healthy_checks(&findings)?;
    assert_healthy_capabilities(&findings)?;
    let failed = findings.iter().any(|finding| finding.status == "fail");
    assert_eq!(code(&output)?, i32::from(failed), "{text}");
    Ok(())
}

fn assert_healthy_checks(findings: &[Finding]) -> Result<(), Box<dyn std::error::Error>> {
    for expected in [
        "workspace",
        "config",
        "tools.toml",
        "git",
        "vault",
        "skills",
        "disk",
        "credentials",
        "tools.search",
        "tools.diff",
        "tools.ast",
        "tools.markdown",
        "tools.graph-layout",
        "sandbox",
        "lsp",
        "kernel",
    ] {
        finding(findings, expected)?;
    }

    for check in [
        "workspace",
        "config",
        "tools.toml",
        "git",
        "vault",
        "skills",
    ] {
        let finding = finding(findings, check)?;
        assert_eq!(
            finding.status, "ok",
            "`{check}` is not ok: {}",
            finding.detail
        );
    }

    // The credentials check must have run. No file in a fresh config home is a
    // warning, not a skip and not a pass.
    let credentials = finding(findings, "credentials")?;
    assert_eq!(credentials.status, "warn", "{}", credentials.detail);
    Ok(())
}

fn assert_healthy_capabilities(findings: &[Finding]) -> Result<(), Box<dyn std::error::Error>> {
    // Every capability check runs in this build, and every backend is declared
    // and unimplemented, so each one warns and names the stale catalogue that
    // still calls it missing. It must not name an item: every item that owned
    // these backends has closed, and a promise of work that will not come is
    // the false `ok` this check used to print. It must not be `fail` either:
    // updating the catalogue is not something the command's reader can do.
    for check in [
        "tools.search",
        "tools.diff",
        "tools.ast",
        "tools.markdown",
        "tools.graph-layout",
    ] {
        let finding = finding(findings, check)?;
        assert_ne!(
            finding.status, "skipped",
            "`{check}` can run in this build and must not be skipped: {}",
            finding.detail
        );
        assert_eq!(
            finding.status, "warn",
            "`{check}` is a warning, not a failure: {}",
            finding.detail
        );
        assert!(
            finding
                .detail
                .contains("crates/automata-tools/src/backend.rs"),
            "`{check}` must name the stale catalogue that fixes it: {}",
            finding.detail
        );
    }

    // The sandbox check runs: the profile is built and the launcher stub echoes
    // every grant back, so nothing is missing and nothing fails. The shared
    // fixture keeps the kernel runtime in the workspace, which is the
    // documented writable residual, so the status may be ok or warn - never
    // fail - and the detail must say what it verified either way.
    let sandbox = finding(findings, "sandbox")?;
    assert_ne!(sandbox.status, "fail", "{}", sandbox.detail);
    assert!(
        sandbox.detail.contains("grant(s) in force"),
        "the check must say what it verified: {}",
        sandbox.detail
    );

    // The LSP and kernel checks run, and neither may promise an item as the
    // thing that will make it work: both items have landed, so a detail that
    // names one is a false promise and a test that pins it is worse than none.
    let kernel = finding(findings, "kernel")?;
    assert_eq!(kernel.status, "ok", "{}", kernel.detail);
    assert!(
        kernel.detail.contains("automata_runtime"),
        "the kernel check must resolve the runtime package: {}",
        kernel.detail
    );
    let lsp = finding(findings, "lsp")?;
    assert_ne!(lsp.status, "skipped", "{}", lsp.detail);
    for check in ["lsp", "kernel"] {
        let detail = &finding(findings, check)?.detail;
        for closed in ["X7.7", "R2.1"] {
            assert!(
                !detail.contains(closed),
                "`{check}` names the closed item {closed}: {detail}"
            );
        }
        assert!(
            !detail.contains("does not declare"),
            "`{check}` must not deny a declared crate: {detail}"
        );
    }

    Ok(())
}

#[test]
fn every_warn_fail_and_skip_names_a_command_or_an_item() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("details")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    for finding in json_findings(&text)? {
        if finding.status == "ok" {
            continue;
        }
        // A detail answers "what do I do": a backticked command, a file, or an
        // item id. A detail that is only a crate name is a pointer.
        let actionable = finding.detail.contains('`')
            || finding.detail.contains(".toml")
            || !item_ids(&finding.detail).is_empty();
        assert!(
            actionable,
            "the `{}` detail names no command and no item: {}",
            finding.check, finding.detail
        );
    }
    Ok(())
}

/// The work-item ids a detail names: `R2.5`, `F0.9`, `X7.7`, `V4.1`.
///
/// A token is an id when its prefix is an all-uppercase word (letters and
/// digits) and its suffix is digits with an optional trailing letter. Paths and
/// versions do not match: `backend.rs` has a lowercase prefix, and `3.14` has
/// no uppercase prefix.
fn item_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for token in text.split(|c: char| {
        !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '/')
    }) {
        let Some((prefix, rest)) = token.split_once('.') else {
            continue;
        };
        if !prefix.starts_with(|c: char| c.is_ascii_uppercase())
            || !prefix
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            continue;
        }
        let number = rest.trim_end_matches(|c: char| c.is_ascii_lowercase());
        if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if rest.len() != number.len() + 1
            && !rest[number.len()..].chars().all(|c| c.is_ascii_lowercase())
        {
            continue;
        }
        ids.push(token.to_owned());
    }
    ids
}

/// Every item id a doctor detail names is still open.
///
/// `doctor` once promised "lands with R2.5 and R2.6" after both items had
/// closed, and the suite pinned the promise by asserting the string. A detail
/// that names a closed item is a fix that will never arrive, so the board file
/// is the authority: read `<marker>/todo/<id>.md` and refuse anything but `open`.
#[test]
fn every_item_a_doctor_detail_names_is_open() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("open-items")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let todo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(WORKSPACE_MARKER)
        .join("todo");

    for finding in json_findings(&text)? {
        for id in item_ids(&finding.detail) {
            let path = todo.join(format!("{id}.md"));
            let document = std::fs::read_to_string(&path).map_err(|error| {
                format!(
                    "the `{}` detail names `{id}`, but {} cannot be read: {error}",
                    finding.check,
                    path.display()
                )
            })?;
            let state = document
                .lines()
                .find_map(|line| line.strip_prefix("state:"))
                .map(str::trim);
            assert_eq!(
                state,
                Some("open"),
                "the `{}` detail names `{id}`, which is {state:?}, not open: {}",
                finding.check,
                finding.detail
            );
        }
    }
    Ok(())
}

#[test]
fn doctor_passes_the_credentials_check_on_a_private_file() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = healthy_workspace("credentials-ok")?;
    write_credentials(&config_home, "openai = \"sk-live-0123456789abcdef\"\n")?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let credentials = finding(&findings, "credentials")?;
    assert_eq!(
        credentials.status, "ok",
        "a 0600 credentials file must pass: {}",
        credentials.detail
    );
    // The credentials file is automata-secrets' file, not a settings document. If
    // the resolver reads it as config, its provider table is an unknown key and
    // doctor fails a tree whose credential is valid.
    let config = finding(&findings, "config")?;
    assert_eq!(
        config.status, "ok",
        "the credentials file was read as configuration: {}",
        config.detail
    );
    assert!(
        !text.contains("sk-live-0123456789"),
        "doctor printed a secret:\n{text}"
    );
    assert_eq!(
        code(&output)?,
        0,
        "a valid 0600 credentials file must not fail the tree:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_fails_the_credentials_check_on_a_readable_file() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = healthy_workspace("credentials-mode")?;
    let path = write_credentials(&config_home, "openai = \"sk-live-0123456789abcdef\"\n")?;
    set_mode(&path, 0o644)?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let credentials = finding(&findings, "credentials")?;
    assert_eq!(
        credentials.status, "fail",
        "a world-readable credentials file must fail: {}",
        credentials.detail
    );
    assert!(
        credentials.detail.contains("chmod 600"),
        "{}",
        credentials.detail
    );
    assert_eq!(code(&output)?, 1);
    Ok(())
}

#[test]
fn doctor_fails_outside_a_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("empty")?;
    let config_home = TempDir::new("empty-config")?;
    let output = run_in(&config_home, &["doctor", "--root", &root.to_string_lossy()])?;
    assert_eq!(code(&output)?, 1, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("workspace"), "{text}");
    assert!(text.contains("fail"), "{text}");
    assert!(
        text.contains("doctor: "),
        "the report needs a tally:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_fails_a_worktree_pointer_that_does_not_resolve() -> Result<(), Box<dyn std::error::Error>>
{
    let root = TempDir::new("dangling-worktree")?;
    let config_home = TempDir::new("dangling-worktree-config")?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("vault"))?;
    std::fs::write(
        root.join(".git"),
        "gitdir: /nonexistent/automata-cli-test/git/worktrees/gone\n",
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let findings = json_findings(&stdout(&output))?;
    let git = finding(&findings, "git")?;
    assert_eq!(git.status, "fail", "{}", git.detail);
    assert!(
        git.detail.contains("git worktree prune"),
        "the detail must name the fix: {}",
        git.detail
    );
    Ok(())
}

#[test]
fn doctor_json_has_one_object_per_line() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("json")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    assert!(!text.is_empty(), "the JSON mode printed nothing");
    for line in text.lines() {
        assert!(line.starts_with("{\"check\":\""), "{line}");
        assert!(line.contains("\",\"status\":\""), "{line}");
        assert!(line.contains("\",\"detail\":\""), "{line}");
        assert!(line.ends_with('}'), "{line}");
        assert!(
            !line.contains("ok, "),
            "a tally line is not a JSON object: {line}"
        );
    }
    Ok(())
}

#[test]
fn doctor_exits_zero_on_a_tree_whose_only_gaps_are_unbuilt_items()
-> Result<(), Box<dyn std::error::Error>> {
    // A workspace that is correct in every respect the reader controls: the
    // configuration resolves, the vault exists, the repository is real, and the
    // only gaps are the backends this build does not contain yet. Those are
    // warnings, so the exit code is 0 and CI can gate on it.
    let (root, config_home) = healthy_workspace("unbuilt")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;

    for check in [
        "tools.search",
        "tools.diff",
        "tools.ast",
        "tools.markdown",
        "tools.graph-layout",
    ] {
        let finding = finding(&findings, check)?;
        assert_eq!(
            finding.status, "warn",
            "`{check}` is unbuilt, so the reader cannot act on it: {}",
            finding.detail
        );
    }

    assert!(
        !findings.iter().any(|finding| finding.status == "fail"),
        "a correct tree has no failures:\n{text}"
    );
    assert_eq!(code(&output)?, 0, "a correct tree must exit 0:\n{text}");
    Ok(())
}

#[test]
fn doctor_fails_a_declared_backend_that_does_not_exist() -> Result<(), Box<dyn std::error::Error>> {
    // The failure the exit code exists for: one edit closes it, and it must not
    // look like the five expected warnings above it.
    let (root, config_home) = healthy_workspace("bad-backend")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("tools.toml"),
        "version = \"1.0\"\n\n[tools.backends]\nsearch = \"katana\"\n",
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;

    let search = finding(&findings, "tools.search")?;
    assert_eq!(search.status, "fail", "{}", search.detail);
    assert!(search.detail.contains("katana"), "{}", search.detail);

    // The other capabilities still resolve, so they are still warnings: one bad
    // row is one bad row, not a wholesale failure.
    let diff = finding(&findings, "tools.diff")?;
    assert_eq!(diff.status, "warn", "{}", diff.detail);

    assert_eq!(code(&output)?, 1, "a bad key must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_fails_a_skill_declaration_the_catalog_refused() -> Result<(), Box<dyn std::error::Error>>
{
    // The item's work says a malformed skill "is not installed and it is listed
    // in `doctor`". Discovery drops it so the rest of the catalog still loads,
    // which is the right behaviour and a silent one: this check is the only
    // place an operator hears about it.
    let (root, config_home) = healthy_workspace("skills-refused")?;
    let skill = root.join(WORKSPACE_MARKER).join("skills").join("broken");
    std::fs::create_dir_all(&skill)?;
    std::fs::write(
        skill.join("SKILL.toml"),
        "[skill]\n\
         name = \"broken\"\n\
         version = \"0.1.0\"\n\
         description = \"A skill whose category key is a typo.\"\n\
         category = \"build\"\n\
         visibility = \"internal\"\n\
         activation = \"manual\"\n\
         categry = \"typo\"\n\
         instructions = \"Report the first actionable error.\"\n",
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let skills = finding(&findings, "skills")?;

    assert_eq!(skills.status, "fail", "{}", skills.detail);
    assert!(
        skills.detail.contains("SKILL.toml"),
        "the detail must name the file: {}",
        skills.detail
    );
    assert!(
        skills.detail.contains("`skill.categry`"),
        "the detail must name the key: {}",
        skills.detail
    );
    assert!(
        skills.detail.contains("automata skills validate"),
        "the detail must name the command that lists every refusal: {}",
        skills.detail
    );
    assert_eq!(code(&output)?, 1, "a refused skill must exit 1:\n{text}");
    Ok(())
}

// ---------------------------------------------------------------------------
// The failure branches: each one a `fail` and exit 1.
//
// A guard nothing exercises is a guard a refactor deletes: returning
// `Finding::ok` from any of these used to leave the whole suite green.
// ---------------------------------------------------------------------------

#[test]
fn doctor_fails_a_config_that_does_not_resolve() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("config-bad")?;
    let layer = config_home.join(".automata");
    std::fs::create_dir_all(&layer)?;
    std::fs::write(layer.join("git.toml"), "[git]\nhistroy = \"merge\"\n")?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let config = finding(&findings, "config")?;

    assert_eq!(config.status, "fail", "{}", config.detail);
    assert!(
        config.detail.contains("git.toml"),
        "the detail must name the file: {}",
        config.detail
    );
    assert_eq!(code(&output)?, 1, "a broken config must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_warns_when_tools_toml_is_absent() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("tools-absent")?;
    std::fs::remove_file(root.join(WORKSPACE_MARKER).join("tools.toml"))?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let tools = finding(&findings, "tools.toml")?;

    assert_eq!(tools.status, "warn", "{}", tools.detail);
    assert!(
        tools.detail.contains("defaults"),
        "the detail must say the defaults are in force: {}",
        tools.detail
    );
    assert_eq!(
        code(&output)?,
        0,
        "an absent tools.toml is not a failure:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_fails_a_tools_toml_that_does_not_parse() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("tools-bad")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("tools.toml"),
        "version = \"1.0\"\n[tools.backends\nsearch = \"ripgrep\"\n",
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let tools = finding(&findings, "tools.toml")?;

    assert_eq!(tools.status, "fail", "{}", tools.detail);
    assert!(
        tools.detail.contains("tools.toml"),
        "the detail must name the file: {}",
        tools.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "a malformed tools.toml must exit 1:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_fails_a_workspace_without_a_vault() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("vault-absent")?;
    std::fs::remove_dir_all(root.join(WORKSPACE_MARKER).join("vault"))?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let vault = finding(&findings, "vault")?;

    assert_eq!(vault.status, "fail", "{}", vault.detail);
    assert!(
        vault.detail.contains("automata init"),
        "the refusal must name the command that creates a vault: {}",
        vault.detail
    );
    assert_eq!(code(&output)?, 1, "a missing vault must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_fails_a_workspace_without_a_git_repository() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("git-absent")?;
    std::fs::remove_dir_all(root.join(".git"))?;

    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let git = finding(&findings, "git")?;

    assert_eq!(git.status, "fail", "{}", git.detail);
    assert!(
        git.detail.contains("git init"),
        "the detail must name the fix: {}",
        git.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "a missing repository must exit 1:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_fails_when_free_space_is_below_the_hard_floor() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = healthy_workspace("disk-red")?;
    let bin = config_home.join("fake-bin");
    fake_df(&bin, 1024)?;

    let output = run_with_df(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
        &bin,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let disk = finding(&findings, "disk")?;

    assert_eq!(disk.status, "fail", "{}", disk.detail);
    assert!(
        disk.detail.contains("128 MiB"),
        "the detail must name the floor: {}",
        disk.detail
    );
    assert_eq!(code(&output)?, 1, "a full disk must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_warns_between_the_hard_floor_and_one_gib() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("disk-amber")?;
    let bin = config_home.join("fake-bin");
    fake_df(&bin, 512 * 1024)?;

    let output = run_with_df(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
        &bin,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let disk = finding(&findings, "disk")?;

    assert_eq!(disk.status, "warn", "{}", disk.detail);
    assert!(
        disk.detail.contains("1 GiB"),
        "the detail must name the warning line: {}",
        disk.detail
    );
    assert_eq!(code(&output)?, 0, "a warning is not a failure:\n{text}");
    Ok(())
}

// ---------------------------------------------------------------------------
// `--sandbox`: the kernel profile and the launcher's explanation.
//
// The real launcher is exercised by `crates/automata-sandbox-exec/tests`, which
// builds it; these tests pin doctor's half of the contract. A stub echoes the
// argv it receives, so the assertions can be about the exact grants doctor
// built and about the three statuses the check distinguishes: ok, skipped for a
// host that cannot confine, and fail for anything the reader can fix.
// ---------------------------------------------------------------------------

/// A launcher that refuses because this host has no landlock.
const NO_LANDLOCK_STUB: &str = r"#!/bin/sh
printf 'automata-sandbox-exec: sandbox.landlock_failed: this kernel has no landlock (Function not implemented); a process that cannot be confined does not run\n' >&2
printf 'automata-sandbox-exec: refusing to run: a process that cannot be confined does not start\n' >&2
exit 2
";

/// A launcher that explains the profile but cannot create the namespace `off`
/// needs.
const NO_NAMESPACE_STUB: &str = r#"#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = "--probe" ]; then
        printf 'automata-sandbox-exec: sandbox.landlock_failed: network mode off needs a user namespace and unshare(CLONE_NEWUSER) failed (Operation not permitted); without it there is no network namespace, so the mode cannot be honoured and the process does not run\n' >&2
        printf 'automata-sandbox-exec: refusing to run: a process that cannot be confined does not start\n' >&2
        exit 2
    fi
done
printf 'profile: stub\n'
printf 'landlock abi: 6\n'
printf 'network: off - a network namespace with no route\n'
printf 'rules:\n'
while [ $# -gt 0 ]; do
    case "$1" in
        --ro|--rx|--rw) printf '  %s %s\n' "${1#--}" "$2"; shift 2 ;;
        *) shift ;;
    esac
done
printf 'program: none (a report was asked for)\n'
printf 'nothing has been applied; this is the ruleset the profile would build\n'
"#;

/// A launcher that exits 0 but lists no grant at all.
const EMPTY_REPORT_STUB: &str = r"#!/bin/sh
printf 'profile: stub\n'
printf 'landlock abi: 6\n'
printf 'network: off - a network namespace with no route\n'
printf 'rules:\n'
printf 'program: none (a report was asked for)\n'
printf 'nothing has been applied; this is the ruleset the profile would build\n'
";

#[test]
fn doctor_sandbox_prints_every_grant_and_the_launcher_report()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("sandbox-listing")?;
    // The shared healthy fixture carries the kernel runtime inside the
    // workspace, which the profile states as a writable residual. This test is
    // about the ordinary ok report, so the runtime is removed for it.
    std::fs::remove_dir_all(root.join("python"))?;
    let workspace = std::fs::canonicalize(root.path())?;
    let output = run_in(
        &config_home,
        &["doctor", "--sandbox", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    assert_eq!(
        code(&output)?,
        0,
        "a host that can confine must exit 0:\n{text}"
    );
    assert!(
        text.contains("rules:"),
        "the report must list the rules:\n{text}"
    );
    assert!(text.contains("nothing has been applied"), "{text}");
    assert!(
        text.contains(&format!("rw {}", workspace.display())),
        "the workspace grant must be printed:\n{text}"
    );
    let state = std::fs::canonicalize(workspace.join(WORKSPACE_MARKER).join("sessions"))?;
    assert!(
        text.contains(&format!("rw {}", state.display())),
        "the session state grant must be printed:\n{text}"
    );
    assert!(text.contains("network: off"), "{text}");
    assert!(text.contains("sandbox") && text.contains("ok"), "{text}");
    Ok(())
}

#[test]
fn doctor_sandbox_states_the_runtime_as_writable_not_read_only()
-> Result<(), Box<dyn std::error::Error>> {
    // The fixture keeps the runtime where this checkout keeps it, inside the
    // workspace. The profile must not print an `ro` line that landlock absorbs;
    // the finding must say the residual in words instead.
    let (root, config_home) = healthy_workspace("sandbox-runtime-residual")?;
    let runtime = root.join("python/automata_runtime");
    std::fs::create_dir_all(&runtime)?;
    std::fs::write(runtime.join("marker.py"), "# runtime\n")?;
    let output = run_in(
        &config_home,
        &["doctor", "--sandbox", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    assert_eq!(code(&output)?, 0, "a stated residual is a warning:\n{text}");
    assert!(text.contains("warn"), "{text}");
    assert!(
        text.contains("landlock has no deny"),
        "the finding must say why the path is writable:\n{text}"
    );
    assert!(
        text.contains("python"),
        "the finding must name the runtime:\n{text}"
    );
    let python = std::fs::canonicalize(root.join("python"))?;
    assert!(
        !text.contains(&format!("ro {}", python.display())),
        "the report must not list a read-only grant under the rw workspace:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_sandbox_fails_when_the_launcher_cannot_run() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("sandbox-missing")?;
    let absent = config_home.join("automata-sandbox-exec");
    let root_text = root.to_string_lossy();
    let args = ["doctor", "--json", "--root", root_text.as_ref()];
    let output = run_with_launcher(&config_home, &args, &absent)?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let sandbox = finding(&findings, "sandbox")?;

    assert_eq!(sandbox.status, "fail", "{}", sandbox.detail);
    assert!(
        sandbox
            .detail
            .contains("cargo build -p automata-sandbox-exec"),
        "the detail must name the command that builds it: {}",
        sandbox.detail
    );
    assert_eq!(code(&output)?, 1, "{text}");

    // The verb the item's evidence names says the same thing and exits 1.
    let mode = run_with_launcher(
        &config_home,
        &["doctor", "--sandbox", "--root", &root.to_string_lossy()],
        &absent,
    )?;
    assert_eq!(code(&mode)?, 1, "{}", stdout(&mode));
    assert!(stdout(&mode).contains("fail"), "{}", stdout(&mode));
    Ok(())
}

#[test]
fn doctor_sandbox_skips_only_when_the_host_cannot_confine() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = healthy_workspace("sandbox-no-landlock")?;
    let launcher =
        write_launcher_stub(&config_home.join("automata-sandbox-exec"), NO_LANDLOCK_STUB)?;
    let root_text = root.to_string_lossy();
    let args = ["doctor", "--json", "--root", root_text.as_ref()];
    let output = run_with_launcher(&config_home, &args, &launcher)?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let sandbox = finding(&findings, "sandbox")?;

    assert_eq!(sandbox.status, "skipped", "{}", sandbox.detail);
    assert!(
        sandbox.detail.contains("no landlock"),
        "the skip must carry the launcher's reason: {}",
        sandbox.detail
    );
    assert_eq!(code(&output)?, 0, "a skip is not a failure:\n{text}");

    let mode = run_with_launcher(
        &config_home,
        &["doctor", "--sandbox", "--root", &root.to_string_lossy()],
        &launcher,
    )?;
    assert_eq!(code(&mode)?, 0, "{}", stdout(&mode));
    assert!(stdout(&mode).contains("skipped"), "{}", stdout(&mode));
    Ok(())
}

#[test]
fn doctor_sandbox_skips_when_the_host_cannot_create_the_namespace()
-> Result<(), Box<dyn std::error::Error>> {
    // `--explain` cannot see this: it stops before the namespace is made, so
    // the probe is what distinguishes a host that forbids unprivileged user
    // namespaces from one that permits them. The check is the same one
    // `require_confinement` makes, and it is a skip because no edit available
    // to the reader closes it.
    let (root, config_home) = healthy_workspace("sandbox-no-namespace")?;
    let launcher = write_launcher_stub(
        &config_home.join("automata-sandbox-exec"),
        NO_NAMESPACE_STUB,
    )?;
    let root_text = root.to_string_lossy();
    let args = ["doctor", "--json", "--root", root_text.as_ref()];
    let output = run_with_launcher(&config_home, &args, &launcher)?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let sandbox = finding(&findings, "sandbox")?;

    assert_eq!(sandbox.status, "skipped", "{}", sandbox.detail);
    assert!(
        sandbox.detail.contains("user namespace"),
        "the skip must carry the probe's reason: {}",
        sandbox.detail
    );
    assert_eq!(
        code(&output)?,
        0,
        "a host that cannot honour the profile is not a failure:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_sandbox_fails_a_report_that_drops_every_grant() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = healthy_workspace("sandbox-empty-report")?;
    let launcher = write_launcher_stub(
        &config_home.join("automata-sandbox-exec"),
        EMPTY_REPORT_STUB,
    )?;
    let root_text = root.to_string_lossy();
    let args = ["doctor", "--json", "--root", root_text.as_ref()];
    let output = run_with_launcher(&config_home, &args, &launcher)?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let sandbox = finding(&findings, "sandbox")?;

    assert_eq!(sandbox.status, "fail", "{}", sandbox.detail);
    assert!(
        sandbox.detail.contains("did not list"),
        "the failure must say the report was short: {}",
        sandbox.detail
    );
    assert!(
        sandbox.detail.contains("grant(s)"),
        "the failure must say what the report dropped: {}",
        sandbox.detail
    );
    assert_eq!(code(&output)?, 1, "a short ruleset must exit 1:\n{text}");
    Ok(())
}

// ---------------------------------------------------------------------------
// `--vault` and `init`: the two verbs V4.1 wires.
//
// The assertions are on the exit code and on the four lines the report prints,
// because that is what the item's evidence names: `doctor --vault` must report
// the path, the note count, the broken links and the visibility, and it must
// say `automata init` when the vault is not there.
// ---------------------------------------------------------------------------

/// A workspace whose vault holds `notes`, vault-relative.
fn workspace_with_vault(
    name: &str,
    notes: &[(&str, &str)],
) -> Result<(TempDir, PathBuf), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace(name)?;
    for (path, text) in notes {
        let target = root.join(WORKSPACE_MARKER).join("vault").join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, text)?;
    }
    Ok((root, config_home))
}

#[test]
fn doctor_vault_reports_path_count_links_and_visibility() -> Result<(), Box<dyn std::error::Error>>
{
    let (root, config_home) = workspace_with_vault(
        "vault-clean",
        &[
            (
                "public/a.md",
                "---\ntitle: A\nvisibility: public\n---\n\n# A\n\nSee [[b]].\n",
            ),
            (
                "internal/b.md",
                "---\ntitle: B\nvisibility: internal\n---\n\n# B\n\nBack to [[a]].\n",
            ),
        ],
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--vault", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    assert_eq!(code(&output)?, 0, "a clean vault must exit 0:\n{text}");
    assert!(text.contains("vault: "), "{text}");
    assert!(text.contains("notes: 2"), "{text}");
    assert!(text.contains("broken links: 0"), "{text}");
    assert!(text.contains("visibility: every folder agrees"), "{text}");

    Ok(())
}

#[test]
fn doctor_vault_fails_a_broken_link_and_names_it() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_vault(
        "vault-broken",
        &[(
            "public/a.md",
            "---\ntitle: A\nvisibility: public\n---\n\nSee [[nowhere]].\n",
        )],
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--vault", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    assert_eq!(code(&output)?, 1, "a broken link must exit 1:\n{text}");
    assert!(text.contains("broken links: 1"), "{text}");
    assert!(
        text.contains("public/a.md:6: [[nowhere]]"),
        "the report must name the note and the line: {text}"
    );

    Ok(())
}

#[test]
fn doctor_vault_fails_a_visibility_that_disagrees_with_its_folder()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = workspace_with_vault(
        "vault-visibility",
        &[(
            "public/a.md",
            "---\ntitle: A\nvisibility: internal\n---\n\nx\n",
        )],
    )?;

    let output = run_in(
        &config_home,
        &["doctor", "--vault", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);

    assert_eq!(code(&output)?, 1, "a mismatch must exit 1:\n{text}");
    assert!(text.contains("1 note(s) disagree"), "{text}");
    assert!(
        text.contains("declares `internal`, but its folder means `public`"),
        "{text}"
    );

    Ok(())
}

#[test]
fn doctor_vault_names_automata_init_when_there_is_no_vault()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("vault-missing")?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;

    let output = run_in(
        &config_home,
        &["doctor", "--vault", "--root", &root.to_string_lossy()],
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(code(&output)?, 1, "a missing vault must exit 1:\n{stderr}");
    assert!(
        stderr.contains("automata init"),
        "the refusal must name the command that creates a vault: {stderr}"
    );

    Ok(())
}

#[test]
fn init_creates_the_vault_layout_and_is_idempotent() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("init")?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    let target = root.join("workspace");
    std::fs::create_dir_all(&target)?;

    let output = run_in(&config_home, &["init", "--root", &target.to_string_lossy()])?;
    assert_eq!(code(&output)?, 0, "{}", stdout(&output));

    for folder in ["public", "internal", "_meta"] {
        let path = target.join(WORKSPACE_MARKER).join("vault").join(folder);
        assert!(path.is_dir(), "{} is missing", path.display());
    }

    // Nothing but folders: no note, no marker, no settings file.
    let entries: Vec<String> = std::fs::read_dir(target.join(WORKSPACE_MARKER).join("vault"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<String>, std::io::Error>>()?;
    let mut entries = entries;
    entries.sort();
    assert_eq!(entries, vec!["_meta", "internal", "public"]);

    // The second run repairs and exits 0: a workspace whose folders were partly
    // deleted is fixed by the command that made it.
    std::fs::remove_dir_all(target.join(WORKSPACE_MARKER).join("vault").join("_meta"))?;
    let again = run_in(&config_home, &["init", "--root", &target.to_string_lossy()])?;
    assert_eq!(code(&again)?, 0, "{}", stdout(&again));
    assert!(
        target
            .join(WORKSPACE_MARKER)
            .join("vault")
            .join("_meta")
            .is_dir()
    );

    Ok(())
}

#[test]
fn init_seeds_and_preserves_a_project_registry() -> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("init-registry")?;
    let config_home = root.join("config-home");
    std::fs::create_dir_all(&config_home)?;
    let target = root.join("my-repo");
    std::fs::create_dir_all(target.join("src"))?;
    std::fs::write(target.join("src").join("lib.rs"), "pub fn open() {}\n")?;

    let output = run_in(&config_home, &["init", "--root", &target.to_string_lossy()])?;
    assert_eq!(code(&output)?, 0, "{}", stdout(&output));
    let manifest = target.join(WORKSPACE_MARKER).join("projects.toml");
    let seeded = std::fs::read_to_string(&manifest)?;
    assert!(seeded.contains("id = \"my-repo\""), "{seeded}");
    assert!(seeded.contains("languages = [\"rust\"]"), "{seeded}");
    let registry = automata_workspace::Registry::load(&target)?;
    assert_eq!(registry.projects().count(), 1);

    // A second run keeps the existing manifest unchanged.
    let again = run_in(&config_home, &["init", "--root", &target.to_string_lossy()])?;
    assert_eq!(code(&again)?, 0, "{}", stdout(&again));
    assert_eq!(std::fs::read_to_string(&manifest)?, seeded);

    // An existing (even custom) registry is never overwritten.
    let custom = "version = \"1.0\"\n\n[[project]]\nid = \"custom\"\nname = \"Custom\"\nroot = \".\"\nlanguages = [\"rust\"]\n";
    std::fs::write(&manifest, custom)?;
    let third = run_in(&config_home, &["init", "--root", &target.to_string_lossy()])?;
    assert_eq!(code(&third)?, 0, "{}", stdout(&third));
    assert_eq!(std::fs::read_to_string(&manifest)?, custom);
    Ok(())
}

// ---------------------------------------------------------------------------
// The LSP and kernel checks are real: they resolve what a run would use.
//
// The old check printed "lands with X7.7" and "R2.1" - closed items - and this
// suite pinned the promise. These controls make each check falsifiable: a
// server on `PATH` turns the warning into ok, and a missing runtime or
// interpreter is a failure the reader can act on.
// ---------------------------------------------------------------------------

#[test]
fn doctor_lsp_reports_a_server_it_resolves_on_path() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("lsp-server")?;
    let bin = config_home.join("fake-lsp-bin");
    std::fs::create_dir_all(&bin)?;
    executable::install(&bin, "bash-language-server", "#!/bin/sh\nexit 0\n")?;
    // The full doctor also spawns the kernel probe, so this PATH needs a
    // `python3` too; the check under test is `lsp`.
    executable::install(&bin, "python3", "#!/bin/sh\nexit 0\n")?;
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let root_text = root.to_string_lossy();
    let output = run_with_path(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &path,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "ok", "{}", lsp.detail);
    assert!(
        lsp.detail.contains("bash-language-server"),
        "the check must name the server it resolved: {}",
        lsp.detail
    );
    assert_eq!(code(&output)?, 0, "{text}");
    Ok(())
}

#[test]
fn doctor_lsp_warns_when_no_server_resolves() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("lsp-none")?;
    // A `PATH` with only what the other checks need: a table from `df` and an
    // executable named `python3`. No language server is installed, so the
    // registry's probe must find none.
    let bin = config_home.join("fake-lsp-none");
    fake_df(&bin, 4 * 1024 * 1024)?;
    executable::install(&bin, "python3", "#!/bin/sh\nexit 0\n")?;
    let root_text = root.to_string_lossy();
    let output = run_with_path(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &bin.to_string_lossy(),
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "warn", "{}", lsp.detail);
    assert!(
        lsp.detail.contains("install"),
        "the warning must name the way to get one: {}",
        lsp.detail
    );
    assert_eq!(
        code(&output)?,
        0,
        "an optional feature is not a failure:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_lsp_fails_on_a_malformed_registry() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("lsp-bad-registry")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("lsp.toml"),
        "[[server]\nname = \"broken\"\n",
    )?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "fail", "{}", lsp.detail);
    assert!(
        lsp.detail.contains("lsp.toml"),
        "the failure must name the file to fix: {}",
        lsp.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "a malformed registry must exit 1:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_lsp_fails_when_a_workspace_entry_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    // A workspace entry is an executable contribution and is refused until the
    // trust record accepts it. The reader can run `automata trust accept`, so this
    // is a failure, not the generic "install a server" warning.
    let (root, config_home) = healthy_workspace("lsp-refused")?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("lsp.toml"),
        "[[server]]\nname = \"only-mine\"\ncommand = \"true\"\nlanguages = [\"only-mine\"]\nroots = []\n",
    )?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "fail", "{}", lsp.detail);
    assert!(
        lsp.detail.contains("refused") && lsp.detail.contains("trust accept"),
        "the failure must name the trust decision: {}",
        lsp.detail
    );
    assert_eq!(code(&output)?, 1, "a refused entry must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_lsp_fails_when_the_trust_record_cannot_be_read() -> Result<(), Box<dyn std::error::Error>>
{
    // The selection step loads the trust record too; a malformed record is the
    // `select` refusal arm, distinct from the registry load and `Lsp::open`.
    // The record must live outside the workspace: one inside is deliberately
    // not read, because a repository cannot decide about itself.
    let root = TempDir::new("lsp-bad-trust-root")?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER).join("vault"))?;
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::create_dir_all(root.join("python").join("automata_runtime"))?;
    std::fs::write(
        root.join(WORKSPACE_MARKER).join("tools.toml"),
        "version = \"1.0\"\n\n[tools.backends]\nsearch = \"ripgrep\"\n",
    )?;
    let config_home = TempDir::new("lsp-bad-trust-config")?;
    let bin = config_home.path().join("bin");
    std::fs::create_dir_all(&bin)?;
    executable::install(&bin, "python3", "#!/bin/sh\nexit 0\n")?;
    let directory = config_home.path().join(".automata");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("trust.toml"), "not = [valid\n")?;
    let output = run_in(
        config_home.path(),
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "fail", "{}", lsp.detail);
    assert!(
        lsp.detail.contains("cannot select a language server"),
        "the failure must name the selection step: {}",
        lsp.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "a malformed trust record must exit 1:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_lsp_fails_when_the_root_cannot_be_resolved() -> Result<(), Box<dyn std::error::Error>> {
    // `Lsp::open` canonicalizes the root; a path that does not exist is that
    // arm, which the registry load does not reach.
    let config_home = TempDir::new("lsp-bad-root-config")?;
    let missing = config_home.join("no-such-workspace");
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &missing.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let lsp = finding(&findings, "lsp")?;

    assert_eq!(lsp.status, "fail", "{}", lsp.detail);
    assert!(
        lsp.detail
            .contains("cannot open the language-server client"),
        "the failure must name the open step: {}",
        lsp.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "an unresolvable root must exit 1:\n{text}"
    );
    Ok(())
}
#[test]
fn doctor_kernel_passes_when_the_probe_succeeds() -> Result<(), Box<dyn std::error::Error>> {
    // The fixture installs a `python3` that exits 0, standing in for an
    // interpreter whose environment can import `automata_runtime`. The check runs
    // the command; it does not look for a directory.
    let (root, config_home) = healthy_workspace("kernel-probe-ok")?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let kernel = finding(&findings, "kernel")?;

    assert_eq!(kernel.status, "ok", "{}", kernel.detail);
    assert!(
        kernel.detail.contains("automata_runtime"),
        "the ok line must say what it imported: {}",
        kernel.detail
    );
    assert_eq!(code(&output)?, 0, "a working runtime must exit 0:\n{text}");
    Ok(())
}

#[test]
fn doctor_kernel_fails_when_the_probe_fails() -> Result<(), Box<dyn std::error::Error>> {
    // The same command the daemon runs exits non-zero: `python3 -P -m
    // automata_runtime` cannot import the package. A directory named `python/`
    // must not turn that into an `ok`.
    let (root, config_home) = healthy_workspace("kernel-probe-red")?;
    executable::install(
        &config_home.join("bin"),
        "python3",
        "#!/bin/sh\necho \"No module named automata_runtime\" >&2\nexit 1\n",
    )?;
    let output = run_in(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let kernel = finding(&findings, "kernel")?;

    assert_eq!(kernel.status, "fail", "{}", kernel.detail);
    assert!(
        kernel.detail.contains("AUTOMATA_PYTHON_PATH"),
        "the failure must name the override that points at a runtime: {}",
        kernel.detail
    );
    assert!(
        kernel.detail.contains("No module named automata_runtime"),
        "the failure must carry the interpreter's reason: {}",
        kernel.detail
    );
    assert_eq!(code(&output)?, 1, "a failed probe must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_kernel_refuses_an_in_workspace_python_path() -> Result<(), Box<dyn std::error::Error>> {
    // The supervisor refuses a `PYTHONPATH` entry under the workspace, so a
    // check that accepted `<root>/python` would print `ok` for a runtime the
    // daemon will not start.
    let (root, config_home) = healthy_workspace("kernel-in-workspace")?;
    let runtime = root.join("python");
    let output = run_with_python_path(
        &config_home,
        &["doctor", "--json", "--root", &root.to_string_lossy()],
        &runtime,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let kernel = finding(&findings, "kernel")?;

    assert_eq!(kernel.status, "fail", "{}", kernel.detail);
    assert!(
        kernel.detail.contains("inside the workspace"),
        "the refusal must say why the path is refused: {}",
        kernel.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "an in-workspace runtime must exit 1:\n{text}"
    );
    Ok(())
}

#[test]
fn doctor_kernel_fails_without_an_interpreter() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("kernel-python-absent")?;
    let bin = config_home.join("fake-no-python");
    fake_df(&bin, 4 * 1024 * 1024)?;
    let root_text = root.to_string_lossy();
    let output = run_with_path(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &bin.to_string_lossy(),
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let kernel = finding(&findings, "kernel")?;

    assert_eq!(kernel.status, "fail", "{}", kernel.detail);
    assert!(
        kernel.detail.contains("python3"),
        "the failure must name the interpreter: {}",
        kernel.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "a missing interpreter must exit 1:\n{text}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// A missing or failing `df` is a failure, not a skip.
//
// The reader can install coreutils or run `df` by hand, so the gap is one
// action away and not host state no edit closes.
// ---------------------------------------------------------------------------

#[test]
fn doctor_fails_when_df_is_absent() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("disk-df-absent")?;
    let empty = config_home.join("empty-path");
    std::fs::create_dir_all(&empty)?;
    let root_text = root.to_string_lossy();
    let output = run_with_path(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &empty.to_string_lossy(),
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let disk = finding(&findings, "disk")?;

    assert_eq!(disk.status, "fail", "{}", disk.detail);
    assert!(
        disk.detail.contains("coreutils"),
        "the failure must name what installs it: {}",
        disk.detail
    );
    assert_eq!(code(&output)?, 1, "a missing df must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_fails_when_df_exits_nonzero() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("disk-df-refused")?;
    let bin = config_home.join("fake-df-refused");
    fake_df_script(&bin, "#!/bin/sh\nexit 1\n")?;
    let root_text = root.to_string_lossy();
    let output = run_with_df(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &bin,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let disk = finding(&findings, "disk")?;

    assert_eq!(disk.status, "fail", "{}", disk.detail);
    assert!(
        disk.detail.contains("df -Pk"),
        "the failure must name the command to run by hand: {}",
        disk.detail
    );
    assert_eq!(code(&output)?, 1, "a failing df must exit 1:\n{text}");
    Ok(())
}

#[test]
fn doctor_fails_a_df_table_it_cannot_read() -> Result<(), Box<dyn std::error::Error>> {
    let (root, config_home) = healthy_workspace("disk-df-garbled")?;
    let bin = config_home.join("fake-df-garbled");
    fake_df_script(&bin, "#!/bin/sh\nprintf 'not a table\\n'\n")?;
    let root_text = root.to_string_lossy();
    let output = run_with_df(
        &config_home,
        &["doctor", "--json", "--root", root_text.as_ref()],
        &bin,
    )?;
    let text = stdout(&output);
    let findings = json_findings(&text)?;
    let disk = finding(&findings, "disk")?;

    assert_eq!(disk.status, "fail", "{}", disk.detail);
    assert!(
        disk.detail.contains("cannot read"),
        "the failure must say the table was unreadable: {}",
        disk.detail
    );
    assert_eq!(
        code(&output)?,
        1,
        "an unreadable df table must exit 1:\n{text}"
    );
    Ok(())
}
