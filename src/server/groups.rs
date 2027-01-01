//! The group and policy rules for deferred jobs.
//!
//! A deferred call is one job. Left alone, each terminal job is its own wake.
//! A `group` is the handful of calls that belong to one piece of work - a
//! suite, a build, a language-server pass - and the rule is that the turn is
//! woken once for the group, not once per member.
//!
//! The two rules that are easy to get wrong, and are the reason this is a
//! module rather than a condition in the turn loop:
//!
//! - **The window opens on the first completion**, not when the group is
//!   created. A group whose only job hangs has no completion, so it has no
//!   window and never flushes empty every timeout.
//! - **A flush ends one window, not the group.** Members that are still
//!   running stay; the next completion opens the next window. A steady stream
//!   of completions cannot keep pushing the flush out.
//!
//! The policies are the closed values `queue`, `interrupt` and `ignore`. They
//! are values, not callables: a callback that fires after the cell has ended
//! would race the next cell in a one-cell interpreter, and "what to do when a
//! job ends" is a rule a function can compute, so `SPEC.md` section 4 keeps it
//! out of model code. Defaults are `on_success = queue`, `on_error = queue`,
//! `on_cancel = ignore`; a success never interrupts.
//!
//! The group is session-scoped. The book is keyed by session first, so a group
//! named `build` in one session and a group named `build` in another never
//! share a window or a member.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use replen_base::replen_agent::Millis;
use replen_base::replen_errors::ErrorCode;
use replen_base::replen_kernel::capability::JobOutcome;
use replen_base::replen_proto::serde_json::Value;

use crate::server::turn::{Batch, JobReport};

/// The default number of results one turn may carry.
pub const DEFAULT_BATCH_CAP: usize = 8;

/// How many times one job may wake its model on a milestone.
///
/// A wake is a turn and a turn costs tokens. Three is the default the design
/// names: enough to hear about a build's phases, few enough that a chatty
/// command cannot turn its log into a conversation.
pub const DEFAULT_WAKE_CAP: u32 = 3;

/// When a job's progress is allowed to wake the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WakeMode {
    /// Only the terminal state wakes. Progress updates the TUI and is not a
    /// turn. This is the default: a line is for the operator.
    #[default]
    Terminal,
    /// A matching `wake_on` milestone may wake, up to the job's cap.
    Milestones,
}

impl WakeMode {
    /// Parse the `wake_mode` value.
    fn parse(value: &Value) -> Result<Self, StrategyError> {
        match value.as_str() {
            Some("terminal") => Ok(Self::Terminal),
            Some("milestones") => Ok(Self::Milestones),
            Some(other) => Err(StrategyError::new(format!(
                "`wake_mode` must be terminal or milestones; `{other}` is neither"
            ))),
            None => Err(StrategyError::new(
                "`wake_mode` must be the string terminal or milestones",
            )),
        }
    }
}

/// What a progress line must match to be a milestone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeOn {
    /// A line that contains this text.
    Line(String),
    /// The line at this 1-based position in the job's progress.
    Threshold(u32),
}

impl WakeOn {
    /// Parse the `wake_on` value: a non-empty string is a line pattern, a
    /// positive integer is a progress threshold.
    fn parse(value: &Value) -> Result<Self, StrategyError> {
        if let Some(pattern) = value.as_str() {
            if pattern.is_empty() {
                return Err(StrategyError::new(
                    "`wake_on` is a line pattern or a progress threshold, and an empty pattern matches every line",
                ));
            }
            return Ok(Self::Line(pattern.to_owned()));
        }
        if let Some(threshold) = value.as_u64() {
            let threshold = u32::try_from(threshold).map_err(|_| {
                StrategyError::new("`wake_on` threshold is larger than a job can report")
            })?;
            if threshold == 0 {
                return Err(StrategyError::new(
                    "`wake_on` threshold is 1-based; zero is not a progress line",
                ));
            }
            return Ok(Self::Threshold(threshold));
        }
        Err(StrategyError::new(
            "`wake_on` must be a line pattern (a string) or a progress threshold (a positive integer)",
        ))
    }

    /// Whether this line is the declared milestone.
    fn matches(&self, line: &str, index: u32) -> bool {
        match self {
            Self::Line(pattern) => line.contains(pattern),
            Self::Threshold(threshold) => index == *threshold,
        }
    }
}

/// One progress line that crossed its job's declaration.
///
/// A milestone is carried in the batch, not in the group window: it is not a
/// member's terminal state and it does not close a window. It is delivered on
/// the same boundary as a terminal report, so the turn it wakes is the daemon's
/// ordinary wake turn and there is no second scheduler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Milestone {
    /// The call id the job answers.
    pub id: String,
    /// The line that matched.
    pub line: String,
    /// The 1-based position of the line in the job's progress.
    pub index: u32,
}

/// What one job's progress has said so far.
#[derive(Clone, Copy, Debug, Default)]
struct ProgressState {
    /// How many lines have arrived.
    lines: u32,
    /// How many of them woke the model.
    wakes: u32,
}

/// What the caller asked to happen when one job ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Add the result to the pending batch.
    #[default]
    Queue,
    /// Flush the group at once and cancel the turn in flight. A success never
    /// takes this branch.
    Interrupt,
    /// Record the terminal state and do not wake for it.
    Ignore,
}

impl Policy {
    /// Parse one policy value from a call argument.
    fn parse(field: &str, value: &Value) -> Result<Self, StrategyError> {
        let Some(word) = value.as_str() else {
            return Err(StrategyError::new(format!(
                "`{field}` must be one of queue, interrupt, ignore; a non-string value is not a policy"
            )));
        };
        match word {
            "queue" => Ok(Self::Queue),
            "interrupt" => Ok(Self::Interrupt),
            "ignore" => Ok(Self::Ignore),
            other => Err(StrategyError::new(format!(
                "`{field}` must be one of queue, interrupt, ignore; `{other}` is not a policy"
            ))),
        }
    }
}

/// One named group, as the call declared it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupSpec {
    /// The name the group is scoped by, within its session.
    pub name: String,
    /// How long after the first completion the window stays open.
    pub timeout: Millis,
    /// How many results one flush may carry.
    pub batch_cap: usize,
}

impl GroupSpec {
    /// Parse the `group` argument.
    ///
    /// The shape is `{name, timeout}`: `name` is a non-empty string, `timeout`
    /// is seconds (a positive integer or fraction), and `batch_cap` is the
    /// optional positive integer the flush is split at, defaulting to
    /// [`DEFAULT_BATCH_CAP`]. Every other key is refused: a typo that silently
    /// left the timeout at a default would be a window nobody asked for.
    fn parse(value: &Value) -> Result<Self, StrategyError> {
        let Some(mut object) = value.as_object().cloned() else {
            return Err(StrategyError::new(
                "`group` must be an object such as {name = 'build', timeout = 30}",
            ));
        };
        let name = object
            .remove("name")
            .and_then(|value| value.as_str().map(str::to_owned))
            .filter(|name| !name.is_empty())
            .ok_or_else(|| StrategyError::new("`group.name` must be a non-empty string"))?;
        let seconds = object
            .remove("timeout")
            .and_then(|value| value.as_f64())
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .ok_or_else(|| {
                StrategyError::new("`group.timeout` must be a positive number of seconds")
            })?;
        let duration = Duration::try_from_secs_f64(seconds).map_err(|_| {
            StrategyError::new("`group.timeout` is outside the range a window can carry")
        })?;
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        if millis == 0 {
            return Err(StrategyError::new(
                "`group.timeout` is seconds and must be at least one millisecond",
            ));
        }
        let batch_cap = object
            .remove("batch_cap")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|cap| *cap > 0)
                    .and_then(|cap| usize::try_from(cap).ok())
                    .ok_or_else(|| {
                        StrategyError::new(
                            "`group.batch_cap` must be a positive integer when given",
                        )
                    })
            })
            .transpose()?
            .unwrap_or(DEFAULT_BATCH_CAP);
        if let Some(key) = object.keys().next() {
            return Err(StrategyError::new(format!(
                "`group.{key}` is not a group option; the options are name, timeout and batch_cap"
            )));
        }
        Ok(Self {
            name,
            timeout: Millis::from_millis(millis),
            batch_cap,
        })
    }
}

/// A window timeout in the caller's unit, for a refusal sentence.
///
/// The caller writes `group.timeout` in seconds (`GroupSpec::parse`), so a
/// refusal that repeats the existing declaration must speak seconds too. The
/// internal `Millis` value is an implementation detail and printing it would
/// tell a caller who wrote `0.5` that the group has a 500 ms window.
const fn timeout_seconds(timeout: Millis) -> f64 {
    Duration::from_millis(timeout.as_millis()).as_secs_f64()
}

/// Everything one call declared about its completion, or the defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallStrategy {
    /// The group this job joins, if any. No group is `instant`.
    pub group: Option<GroupSpec>,
    /// What a success does. `interrupt` is accepted and behaves as `queue`:
    /// a success never interrupts.
    pub on_success: Policy,
    /// What an error does.
    pub on_error: Policy,
    /// What a cancellation does.
    pub on_cancel: Policy,
    /// What progress line is a milestone, when the caller declared one.
    pub wake_on: Option<WakeOn>,
    /// Whether progress may wake at all. `Terminal` by default.
    pub wake_mode: WakeMode,
    /// How many milestone wakes one job may cause.
    pub wake_cap: u32,
}

impl Default for CallStrategy {
    /// The defaults a call that named no policy gets.
    ///
    /// The `on_success` and `on_error` defaults are `Queue`; the `on_cancel`
    /// default is `Ignore`, not `Policy::default()`. A type-level default that
    /// matched the enum's default would silently queue every cancellation, so
    /// the three fields are written here rather than derived.
    fn default() -> Self {
        Self {
            group: None,
            on_success: Policy::Queue,
            on_error: Policy::Queue,
            on_cancel: Policy::Ignore,
            wake_on: None,
            wake_mode: WakeMode::Terminal,
            wake_cap: DEFAULT_WAKE_CAP,
        }
    }
}

impl CallStrategy {
    /// Take the reserved keys out of one call's arguments.
    ///
    /// The keys are `group`, `on_success`, `on_error`, `on_cancel`, `wake_on`,
    /// `wake_mode` and `wake_cap`. They are call options, not capability
    /// arguments, so they are removed before the bridge validates the call:
    /// `proc.bash` does not declare them and would refuse the call as an
    /// unknown argument. The options are only meaningful for a deferred call;
    /// the caller checks `background` before it asks.
    ///
    /// This is the dynamic path the generated `ai.lsp` and skill worker stubs
    /// do not spell yet. Their signatures carry the capability's own arguments
    /// and, at most, `background`; `group`, `on_success`, `on_error`,
    /// `on_cancel`, `wake_on`, `wake_mode` and `wake_cap` reach this method
    /// because the host parses them from the wire for every deferred call. A
    /// stub that spells all seven is a docs-surface change (R2.26e), not a
    /// second parser here, and a stub that does not is still deferred and still
    /// policy-bearing.
    ///
    /// # Errors
    ///
    /// Returns [`StrategyError`] when a key is present with a value outside its
    /// closed shape.
    pub fn take(arguments: &mut Value) -> Result<Self, StrategyError> {
        let Some(object) = arguments.as_object() else {
            return Ok(Self::default());
        };
        // Parse every value before anything is removed: a refused option
        // leaves the arguments as they arrived, so the refusal names the value
        // the caller actually wrote.
        let group = object.get("group").map(GroupSpec::parse).transpose()?;
        let on_success = object
            .get("on_success")
            .map(|value| Policy::parse("on_success", value))
            .transpose()?
            .unwrap_or(Policy::Queue);
        let on_error = object
            .get("on_error")
            .map(|value| Policy::parse("on_error", value))
            .transpose()?
            .unwrap_or(Policy::Queue);
        let on_cancel = object
            .get("on_cancel")
            .map(|value| Policy::parse("on_cancel", value))
            .transpose()?
            .unwrap_or(Policy::Ignore);
        let wake_on = object.get("wake_on").map(WakeOn::parse).transpose()?;
        let wake_mode = object
            .get("wake_mode")
            .map(WakeMode::parse)
            .transpose()?
            .unwrap_or_default();
        let wake_cap = object
            .get("wake_cap")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|cap| *cap > 0)
                    .and_then(|cap| u32::try_from(cap).ok())
                    .ok_or_else(|| {
                        StrategyError::new("`wake_cap` must be a positive integer when given")
                    })
            })
            .transpose()?
            .unwrap_or(DEFAULT_WAKE_CAP);
        if let Some(object) = arguments.as_object_mut() {
            object.remove("group");
            object.remove("on_success");
            object.remove("on_error");
            object.remove("on_cancel");
            object.remove("wake_on");
            object.remove("wake_mode");
            object.remove("wake_cap");
        }
        Ok(Self {
            group,
            on_success,
            on_error,
            on_cancel,
            wake_on,
            wake_mode,
            wake_cap,
        })
    }

    /// The policy for one terminal class.
    const fn policy(&self, terminal: Terminal) -> Policy {
        match terminal {
            Terminal::Success => match self.on_success {
                // A success never interrupts. The value is in the closed set,
                // so it parses; the branch is what makes the sentence true.
                Policy::Interrupt => Policy::Queue,
                other => other,
            },
            Terminal::Error => self.on_error,
            Terminal::Cancelled => self.on_cancel,
        }
    }

    /// Whether this terminal state wakes the turn at once and stops it.
    fn interrupts(&self, terminal: Terminal) -> bool {
        terminal != Terminal::Success && self.policy(terminal) == Policy::Interrupt
    }
}

/// How one job ended, in the three classes a policy can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    /// The capability returned a value.
    Success,
    /// The capability refused.
    Error,
    /// The capability was cancelled, by the model or by teardown.
    Cancelled,
}

impl Terminal {
    /// Classify one job outcome.
    ///
    /// Cancellation is the catalog's `tool.cancelled`, which is the one code a
    /// later kill path is required to produce. A refusal from a killed
    /// process that reports `tool.failed` is an error: the kernel does not
    /// claim a cancellation it did not type.
    pub(crate) fn of(outcome: &JobOutcome) -> Self {
        match outcome {
            JobOutcome::Returned(_) => Self::Success,
            JobOutcome::Refused(error) if error.code == ErrorCode::ToolCancelled.as_str() => {
                Self::Cancelled
            }
            JobOutcome::Refused(_) => Self::Error,
        }
    }
}

/// Why a flush happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushReason {
    /// A job with no group reached its terminal state.
    Instant,
    /// Every member of the group is terminal.
    AllDone,
    /// The window opened on a completion and then ran out.
    Timeout,
    /// A member's `on_error` is `interrupt`.
    Error,
    /// A member's `on_cancel` is `interrupt`.
    Cancelled,
}

impl FlushReason {
    /// The one word the `jobs.flush` record carries.
    ///
    /// The record's closed set is three words, because replay only needs to
    /// know why the window closed: a group that was all done, one whose window
    /// ran out, or one a failure stopped. A cancellation is the interrupt
    /// class's second member and records as `error`, which is the same class
    /// the wake turn's stop reason draws from.
    pub const fn record(self) -> &'static str {
        match self {
            Self::Instant | Self::AllDone => "all_done",
            Self::Timeout => "timeout",
            Self::Error | Self::Cancelled => "error",
        }
    }

    /// The sentence the wake message adds for a flush that needs one.
    fn note(self, group: Option<&str>) -> Option<String> {
        match self {
            Self::Instant | Self::AllDone => None,
            Self::Timeout => {
                let group = group.unwrap_or("the group");
                Some(format!(
                    "The window for group `{group}` ran out before every member finished."
                ))
            }
            Self::Error => Some(format!(
                "Group `{}` flushed at once because a member failed.",
                group.unwrap_or("the group")
            )),
            Self::Cancelled => Some(format!(
                "Group `{}` flushed at once because a member was cancelled.",
                group.unwrap_or("the group")
            )),
        }
    }
}

/// The one message a flush records, and the turns it becomes.
///
/// `ids` is the flush's reports in **completion order** - the order the jobs
/// reached the sink - and `order` is the turns the flush is delivered as, each
/// inner list in delivery order. The two differ only when an interrupt moves
/// the report that stopped the turn to the front, or when the batch cap splits
/// one flush across several turns. The record exists so a replay follows this
/// list instead of re-coalescing by a live clock: one flush is one message even
/// when its cap chunks the delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlushRecord {
    /// `all_done`, `timeout` or `error`.
    pub reason: &'static str,
    /// Every id the flush covers, in completion order.
    pub ids: Vec<String>,
    /// The turns the flush is delivered as, in delivery order.
    pub order: Vec<Vec<String>>,
}

/// A named cut: the batch cap split one flush and left results behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The group the cut belongs to.
    pub group: String,
    /// The cap that split the flush.
    pub cap: usize,
    /// Reports still waiting when this flush was taken.
    pub remaining: usize,
}

/// One flush's worth of reports, and what asked for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flush {
    /// The reports this flush delivers in the turn it was taken for.
    pub reports: Vec<JobReport>,
    /// The one log record for this flush.
    ///
    /// `None` for the tail of a flush already recorded: a capped flush is one
    /// message even though its overflow is delivered by later turns.
    pub record: Option<FlushRecord>,
    /// What closed the window.
    pub reason: FlushReason,
    /// The group the flush belongs to, when it has one.
    pub group: Option<String>,
    /// The named cut, when the batch cap split the flush.
    pub cut: Option<Cut>,
    /// Whether this flush must also cancel the turn in flight.
    pub interrupt: bool,
}

/// One open group in one session.
#[derive(Debug)]
struct GroupWindow {
    /// The declaration the first call fixed for the name.
    spec: GroupSpec,
    /// Members that have not reported a terminal state yet.
    waiting: BTreeSet<String>,
    /// Terminal reports not delivered yet, in completion order.
    ready: Vec<JobReport>,
    /// Reports at the front of `ready` already covered by a recorded flush.
    ///
    /// A capped flush leaves its overflow here and records all of it in one
    /// `jobs.flush`; the next boundary takes the next chunk without recording
    /// a second flush for the same window.
    recorded: usize,
    /// The first completion's instant; `None` before it and after a flush.
    opened: Option<Millis>,
    /// An interrupt's new record overtook this window's recorded tail.
    ///
    /// The old record already named the tail's next turn. Delivering the
    /// interrupt report first would make the live order differ from the
    /// recorded order, so the boundary takes the tail first and hands the
    /// interrupt's batch to the next turn.
    ahead: bool,
}

/// One session's strategies, groups and unstarted batch.
#[derive(Debug, Default)]
struct SessionJobs {
    /// Per-call options, removed when the call reaches a terminal state.
    strategies: BTreeMap<String, CallStrategy>,
    /// Per-call progress counters, removed with the strategy.
    progress: BTreeMap<String, ProgressState>,
    /// The session's named groups.
    groups: BTreeMap<String, GroupWindow>,
    /// A batch whose wake turn could not start, kept for the next boundary.
    pending: Batch,
    /// The records that belong to `pending`, in completion order.
    pending_records: Vec<FlushRecord>,
}

impl SessionJobs {
    /// Whether there is nothing left to deliver or wait for.
    fn is_empty(&self) -> bool {
        self.strategies.is_empty()
            && self.progress.is_empty()
            && self.groups.is_empty()
            && self.pending.is_empty()
            && self.pending_records.is_empty()
    }
}

/// The session-scoped group and policy book.
#[derive(Debug, Default)]
pub struct GroupBook {
    sessions: BTreeMap<replen_base::replen_core::SessionId, SessionJobs>,
}

impl GroupBook {
    /// Record one call's completion strategy.
    ///
    /// A job belongs to at most one group: a second declaration for the same
    /// call is refused, never merged. A group name is fixed by its first
    /// declaration; a later call that names the same group with a different
    /// timeout or cap is an overlapping group and is refused, not merged by a
    /// heuristic.
    ///
    /// # Errors
    ///
    /// Returns [`StrategyError`] when the call was already declared, or when
    /// the name is already a group with a different spec.
    pub fn declare(
        &mut self,
        session: replen_base::replen_core::SessionId,
        call: &str,
        strategy: CallStrategy,
    ) -> Result<(), StrategyError> {
        let jobs = self.sessions.entry(session).or_default();
        if let Some(existing) = jobs.strategies.get(call) {
            let where_ = existing.group.as_ref().map_or_else(
                || "no group".to_owned(),
                |spec| format!("group `{}`", spec.name),
            );
            return Err(StrategyError::new(format!(
                "the job `{call}` already belongs to {where_}; a job belongs to at most one group"
            )));
        }
        if let Some(spec) = &strategy.group {
            let conflict = jobs
                .groups
                .get(&spec.name)
                .is_some_and(|existing| existing.spec != *spec);
            if conflict {
                let existing = jobs
                    .groups
                    .get(&spec.name)
                    .map_or_else(String::new, |existing| {
                        format!(
                            "timeout {} s and batch cap {}",
                            timeout_seconds(existing.spec.timeout),
                            existing.spec.batch_cap
                        )
                    });
                return Err(StrategyError::new(format!(
                    "group `{}` is already declared with {existing}; overlapping group names are refused, not merged",
                    spec.name
                )));
            }
            if let Some(existing) = jobs.groups.get_mut(&spec.name) {
                existing.waiting.insert(call.to_owned());
            } else {
                jobs.groups.insert(
                    spec.name.clone(),
                    GroupWindow {
                        spec: spec.clone(),
                        waiting: BTreeSet::from([call.to_owned()]),
                        ready: Vec::new(),
                        recorded: 0,
                        opened: None,
                        ahead: false,
                    },
                );
            }
        }
        jobs.strategies.insert(call.to_owned(), strategy);
        Ok(())
    }

    /// Forget a call that never became a job.
    ///
    /// The bridge can refuse a background call after the strategy is
    /// registered (an unknown capability, a bad argument). No worker will ever
    /// report, so the member is removed rather than left waiting forever.
    pub fn forget(&mut self, session: replen_base::replen_core::SessionId, call: &str) {
        let Some(jobs) = self.sessions.get_mut(&session) else {
            return;
        };
        remove_member(jobs, call);
        prune(jobs);
        self.prune_session(session);
    }

    /// Forget every call a closed window never saw report.
    ///
    /// A job that finishes after its run's window closed is dropped by the
    /// design R2.26b fixed; its group membership must not keep the group
    /// waiting for a report that will never arrive.
    pub fn abandon(&mut self, session: replen_base::replen_core::SessionId, calls: &[String]) {
        let Some(jobs) = self.sessions.get_mut(&session) else {
            return;
        };
        for call in calls {
            remove_member(jobs, call);
        }
        prune(jobs);
        self.prune_session(session);
    }

    /// Record one terminal job and answer the flush it caused, if any.
    ///
    /// An ungrouped result is `Instant` unless its policy is `ignore`. A
    /// grouped result is held in its group: the first completion opens the
    /// window, the last member closes it, an `interrupt` policy closes it at
    /// once, and the window timeout closes it at the next boundary.
    pub fn complete(
        &mut self,
        session: replen_base::replen_core::SessionId,
        call: &str,
        report: JobReport,
        terminal: Terminal,
        now: Millis,
    ) -> Option<Flush> {
        let flush = self.complete_inner(session, call, report, terminal, now);
        self.prune_session(session);
        flush
    }

    /// Record one progress line and answer the milestone it earned, if any.
    ///
    /// Progress is not a completion: it removes no member from a group and
    /// closes no window. The default mode is `terminal`, so a line is recorded
    /// for the counters and returns `None`; only a `wake_on` declaration under
    /// `milestones` can wake, and only while the job has wakes left under its
    /// cap. A milestone past the cap is returned as `None`: the line still
    /// updates the operator's view, it just does not start a turn.
    pub fn progress(
        &mut self,
        session: replen_base::replen_core::SessionId,
        call: &str,
        line: &str,
    ) -> Option<Milestone> {
        let milestone = self.progress_inner(session, call, line);
        self.prune_session(session);
        milestone
    }

    /// The body of [`GroupBook::progress`], without the session prune.
    fn progress_inner(
        &mut self,
        session: replen_base::replen_core::SessionId,
        call: &str,
        line: &str,
    ) -> Option<Milestone> {
        let jobs = self.sessions.entry(session).or_default();
        let strategy = jobs.strategies.get(call)?;
        let wake_on = strategy.wake_on.clone()?;
        if strategy.wake_mode != WakeMode::Milestones {
            return None;
        }
        let cap = strategy.wake_cap;
        let state = jobs.progress.entry(call.to_owned()).or_default();
        state.lines = state.lines.saturating_add(1);
        let index = state.lines;
        if !wake_on.matches(line, index) || state.wakes >= cap {
            return None;
        }
        state.wakes += 1;
        Some(Milestone {
            id: call.to_owned(),
            line: line.to_owned(),
            index,
        })
    }

    /// The body of [`GroupBook::complete`], without the session prune.
    fn complete_inner(
        &mut self,
        session: replen_base::replen_core::SessionId,
        call: &str,
        report: JobReport,
        terminal: Terminal,
        now: Millis,
    ) -> Option<Flush> {
        let jobs = self.sessions.entry(session).or_default();
        let strategy = jobs.strategies.remove(call).unwrap_or_default();
        jobs.progress.remove(call);
        let policy = strategy.policy(terminal);
        let interrupts = strategy.interrupts(terminal);
        let Some(spec) = strategy.group else {
            if policy == Policy::Ignore {
                return None;
            }
            let id = report.id.clone();
            return Some(Flush {
                reports: vec![report],
                record: Some(FlushRecord {
                    reason: FlushReason::Instant.record(),
                    ids: vec![id.clone()],
                    order: vec![vec![id]],
                }),
                reason: FlushReason::Instant,
                group: None,
                cut: None,
                interrupt: interrupts,
            });
        };
        let Some(window) = jobs.groups.get_mut(&spec.name) else {
            // The group was abandoned while this report was in flight. The
            // job still happened, so it is delivered as an instant result
            // rather than lost.
            if policy == Policy::Ignore {
                return None;
            }
            let id = report.id.clone();
            return Some(Flush {
                reports: vec![report],
                record: Some(FlushRecord {
                    reason: FlushReason::Instant.record(),
                    ids: vec![id.clone()],
                    order: vec![vec![id]],
                }),
                reason: FlushReason::Instant,
                group: None,
                cut: None,
                interrupt: interrupts,
            });
        };
        window.waiting.remove(call);
        if policy != Policy::Ignore {
            window.ready.push(report);
        }
        let all_done = window.waiting.is_empty();
        let expired = window
            .opened
            .is_some_and(|opened| opened.elapsed_at_least(now, window.spec.timeout));
        let reason = if interrupts {
            if terminal == Terminal::Error {
                FlushReason::Error
            } else {
                FlushReason::Cancelled
            }
        } else if all_done {
            FlushReason::AllDone
        } else if expired {
            FlushReason::Timeout
        } else {
            // The first completion opens the window. A later completion that
            // is not the last one leaves the same window open: the clock runs
            // from the first completion, not from the latest one.
            if window.opened.is_none() {
                window.opened = Some(now);
            }
            return None;
        };
        flush_group(
            jobs,
            &spec.name,
            reason,
            if interrupts {
                FlushMode::Interrupt
            } else {
                FlushMode::Ordinary
            },
            Some(call),
        )
    }

    /// Put an unstarted batch back before the session's waiting results.
    pub fn prepend(&mut self, session: replen_base::replen_core::SessionId, mut batch: Batch) {
        if batch.is_empty() {
            return;
        }
        let jobs = self.sessions.entry(session).or_default();
        batch.append(std::mem::take(&mut jobs.pending));
        jobs.pending = batch;
    }

    /// Put an unstarted batch and its records back before the waiting results.
    ///
    /// The records travel with the batch: a boundary that deferred an
    /// interrupt behind a recorded tail must publish the interrupt's record
    /// with the turn it belongs to, not before the reports it names.
    pub fn prepend_with_records(
        &mut self,
        session: replen_base::replen_core::SessionId,
        mut batch: Batch,
        mut records: Vec<FlushRecord>,
    ) {
        if batch.is_empty() && records.is_empty() {
            return;
        }
        let jobs = self.sessions.entry(session).or_default();
        batch.append(std::mem::take(&mut jobs.pending));
        jobs.pending = batch;
        // The new batch is delivered before the older pending one, but the
        // older reports finished first, so their records keep the completion
        // order the log's `ids` must follow.
        let mut merged = std::mem::take(&mut jobs.pending_records);
        merged.append(&mut records);
        jobs.pending_records = merged;
    }

    /// Whether one of `groups` has an interrupt ahead of a recorded tail.
    pub fn has_ahead_tail(
        &self,
        session: replen_base::replen_core::SessionId,
        groups: &BTreeSet<String>,
    ) -> bool {
        self.sessions.get(&session).is_some_and(|jobs| {
            groups
                .iter()
                .any(|name| jobs.groups.get(name).is_some_and(|window| window.ahead))
        })
    }

    /// Take everything ready at this turn boundary.
    ///
    /// The carried batch is older than anything a group flushed later, so it
    /// comes first; then a group whose window ran out at this boundary; then
    /// the run's own batch, in completion order. The sweep is what makes the
    /// timeout a clock the turn can see without a second thread: a window that
    /// expired while the turn was running is flushed at its end.
    /// The batch form, for the group unit tests.
    #[cfg(test)]
    pub fn drain(
        &mut self,
        session: replen_base::replen_core::SessionId,
        own: Batch,
        now: Millis,
    ) -> Batch {
        self.drain_with_records(session, own, now).0
    }

    /// The same sweep, with the flush records the boundary produced.
    ///
    /// A flush is recorded once, so a capped flush's later chunks are part of
    /// the record its first boundary wrote. The sweep returns only the records
    /// that have not been published yet.
    #[cfg(test)]
    pub fn drain_with_records(
        &mut self,
        session: replen_base::replen_core::SessionId,
        own: Batch,
        now: Millis,
    ) -> (Batch, Vec<FlushRecord>) {
        let (batch, mut pending, due) = self.drain_split(session, own, now);
        pending.extend(due);
        (batch, pending)
    }

    /// The sweep, keeping the carried records apart from the boundary's own.
    ///
    /// A record's `ids` must stay in completion order, and the carried batch
    /// is older than anything this boundary flushed. The boundary that folds
    /// records into one published record needs the two lists apart to put the
    /// carried ids first, while the batch keeps its own delivery order.
    pub fn drain_split(
        &mut self,
        session: replen_base::replen_core::SessionId,
        own: Batch,
        now: Millis,
    ) -> (Batch, Vec<FlushRecord>, Vec<FlushRecord>) {
        let (batch, pending, due) = self.drain_inner(session, own, now);
        self.prune_session(session);
        (batch, pending, due)
    }

    /// The body of [`GroupBook::drain_split`], without the session prune.
    fn drain_inner(
        &mut self,
        session: replen_base::replen_core::SessionId,
        own: Batch,
        now: Millis,
    ) -> (Batch, Vec<FlushRecord>, Vec<FlushRecord>) {
        let Some(jobs) = self.sessions.get_mut(&session) else {
            return (own, Vec::new(), Vec::new());
        };
        let mut batch = std::mem::take(&mut jobs.pending);
        let pending_records = std::mem::take(&mut jobs.pending_records);
        let mut records = Vec::new();
        let due: Vec<String> = jobs
            .groups
            .iter()
            .filter(|(_, window)| {
                (window.waiting.is_empty() && !window.ready.is_empty())
                    || window
                        .opened
                        .is_some_and(|opened| opened.elapsed_at_least(now, window.spec.timeout))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            // One group gets one chunk per turn: its overflow is the next
            // turn's batch, not more of this one.
            if batch.groups.contains(&name) || own.groups.contains(&name) {
                continue;
            }
            let all_done = jobs
                .groups
                .get(&name)
                .is_some_and(|window| window.waiting.is_empty());
            let reason = if all_done {
                FlushReason::AllDone
            } else {
                FlushReason::Timeout
            };
            if let Some(mut flush) = flush_group(jobs, &name, reason, FlushMode::Ordinary, None) {
                if let Some(record) = flush.record.take() {
                    records.push(record);
                }
                batch.append(flush.into_batch());
            }
        }
        batch.append(own);
        (batch, pending_records, records)
    }

    /// How many reports a failed wake turn is still holding for one session.
    #[cfg(test)]
    pub fn pending_len(&self, session: replen_base::replen_core::SessionId) -> usize {
        self.sessions
            .get(&session)
            .map_or(0, |jobs| jobs.pending.len())
    }

    /// Drop a session's entry once it holds nothing.
    fn prune_session(&mut self, session: replen_base::replen_core::SessionId) {
        if self
            .sessions
            .get(&session)
            .is_some_and(SessionJobs::is_empty)
        {
            self.sessions.remove(&session);
        }
    }
}

impl Flush {
    /// The batch view of one flush, with the sentence its reason adds.
    pub(crate) fn into_batch(self) -> Batch {
        let groups = self.group.iter().cloned().collect();
        let mut notes: Vec<String> = self
            .reason
            .note(self.group.as_deref())
            .into_iter()
            .collect();
        // A cap is a cut, not a reason: the record keeps the window's own
        // word, and the wake message adds the sentence the model needs so the
        // tail does not look like a lost result.
        if self.cut.is_some() && !self.interrupt {
            notes.push(format!(
                "Group `{}` flushed in batches.",
                self.group.as_deref().unwrap_or("the group")
            ));
        }
        Batch {
            reports: self.reports,
            milestones: Vec::new(),
            cuts: self.cut.into_iter().collect(),
            notes,
            groups,
        }
    }
}

/// Remove one call's strategy and membership, wherever it was.
fn remove_member(jobs: &mut SessionJobs, call: &str) {
    let name = jobs
        .strategies
        .remove(call)
        .and_then(|strategy| strategy.group)
        .map(|spec| spec.name);
    jobs.progress.remove(call);
    if let Some(window) = name.and_then(|name| jobs.groups.get_mut(&name)) {
        window.waiting.remove(call);
    }
}

/// Drop empty groups from one session.
fn prune(jobs: &mut SessionJobs) {
    jobs.groups
        .retain(|_, window| !window.waiting.is_empty() || !window.ready.is_empty());
}

/// Whether a flush was asked for by an interrupt or by ordinary completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushMode {
    Ordinary,
    Interrupt,
}

/// Take one group's flush, split at its batch cap.
///
/// `trigger` is the call whose terminal state asked for the flush. An
/// interrupt flush moves that report to the front before the cap is applied,
/// so the report that caused the interrupt is in the turn that cancels the
/// work rather than behind unrelated results. An ordinary flush keeps the
/// completion order.
///
/// The flush is recorded once. `ids` names every report the window held, in
/// completion order, and `order` names the turns the cap splits them into; a
/// later boundary that drains the overflow takes another chunk of the same
/// record rather than writing a second one.
fn flush_group(
    jobs: &mut SessionJobs,
    name: &str,
    reason: FlushReason,
    mode: FlushMode,
    trigger: Option<&str>,
) -> Option<Flush> {
    let interrupt = matches!(mode, FlushMode::Interrupt);
    let window = jobs.groups.get_mut(name)?;
    let cap = window.spec.batch_cap.max(1);
    // Completion order is taken before the interrupt moves its trigger: the
    // record keeps what happened, and `order` keeps what the turn is told.
    let completion: Vec<String> = window
        .ready
        .iter()
        .map(|report| report.id.clone())
        .collect();
    let recorded = window.recorded.min(completion.len());
    // An interrupt jumps ahead of a tail the old record already named. The
    // boundary has to deliver that tail before the interrupt's batch, or the
    // live turn order would disagree with the recorded order.
    if interrupt && recorded > 0 {
        window.ahead = true;
    } else if !interrupt {
        window.ahead = false;
    }
    // The new flush owns the reports after the old record's tail. Its turn
    // order starts in completion order and moves the interrupting report to
    // the front of the first chunk; the old tail stays in the old record.
    let fresh: Vec<String> = completion[recorded..].to_vec();
    let mut order = fresh.clone();
    if interrupt
        && let Some(trigger) = trigger
        && let Some(index) = order.iter().position(|id| id == trigger)
    {
        let report = order.remove(index);
        order.insert(0, report);
    }
    // Do not mix a new flush with the tail of the old one. The old record
    // already names the tail's turn, and a turn carrying reports from two
    // records could not be replayed from either. The recorded tail is taken
    // alone, up to the cap; the fresh reports wait for the next boundary. An
    // interrupt is the exception: the report that stopped the turn is the new
    // record's first chunk, and the old tail keeps its own turn.
    let take = if interrupt {
        cap.min(order.len())
    } else if recorded > 0 {
        cap.min(recorded)
    } else {
        cap.min(window.ready.len())
    };
    let reports: Vec<JobReport> = if interrupt {
        order
            .iter()
            .take(take)
            .filter_map(|id| {
                let index = window.ready.iter().position(|report| &report.id == id)?;
                Some(window.ready.remove(index))
            })
            .collect()
    } else {
        window.ready.drain(..take).collect()
    };
    // Every report this window still holds is covered by a record: the old
    // tail by the old flush, the fresh reports by the record below.
    window.recorded = window.ready.len();
    let remaining = window.ready.len();
    let cut = (remaining > 0).then(|| Cut {
        group: name.to_owned(),
        cap,
        remaining,
    });
    let record = (!fresh.is_empty()).then(|| FlushRecord {
        reason: reason.record(),
        ids: fresh,
        order: order.chunks(cap).map(<[String]>::to_vec).collect(),
    });
    // One flush ends one window. A member that is still running stays, and the
    // next completion opens the next window; a ready overflow is already
    // terminal, so it needs no window and the next boundary takes it.
    window.opened = None;
    if window.waiting.is_empty() && window.ready.is_empty() {
        jobs.groups.remove(name);
    }
    if reports.is_empty() {
        return None;
    }
    Some(Flush {
        reports,
        record,
        reason,
        group: Some(name.to_owned()),
        cut,
        interrupt,
    })
}

/// Why a call's strategy could not be recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrategyError {
    /// One sentence a cell can read.
    pub message: String,
}

impl StrategyError {
    /// One refusal sentence.
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for StrategyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StrategyError {}

#[cfg(test)]
mod tests {
    use super::*;
    use replen_base::replen_core::SessionId;
    use replen_base::replen_kernel::protocol::CapabilityErrorObject;
    use replen_base::replen_proto::serde_json::json;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn report(call: &str) -> JobReport {
        JobReport {
            run: replen_base::replen_core::RunId::generate(),
            id: call.to_owned(),
            capability: "proc.bash".to_owned(),
            exit: "0".to_owned(),
            digest: "true".to_owned(),
            artifact: None,
            elapsed_ms: 1,
        }
    }

    fn cancelled() -> JobOutcome {
        JobOutcome::Refused(CapabilityErrorObject {
            code: "tool.cancelled".to_owned(),
            message: "the job was cancelled".to_owned(),
            details: json!({"job": "call-1"}),
            retryable: false,
            correlation_id: "call-1".to_owned(),
        })
    }

    fn strategy(name: Option<&str>) -> CallStrategy {
        CallStrategy {
            group: name.map(|name| GroupSpec {
                name: name.to_owned(),
                timeout: Millis::from_millis(100),
                batch_cap: DEFAULT_BATCH_CAP,
            }),
            ..CallStrategy::default()
        }
    }

    fn session() -> SessionId {
        SessionId::generate()
    }

    #[test]
    fn window_opens_on_the_first_completion_not_when_the_group_is_created() -> Fallible {
        // The hung-group rule in miniature: joining a group starts no clock.
        // Only the first completion does, so draining long after the group was
        // created writes nothing.
        let mut book = GroupBook::default();
        let session = session();
        book.declare(session, "call-1", strategy(Some("build")))?;
        let batch = book.drain(session, Batch::default(), Millis::from_millis(10_000));
        assert!(
            batch.is_empty(),
            "a group with no completion must not flush"
        );
        Ok(())
    }

    #[test]
    fn a_hung_group_never_flushes_empty_and_a_completion_opens_the_window() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        book.declare(session, "call-1", strategy(Some("build")))?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        // Nothing reports; no window and no empty flush, even after the timeout.
        assert!(
            book.drain(session, Batch::default(), Millis::from_millis(1_000))
                .is_empty()
        );
        // The first completion opens the window; the second member still
        // runs, so the flush waits for the timeout.
        assert!(
            book.complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(2_000),
            )
            .is_none()
        );
        assert!(
            book.drain(session, Batch::default(), Millis::from_millis(2_050))
                .is_empty(),
            "the window has not run out yet"
        );
        let batch = book.drain(session, Batch::default(), Millis::from_millis(2_100));
        assert_eq!(
            batch.len(),
            1,
            "the completed member is delivered on timeout"
        );
        assert_eq!(batch[0].id, "call-1");
        Ok(())
    }

    #[test]
    fn window_after_a_flush_opens_on_the_next_completion() -> Fallible {
        // A flush ends one window. The member still running must not inherit
        // the old clock, or a steady stream would keep pushing the next flush
        // out; the next completion opens the next window.
        let mut book = GroupBook::default();
        let session = session();
        for call in ["call-1", "call-2", "call-3"] {
            book.declare(session, call, strategy(Some("build")))?;
        }
        book.complete(
            session,
            "call-1",
            report("call-1"),
            Terminal::Success,
            Millis::from_millis(1_000),
        );
        let first = book.drain(session, Batch::default(), Millis::from_millis(1_100));
        assert_eq!(first.len(), 1, "the first window timed out");
        // Delivered at 1_100. The next completion is at 1_500; the window now
        // runs from 1_500, not from 1_000. `call-3` is still running, so this
        // completion is not the all-done flush.
        assert!(
            book.complete(
                session,
                "call-2",
                report("call-2"),
                Terminal::Success,
                Millis::from_millis(1_500),
            )
            .is_none()
        );
        assert!(
            book.drain(session, Batch::default(), Millis::from_millis(1_550))
                .is_empty(),
            "the old window must not close the new completion"
        );
        let second = book.drain(session, Batch::default(), Millis::from_millis(1_600));
        assert_eq!(second.len(), 1, "the new window times out on its own clock");
        assert_eq!(second[0].id, "call-2");
        Ok(())
    }

    #[test]
    fn batch_cap_chunks_a_large_group_and_names_the_cut() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut spec = strategy(Some("build")).group.ok_or("a group spec")?;
        spec.batch_cap = 3;
        for call in ["call-1", "call-2", "call-3", "call-4", "call-5"] {
            book.declare(
                session,
                call,
                CallStrategy {
                    group: Some(spec.clone()),
                    ..CallStrategy::default()
                },
            )?;
        }
        let mut last = None;
        for call in ["call-1", "call-2", "call-3", "call-4", "call-5"] {
            last = book.complete(
                session,
                call,
                report(call),
                Terminal::Success,
                Millis::from_millis(1),
            );
        }
        let flush = last.ok_or("the group flushed when the last member finished")?;
        assert_eq!(
            flush.reason,
            FlushReason::AllDone,
            "the cap is a cut, not the reason the window closed"
        );
        let cut = flush.cut.ok_or("the cut is named")?;
        assert_eq!(cut.group, "build");
        assert_eq!(cut.cap, 3);
        assert_eq!(cut.remaining, 2);
        assert_eq!(flush.reports.len(), 3);
        let record = flush.record.ok_or("the flush is recorded once")?;
        assert_eq!(record.reason, "all_done");
        assert_eq!(
            record.ids,
            ["call-1", "call-2", "call-3", "call-4", "call-5"]
        );
        assert_eq!(
            record.order,
            vec![
                vec![
                    "call-1".to_owned(),
                    "call-2".to_owned(),
                    "call-3".to_owned()
                ],
                vec!["call-4".to_owned(), "call-5".to_owned()],
            ],
            "one message names both turns the cap splits"
        );
        let rest = book.drain(session, Batch::default(), Millis::from_millis(2));
        assert_eq!(rest.len(), 2, "the overflow is the next turn's batch");
        assert!(
            rest.cuts.is_empty(),
            "the tail is not cut again: the first flush named the only cut"
        );
        let after = book.drain_with_records(session, Batch::default(), Millis::from_millis(3));
        assert!(
            after.1.is_empty(),
            "the overflow is the recorded flush's tail, not a second flush"
        );
        Ok(())
    }

    #[test]
    fn a_recorded_flush_replays_the_same_turns_in_the_same_order() -> Fallible {
        // The record is the replay's whole input: `ids` is the flush in
        // completion order and `order` is the turns the cap delivers it in.
        // The live batches must equal the recorded chunks, and a capped flush
        // writes one message, not one per chunk.
        let mut book = GroupBook::default();
        let session = session();
        let mut spec = strategy(Some("many")).group.ok_or("a group spec")?;
        spec.batch_cap = 3;
        let calls = [
            "call-1", "call-2", "call-3", "call-4", "call-5", "call-6", "call-7",
        ];
        for call in calls {
            book.declare(
                session,
                call,
                CallStrategy {
                    group: Some(spec.clone()),
                    ..CallStrategy::default()
                },
            )?;
        }
        let mut flush = None;
        for call in calls {
            flush = book.complete(
                session,
                call,
                report(call),
                Terminal::Success,
                Millis::from_millis(1),
            );
        }
        let flush = flush.ok_or("the last completion closes the group")?;
        let record = flush.record.clone().ok_or("the flush is recorded")?;
        let mut live: Vec<Vec<String>> = vec![ids(&flush.reports)];
        let (second, records) =
            book.drain_with_records(session, Batch::default(), Millis::from_millis(2));
        assert!(records.is_empty(), "the overflow is not a second flush");
        live.push(ids(&second));
        let (third, records) =
            book.drain_with_records(session, Batch::default(), Millis::from_millis(3));
        assert!(records.is_empty(), "the tail is still the same flush");
        live.push(ids(&third));

        let replayed = replay_record(
            &record,
            &calls.iter().map(ToString::to_string).collect::<Vec<_>>(),
        );
        assert_eq!(
            replayed, live,
            "the recorded order is the turns the live daemon delivered"
        );
        assert_eq!(
            record.ids,
            calls
                .iter()
                .map(|call| (*call).to_owned())
                .collect::<Vec<_>>(),
            "the ids are the completion order, tail included"
        );
        Ok(())
    }

    /// Replay one record: validate its completion order and return its turns.
    ///
    /// The fold is small but not vacuous: `ids` must equal the reports that
    /// finished, and flattening `order` must cover those ids exactly once. The
    /// turn test runs the same check over the committed events; this one keeps
    /// the book-level record honest on its own.
    fn replay_record(record: &FlushRecord, completion: &[String]) -> Vec<Vec<String>> {
        assert_eq!(
            record.ids, completion,
            "the record names the completion order"
        );
        let flattened: Vec<&String> = record.order.iter().flatten().collect();
        assert_eq!(
            flattened,
            completion.iter().collect::<Vec<_>>(),
            "every id is in exactly one turn"
        );
        record.order.clone()
    }

    /// One batch's report ids, in delivery order.
    fn ids(batch: &[JobReport]) -> Vec<String> {
        batch.iter().map(|report| report.id.clone()).collect()
    }

    #[test]
    fn a_new_flush_does_not_share_a_turn_with_a_recorded_tail() -> Fallible {
        // The old flush's overflow is already named by its record. A report
        // that joins the group afterwards opens a new flush, and the boundary
        // takes the old tail alone: a turn mixing two records could not be
        // replayed from either record's order.
        let mut book = GroupBook::default();
        let session = session();
        let mut spec = strategy(Some("many")).group.ok_or("a group spec")?;
        spec.batch_cap = 3;
        for call in ["call-1", "call-2", "call-3", "call-4", "call-5"] {
            book.declare(
                session,
                call,
                CallStrategy {
                    group: Some(spec.clone()),
                    ..CallStrategy::default()
                },
            )?;
        }
        let mut first = None;
        for call in ["call-1", "call-2", "call-3", "call-4", "call-5"] {
            first = book.complete(
                session,
                call,
                report(call),
                Terminal::Success,
                Millis::from_millis(1),
            );
        }
        let first = first.ok_or("the last completion closes the window")?;
        assert_eq!(first.reports.len(), 3, "the first chunk is the cap");
        let tail = first.cut.ok_or("the tail is named")?.remaining;
        assert_eq!(tail, 2);

        // A member joins after the flush and completes while the tail is ready.
        book.declare(
            session,
            "call-6",
            CallStrategy {
                group: Some(spec),
                ..CallStrategy::default()
            },
        )?;
        let second = book
            .complete(
                session,
                "call-6",
                report("call-6"),
                Terminal::Success,
                Millis::from_millis(2),
            )
            .ok_or("the new member closes its window")?;
        assert_eq!(
            ids(&second.reports),
            ["call-4", "call-5"],
            "the boundary takes the recorded tail alone"
        );
        let record = second.record.ok_or("the new flush is recorded")?;
        assert_eq!(record.ids, ["call-6"]);
        assert_eq!(record.order, vec![vec!["call-6".to_owned()]]);
        assert_eq!(record.reason, "all_done");

        let rest = book.drain(session, Batch::default(), Millis::from_millis(3));
        assert_eq!(ids(&rest), ["call-6"], "the new report is its own turn");
        Ok(())
    }

    #[test]
    fn an_interrupt_names_its_own_turn_and_leaves_the_recorded_tail_alone() -> Fallible {
        // A capped timeout flush leaves call-3 recorded. The running member
        // then fails with `on_error = interrupt`: the report that stopped the
        // turn is the new record's only turn, and the old tail keeps the turn
        // the old record already named. The record must not pair call-4's id
        // with call-3's order, which is what the post-move index did.
        let mut book = GroupBook::default();
        let session = session();
        let mut spec = strategy(Some("many")).group.ok_or("a group spec")?;
        spec.batch_cap = 2;
        for call in ["call-1", "call-2", "call-3"] {
            book.declare(
                session,
                call,
                CallStrategy {
                    group: Some(spec.clone()),
                    ..CallStrategy::default()
                },
            )?;
        }
        book.declare(
            session,
            "call-4",
            CallStrategy {
                group: Some(spec),
                on_error: Policy::Interrupt,
                ..CallStrategy::default()
            },
        )?;
        for call in ["call-1", "call-2", "call-3"] {
            assert!(
                book.complete(
                    session,
                    call,
                    report(call),
                    Terminal::Success,
                    Millis::from_millis(1),
                )
                .is_none(),
                "the running member keeps the window open"
            );
        }
        let (first, records) =
            book.drain_with_records(session, Batch::default(), Millis::from_millis(200));
        assert_eq!(ids(&first), ["call-1", "call-2"]);
        let first_record = records
            .into_iter()
            .next()
            .ok_or("the first flush is recorded")?;
        assert_eq!(first_record.ids, ["call-1", "call-2", "call-3"]);
        assert_eq!(
            first_record.order,
            vec![
                vec!["call-1".to_owned(), "call-2".to_owned()],
                vec!["call-3".to_owned()]
            ],
            "the old record names the tail's turn"
        );

        let second = book
            .complete(
                session,
                "call-4",
                report("call-4"),
                Terminal::Error,
                Millis::from_millis(300),
            )
            .ok_or("the interrupt flush")?;
        assert_eq!(ids(&second.reports), ["call-4"]);
        let record = second.record.ok_or("the interrupt flush is recorded")?;
        assert_eq!(record.reason, "error");
        assert_eq!(record.ids, ["call-4"]);
        assert_eq!(record.order, vec![vec!["call-4".to_owned()]]);

        let tail = book.drain(session, Batch::default(), Millis::from_millis(400));
        assert_eq!(ids(&tail), ["call-3"], "the old tail is unchanged");
        Ok(())
    }

    #[test]
    fn group_names_are_scoped_to_their_session() -> Fallible {
        // Two sessions may each have a `call-1` and a group named `build`;
        // the book keys by session first, so one session's completion cannot
        // flush the other's window.
        let mut book = GroupBook::default();
        let alice = session();
        let bob = session();
        book.declare(alice, "call-1", strategy(Some("build")))?;
        book.declare(bob, "call-1", strategy(Some("build")))?;
        let flush = book
            .complete(
                alice,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(1),
            )
            .ok_or("the one-member group is all done")?;
        assert_eq!(flush.reports.len(), 1);
        assert!(
            book.drain(bob, Batch::default(), Millis::from_millis(2))
                .is_empty(),
            "Bob's group must not see Alice's completion"
        );
        let flush = book
            .complete(
                bob,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(3),
            )
            .ok_or("Bob's one-member group is all done")?;
        assert_eq!(flush.reports.len(), 1);
        Ok(())
    }

    #[test]
    fn overlapping_group_names_are_refused_not_merged() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        book.declare(session, "call-1", strategy(Some("build")))?;
        // The same group name with a different window is an overlap.
        let mut other = strategy(Some("build"));
        other.group = other.group.map(|mut spec| {
            spec.timeout = Millis::from_millis(500);
            spec
        });
        let Err(error) = book.declare(session, "call-2", other) else {
            return Err("a different window under one name must be refused".into());
        };
        assert!(error.message.contains("build"), "{error}");
        // A job cannot join a second group under another name either.
        let Err(error) = book.declare(session, "call-1", strategy(Some("test"))) else {
            return Err("one job belongs to one group".into());
        };
        assert!(error.message.contains("at most one group"), "{error}");
        Ok(())
    }

    #[test]
    fn overlap_refusal_prints_the_window_in_the_callers_seconds() -> Fallible {
        // The caller writes `group.timeout` in seconds, so the refusal must not
        // answer a caller who wrote 0.5 with "500 ms". The internal Millis
        // value is not the caller's unit.
        let mut book = GroupBook::default();
        let session = session();
        let mut first = strategy(Some("build"));
        first.group = first.group.map(|mut spec| {
            spec.timeout = Millis::from_millis(500);
            spec
        });
        book.declare(session, "call-1", first)?;
        let mut other = strategy(Some("build"));
        other.group = other.group.map(|mut spec| {
            spec.timeout = Millis::from_millis(900);
            spec
        });
        let Err(error) = book.declare(session, "call-2", other) else {
            return Err("a different window under one name must be refused".into());
        };
        assert!(error.message.contains("timeout 0.5 s"), "{error}");
        assert!(!error.message.contains("500 ms"), "{error}");
        Ok(())
    }

    #[test]
    fn a_cancelled_member_counts_terminal_and_ignore_only_suppresses_the_wake() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut cancelled_strategy = strategy(Some("build"));
        cancelled_strategy.on_cancel = Policy::Ignore;
        book.declare(session, "call-1", cancelled_strategy)?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        // The cancellation is terminal: it is not delivered, but it removes the
        // member from `waiting`, so the success closes the group instead of
        // waiting for a report that will never come.
        assert!(
            book.complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Cancelled,
                Millis::from_millis(1),
            )
            .is_none(),
            "ignore suppresses the wake"
        );
        let flush = book
            .complete(
                session,
                "call-2",
                report("call-2"),
                Terminal::Success,
                Millis::from_millis(2),
            )
            .ok_or("the group flushes when the last member is terminal")?;
        assert_eq!(flush.reason, FlushReason::AllDone);
        assert_eq!(flush.reports.len(), 1);
        assert_eq!(flush.reports[0].id, "call-2");
        Ok(())
    }

    #[test]
    fn policy_on_error_interrupt_flushes_at_once_and_calls_for_the_turn_to_stop() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut failing = strategy(Some("build"));
        failing.on_error = Policy::Interrupt;
        book.declare(session, "call-1", failing)?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        let flush = book
            .complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Error,
                Millis::from_millis(1),
            )
            .ok_or("an interrupt error flushes the ready batch")?;
        assert!(flush.interrupt, "the turn in flight is cancelled");
        assert_eq!(flush.reason, FlushReason::Error);
        assert_eq!(flush.reports.len(), 1);
        assert_eq!(flush.reports[0].id, "call-1");
        Ok(())
    }

    #[test]
    fn an_interrupt_takes_the_interrupting_report_first_and_names_the_rest() -> Fallible {
        // A cap of one used to put the earlier success in the interrupt flush
        // and leave the error behind: the turn was cancelled for a failure the
        // model had not seen. The report that caused the interrupt is first,
        // the reason survives the cut, and the success is the named remainder.
        let mut book = GroupBook::default();
        let session = session();
        let mut spec = strategy(Some("cut")).group.ok_or("a group spec")?;
        spec.batch_cap = 1;
        book.declare(
            session,
            "call-1",
            CallStrategy {
                group: Some(spec.clone()),
                ..CallStrategy::default()
            },
        )?;
        book.declare(
            session,
            "call-2",
            CallStrategy {
                group: Some(spec),
                on_error: Policy::Interrupt,
                ..CallStrategy::default()
            },
        )?;
        assert!(
            book.complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(1),
            )
            .is_none(),
            "the success opens the window and waits for the failing member"
        );
        let flush = book
            .complete(
                session,
                "call-2",
                report("call-2"),
                Terminal::Error,
                Millis::from_millis(2),
            )
            .ok_or("the error interrupts the group")?;
        assert!(flush.interrupt, "the turn in flight is cancelled");
        assert_eq!(
            flush.reason,
            FlushReason::Error,
            "a capped interrupt does not become a plain batch cut"
        );
        assert_eq!(flush.reports.len(), 1);
        assert_eq!(
            flush.reports[0].id, "call-2",
            "the interrupting report is in its own flush"
        );
        let cut = flush.cut.ok_or("the success is the named remainder")?;
        assert_eq!(cut.group, "cut");
        assert_eq!(cut.cap, 1);
        assert_eq!(cut.remaining, 1);
        let record = flush
            .record
            .as_ref()
            .ok_or("the interrupt flush is recorded")?;
        assert_eq!(record.reason, "error");
        assert_eq!(
            record.ids,
            ["call-1", "call-2"],
            "the record keeps completion order"
        );
        assert_eq!(
            record.order,
            vec![vec!["call-2".to_owned()], vec!["call-1".to_owned()]],
            "the turn is told the interrupting report first"
        );
        // The success is terminal and is delivered at the next boundary, not
        // dropped by the cut.
        let rest = book.drain(session, Batch::default(), Millis::from_millis(2));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "call-1");
        Ok(())
    }

    #[test]
    fn an_interrupt_error_is_in_the_first_default_cap_chunk() -> Fallible {
        // The default cap of eight must not hide an interrupt either: eight
        // successes are ready when the ninth member fails, and the error is
        // still in the chunk that cancels the turn.
        let mut book = GroupBook::default();
        let session = session();
        for call in [
            "call-1", "call-2", "call-3", "call-4", "call-5", "call-6", "call-7", "call-8",
        ] {
            book.declare(session, call, strategy(Some("many")))?;
        }
        let mut failing = strategy(Some("many"));
        failing.on_error = Policy::Interrupt;
        book.declare(session, "call-9", failing)?;
        for call in [
            "call-1", "call-2", "call-3", "call-4", "call-5", "call-6", "call-7", "call-8",
        ] {
            assert!(
                book.complete(
                    session,
                    call,
                    report(call),
                    Terminal::Success,
                    Millis::from_millis(1),
                )
                .is_none(),
                "the first eight are held for the group"
            );
        }
        let flush = book
            .complete(
                session,
                "call-9",
                report("call-9"),
                Terminal::Error,
                Millis::from_millis(2),
            )
            .ok_or("the ninth member interrupts the group")?;
        assert!(flush.interrupt);
        assert_eq!(flush.reason, FlushReason::Error);
        assert_eq!(flush.reports.len(), DEFAULT_BATCH_CAP);
        assert_eq!(flush.reports[0].id, "call-9");
        assert!(flush.reports.iter().any(|report| report.id == "call-9"));
        let cut = flush.cut.ok_or("one success is the named remainder")?;
        assert_eq!(cut.cap, DEFAULT_BATCH_CAP);
        assert_eq!(cut.remaining, 1);
        Ok(())
    }

    #[test]
    fn policy_on_cancel_interrupt_flushes_at_once_and_calls_for_the_turn_to_stop() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut cancelled_strategy = strategy(Some("build"));
        cancelled_strategy.on_cancel = Policy::Interrupt;
        book.declare(session, "call-1", cancelled_strategy)?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        let flush = book
            .complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Cancelled,
                Millis::from_millis(1),
            )
            .ok_or("an interrupt cancellation flushes the ready batch")?;
        assert!(flush.interrupt, "the turn in flight is cancelled");
        assert_eq!(flush.reason, FlushReason::Cancelled);
        assert_eq!(flush.reports.len(), 1);
        Ok(())
    }

    #[test]
    fn policy_queue_on_error_does_not_interrupt() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        book.declare(session, "call-1", strategy(Some("build")))?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        let flush = book.complete(
            session,
            "call-1",
            report("call-1"),
            Terminal::Error,
            Millis::from_millis(1),
        );
        assert!(flush.is_none(), "queue holds the error for the batch");
        Ok(())
    }

    #[test]
    fn policy_queue_on_cancel_wakes_and_policy_ignore_on_error_does_not() -> Fallible {
        // The closed set accepts every value for every terminal class, so the
        // two combinations the other policy tests do not name are pinned here:
        // a queued cancellation is delivered, and an ignored error is not.
        let cases = [
            ("on_cancel=queue", Policy::Queue, Terminal::Cancelled, true),
            ("on_error=ignore", Policy::Ignore, Terminal::Error, false),
        ];
        for (label, policy, terminal, expect_flush) in cases {
            let mut book = GroupBook::default();
            let session = session();
            let mut call_strategy = strategy(None);
            match terminal {
                Terminal::Cancelled => call_strategy.on_cancel = policy,
                Terminal::Error => call_strategy.on_error = policy,
                Terminal::Success => return Err("the table has no success case".into()),
            }
            book.declare(session, "call-1", call_strategy)?;
            let flush = book.complete(
                session,
                "call-1",
                report("call-1"),
                terminal,
                Millis::from_millis(1),
            );
            assert_eq!(flush.is_some(), expect_flush, "{label}");
            if let Some(flush) = flush {
                assert_eq!(flush.reason, FlushReason::Instant, "{label}");
                assert!(!flush.interrupt, "{label}");
                assert_eq!(flush.reports.len(), 1, "{label}");
                assert_eq!(flush.reports[0].id, "call-1", "{label}");
            }
            assert!(
                book.drain(session, Batch::default(), Millis::from_millis(2))
                    .is_empty(),
                "{label}: no result is left pending"
            );
        }
        Ok(())
    }

    #[test]
    fn policy_a_success_never_interrupts_even_when_asked() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut success = strategy(Some("build"));
        success.on_success = Policy::Interrupt;
        book.declare(session, "call-1", success)?;
        book.declare(session, "call-2", strategy(Some("build")))?;
        assert!(
            book.complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(1),
            )
            .is_none(),
            "the success is queued, and no window interrupt is asked for"
        );
        Ok(())
    }

    #[test]
    fn policy_ignore_on_success_records_a_completion_without_a_wake() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut ignored = strategy(Some("build"));
        ignored.on_success = Policy::Ignore;
        book.declare(session, "call-1", ignored)?;
        assert!(
            book.complete(
                session,
                "call-1",
                report("call-1"),
                Terminal::Success,
                Millis::from_millis(1),
            )
            .is_none()
        );
        assert!(
            book.drain(session, Batch::default(), Millis::from_millis(10_000))
                .is_empty(),
            "an ignored completion must not produce an empty flush later"
        );
        Ok(())
    }

    #[test]
    fn policy_defaults_are_queue_queue_ignore() -> Fallible {
        let mut arguments = json!({});
        let strategy = CallStrategy::take(&mut arguments)?;
        assert!(strategy.group.is_none());
        assert_eq!(strategy.on_success, Policy::Queue);
        assert_eq!(strategy.on_error, Policy::Queue);
        assert_eq!(strategy.on_cancel, Policy::Ignore);
        // The type-level default is the same one the caller gets; it must not
        // fall back to Policy::default() (Queue) for a cancellation.
        let default = CallStrategy::default();
        assert_eq!(default.on_success, Policy::Queue);
        assert_eq!(default.on_error, Policy::Queue);
        assert_eq!(default.on_cancel, Policy::Ignore);
        Ok(())
    }

    #[test]
    fn policy_closed_set_refuses_an_unknown_value() -> Fallible {
        let mut arguments = json!({"on_error": "explode"});
        let Err(error) = CallStrategy::take(&mut arguments) else {
            return Err("an unknown policy must be refused".into());
        };
        assert!(
            error.message.contains("queue, interrupt, ignore"),
            "{error}"
        );
        assert!(
            arguments.get("on_error").is_some(),
            "a refused option is not silently stripped"
        );
        Ok(())
    }

    #[test]
    fn terminal_classification_reads_the_typed_cancellation() {
        assert_eq!(Terminal::of(&cancelled()), Terminal::Cancelled);
        assert_eq!(
            Terminal::of(&JobOutcome::Returned(json!(null))),
            Terminal::Success
        );
        assert_eq!(
            Terminal::of(&JobOutcome::Refused(CapabilityErrorObject {
                code: "tool.failed".to_owned(),
                message: "failed".to_owned(),
                details: json!({}),
                retryable: false,
                correlation_id: "call-1".to_owned(),
            })),
            Terminal::Error
        );
    }

    #[test]
    fn a_group_spec_carries_its_timeout_in_seconds_and_the_default_cap() -> Fallible {
        let mut arguments = json!({
            "group": {"name": "build", "timeout": 1.5},
            "script": "true"
        });
        let strategy = CallStrategy::take(&mut arguments)?;
        let spec = strategy.group.ok_or("the group is present")?;
        assert_eq!(spec.name, "build");
        assert_eq!(spec.timeout, Millis::from_millis(1_500));
        assert_eq!(spec.batch_cap, DEFAULT_BATCH_CAP);
        assert_eq!(
            arguments,
            json!({"script": "true"}),
            "the options are stripped"
        );
        Ok(())
    }

    #[test]
    fn wake_on_parses_a_line_pattern_a_threshold_and_the_defaults() -> Fallible {
        let mut arguments = json!({
            "script": "true",
            "wake_on": "build",
            "wake_mode": "milestones",
            "wake_cap": 2
        });
        let strategy = CallStrategy::take(&mut arguments)?;
        assert_eq!(strategy.wake_on, Some(WakeOn::Line("build".to_owned())));
        assert_eq!(strategy.wake_mode, WakeMode::Milestones);
        assert_eq!(strategy.wake_cap, 2);
        assert_eq!(
            arguments,
            json!({"script": "true"}),
            "the wake options are stripped"
        );

        let mut threshold = json!({"wake_on": 5});
        let strategy = CallStrategy::take(&mut threshold)?;
        assert_eq!(strategy.wake_on, Some(WakeOn::Threshold(5)));
        assert_eq!(strategy.wake_mode, WakeMode::Terminal);
        assert_eq!(strategy.wake_cap, DEFAULT_WAKE_CAP);
        Ok(())
    }

    #[test]
    fn wake_options_refuse_a_zero_threshold_an_empty_pattern_and_an_unknown_mode() {
        for arguments in [
            json!({"wake_on": 0}),
            json!({"wake_on": ""}),
            json!({"wake_mode": "sometimes"}),
            json!({"wake_cap": 0}),
        ] {
            let mut arguments = arguments;
            assert!(
                CallStrategy::take(&mut arguments).is_err(),
                "a bad wake option was accepted: {arguments}"
            );
        }
    }

    #[test]
    fn progress_in_terminal_mode_is_never_a_milestone() -> Fallible {
        // The default mode is terminal: the line is for the operator, and a
        // wake costs a turn. A `wake_on` without the milestones mode is not a
        // licence to wake.
        let mut book = GroupBook::default();
        let session = session();
        let mut declared = strategy(None);
        declared.wake_on = Some(WakeOn::Line("build".to_owned()));
        book.declare(session, "call-1", declared)?;
        assert!(
            book.progress(session, "call-1", "building the thing")
                .is_none(),
            "a terminal-mode job woke on a progress line"
        );
        Ok(())
    }

    #[test]
    fn a_milestone_wakes_within_the_cap_and_a_line_past_it_does_not() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut declared = strategy(None);
        declared.wake_on = Some(WakeOn::Line("build".to_owned()));
        declared.wake_mode = WakeMode::Milestones;
        declared.wake_cap = 3;
        book.declare(session, "call-1", declared)?;

        let mut wakes = Vec::new();
        for line in [
            "build: one",
            "nothing to see",
            "build: two",
            "build: three",
            "build: four",
            "build: five",
        ] {
            if let Some(milestone) = book.progress(session, "call-1", line) {
                wakes.push(milestone);
            }
        }
        assert_eq!(wakes.len(), 3, "the cap is three wakes, not three lines");
        assert_eq!(wakes[0].index, 1);
        assert_eq!(wakes[1].index, 3);
        assert_eq!(wakes[2].index, 4);
        assert_eq!(wakes[0].id, "call-1");
        Ok(())
    }

    #[test]
    fn a_threshold_milestone_wakes_on_the_line_it_names() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut declared = strategy(None);
        declared.wake_on = Some(WakeOn::Threshold(2));
        declared.wake_mode = WakeMode::Milestones;
        book.declare(session, "call-1", declared)?;
        assert!(book.progress(session, "call-1", "one").is_none());
        let milestone = book
            .progress(session, "call-1", "two")
            .ok_or("the second line is the declared threshold")?;
        assert_eq!(milestone.index, 2);
        assert!(
            book.progress(session, "call-1", "three").is_none(),
            "a threshold wakes once, not on every later line"
        );
        Ok(())
    }

    #[test]
    fn a_terminal_state_removes_the_progress_counters() -> Fallible {
        let mut book = GroupBook::default();
        let session = session();
        let mut declared = strategy(None);
        declared.wake_on = Some(WakeOn::Line("build".to_owned()));
        declared.wake_mode = WakeMode::Milestones;
        book.declare(session, "call-1", declared)?;
        assert!(book.progress(session, "call-1", "build").is_some());
        book.complete(
            session,
            "call-1",
            report("call-1"),
            Terminal::Success,
            Millis::from_millis(1),
        );
        assert!(
            book.progress(session, "call-1", "build").is_none(),
            "progress after the terminal state found a live strategy"
        );
        Ok(())
    }
}
