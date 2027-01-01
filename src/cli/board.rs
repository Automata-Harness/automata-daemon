//! The board's item files, edited through the board's own validation.
//!
//! One surface writes a board row: `plan.edit` from the TUI. A board row is a
//! Markdown file under `<marker>/todo`, and the rules that make it a board row - the
//! state vocabulary, the size floor, the epic relation, the dependency graph -
//! live in `scripts/coord/dispatch.py`. This module does not restate one of
//! them. It validates the candidate through `dispatch.py validate`, the same
//! command the board's gate runs, and writes the file only when that command
//! exits clean.
//!
//! # A refused edit leaves the file byte-identical
//!
//! The candidate is written into a scratch copy of the todo directory, never
//! over the source. The source is replaced only after the validator accepted
//! the candidate, so a refusal cannot leave a half-written item, a reordered
//! field or a newline the reader did not type. The scratch copy is removed on
//! every path, including the refusal path.
//!
//! # The item id is a file stem
//!
//! `plan edit <item>` names `<todo>/<item>.md`, so a slash, `..` or a control
//! byte would name a file outside the board. The id is checked here as well as
//! by the board, because the path is built before the board is asked.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A board edit that was accepted and written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BoardEdit {
    /// The item id that was edited.
    pub item: String,
    /// The item file that was written.
    pub written: PathBuf,
}

/// Why an edit was refused.
///
/// The code is the CLI's convention: `1` is the board refusing the content,
/// `2` is the command that could not run. The daemon maps `1` to
/// `invalid_params` and `2` to `tool.failed`, the same split the skills and
/// addons methods use.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BoardFailure {
    /// The CLI exit code this refusal earns.
    pub code: u8,
    /// The refusal in one sentence, naming the rule when the board did.
    pub message: String,
}

impl std::fmt::Display for BoardFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BoardFailure {}

/// Read one item file's content.
///
/// # Errors
///
/// Returns [`BoardFailure`] when the item id is not a file stem, the file does
/// not exist, or it cannot be read.
pub fn read_item(todo: &Path, item: &str) -> Result<String, BoardFailure> {
    let path = item_path(todo, item)?;
    std::fs::read_to_string(&path).map_err(|error| BoardFailure {
        code: 2,
        message: format!("cannot read {}: {error}", path.display()),
    })
}

/// Validate and write one item file through the board's own validator.
///
/// `todo` is the directory of `*.md` items, `script` is the board's
/// `dispatch.py`, and `workdir` is the checkout the validator runs in. The real
/// item is untouched until `dispatch.py validate` accepts the candidate.
///
/// # Errors
///
/// Returns [`BoardFailure`] with code `1` when the board refuses the candidate
/// (the message names the rule), and code `2` when the validator cannot run or
/// the file cannot be written. A refusal leaves the source file byte-identical.
pub fn edit_item(
    todo: &Path,
    script: &Path,
    workdir: &Path,
    item: &str,
    content: &str,
) -> Result<BoardEdit, BoardFailure> {
    let path = item_path(todo, item)?;
    if !path.is_file() {
        return Err(BoardFailure {
            code: 1,
            message: format!("{} is not a board item", path.display()),
        });
    }
    if !script.is_file() {
        return Err(BoardFailure {
            code: 2,
            message: format!("the board's validator is missing at {}", script.display()),
        });
    }

    let scratch = ScratchBoard::create(todo)?;
    scratch.write_candidate(item, content)?;
    validate(script, scratch.path(), workdir)?;

    // The candidate passed the board's own check; only now does the real file
    // change. The write is a rename inside the same directory, so the reader
    // never sees a partial file.
    let staged = todo.join(format!(".{item}.md.staged"));
    std::fs::write(&staged, content).map_err(|error| BoardFailure {
        code: 2,
        message: format!("cannot stage {}: {error}", path.display()),
    })?;
    if let Err(error) = std::fs::rename(&staged, &path) {
        let _ = std::fs::remove_file(&staged);
        return Err(BoardFailure {
            code: 2,
            message: format!("cannot write {}: {error}", path.display()),
        });
    }
    Ok(BoardEdit {
        item: item.to_owned(),
        written: path,
    })
}

/// The path an item id names, after refusing anything that is not a stem.
fn item_path(todo: &Path, item: &str) -> Result<PathBuf, BoardFailure> {
    let valid = !item.is_empty()
        && item != "."
        && item != ".."
        && item.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        });
    if !valid {
        return Err(BoardFailure {
            code: 2,
            message: format!(
                "`{item}` is not a board item id: use letters, digits, `.`, `_` and `-`, \
                 and no path separator"
            ),
        });
    }
    Ok(todo.join(format!("{item}.md")))
}

/// Run `dispatch.py validate` over the scratch board.
fn validate(script: &Path, todo: &Path, workdir: &Path) -> Result<(), BoardFailure> {
    let output = std::process::Command::new("python3")
        .arg(script)
        .arg("--todo-dir")
        .arg(todo)
        .arg("validate")
        .current_dir(workdir)
        .output()
        .map_err(|error| BoardFailure {
            code: 2,
            message: format!("the board's validator could not run: {error}"),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || format!("the board's validator failed ({})", output.status),
            |line| line.strip_prefix("FAIL ").unwrap_or(line).to_owned(),
        );
    // The board's own exit codes: one is a verdict about the items, two is the
    // command that could not run. A validator that cannot run is not a refusal
    // about the edit, and the daemon must not report it as one.
    let code = if output.status.code() == Some(1) {
        1
    } else {
        2
    };
    Err(BoardFailure { code, message })
}

/// A scratch copy of the todo directory, removed when it drops.
///
/// The copy lives at `<board>/<marker>/.board-edit-<id>`, so the board's own reader
/// resolves the checkout from the same two levels up it always does and the
/// tree's `scripts`, `crates` and manifests are still in reach.
struct ScratchBoard {
    root: PathBuf,
    todo: PathBuf,
}

impl ScratchBoard {
    /// Copy every `*.md` item into a fresh scratch directory.
    fn create(todo: &Path) -> Result<Self, BoardFailure> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = todo
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(
                ".board-edit-{}-{nanos}-{sequence}",
                std::process::id()
            ));
        std::fs::create_dir_all(&path).map_err(|error| BoardFailure {
            code: 2,
            message: format!("cannot create the board's scratch directory: {error}"),
        })?;
        let board = Self {
            root: path.clone(),
            todo: path,
        };
        let entries = std::fs::read_dir(todo).map_err(|error| BoardFailure {
            code: 2,
            message: format!("cannot read {}: {error}", todo.display()),
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| BoardFailure {
                code: 2,
                message: format!("cannot read {}: {error}", todo.display()),
            })?;
            let source = entry.path();
            if source.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let name = entry.file_name();
            std::fs::copy(&source, board.todo.join(&name)).map_err(|error| BoardFailure {
                code: 2,
                message: format!("cannot copy {}: {error}", source.display()),
            })?;
        }
        Ok(board)
    }

    /// The scratch todo directory the validator reads.
    fn path(&self) -> &Path {
        &self.todo
    }

    /// Write the candidate over its item's copy in the scratch directory.
    fn write_candidate(&self, item: &str, content: &str) -> Result<(), BoardFailure> {
        let path = self.todo.join(format!("{item}.md"));
        std::fs::write(&path, content).map_err(|error| BoardFailure {
            code: 2,
            message: format!("cannot write the candidate {}: {error}", path.display()),
        })
    }
}

impl Drop for ScratchBoard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_board_edit_refuses_an_id_that_is_not_a_file_stem() {
        let failure = edit_item(
            Path::new("/tmp"),
            Path::new("/tmp/dispatch.py"),
            Path::new("/tmp"),
            "../guarded",
            "x",
        )
        .err()
        .unwrap_or_else(|| panic!("a traversal id must be refused"));
        assert_eq!(failure.code, 2, "{failure}");
        assert!(failure.message.contains("not a board item id"), "{failure}");
    }

    #[test]
    fn a_validator_that_cannot_run_is_not_a_refusal_about_the_edit() -> TestResult {
        let fixture = replen_base::replen_testkit::TempDir::new("replen-board-exit-2")?;
        let todo = fixture.path().join("todo");
        std::fs::create_dir_all(&todo)?;
        std::fs::write(todo.join("U9b3.md"), "title: fixture\n")?;
        let script = fixture.path().join("validate.py");
        std::fs::write(&script, "raise SystemExit(2)\n")?;

        let failure = edit_item(&todo, &script, fixture.path(), "U9b3", "title: changed\n")
            .err()
            .unwrap_or_else(|| panic!("a validator that cannot run must fail"));
        assert_eq!(failure.code, 2, "{failure}");
        assert!(
            failure.message.contains("validator failed"),
            "{}",
            failure.message
        );
        assert_eq!(
            std::fs::read_to_string(todo.join("U9b3.md"))?,
            "title: fixture\n",
            "the item changed although the validator never ran"
        );
        Ok(())
    }

    #[test]
    fn reading_an_item_that_is_not_there_is_a_failure() -> TestResult {
        let directory = replen_base::replen_testkit::TempDir::new("replen-board-read")?;
        let failure = read_item(directory.path(), "missing")
            .err()
            .unwrap_or_else(|| panic!("a missing item must be refused"));
        assert_eq!(failure.code, 2);
        Ok(())
    }
}
