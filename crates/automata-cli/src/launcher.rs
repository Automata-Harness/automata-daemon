//! The kernel runtime, the doctor's build helper, and the launcher re-export.
//!
//! The launcher search itself lives in `automata_sandbox::launcher`: `automata run`, `automata
//! doctor --sandbox` and the daemon must all find the same binary, so one
//! lookup answers for all three. What stays here is the runtime lookup and the
//! doctor's build-on-a-cold-target convenience, which are the CLI's own
//! concerns.
//!
//! The runtime lookup names `AUTOMATA_PYTHON_PATH` or `<root>/python`; `automata run`
//! does not call it (a workspace runtime is cell-writable and refused there),
//! but the doctor still explains the profile a caller using the checkout's copy
//! would get.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The launcher the kernel profile is handed to.
pub use automata_sandbox::launcher::LAUNCHER;

/// Where `automata-sandbox-exec` is, in the order an operator can predict.
///
/// The search itself lives in `automata_sandbox::launcher` because the daemon needs
/// the same answer: two lookups could disagree about which binary confines a
/// cell.
///
/// # Errors
///
/// Returns a message naming what was tried when no executable is found, when a
/// candidate is a symlink, when `AUTOMATA_SANDBOX_EXEC` names a file whose name is
/// not [`LAUNCHER`], and when `AUTOMATA_SANDBOX_EXEC` names a file that is not
/// executable.
pub fn path() -> Result<PathBuf, String> {
    automata_sandbox::launcher::path()
}

/// Where the kernel runtime is, when this workspace has one.
///
/// `AUTOMATA_PYTHON_PATH` names it when the binary is not run from the tree;
/// `<root>/python` is the workspace's own copy; otherwise the interpreter's own
/// path is used and a missing package is a typed refusal rather than a panic.
///
/// The path is returned even when it does not exist: the profile's
/// `grant_if_present`-style resolution skips an absent root, and the run then
/// fails on the import with the interpreter's own message rather than losing
/// the path in this function.
#[must_use]
pub fn runtime(root: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("AUTOMATA_PYTHON_PATH") {
        return Some(PathBuf::from(path));
    }
    let candidate = root.join("python");
    candidate.is_dir().then_some(candidate)
}

/// Build the launcher when this binary runs from its own checkout's target.
///
/// `cargo run -p automata-cli -- doctor --sandbox` on a cold target would otherwise
/// fail on a binary the same checkout can build in one command. The build is
/// deliberately confined to the doctor's own checkout: an installed `automata` has
/// no `crates/automata-sandbox-exec` beside it and gets the ordinary failure, and
/// `automata run` never builds anything (a run must refuse, not compile its
/// sandbox).
///
/// # Errors
///
/// Returns the reason the build could not be attempted or did not succeed. The
/// caller still looks `automata-sandbox-exec` up again, so a successful command that
/// put the binary somewhere else is still a failure.
pub fn build_checkout_launcher() -> Result<(), String> {
    let root = checkout_root().ok_or_else(|| {
        format!(
            "no checkout beside this binary; `{LAUNCHER}` must be installed or named by \
             AUTOMATA_SANDBOX_EXEC"
        )
    })?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "-p", "automata-sandbox-exec", "--locked"])
        .current_dir(&root)
        .status()
        .map_err(|error| format!("cannot run cargo in {}: {error}", root.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`cargo build -p automata-sandbox-exec --locked` exited {status} in {}",
            root.display()
        ))
    }
}

/// The checkout whose target directory holds this binary, when there is one.
///
/// `target/debug/automata` is three ancestors below the workspace root. A custom
/// `CARGO_TARGET_DIR` puts the binary outside the checkout, and then there is
/// nothing this function can safely build; the caller falls back to the
/// ordinary lookup failure.
#[must_use]
pub fn checkout_root() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let root = executable.parent()?.parent()?.parent()?;
    if root
        .join("crates/automata-sandbox-exec/Cargo.toml")
        .is_file()
    {
        Some(root.to_path_buf())
    } else {
        None
    }
}
