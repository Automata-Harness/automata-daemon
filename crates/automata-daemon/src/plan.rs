//! The board's item edit as the protocol sees it.
//!
//! `plan.edit` is the one protocol method that writes a board row. The write is
//! `automata_cli::board::edit_item`'s, which validates the candidate with the board's
//! own `scripts/coord/dispatch.py validate` before it touches the file. There is
//! no second rule here: a candidate the validator refuses is refused, and the
//! item file stays byte-identical.
//!
//! # The board root is the daemon's
//!
//! The daemon edits the board it serves - the coordinator worktree when one
//! exists, the checkout otherwise - so a client names an item id and content,
//! never a path.

use std::path::Path;

use automata_core::WORKSPACE_MARKER;
use automata_proto::error::{Code, Refusal};
use automata_proto::method::{PlanEdit, PlanEditResult};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// Validate `params.content` with the board's own reader and write it back.
///
/// # Errors
///
/// Returns `invalid_params` with the board's own rule when the candidate is
/// refused - the message names the rule that refused it - and `tool.failed`
/// when the validator cannot run or the file cannot be written. A refusal
/// leaves the item file byte-identical.
pub fn edit(
    todo: &Path,
    script: &Path,
    workdir: &Path,
    params: &PlanEdit,
) -> Result<PlanEditResult, Refusal> {
    let edited =
        automata_cli::board::edit_item(todo, script, workdir, &params.item, &params.content)
            .map_err(|failure| {
                let code = if failure.code == 1 {
                    Code::InvalidParams
                } else {
                    Code::ToolFailed
                };
                Refusal::new(code, bounded(&failure.message))
            })?;
    Ok(PlanEditResult {
        item: edited.item,
        written: edited.written.display().to_string(),
    })
}

/// The todo directory under a board root.
#[must_use]
pub fn todo_dir(board: &Path) -> std::path::PathBuf {
    board.join(WORKSPACE_MARKER).join("todo")
}

/// The board's validator.
#[must_use]
pub fn validator(board: &Path) -> std::path::PathBuf {
    board.join("scripts").join("coord").join("dispatch.py")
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

    /// The fixture's path, which is also the resource U9b3 tracked.
    ///
    /// It is a constant rather than a literal so the `Drop` below and the
    /// builder cannot disagree about what to remove.

    #[test]
    fn bounded_clips_a_long_board_message_at_the_protocol_limit() {
        let long = "x".repeat(MAX_MESSAGE + 20);
        let clipped = bounded(&long);
        assert!(clipped.len() <= MAX_MESSAGE, "{}", clipped.len());
        assert!(clipped.ends_with("..."), "{clipped}");
        assert_eq!(bounded("short"), "short");
    }
}
