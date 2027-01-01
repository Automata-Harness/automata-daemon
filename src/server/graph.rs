//! The code graph's rebuild as the protocol sees it.
//!
//! `graph.rebuild` is answered by `crate::cli::graph::rebuild_workspace`, the same
//! pass `replen graph rebuild` runs. There is no second indexer and no second
//! report here: the daemon hands the workspace root to the shared function and
//! projects its report into the protocol's shape.
//!
//! # The rebuild writes, and the client names no path
//!
//! The graph lives in the workspace's index directory, derived from the root
//! the daemon serves. A client cannot name another tree, and it cannot keep a
//! stale row: the shared pass empties the graph before it walks, so a file that
//! disappeared does not survive as an answer.

use std::path::Path;

use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{GraphFailureView, GraphRebuildResult};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// Empty the graph and index the workspace's projects again.
///
/// # Errors
///
/// Returns `tool.failed` when the registry cannot be read, the graph cannot be
/// opened, or the pass fails. A file the extractor refuses is a row in the
/// result, not a refusal.
pub fn rebuild(root: &Path) -> Result<GraphRebuildResult, Refusal> {
    let report = crate::cli::graph::rebuild_workspace(root).map_err(|message| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!("replen graph rebuild: {message}")),
        )
    })?;
    Ok(GraphRebuildResult {
        discovered: report.discovered,
        parsed: report.parsed,
        skipped: report.skipped,
        failed: report
            .failed
            .into_iter()
            .map(|failure| GraphFailureView {
                file: failure.file,
                reason: failure.reason,
            })
            .collect(),
        symbols: report.symbols,
        edges: report.edges,
        labels: report.labels,
        unresolved: report.unresolved,
        commit: report.commit,
    })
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

    use replen_base::replen_testkit::TempDir;

    #[test]
    fn a_rebuild_of_a_workspace_that_is_not_one_is_a_tool_failure() {
        let directory =
            TempDir::new("daemon-graph-rebuild").unwrap_or_else(|error| panic!("fixture: {error}"));
        let refusal = rebuild(directory.path())
            .err()
            .unwrap_or_else(|| panic!("an empty directory is not a workspace"));
        assert_eq!(refusal.code, Code::ToolFailed, "{refusal:?}");
        assert!(
            refusal.message.contains("replen graph rebuild:"),
            "the refusal does not name the verb: {}",
            refusal.message
        );
    }

    #[test]
    fn bounded_clips_a_long_rebuild_message_at_the_protocol_limit() {
        let long = "x".repeat(MAX_MESSAGE + 20);
        let clipped = bounded(&long);
        assert!(clipped.len() <= MAX_MESSAGE, "{}", clipped.len());
        assert!(clipped.ends_with("..."), "{clipped}");
        assert_eq!(bounded("short"), "short");
    }
}
