//! The kernel runtime, the doctor's build helper, and the launcher re-export.
//!
//! The launcher search itself lives in `replen_base::replen_sandbox::launcher`: `replen run`, `replen
//! doctor --sandbox` and the daemon must all find the same binary, so one
//! lookup answers for all three. What stays here is the runtime lookup and the
//! doctor's build-on-a-cold-target convenience, which are the CLI's own
//! concerns.
//!
//! The runtime lookup names `REPLEN_PYTHON_PATH` or `<root>/python`; `replen run`
//! does not call it (a workspace runtime is cell-writable and refused there),
//! but the doctor still explains the profile a caller using the checkout's copy
//! would get.

use std::path::{Path, PathBuf};

/// The launcher the kernel profile is handed to.
pub use replen_base::replen_sandbox::launcher::LAUNCHER;

/// Where `replen-sandbox-exec` is, in the order an operator can predict.
///
/// The search itself lives in `replen_base::replen_sandbox::launcher` because the daemon needs
/// the same answer: two lookups could disagree about which binary confines a
/// cell.
///
/// # Errors
///
/// Returns a message naming what was tried when no executable is found, when a
/// candidate is a symlink, when `REPLEN_SANDBOX_EXEC` names a file whose name is
/// not [`LAUNCHER`], and when `REPLEN_SANDBOX_EXEC` names a file that is not
/// executable.
pub fn path() -> Result<PathBuf, String> {
    replen_base::replen_sandbox::launcher::path()
}

/// Where the kernel runtime is, when this workspace has one.
///
/// `REPLEN_PYTHON_PATH` names it when the binary is not run from the tree;
/// `<root>/python` is the workspace's own copy; otherwise the interpreter's own
/// path is used and a missing package is a typed refusal rather than a panic.
///
/// The path is returned even when it does not exist: the profile's
/// `grant_if_present`-style resolution skips an absent root, and the run then
/// fails on the import with the interpreter's own message rather than losing
/// the path in this function.
#[must_use]
pub fn runtime(root: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("REPLEN_PYTHON_PATH") {
        return Some(PathBuf::from(path));
    }
    let candidate = root.join("python");
    candidate.is_dir().then_some(candidate)
}

/// Build the launcher when this binary runs from its own checkout's target.
///
/// `cargo run -p replen-cli -- doctor --sandbox` on a cold target would otherwise
/// fail on a binary the same checkout can build in one command. The build is
/// deliberately confined to the doctor's own checkout: an installed `replen` has
/// no `crates/replen-sandbox-exec` beside it and gets the ordinary failure, and
/// `replen run` never builds anything (a run must refuse, not compile its
/// sandbox).
///
/// # Errors
///
/// Returns the reason the build could not be attempted or did not succeed. The
/// caller still looks `replen-sandbox-exec` up again, so a successful command that
/// put the binary somewhere else is still a failure.
pub fn build_checkout_launcher() -> Result<(), String> {
    match replen_base::replen_sandbox::launcher::ensure_checkout_launcher() {
        Some(Ok(_)) => Ok(()),
        Some(Err(error)) => Err(error),
        None => Err(format!(
            "no checkout beside this binary; `{LAUNCHER}` must be installed or named by \
             REPLEN_SANDBOX_EXEC"
        )),
    }
}
