//! The daemon's permission-broker ask hub.
//!
//! A capability whose policy decision is `ask` blocks on a pending ask here.
//! The run's asker publishes `permission.asked`, waits on the hub's condition
//! variable, and returns the grant (or denial) when a client answers through
//! `permissions.answer`. Session grants are remembered for the rest of the
//! session; a once grant authorizes only the waiting call.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use automata_core::SessionId;
use automata_permissions::{Action, Answer, Grant, Lifetimes, Request, Resource};
use automata_proto::method::PermissionAnswer;

/// How long one `allow once` grant stays usable.
const ONCE_MS: u64 = 120_000;
/// How long one `allow session` grant stays usable.
const SESSION_MS: u64 = 8 * 60 * 60 * 1_000;
/// How long a workspace grant would live, when a caller offers one.
const WORKSPACE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;

/// What a waiting capability call saw.
#[derive(Debug, Clone)]
pub enum WaitOutcome {
    /// The operator answered allow; the grant is carried for the waiter.
    Allowed {
        /// The answer as recorded.
        answer: PermissionAnswer,
    },
    /// The operator refused the request.
    Deny,
    /// The ask's deadline passed without an answer.
    Timeout,
    /// The run was cancelled while the ask was pending.
    Cancelled,
}

/// The pending permission asks and the session grants answered in this daemon.
#[derive(Debug)]
pub struct PermissionHub {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug)]
struct State {
    next: u64,
    open: BTreeMap<u64, OpenAsk>,
    grants: BTreeMap<SessionId, Vec<Grant>>,
    /// Workspace/global grants answered in this daemon. They are held in
    /// memory only and never written into repository configuration.
    shared_grants: Vec<Grant>,
}

#[derive(Debug)]
struct OpenAsk {
    session: SessionId,
    action: Action,
    resource: Resource,
    deadline: Instant,
    reply: Option<PermissionAnswer>,
}

impl PermissionHub {
    /// An empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                next: 1,
                open: BTreeMap::new(),
                grants: BTreeMap::new(),
                shared_grants: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A session grant already answered for this request, when still valid.
    #[must_use]
    pub fn grant_for(&self, session: SessionId, request: &Request, now_ms: u64) -> Option<Grant> {
        let state = self.lock();
        if let Some(grant) = state
            .shared_grants
            .iter()
            .find(|grant| grant.matches(request) && !grant.is_expired(now_ms))
        {
            return Some(grant.clone());
        }
        state
            .grants
            .get(&session)?
            .iter()
            .find(|grant| grant.matches(request) && !grant.is_expired(now_ms))
            .cloned()
    }

    /// Open one pending permission ask and return its `perm_N` handle.
    pub fn open(
        &self,
        session: SessionId,
        action: Action,
        resource: Resource,
        timeout_ms: u64,
    ) -> String {
        let mut state = self.lock();
        let id = state.next;
        state.next += 1;
        state.open.insert(
            id,
            OpenAsk {
                session,
                action,
                resource,
                deadline: Instant::now() + Duration::from_millis(timeout_ms),
                reply: None,
            },
        );
        format!("perm_{id}")
    }

    /// Record a client's answer for one pending ask.
    pub fn answer(&self, ask: &str, answer: PermissionAnswer, now_ms: u64) -> bool {
        let Some(id) = ask
            .strip_prefix("perm_")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return false;
        };
        let mut state = self.lock();
        let Some(open) = state.open.get_mut(&id) else {
            return false;
        };
        if open.reply.is_some() {
            return false;
        }
        let session = open.session;
        let action = open.action;
        let resource = open.resource.clone();
        let lifetimes = Lifetimes {
            once_ms: ONCE_MS,
            session_ms: SESSION_MS,
            workspace_ms: WORKSPACE_MS,
        };
        let permissions_answer = match answer {
            PermissionAnswer::AllowOnce => Answer::Once,
            PermissionAnswer::AllowSession => Answer::Session,
            PermissionAnswer::AllowWorkspace => Answer::Workspace,
            PermissionAnswer::AllowGlobal => Answer::Global,
            PermissionAnswer::Deny => Answer::Deny,
        };
        let grant = Grant::from_answer(action, &resource, permissions_answer, now_ms, lifetimes);
        open.reply = Some(answer);
        if matches!(
            answer,
            PermissionAnswer::AllowWorkspace | PermissionAnswer::AllowGlobal
        ) && let Some(grant) = grant
        {
            state.shared_grants.push(grant);
        } else if answer == PermissionAnswer::AllowSession
            && let Some(grant) = grant
        {
            state.grants.entry(session).or_default().push(grant);
        }
        drop(state);
        self.changed.notify_all();
        true
    }

    /// Wait for one pending ask's answer, cancellation, or deadline.
    pub fn wait(&self, ask: &str, cancel: &dyn Fn() -> bool) -> WaitOutcome {
        let Some(id) = ask
            .strip_prefix("perm_")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return WaitOutcome::Deny;
        };
        let mut state = self.lock();
        loop {
            let Some(open) = state.open.get(&id) else {
                return WaitOutcome::Deny;
            };
            if let Some(reply) = open.reply {
                state.open.remove(&id);
                return match reply {
                    PermissionAnswer::Deny => WaitOutcome::Deny,
                    other => WaitOutcome::Allowed { answer: other },
                };
            }
            if cancel() {
                state.open.remove(&id);
                return WaitOutcome::Cancelled;
            }
            let now = Instant::now();
            if now >= open.deadline {
                state.open.remove(&id);
                return WaitOutcome::Timeout;
            }
            let remaining = open.deadline.saturating_duration_since(now);
            let (guard, _) = self
                .changed
                .wait_timeout(state, remaining.min(Duration::from_millis(100)))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
        }
    }

    /// Wake every waiting asker so a cancel is observed promptly.
    pub fn wake(&self) {
        self.changed.notify_all();
    }
}

impl Default for PermissionHub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use automata_permissions::Request;

    #[test]
    fn workspace_and_global_answers_share_grants_across_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("permission-hub")?;
        let request = Request::parse("fs.write", "allowed.txt", root.path())?;
        let hub = PermissionHub::new();
        let first = SessionId::generate();
        let second = SessionId::generate();
        let ask = hub.open(first, request.action(), request.resource().clone(), 60_000);
        assert!(hub.answer(&ask, PermissionAnswer::AllowWorkspace, 1_000));
        assert!(hub.grant_for(second, &request, 2_000).is_some());
        let ask = hub.open(first, request.action(), request.resource().clone(), 60_000);
        assert!(hub.answer(&ask, PermissionAnswer::AllowGlobal, 2_000));
        assert!(hub.grant_for(second, &request, 3_000).is_some());
        Ok(())
    }

    #[test]
    fn a_once_answer_does_not_persist_a_grant() -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("permission-hub-once")?;
        let request = Request::parse("fs.write", "allowed.txt", root.path())?;
        let hub = PermissionHub::new();
        let session = SessionId::generate();
        let ask = hub.open(
            session,
            request.action(),
            request.resource().clone(),
            60_000,
        );
        assert!(hub.answer(&ask, PermissionAnswer::AllowOnce, 1_000));
        assert!(hub.grant_for(session, &request, 2_000).is_none());
        Ok(())
    }
    #[test]
    fn concurrent_permission_answers_accept_exactly_one_once_answer()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, Barrier};

        let root = automata_testkit::TempDir::new("permission-hub-race")?;
        let request = Request::parse("fs.write", "allowed.txt", root.path())?;
        let hub = Arc::new(PermissionHub::new());
        let session = SessionId::generate();
        let ask = hub.open(
            session,
            request.action(),
            request.resource().clone(),
            60_000,
        );
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let hub = Arc::clone(&hub);
            let barrier = Arc::clone(&barrier);
            let ask = ask.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                hub.answer(&ask, PermissionAnswer::AllowOnce, 1_000)
            }));
        }
        let accepted: u32 = handles
            .into_iter()
            .map(|handle| u32::from(handle.join().expect("answer thread")))
            .sum();
        assert_eq!(accepted, 1, "one ask accepts exactly one answer");
        assert!(
            !hub.answer(&ask, PermissionAnswer::Deny, 1_100),
            "a late duplicate answer is refused"
        );
        assert!(
            hub.grant_for(session, &request, 1_200).is_none(),
            "a once answer persists no session grant"
        );
        Ok(())
    }
}
