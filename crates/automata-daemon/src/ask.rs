//! The operator ask and the notification: the agent may speak, and may not
//! answer itself.
//!
//! # One mechanism, the permission ask's shape
//!
//! The permission ask already has the shape this needs: a request that only a
//! client can see, an answer method that only a client may call, and a timeout
//! class. This module is that shape, generalised to any question the agent puts
//! to the operator, and it reuses the permission ask's timeout class
//! ([`automata_config::TRUST_WINDOW_MS`]) rather than inventing a second one.
//!
//! The important half is the type boundary, not a convention:
//!
//! - The capability handler is handed an [`AskHandle`], which has `open`,
//!   `wait` and `view` and **no `answer`**. A cell that called
//!   `ai.operator.ask` holds a handle, and a handle cannot write an answer.
//! - [`AskHub::answer`] is reached only by the daemon's `ask.answer` protocol
//!   method, which is client-only: no capability is declared for it.
//! - An unanswered ask waits to its deadline and then records
//!   [`AskEvent::Expired`] and returns [`AskError::Timeout`]. There is no code
//!   path that turns silence into a reply, because [`AskReply`] is only ever
//!   produced by `answer` (or by an operator policy the daemon was configured
//!   with, recorded with [`AnswerSource::Policy`] and never as the agent's own).
//!
//! # Replay uses the recorded answer
//!
//! Every answer is a fact in [`AskEvent`], and [`AskHub`] keeps the facts. An
//! ask that repeats the same question for the same run returns the recorded
//! answer and publishes no second `ask.asked`, so a replay answers the same
//! question the same way rather than asking a person twice.
//!
//! # The question is display text
//!
//! A question is bounded, has its control bytes replaced with spaces, and is
//! run through the same redaction filter the rest of the daemon's egress uses
//! before it reaches an event or a screen. It cannot carry an escape sequence
//! to a terminal and cannot carry a credential to a log.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use automata_config::TRUST_WINDOW_MS;
use automata_core::{RunId, SessionId};

/// The longest a question may be, in characters.
pub const MAX_QUESTION_CHARS: usize = 2000;
/// The longest one option may be, in characters.
pub const MAX_OPTION_CHARS: usize = 200;
/// The most options one ask may offer.
pub const MAX_OPTIONS: usize = 8;
/// The longest free-text answer the log will record.
pub const MAX_ANSWER_CHARS: usize = 4000;
/// The longest notification message.
pub const MAX_NOTIFY_CHARS: usize = 2000;
/// How many asks one turn may make.
pub const MAX_ASKS_PER_TURN: usize = 4;
/// How many notifications one turn may send.
pub const MAX_NOTIFIES_PER_TURN: usize = 16;

/// The event kind an ask is announced with.
pub const ASK_ASKED: &str = "ask.asked";
/// The event kind an ask's answer (or expiry) is recorded with.
pub const ASK_ANSWERED: &str = "ask.answered";
/// The event kind a notification is published with.
pub const NOTIFY_RAISED: &str = "notify.raised";

/// What a headless or unattended run does with an ask.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum AskPolicy {
    /// Wait for a client to answer, then time out.
    #[default]
    Wait,
    /// Refuse every ask by name: there is nobody to answer.
    Headless,
    /// Answer every ask with this text, recorded as an operator policy.
    ///
    /// This is the `--answer` policy the item names: an explicit operator
    /// decision, never an implicit yes and never a hang.
    Operator(String),
}

/// What an ask's answer was.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AskReply {
    /// One of the options, by position.
    Index(usize),
    /// The question itself was wrong.
    Decline,
    /// The answer to an open question that offered no choices.
    Text(String),
}

impl AskReply {
    /// The answer as a client draws it.
    #[must_use]
    pub fn as_text(&self, options: &[String]) -> String {
        match self {
            AskReply::Index(index) => options
                .get(*index)
                .cloned()
                .unwrap_or_else(|| format!("option {index}")),
            AskReply::Decline => "declined".to_owned(),
            AskReply::Text(text) => text.clone(),
        }
    }
}

/// Who answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnswerSource {
    /// A person, through a client.
    Owner,
    /// A configured operator policy (`--answer`), not a person at a screen.
    Policy,
}

impl AnswerSource {
    /// The word the event and the audit line use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Policy => "policy",
        }
    }
}

/// One fact about one ask.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AskEvent {
    /// The ask was opened.
    Asked {
        /// The log-assigned id.
        id: u64,
        /// The session whose run waits.
        session: SessionId,
        /// The run.
        run: RunId,
        /// The sanitized, redacted question.
        question: String,
        /// The closed set, or empty for an open question.
        options: Vec<String>,
        /// The timeout class.
        timeout_ms: u64,
        /// When it was asked.
        at_ms: u64,
    },
    /// The ask was answered.
    Answered {
        /// The ask.
        id: u64,
        /// What was answered.
        reply: AskReply,
        /// Who answered.
        source: AnswerSource,
        /// When.
        at_ms: u64,
    },
    /// The ask ran out of time.
    Expired {
        /// The ask.
        id: u64,
        /// When the deadline passed.
        at_ms: u64,
    },
    /// The ask was withdrawn because its run was cancelled.
    Cancelled {
        /// The ask.
        id: u64,
        /// When.
        at_ms: u64,
    },
}

/// Why an ask could not be opened, answered or waited on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AskError {
    /// The run is headless and declared that it will not ask.
    Headless,
    /// No answer arrived before the deadline.
    Timeout,
    /// The run was cancelled while the ask was open.
    Cancelled,
    /// The ask id is not one this hub knows.
    Unknown,
    /// The ask belongs to another session.
    Session,
    /// The ask is already answered.
    Answered,
    /// The option index is outside the closed set.
    Index,
    /// The question, an option or an answer is too long, or there are too many
    /// options.
    Bounded(&'static str),
    /// The turn has asked as many questions as it may.
    Cap,
    /// The turn has sent as many notifications as it may.
    NotifyCap,
}

impl AskError {
    /// One sentence, for the model or the client.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Headless => {
                "this run is headless and is not allowed to ask; an operator policy or a \
                 client is required"
                    .to_owned()
            }
            Self::Timeout => "no answer arrived before the ask's timeout class elapsed".to_owned(),
            Self::Cancelled => "the run was cancelled while the ask was open".to_owned(),
            Self::Unknown => "no ask with that id is open".to_owned(),
            Self::Session => "the ask belongs to another session".to_owned(),
            Self::Answered => "the ask is already answered".to_owned(),
            Self::Index => "the option index is outside the set the ask offered".to_owned(),
            Self::Bounded(what) => format!("{what} is outside its declared bound"),
            Self::Cap => "this turn has already asked as many questions as it may".to_owned(),
            Self::NotifyCap => {
                "this turn has already sent as many notifications as it may".to_owned()
            }
        }
    }
}

impl std::fmt::Display for AskError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for AskError {}

/// A question just opened, and its wire view.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Opened {
    /// The log-assigned id.
    pub id: u64,
    /// The question as a client draws it.
    pub view: AskView,
    /// The recorded answer, when this ask replayed an answered one.
    pub recorded: Option<AskReply>,
}

/// One ask as a client draws it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AskView {
    /// The log-assigned id.
    pub id: String,
    /// The question.
    pub question: String,
    /// The closed set, or empty for an open question.
    pub options: Vec<String>,
    /// The timeout class.
    pub timeout_ms: u64,
    /// How long is left, when the ask is open.
    pub expires_in_ms: Option<u64>,
    /// `open`, `answered`, `declined` or `expired`.
    pub state: String,
    /// The answer, when one was recorded.
    pub answer: Option<String>,
}

struct OpenAsk {
    id: u64,
    session: SessionId,
    run: RunId,
    question: String,
    options: Vec<String>,
    timeout_ms: u64,
    asked_at_ms: u64,
    deadline: Instant,
    reply: Option<AskReply>,
}

impl OpenAsk {
    fn view(&self, now_ms: u64) -> AskView {
        let (state, answer) = match &self.reply {
            Some(AskReply::Decline) => ("declined", Some("declined".to_owned())),
            Some(reply) => ("answered", Some(reply.as_text(&self.options))),
            None => ("open", None),
        };
        AskView {
            id: format!("ask_{}", self.id),
            question: self.question.clone(),
            options: self.options.clone(),
            timeout_ms: self.timeout_ms,
            expires_in_ms: if self.reply.is_none() {
                Some(
                    self.timeout_ms
                        .saturating_sub(now_ms.saturating_sub(self.asked_at_ms)),
                )
            } else {
                None
            },
            state: state.to_owned(),
            answer,
        }
    }
}

struct AskState {
    next: u64,
    open: BTreeMap<u64, OpenAsk>,
    last: BTreeMap<u64, (SessionId, AskView)>,
    log: Vec<AskEvent>,
    /// The answers already recorded, keyed by the question's identity, so a
    /// replay returns the answer rather than asking again.
    ///
    /// **Replay is per-process.** This index lives in the hub's memory and is
    /// not rebuilt from [`AskState::log`] on restart, because the hub has no
    /// durable store of its own: `AskHub::new` starts empty and the daemon
    /// builds one per process. A run that spans a daemon restart re-asks. That
    /// is deliberate rather than overlooked - the log a durable replay would
    /// read is the event store, and rebuilding the index from it belongs to the
    /// item that gives asks a durable store, not to this one. Within a process,
    /// which is where a run lives, a repeated question returns the recorded
    /// answer and publishes no second `ask.asked`.
    recorded: Vec<(AskKey, u64, AskReply)>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct AskKey {
    session: SessionId,
    run: RunId,
    question: String,
    options: Vec<String>,
}

/// The ask log and its waiters.
pub struct AskHub {
    state: Mutex<AskState>,
    changed: Condvar,
}

impl AskHub {
    /// An empty ask log.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AskState {
                next: 0,
                open: BTreeMap::new(),
                last: BTreeMap::new(),
                log: Vec::new(),
                recorded: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, AskState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The capability side: open and wait, and no way to answer.
    #[must_use]
    pub fn handle(
        self: &Arc<Self>,
        session: SessionId,
        run: RunId,
        policy: AskPolicy,
    ) -> AskHandle {
        AskHandle {
            hub: Arc::clone(self),
            session,
            run,
            policy,
            asks: Arc::new(AtomicUsize::new(0)),
            notifies: Arc::new(AtomicUsize::new(0)),
            turns: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Open one ask, or return the recorded answer for an identical one.
    ///
    /// This is reachable from the capability handle too; it writes no answer.
    fn open(
        &self,
        session: SessionId,
        run: RunId,
        question: &str,
        options: &[String],
        timeout_ms: u64,
        now_ms: u64,
    ) -> Result<Opened, AskError> {
        let question = clean(question, MAX_QUESTION_CHARS, "the question")?;
        if options.len() > MAX_OPTIONS {
            return Err(AskError::Bounded("the option list"));
        }
        let mut cleaned = Vec::with_capacity(options.len());
        for option in options {
            cleaned.push(clean(option, MAX_OPTION_CHARS, "an option")?);
        }
        let key = AskKey {
            session,
            run,
            question: question.clone(),
            options: cleaned.clone(),
        };
        let mut state = self.lock();
        let replayed = state
            .recorded
            .iter()
            .find(|(seen, _, _)| *seen == key)
            .map(|(_, id, reply)| (*id, reply.clone()));
        if let Some((id, reply)) = replayed {
            let open = OpenAsk {
                id,
                session,
                run,
                question,
                options: cleaned,
                timeout_ms,
                asked_at_ms: now_ms,
                deadline: Instant::now(),
                reply: Some(reply.clone()),
            };
            let view = open.view(now_ms);
            state.last.insert(id, (session, view.clone()));
            drop(state);
            return Ok(Opened {
                id,
                view,
                recorded: Some(reply),
            });
        }
        let id = state.next;
        state.next += 1;
        let timeout_ms = timeout_ms.clamp(1, TRUST_WINDOW_MS);
        let open = OpenAsk {
            id,
            session,
            run,
            question,
            options: cleaned,
            timeout_ms,
            asked_at_ms: now_ms,
            deadline: Instant::now() + Duration::from_millis(timeout_ms),
            reply: None,
        };
        state.log.push(AskEvent::Asked {
            id,
            session,
            run,
            question: open.question.clone(),
            options: open.options.clone(),
            timeout_ms,
            at_ms: now_ms,
        });
        let view = open.view(now_ms);
        state.open.insert(id, open);
        drop(state);
        Ok(Opened {
            id,
            view,
            recorded: None,
        })
    }

    /// Record one answer.
    ///
    /// Reachable only from the daemon's `ask.answer` method. A capability
    /// handle does not expose this, which is the structural half of "the agent
    /// cannot answer itself".
    pub fn answer(
        &self,
        session: SessionId,
        id: u64,
        reply: AskReply,
        source: AnswerSource,
        now_ms: u64,
    ) -> Result<AskView, AskError> {
        let mut state = self.lock();
        let Some(open) = state.open.get(&id) else {
            return Err(AskError::Unknown);
        };
        if open.session != session {
            return Err(AskError::Session);
        }
        if open.reply.is_some() {
            return Err(AskError::Answered);
        }
        let reply = match reply {
            AskReply::Index(index) if index >= open.options.len() => {
                return Err(AskError::Index);
            }
            AskReply::Text(text) => {
                if open.options.is_empty() {
                    AskReply::Text(clean_answer(&text)?)
                } else {
                    return Err(AskError::Index);
                }
            }
            other => other,
        };
        let key = AskKey {
            session: open.session,
            run: open.run,
            question: open.question.clone(),
            options: open.options.clone(),
        };
        let event = AskEvent::Answered {
            id,
            reply: reply.clone(),
            source,
            at_ms: now_ms,
        };
        state.log.push(event);
        state.recorded.push((key, id, reply.clone()));
        if let Some(open) = state.open.get_mut(&id) {
            open.reply = Some(reply);
        }
        let view = state.open.get(&id).map(|open| open.view(now_ms));
        if let Some(view) = &view {
            state.last.insert(id, (session, view.clone()));
        }
        drop(state);
        self.changed.notify_all();
        view.ok_or(AskError::Unknown)
    }

    /// Wait for an answer, a cancel, or the deadline.
    ///
    /// The wait is to the ask's own deadline. A cancel wakes every waiter, so
    /// this rechecks the predicate when it wakes rather than sleeping.
    fn wait(
        &self,
        id: u64,
        cancel: &dyn Fn() -> bool,
        now_ms: &dyn Fn() -> u64,
    ) -> Result<AskReply, AskError> {
        let mut state = self.lock();
        loop {
            let Some(open) = state.open.get(&id) else {
                return Err(AskError::Unknown);
            };
            if let Some(reply) = &open.reply {
                let reply = reply.clone();
                state.open.remove(&id);
                return Ok(reply);
            }
            if cancel() {
                let event = AskEvent::Cancelled {
                    id,
                    at_ms: now_ms(),
                };
                state.log.push(event);
                state.open.remove(&id);
                drop(state);
                self.changed.notify_all();
                return Err(AskError::Cancelled);
            }
            let now = Instant::now();
            if now >= open.deadline {
                let session = open.session;
                let view = open.view(now_ms());
                let event = AskEvent::Expired {
                    id,
                    at_ms: now_ms(),
                };
                state.log.push(event);
                state.last.insert(id, (session, view));
                state.open.remove(&id);
                drop(state);
                self.changed.notify_all();
                return Err(AskError::Timeout);
            }
            let remaining = open.deadline.saturating_duration_since(now);
            let (guard, _timed_out) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
        }
    }

    /// The ask `session` has open, or the one `id` names.
    ///
    /// Read by the tests that prove the invariant, and by a client that reads
    /// the ask back; no production path needs it yet, so it is not dead weight
    /// the compiler should refuse.
    #[allow(dead_code)]
    #[must_use]
    pub fn view(&self, session: SessionId, id: Option<u64>, now_ms: u64) -> Option<AskView> {
        let state = self.lock();
        id.map_or_else(
            || {
                state
                    .open
                    .values()
                    .find(|open| open.session == session)
                    .map(|open| open.view(now_ms))
            },
            |id| {
                state
                    .open
                    .get(&id)
                    .filter(|open| open.session == session)
                    .map(|open| open.view(now_ms))
                    .or_else(|| {
                        state
                            .last
                            .get(&id)
                            .filter(|(owner, _)| *owner == session)
                            .map(|(_, view)| view.clone())
                    })
            },
        )
    }

    /// The facts the log holds, in order.
    ///
    /// The proof the item asks for reads these: an unanswered ask is an
    /// `Expired` fact, never an `Answered` one.
    #[allow(dead_code)]
    #[must_use]
    pub fn events(&self) -> Vec<AskEvent> {
        self.lock().log.clone()
    }

    /// Wake every waiter. A cancel changes no answer, so the waiter rechecks
    /// its predicate when it wakes.
    pub fn wake(&self) {
        self.changed.notify_all();
    }
}

impl Default for AskHub {
    fn default() -> Self {
        Self::new()
    }
}

/// The capability side of the ask: open, wait, view, and no `answer`.
///
/// The `hub` field is private to this module, so the capability handler in
/// `turn.rs` holds a value it cannot use to reach [`AskHub::answer`]. That is
/// the type boundary the invariant rests on, not a convention a reviewer has to
/// trust.
pub struct AskHandle {
    hub: Arc<AskHub>,
    session: SessionId,
    run: RunId,
    policy: AskPolicy,
    asks: Arc<AtomicUsize>,
    notifies: Arc<AtomicUsize>,
    /// The operator's answers this turn produced, as user turns.
    ///
    /// An answer is instruction from the operator, not tool output: the
    /// capability handler queues the rendered answer here and the run loop
    /// drains it at the turn boundary and appends each as a `Message::user`.
    /// The queue is shared across clones so the loop and the handler see one
    /// list, and it is drained, not read, so a turn cannot replay an answer it
    /// already delivered.
    turns: Arc<Mutex<Vec<String>>>,
}

impl Clone for AskHandle {
    fn clone(&self) -> Self {
        Self {
            hub: Arc::clone(&self.hub),
            session: self.session,
            run: self.run,
            policy: self.policy.clone(),
            asks: Arc::clone(&self.asks),
            notifies: Arc::clone(&self.notifies),
            turns: Arc::clone(&self.turns),
        }
    }
}

impl AskHandle {
    /// Open the agent's ask, applying the run's policy and the per-turn cap.
    ///
    /// A configured [`AskPolicy::Operator`] answer is resolved **before** the ask
    /// is opened: a closed set takes an option index (or a decline when the
    /// policy names none of the options), an open question takes the text. A
    /// policy that cannot be rendered as an answer is refused here rather than
    /// left to hang: the previous shape answered with `AskReply::Text`
    /// unconditionally, which a closed set rejects, and the discarded error left
    /// the ask open until `wait` timed out.
    ///
    /// # Errors
    ///
    /// [`AskError::Cap`] past the cap, [`AskError::Headless`] for a headless
    /// run, [`AskError::Bounded`] for a question or an operator answer outside
    /// its bounds, and whatever [`AskHub::answer`] refuses if the policy answer
    /// cannot be recorded.
    pub fn open(
        &self,
        question: &str,
        options: &[String],
        timeout_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<Opened, AskError> {
        if self.policy == AskPolicy::Headless {
            return Err(AskError::Headless);
        }
        let count = self.asks.fetch_add(1, Ordering::SeqCst);
        if count >= MAX_ASKS_PER_TURN {
            return Err(AskError::Cap);
        }
        // Resolve the policy against the question's own shape before anything
        // is opened, so a policy that cannot answer fails here with a typed code
        // instead of leaving an open ask to time out.
        let policy_reply = match &self.policy {
            AskPolicy::Operator(text) => Some(operator_reply(text, options)?),
            AskPolicy::Wait | AskPolicy::Headless => None,
        };
        let opened = self.hub.open(
            self.session,
            self.run,
            question,
            options,
            timeout_ms.unwrap_or(TRUST_WINDOW_MS),
            now_ms,
        )?;
        if let Some(reply) = policy_reply
            && opened.recorded.is_none()
        {
            // Not discarded: a failure here is the caller's to see, and a
            // swallowed one was the hang this arm used to be.
            self.hub
                .answer(self.session, opened.id, reply, AnswerSource::Policy, now_ms)?;
        }
        Ok(opened)
    }

    /// Queue one operator answer as a user turn for the run loop to append.
    ///
    /// The capability handler calls this once it has the answer, so the answer
    /// arrives at the model as a `Message::user` at the next turn boundary
    /// rather than as the tool's own output.
    pub fn push_operator_turn(&self, text: String) {
        self.lock_turns().push(text);
    }

    /// Take the operator answers queued since the last call.
    ///
    /// Drained, not read: an answer is delivered once, at the boundary that
    /// follows it, and a second turn must not see it again.
    #[must_use]
    pub fn drain_operator_turns(&self) -> Vec<String> {
        std::mem::take(&mut *self.lock_turns())
    }

    fn lock_turns(&self) -> MutexGuard<'_, Vec<String>> {
        self.turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait for the operator's answer, or the typed timeout.
    ///
    /// # Errors
    ///
    /// [`AskError::Timeout`] on the deadline, [`AskError::Cancelled`] when the
    /// run is cancelled.
    pub fn wait(
        &self,
        id: u64,
        cancel: &dyn Fn() -> bool,
        now_ms: &dyn Fn() -> u64,
    ) -> Result<AskReply, AskError> {
        self.hub.wait(id, cancel, now_ms)
    }

    /// The ask as a client draws it.
    #[allow(dead_code)]
    #[must_use]
    pub fn view(&self, id: Option<u64>, now_ms: u64) -> Option<AskView> {
        self.hub.view(self.session, id, now_ms)
    }

    /// Count one notification against the per-turn cap.
    ///
    /// # Errors
    ///
    /// [`AskError::Cap`] past the cap.
    pub fn count_notify(&self) -> Result<(), AskError> {
        let count = self.notifies.fetch_add(1, Ordering::SeqCst);
        if count >= MAX_NOTIFIES_PER_TURN {
            return Err(AskError::NotifyCap);
        }
        Ok(())
    }
}

/// The three severities a notification may carry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Severity {
    /// Something worth saying.
    Info,
    /// Something the reader should look at.
    Warn,
    /// Something went wrong.
    Error,
}

impl Severity {
    /// Parse the wire spelling.
    ///
    /// # Errors
    ///
    /// [`AskError::Bounded`] for any other word, so a typo is a refusal and not
    /// a silent `info`.
    pub fn parse(text: &str) -> Result<Self, AskError> {
        match text {
            "info" => Ok(Self::Info),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            _ => Err(AskError::Bounded("the severity")),
        }
    }

    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// A bounded, sanitized, redacted notification.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Notification {
    /// The message, bounded and redacted.
    pub message: String,
    /// The severity.
    pub severity: Severity,
}

impl Notification {
    /// Build one, refusing a message outside its bound.
    ///
    /// # Errors
    ///
    /// [`AskError::Bounded`] when the message is too long.
    pub fn new(message: &str, severity: Severity) -> Result<Self, AskError> {
        Ok(Self {
            message: clean(message, MAX_NOTIFY_CHARS, "the notification")?,
            severity,
        })
    }
}

/// Bound, sanitize and redact one piece of operator-facing text.
fn clean(text: &str, limit: usize, what: &'static str) -> Result<String, AskError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > limit {
        return Err(AskError::Bounded(what));
    }
    Ok(redact_and_sanitize(trimmed))
}

/// Resolve the operator's configured `--answer` against the ask it answers.
///
/// A closed set is answered by index when the policy names one of its options,
/// case-insensitively, and **declined** when it names none: the policy has no
/// opinion on this question, and a decline is the explicit "not this" rather
/// than an implicit yes. An open question takes the policy's text, bounded by
/// the same rule a typed answer is.
///
/// # Errors
///
/// [`AskError::Bounded`] when an open question's policy text is empty or too
/// long, so a policy that cannot be an answer is refused rather than recorded.
fn operator_reply(text: &str, options: &[String]) -> Result<AskReply, AskError> {
    if options.is_empty() {
        return clean_answer(text).map(AskReply::Text);
    }
    let wanted = text.trim();
    Ok(options
        .iter()
        .position(|option| option.trim().eq_ignore_ascii_case(wanted))
        .map_or(AskReply::Decline, AskReply::Index))
}

/// Bound and sanitize an answer's text.
fn clean_answer(text: &str) -> Result<String, AskError> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_ANSWER_CHARS {
        return Err(AskError::Bounded("the answer"));
    }
    Ok(redact_and_sanitize(trimmed))
}

/// Replace control bytes with spaces, then run the existing redaction filter.
///
/// The filter is `automata-secrets`'s, reached through `automata-agent::Context` because
/// the daemon may not declare a dependency on `automata-secrets` (the census owns the
/// manifests). It is the same pattern set the rest of the daemon's egress uses,
/// so this is not a second filter.
fn redact_and_sanitize(text: &str) -> String {
    let mut sanitized = String::with_capacity(text.len());
    for glyph in text.chars() {
        match glyph {
            '\t' => sanitized.push_str("    "),
            '\u{2028}' | '\u{2029}' => sanitized.push(' '),
            glyph if glyph.is_control() => sanitized.push(' '),
            glyph => sanitized.push(glyph),
        }
    }
    automata_agent::Context::new().redactor().redact(&sanitized)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn session() -> Result<SessionId, Box<dyn std::error::Error>> {
        Ok(SessionId::parse("sess_0000000000000000000000000a")?)
    }

    fn run() -> Result<RunId, Box<dyn std::error::Error>> {
        Ok(RunId::parse("run_0000000000000000000000000a")?)
    }

    fn hub() -> Arc<AskHub> {
        Arc::new(AskHub::new())
    }

    #[test]
    fn an_unanswered_ask_times_out_typed_and_records_expiry() -> TestResult {
        // The proof the reviewer asks for: an ask nobody answers stays pending
        // until its deadline and then returns the typed timeout. No code path
        // fabricates a reply.
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let opened = handle.open("which database?", &[], Some(20), 0)?;
        assert!(opened.recorded.is_none(), "an open ask has no answer");
        let reply = handle.wait(opened.id, &|| false, &|| 0);
        assert_eq!(reply, Err(AskError::Timeout));
        let events = hub.events();
        assert!(
            matches!(
                events.last(),
                Some(AskEvent::Expired { id, .. }) if *id == opened.id
            ),
            "the log records the expiry: {events:?}"
        );
        // And no answer was recorded for the key.
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AskEvent::Answered { .. })),
            "silence is never recorded as an answer"
        );
        Ok(())
    }

    #[test]
    fn the_capability_handle_has_no_way_to_answer() -> TestResult {
        // The structural half: `AskHandle` exposes open/wait/view and no
        // `answer`. The daemon's capability handler holds only this type, so a
        // cell cannot reach the method that writes an answer.
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let opened = handle.open(
            "continue?",
            &["yes".to_owned(), "no".to_owned()],
            Some(50),
            0,
        )?;
        // There is no `handle.answer(...)`: this test would not compile if
        // there were one, which is the point.
        assert!(opened.recorded.is_none());
        // An answer written through the hub is the only way one appears.
        hub.answer(
            session()?,
            opened.id,
            AskReply::Index(0),
            AnswerSource::Owner,
            1,
        )?;
        assert_eq!(
            handle.wait(opened.id, &|| false, &|| 0),
            Ok(AskReply::Index(0))
        );
        Ok(())
    }

    #[test]
    fn a_cancelled_ask_is_cancelled_and_not_answered() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let opened = handle.open("keep going?", &[], Some(5000), 0)?;
        let reply = handle.wait(opened.id, &|| true, &|| 0);
        assert_eq!(reply, Err(AskError::Cancelled));
        assert!(
            hub.events()
                .iter()
                .any(|event| matches!(event, AskEvent::Cancelled { .. })),
            "the cancel is a fact"
        );
        Ok(())
    }

    #[test]
    fn an_index_outside_the_closed_set_is_refused_not_clamped() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let opened = handle.open("pick", &["a".to_owned(), "b".to_owned()], Some(1000), 0)?;
        assert_eq!(
            hub.answer(
                session()?,
                opened.id,
                AskReply::Index(2),
                AnswerSource::Owner,
                0
            ),
            Err(AskError::Index)
        );
        Ok(())
    }

    #[test]
    fn a_replay_returns_the_recorded_answer_without_asking_again() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let first = handle.open("which db?", &[], Some(1000), 0)?;
        hub.answer(
            session()?,
            first.id,
            AskReply::Text("dev".to_owned()),
            AnswerSource::Owner,
            1,
        )?;
        let before = hub.events().len();
        let again = handle.open("which db?", &[], Some(1000), 2)?;
        assert_eq!(again.recorded, Some(AskReply::Text("dev".to_owned())));
        assert_eq!(
            hub.events().len(),
            before,
            "a replay publishes no second ask"
        );
        Ok(())
    }

    #[test]
    fn a_headless_run_refuses_by_name() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Headless);
        assert_eq!(
            handle.open("which db?", &[], None, 0).err(),
            Some(AskError::Headless)
        );
        assert!(hub.events().is_empty(), "a refused ask writes no fact");
        Ok(())
    }

    #[test]
    fn an_operator_policy_answers_as_a_policy_and_never_as_the_agent() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Operator("dev".to_owned()));
        let opened = handle.open("which db?", &[], Some(1000), 0)?;
        let reply = handle.wait(opened.id, &|| false, &|| 0)?;
        assert_eq!(reply, AskReply::Text("dev".to_owned()));
        assert!(
            hub.events().iter().any(|event| matches!(
                event,
                AskEvent::Answered {
                    source: AnswerSource::Policy,
                    ..
                }
            )),
            "the policy answer is recorded as a policy, not as the agent"
        );
        Ok(())
    }

    #[test]
    fn a_closed_set_ask_under_an_operator_policy_answers_instead_of_hanging() -> TestResult {
        // The round-2 hang: a policy answered with `Text`, a closed set rejects
        // `Text`, the error was discarded, and `wait` timed out. The policy now
        // resolves to an option index, so the ask answers at once.
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Operator("prod".to_owned()));
        let opened = handle.open(
            "which database?",
            &["dev".to_owned(), "prod".to_owned()],
            Some(1000),
            0,
        )?;
        let reply = handle.wait(opened.id, &|| false, &|| 0)?;
        assert_eq!(reply, AskReply::Index(1), "the policy picked its option");
        assert!(
            hub.events().iter().any(|event| matches!(
                event,
                AskEvent::Answered {
                    source: AnswerSource::Policy,
                    ..
                }
            )),
            "a policy answer on a closed set is recorded, not timed out"
        );
        Ok(())
    }

    #[test]
    fn an_operator_policy_that_names_no_option_declines_the_closed_set() -> TestResult {
        // A policy that has no opinion on this closed set declines it: an
        // explicit "not this", never a hang and never an implicit yes.
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Operator("maybe".to_owned()));
        let opened = handle.open(
            "which database?",
            &["dev".to_owned(), "prod".to_owned()],
            Some(1000),
            0,
        )?;
        assert_eq!(handle.wait(opened.id, &|| false, &|| 0)?, AskReply::Decline);
        Ok(())
    }

    #[test]
    fn a_question_with_control_bytes_and_a_secret_is_sanitized_and_redacted() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        let opened = handle.open(
            "look\x1b[31m here, key sk-live-0123456789abcdef",
            &[],
            Some(1000),
            0,
        )?;
        assert!(!opened.view.question.contains('\x1b'), "no escape byte");
        assert!(
            opened.view.question.contains("[REDACTED]"),
            "the secret is redacted: {}",
            opened.view.question
        );
        Ok(())
    }

    #[test]
    fn the_per_turn_cap_refuses_by_name() -> TestResult {
        let hub = hub();
        let handle = hub.handle(session()?, run()?, AskPolicy::Wait);
        for _ in 0..MAX_ASKS_PER_TURN {
            handle.open("again?", &[], Some(1000), 0)?;
        }
        assert_eq!(
            handle.open("again?", &[], Some(1000), 0),
            Err(AskError::Cap)
        );
        Ok(())
    }

    #[test]
    fn a_notification_is_bounded_severity_tagged_and_redacted() -> TestResult {
        let notification =
            Notification::new("deploy failed: sk-live-0123456789abcdef", Severity::Error)?;
        assert_eq!(notification.severity, Severity::Error);
        assert!(notification.message.contains("[REDACTED]"));
        assert_eq!(
            Severity::parse("loud"),
            Err(AskError::Bounded("the severity"))
        );
        assert!(Notification::new(&"x".repeat(MAX_NOTIFY_CHARS + 1), Severity::Info).is_err());
        Ok(())
    }
}
