//! Workspace checkpoints for conversation rewind, built on Git plumbing.
//!
//! Capture writes a tree from a temporary index so the repository's real index
//! and working tree are not touched while a prompt is submitted. Restore uses
//! the captured tree with read-tree --reset -u. Limitations are explicit:
//! tracked files and untracked files captured at the checkpoint are restored;
//! untracked files created later remain unless a checkpoint path overwrites
//! them, ignored files are not captured, submodule contents are not fetched,
//! and effects outside the workspace or of external commands are not undone.

use std::path::{Path, PathBuf};
use std::process::Command;

/// One captured workspace tree and its tracked/untracked counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCheckpoint {
    pub tree: String,
    pub tracked: usize,
    pub untracked: usize,
}

/// Human-readable limitation notice shown with workspace restore confirmations.
pub const LIMITATIONS: &str = "Workspace restore uses the Git checkpoint: tracked files and untracked files captured at that message are restored; untracked files created later remain, ignored files and submodule contents are not restored, and effects outside the workspace or from external commands are not undone.";

/// Capture the current workspace as a Git tree without touching the real index.
///
/// # Errors
/// Returns a message when Git is unavailable or the workspace is not a repository.
pub fn capture(root: &Path) -> Result<WorkspaceCheckpoint, String> {
    run_git(root, &["rev-parse", "--show-toplevel"], None)
        .map_err(|error| format!("workspace checkpoint needs a Git repository: {error}"))?;
    let has_head = run_git(root, &["rev-parse", "--verify", "HEAD"], None).is_ok();
    let tracked = line_count(&run_git(root, &["ls-files", "--cached"], None)?);
    let untracked = line_count(&run_git(
        root,
        &["ls-files", "--others", "--exclude-standard"],
        None,
    )?);
    let dir = root.join(".automata").join("checkpoints");
    std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let index = dir.join(format!(
        "index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos())
    ));
    let _ = std::fs::remove_file(&index);
    let result = (|| {
        if has_head {
            run_git(root, &["read-tree", "HEAD"], Some(&index))?;
        }
        run_git(root, &["add", "-A", "--", "."], Some(&index))?;
        let tree = run_git(root, &["write-tree"], Some(&index))?
            .trim()
            .to_owned();
        if tree.is_empty() {
            return Err(String::from("git write-tree returned no tree"));
        }
        Ok(WorkspaceCheckpoint {
            tree,
            tracked,
            untracked,
        })
    })();
    std::fs::remove_file(&index).map_err(|error| format!("{}: {error}", index.display()))?;
    result
}

/// Restore the workspace working tree and index to a captured Git tree.
///
/// # Errors
/// Returns a message when Git refuses the restore.
pub fn restore(root: &Path, checkpoint: &WorkspaceCheckpoint) -> Result<(), String> {
    run_git(
        root,
        &["read-tree", "--reset", "-u", &checkpoint.tree],
        None,
    )
    .map(|_| ())
}

fn line_count(text: &str) -> usize {
    text.lines().filter(|line| !line.is_empty()).count()
}

fn run_git(root: &Path, args: &[&str], index: Option<&PathBuf>) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {}", args.join(" "), stderr.trim()));
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{LIMITATIONS, capture, restore};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    fn temp(label: &str) -> PathBuf {
        let dir = PathBuf::from("/tmp/opencode").join(format!(
            "automata-checkpoint-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("temp");
        dir
    }

    fn git(root: &PathBuf, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn capture_and_restore_tracked_and_untracked_files_with_limits() {
        let root = temp("restore");
        git(&root, &["init", "-q"]);
        fs::write(root.join("tracked.txt"), "one").expect("tracked");
        git(&root, &["add", "tracked.txt"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let first = capture(&root).expect("capture");
        assert_eq!(first.tracked, 1);
        assert_eq!(first.untracked, 0);
        fs::create_dir_all(root.join(".automata")).expect("marker");
        fs::write(root.join(".gitignore"), ".automata/").expect("ignore");
        fs::write(root.join("tracked.txt"), "two").expect("modify");
        fs::write(root.join("new-untracked.txt"), "later").expect("untracked");
        restore(&root, &first).expect("restore");
        assert_eq!(
            fs::read_to_string(root.join("tracked.txt")).expect("read"),
            "one"
        );
        assert!(
            root.join("new-untracked.txt").exists(),
            "untracked file created after checkpoint remains: {LIMITATIONS}"
        );
        fs::write(root.join("late.txt"), "captured later").expect("late");
        let second = capture(&root).expect("second capture");
        assert!(second.untracked >= 1);
        fs::remove_file(root.join("late.txt")).expect("remove");
        restore(&root, &second).expect("second restore");
        assert_eq!(
            fs::read_to_string(root.join("late.txt")).expect("restored untracked"),
            "captured later"
        );
        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn capture_refuses_a_non_git_directory() {
        let root = temp("nongit");
        let error = capture(&root).expect_err("non-git workspace refused");
        assert!(error.contains("Git repository"), "{error}");
        fs::remove_dir_all(&root).expect("cleanup");
    }
}
