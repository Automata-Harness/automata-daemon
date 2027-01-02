//! The session verbs as the protocol sees them: `replay` and `improve`.
//!
//! Both methods are answered by `replen_cli`, the same functions `replen replay` and
//! `replen improve analyse` run. There is no second fold and no second
//! classification here: the daemon hands its workspace root to the shared
//! function and projects its answer into the protocol's shape. A fingerprint a
//! client draws and the line `replen replay` prints are the same fingerprint; the
//! ledger document a client shows is the document `replen improve analyse` writes.
//!
//! # A refusal is the shared function's sentence
//!
//! A session name that is not a directory name is a malformed request
//! (`protocol.invalid_params`), a session with no log is an unknown session
//! (`protocol.unknown_session`), and a log or a record that cannot be read or
//! written is a tool that could not answer (`tool.failed`).

use std::path::Path;

use replen_base::replen_proto::error::{Code, Refusal};
use replen_base::replen_proto::method::{
    DivergenceView, Improve, ImproveResult, Replay, ReplayResult,
};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// Fold one session's log twice and compare the states.
///
/// # Errors
///
/// Returns `protocol.invalid_params` when the session name is not a directory
/// name, `protocol.unknown_session` when no log exists, and `tool.failed` when
/// the log cannot be read or either fold refuses.
pub fn replay(root: &Path, params: &Replay) -> Result<ReplayResult, Refusal> {
    let report = crate::cli::replay::report(root, &params.session).map_err(|error| {
        let message = error.to_string();
        match error {
            crate::cli::replay::ReplayError::InvalidSession(_) => {
                Refusal::invalid_params(bounded(&message))
            }
            crate::cli::replay::ReplayError::NoSession { .. } => {
                Refusal::new(Code::UnknownSession, bounded(&message))
            }
            _ => Refusal::new(
                Code::ToolFailed,
                bounded(&format!("replen replay: {message}")),
            ),
        }
    })?;
    Ok(project(&report))
}

/// Project a CLI replay report into the protocol's answer.
///
/// Split out from [`replay`] so the projection is testable on its own: the
/// wire test uses a scripted backend and never runs this code, and a matching
/// log carries no divergence to project. Replacing the `divergence` field with
/// `None` here would leave every other test green while a mismatch stopped
/// naming where the runs parted, so the projection's own test feeds a
/// synthetic report carrying one.
fn project(report: &crate::cli::replay::Report) -> ReplayResult {
    ReplayResult {
        session: report.session.clone(),
        events: report.events,
        head: report.head.clone(),
        first: report.first.clone(),
        second: report.second.clone(),
        identical: report.identical,
        divergence: report.divergence.as_ref().map(|divergence| DivergenceView {
            line: divergence.line,
            first: divergence.first.clone(),
            second: divergence.second.clone(),
        }),
    }
}

/// Read the four records, write the defect ledger, and return it whole.
///
/// The ledger is written under the daemon's workspace root, and the answer
/// names the file and carries the exact document that was written, so a client
/// shows the ledger rather than deriving a second one.
///
/// # Errors
///
/// Returns `tool.failed` when a record cannot be read, the ledger cannot be
/// rendered, or the file cannot be written.
pub fn improve(root: &Path, _params: Improve) -> Result<ImproveResult, Refusal> {
    let ledger = crate::cli::improve::analyse_workspace(root).map_err(|error| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!("replen improve analyse: {error}")),
        )
    })?;
    let text = ledger.render_json().map_err(|error| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!(
                "replen improve analyse: cannot render the ledger: {error}"
            )),
        )
    })?;
    let path = crate::cli::improve::ledger_path(root);
    ledger.write(&path).map_err(|error| {
        Refusal::new(
            Code::ToolFailed,
            bounded(&format!(
                "replen improve analyse: cannot write {}: {error}",
                path.display()
            )),
        )
    })?;
    Ok(ImproveResult {
        path: path.display().to_string(),
        entries: u64::try_from(ledger.len()).unwrap_or(u64::MAX),
        ledger: text,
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
    use std::error::Error;
    use std::fs;

    use replen_base::replen_core::{SessionId, WORKSPACE_MARKER};
    use replen_base::replen_events::{Actor, EventDraft, Payload, Timestamp};
    use replen_base::replen_store::Store;
    use replen_base::replen_testkit::TempDir;

    use super::*;

    /// A workspace with one real session log and one stored event.
    fn workspace() -> Result<TempDir, Box<dyn Error>> {
        let root = TempDir::new("daemon-replay")?;
        let session = SessionId::parse("sess_0000000000000000000000000a")?;
        let directory = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(session.to_string());
        fs::create_dir_all(&directory)?;
        let mut store = Store::open(directory.join("events.sqlite"))?;
        store.append(&EventDraft::new(
            Timestamp::from_millis(1),
            Actor::User,
            Payload::SessionCreated {
                session,
                title: String::from("replay fixture"),
            },
        ))?;
        store.close()?;
        Ok(root)
    }

    #[test]
    fn replay_reports_two_matching_fingerprints_and_no_divergence() -> Result<(), Box<dyn Error>> {
        let root = workspace()?;
        let answer = replay(
            root.path(),
            &Replay {
                session: String::from("sess_0000000000000000000000000a"),
            },
        )?;
        assert!(answer.identical, "{answer:?}");
        assert_eq!(answer.first, answer.second);
        assert_eq!(answer.events, 1);
        assert_eq!(answer.divergence, None);
        assert_eq!(answer.head, "1");
        Ok(())
    }

    #[test]
    fn replay_names_an_unknown_session_rather_than_an_empty_answer() -> Result<(), Box<dyn Error>> {
        let root = TempDir::new("daemon-replay-absent")?;
        let answer = replay(
            root.path(),
            &Replay {
                session: String::from("fixture"),
            },
        );
        assert!(
            matches!(answer, Err(ref refusal) if refusal.code == Code::UnknownSession),
            "{answer:?}"
        );
        Ok(())
    }

    #[test]
    fn replay_refuses_a_traversing_session_as_invalid_params() -> Result<(), Box<dyn Error>> {
        let root = TempDir::new("daemon-replay-traverse")?;
        let answer = replay(
            root.path(),
            &Replay {
                session: String::from("../etc"),
            },
        );
        assert!(
            matches!(answer, Err(ref refusal) if refusal.code == Code::InvalidParams),
            "{answer:?}"
        );
        Ok(())
    }

    #[test]
    fn improve_writes_the_ledger_and_returns_the_same_document() -> Result<(), Box<dyn Error>> {
        let root = TempDir::new("daemon-improve")?;
        let todo = root.path().join(WORKSPACE_MARKER).join("todo");
        fs::create_dir_all(&todo)?;
        fs::write(
            todo.join("K3.9b.md"),
            "---\nid: K3.9b\nstate: closed\nscope: [\"crates/replen-knowledge/tests/golden.rs\"]\nfindings:\n  - \"the guard is untested; mutating it leaves 7/7 green\"\n---\n\n# K3.9b\n",
        )?;

        let answer = improve(root.path(), Improve {})?;
        let expected = crate::cli::improve::ledger_path(root.path());
        assert_eq!(answer.path, expected.display().to_string());
        assert!(expected.exists(), "the daemon wrote no ledger");
        let written = fs::read_to_string(&expected)?;
        assert_eq!(
            answer.ledger, written,
            "the client must show the document that was written"
        );
        assert!(
            answer.ledger.contains("claim-without-test"),
            "{}",
            answer.ledger
        );
        assert!(answer.entries >= 1);
        Ok(())
    }

    #[test]
    fn the_projection_carries_the_first_divergence() {
        // The wire test uses a scripted backend, so this projection never runs
        // there, and a matching log carries no divergence to project. Replacing
        // the `divergence` field with `None` would leave every other test green
        // while a mismatch stopped naming where the runs parted.
        let report = crate::cli::replay::Report {
            session: String::from("fixture"),
            events: 3,
            head: String::from("3"),
            first: String::from("1111111111111111"),
            second: String::from("2222222222222222"),
            identical: false,
            divergence: Some(crate::cli::replay::Divergence {
                line: 7,
                first: String::from("sessions=1"),
                second: String::from("sessions=2"),
            }),
        };
        let answer = project(&report);
        let Some(divergence) = answer.divergence.clone() else {
            panic!("the projection dropped the divergence: {answer:?}");
        };
        assert_eq!(divergence.line, 7);
        assert_eq!(divergence.first, "sessions=1");
        assert_eq!(divergence.second, "sessions=2");
        assert!(!answer.identical);
        assert_eq!(answer.first, "1111111111111111");
        assert_eq!(answer.second, "2222222222222222");
    }

    #[test]
    fn the_projection_leaves_a_match_without_a_divergence() {
        let report = crate::cli::replay::Report {
            session: String::from("fixture"),
            events: 3,
            head: String::from("3"),
            first: String::from("aaaaaaaaaaaaaaaa"),
            second: String::from("aaaaaaaaaaaaaaaa"),
            identical: true,
            divergence: None,
        };
        let answer = project(&report);
        assert_eq!(answer.divergence, None);
        assert!(answer.identical);
    }

    #[test]
    fn an_unreadable_log_is_a_tool_failure_not_an_unknown_session() -> Result<(), Box<dyn Error>> {
        // The `_` arm of the refusal mapping. A log that exists and cannot be
        // read is a tool that could not answer, not a session nobody created:
        // the two send a reader to different places, so they cannot share a
        // code. A directory where the log should be is exactly that shape.
        let root = TempDir::new("daemon-replay-unreadable")?;
        let log = crate::cli::replay::log_path(root.path(), "fixture");
        fs::create_dir_all(&log)?;
        let answer = replay(
            root.path(),
            &Replay {
                session: String::from("fixture"),
            },
        );
        assert!(
            matches!(answer, Err(ref refusal) if refusal.code == Code::ToolFailed),
            "{answer:?}"
        );
        Ok(())
    }

    /// The event sink a `CallContext` needs, which these methods never use.
    struct NoEvents;

    impl replen_base::replen_proto::server::Publisher for NoEvents {
        fn publish(&self, _event: replen_base::replen_proto::PendingEvent) -> Result<u64, Refusal> {
            Ok(0)
        }

        fn head(&self) -> u64 {
            0
        }
    }

    /// A registry rooted at `root`, which is the production adapter over a
    /// temporary workspace.
    fn registry(root: &std::path::Path) -> crate::server::turn::Registry {
        crate::server::turn::Registry::with_layers(
            std::sync::Arc::new(crate::server::test_support::NoKernels),
            root,
            replen_base::replen_config::Layers::new(),
        )
    }

    fn context() -> replen_base::replen_proto::server::CallContext<'static> {
        replen_base::replen_proto::server::CallContext {
            events: std::sync::Arc::new(NoEvents),
            client: None,
        }
    }

    #[test]
    fn the_registry_adapter_answers_replay_from_the_shared_function() -> Result<(), Box<dyn Error>>
    {
        // The whole item could ship as `unsupported` with every other test
        // green: the tests above call the free functions, and the TUI test
        // supplies a scripted backend. This one goes through the production
        // adapter, so a `Refusal::unsupported` here reds it.
        use replen_base::replen_proto::server::Backend;
        let root = workspace()?;
        let answer = registry(root.path()).replay(
            &context(),
            Replay {
                session: String::from("sess_0000000000000000000000000a"),
            },
        )?;
        assert!(answer.identical, "{answer:?}");
        assert_eq!(answer.events, 1);
        Ok(())
    }

    #[test]
    fn the_registry_adapter_writes_and_answers_the_ledger() -> Result<(), Box<dyn Error>> {
        use replen_base::replen_proto::server::Backend;
        let root = TempDir::new("daemon-improve-adapter")?;
        let todo = root.path().join(WORKSPACE_MARKER).join("todo");
        fs::create_dir_all(&todo)?;
        fs::write(
            todo.join("K3.9b.md"),
            "---\nid: K3.9b\nstate: closed\nscope: [\"crates/replen-knowledge/tests/golden.rs\"]\nfindings:\n  - \"the guard is untested; mutating it leaves 7/7 green\"\n---\n\n# K3.9b\n",
        )?;

        let answer = registry(root.path()).improve(&context(), Improve {})?;
        let written = crate::cli::improve::ledger_path(root.path());
        assert_eq!(answer.path, written.display().to_string());
        let text = fs::read_to_string(&written)?;
        assert_eq!(answer.ledger, text, "the answer is not the file it wrote");
        assert!(text.contains("claim-without-test"), "{text}");
        Ok(())
    }
}
