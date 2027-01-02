//! Durable per-session prompt queue with write-ahead dispatch claims.
//!
//! The queue is the daemon's state, not a client's. Every transition is
//! persisted atomically before the caller acts on it: an item is marked
//! claimed before a run is started, so a crash between claim and dispatch is
//! recoverable without silently submitting the same prompt twice.

use std::fs;
use std::io::Write as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use replen_base::replen_proto::method::QueueDispatchView;
use replen_base::replen_proto::serde_json::{self, Value, json};

/// When a queued prompt is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueMode {
    /// Start a new run after the current run completes successfully.
    Queue,
    /// Deliver as a user turn at the next safe model boundary in the active run.
    NextRound,
}

impl QueueMode {
    /// Stable spelling persisted and sent over the protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::NextRound => "next_round",
        }
    }
}

/// One queued prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPrompt {
    /// Stable item id used by take/remove operations.
    pub id: String,
    /// Prompt text.
    pub text: String,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
    /// Delivery mode.
    pub mode: QueueMode,
    /// Immutable attachment digest refs mentioned by the prompt.
    pub attachments: Vec<String>,
    /// When non-empty, the write-ahead claim token currently holding this item.
    pub claim: Option<String>,
    /// Settings evaluated when the current claim was dispatched.
    pub dispatch: Option<QueueDispatchView>,
}

/// Result of claiming the next item for dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The claimed prompt.
    pub prompt: QueuedPrompt,
    /// The write-ahead claim token; pass to `finish_claim`.
    pub claim: String,
}

/// Outcome of a claimed prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The run finished successfully; remove the claimed item and keep draining.
    Completed,
    /// The prompt never started; return it to the head and pause the queue.
    NotStarted(String),
    /// The run ended unsuccessfully; remove the claimed item and pause remaining items.
    Failed(String),
}

struct Inner {
    next_seq: u64,
    paused: Option<String>,
    items: Vec<QueuedPrompt>,
}

/// Durable prompt queue backed by one JSON file.
pub struct PromptQueue {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for PromptQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptQueue")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl PromptQueue {
    /// Open (or create empty) a queue file. A malformed existing file is an error.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or parsed.
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let inner = if path.exists() {
            parse(&fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)?
        } else {
            Inner {
                next_seq: 0,
                paused: None,
                items: Vec::new(),
            }
        };
        Ok(Self {
            path: Some(path),
            inner: Mutex::new(inner),
        })
    }

    /// An in-memory queue for daemons without durable storage.
    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            inner: Mutex::new(Inner {
                next_seq: 0,
                paused: None,
                items: Vec::new(),
            }),
        }
    }

    fn persist(&self, inner: &Inner) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let items: Vec<Value> = inner
            .items
            .iter()
            .map(|item| {
                json!({
                    "id": item.id,
                    "text": item.text,
                    "created_at_ms": item.created_at_ms,
                    "mode": item.mode.as_str(),
                    "attachments": item.attachments,
                    "claim": item.claim,
                    "dispatch": item.dispatch,
                })
            })
            .collect();
        let body = json!({
            "version": 1,
            "next_seq": inner.next_seq,
            "paused": inner.paused,
            "items": items,
        });
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let temp = path.with_extension("json.tmp");
        let mut file = fs::File::create(&temp).map_err(|e| format!("{}: {e}", temp.display()))?;
        file.write_all(body.to_string().as_bytes())
            .map_err(|e| format!("{}: {e}", temp.display()))?;
        file.sync_all()
            .map_err(|e| format!("{}: {e}", temp.display()))?;
        fs::rename(&temp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Append a prompt. Works while paused.
    ///
    /// # Errors
    /// Returns a message when the state cannot be persisted.
    #[cfg(test)]
    pub fn enqueue(&self, text: impl Into<String>, now_ms: i64) -> Result<QueuedPrompt, String> {
        self.enqueue_with_mode(text, QueueMode::Queue, now_ms)
    }

    /// Append a prompt with an explicit delivery mode.
    ///
    /// # Errors
    /// Returns a message when the state cannot be persisted.
    pub fn enqueue_with_mode(
        &self,
        text: impl Into<String>,
        mode: QueueMode,
        now_ms: i64,
    ) -> Result<QueuedPrompt, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        inner.next_seq = inner.next_seq.saturating_add(1);
        let text = text.into();
        let prompt = QueuedPrompt {
            id: format!("queued-{}", inner.next_seq),
            attachments: attachment_refs(&text),
            text,
            created_at_ms: now_ms,
            mode,
            claim: None,
            dispatch: None,
        };
        inner.items.push(prompt.clone());
        self.persist(&inner)?;
        drop(inner);
        Ok(prompt)
    }

    /// Current items in order and the pause reason, if paused.
    ///
    /// # Errors
    /// Returns a message when the lock is poisoned.
    pub fn list(&self) -> Result<(Vec<QueuedPrompt>, Option<String>), String> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        Ok((inner.items.clone(), inner.paused.clone()))
    }

    /// Remove a queued item (never a claimed one) by id, or the oldest when None.
    ///
    /// # Errors
    /// Returns a message when there is no such removable item or persistence fails.
    pub fn take(&self, id: Option<&str>) -> Result<QueuedPrompt, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        let position = match id {
            Some(id) => inner
                .items
                .iter()
                .position(|item| item.id == id && item.claim.is_none())
                .ok_or_else(|| format!("no queued prompt {id}"))?,
            None => inner
                .items
                .iter()
                .position(|item| item.claim.is_none())
                .ok_or_else(|| String::from("no queued prompt"))?,
        };
        let prompt = inner.items.remove(position);
        self.persist(&inner)?;
        drop(inner);
        Ok(prompt)
    }

    /// Update the text (and optionally delivery mode) of one unclaimed item.
    ///
    /// A claimed item is already being dispatched and cannot be edited; the
    /// refusal names it instead of silently changing a prompt the model saw.
    ///
    /// # Errors
    /// Returns a message when the item is missing, claimed, or persistence fails.
    pub fn update(
        &self,
        id: &str,
        text: impl Into<String>,
        mode: Option<QueueMode>,
    ) -> Result<QueuedPrompt, String> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(String::from("queued prompt text must not be empty"));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        let Some(item) = inner.items.iter_mut().find(|item| item.id == id) else {
            return Err(format!("no queued prompt {id}"));
        };
        if item.claim.is_some() {
            return Err(format!(
                "queued prompt {id} is already being dispatched and cannot be edited"
            ));
        }
        item.attachments = attachment_refs(&text);
        item.text = text;
        if let Some(mode) = mode {
            item.mode = mode;
        }
        let updated = item.clone();
        self.persist(&inner)?;
        drop(inner);
        Ok(updated)
    }

    /// Clear all queued and claimed items and lift any pause.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn clear(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        inner.items.clear();
        inner.paused = None;
        let result = self.persist(&inner);
        drop(inner);
        result
    }

    /// Pause dispatch with a human-readable reason.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn pause(&self, reason: impl Into<String>) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        inner.paused = Some(reason.into());
        let result = self.persist(&inner);
        drop(inner);
        result
    }

    /// Lift the pause so `claim_next` may dispatch again.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn resume(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        inner.paused = None;
        let result = self.persist(&inner);
        drop(inner);
        result
    }

    /// Claim the oldest unclaimed prompt, persisting the claim before returning.
    /// Returns None while paused or empty.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn claim_next(&self) -> Result<Option<Claim>, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        if inner.paused.is_some() || inner.items.iter().any(|item| item.claim.is_some()) {
            return Ok(None);
        }
        let Some(position) = inner
            .items
            .iter()
            .position(|item| item.claim.is_none() && item.mode == QueueMode::Queue)
        else {
            return Ok(None);
        };
        let claim = format!("claim-{}", inner.items[position].id);
        inner.items[position].claim = Some(claim.clone());
        let prompt = inner.items[position].clone();
        self.persist(&inner)?;
        drop(inner);
        Ok(Some(Claim { prompt, claim }))
    }

    /// Claim every unclaimed next-round prompt for delivery inside the active
    /// run. Returns empty when paused or none are waiting.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn claim_next_round(&self) -> Result<Vec<Claim>, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        if inner.paused.is_some() {
            return Ok(Vec::new());
        }
        let mut claims = Vec::new();
        for item in &mut inner.items {
            if item.mode == QueueMode::NextRound && item.claim.is_none() {
                let claim = format!("round-{}", item.id);
                item.claim = Some(claim.clone());
                claims.push(Claim {
                    prompt: item.clone(),
                    claim,
                });
            }
        }
        if !claims.is_empty() {
            self.persist(&inner)?;
        }
        drop(inner);
        Ok(claims)
    }

    /// Whether an unclaimed next-round prompt remains queued.
    ///
    /// # Errors
    /// Returns a message when the lock is poisoned.
    pub fn has_undelivered_next_round(&self) -> Result<bool, String> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        Ok(inner
            .items
            .iter()
            .any(|item| item.mode == QueueMode::NextRound && item.claim.is_none()))
    }

    /// Attach the dispatch-time session settings to the claimed item.
    ///
    /// # Errors
    /// Returns a message when the claim is unknown or persistence fails.
    pub fn annotate_dispatch(
        &self,
        claim: &str,
        dispatch: QueueDispatchView,
    ) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        let Some(item) = inner
            .items
            .iter_mut()
            .find(|item| item.claim.as_deref() == Some(claim))
        else {
            return Err(format!("no claimed prompt for {claim}"));
        };
        item.dispatch = Some(dispatch);
        let result = self.persist(&inner);
        drop(inner);
        result
    }

    /// Finish a claim. `Completed` removes the item and keeps draining; `Failed`
    /// removes the item and pauses the rest; `NotStarted` returns the item to the
    /// front and pauses it.
    ///
    /// # Errors
    /// Returns a message when the claim is unknown or persistence fails.
    pub fn finish_claim(&self, claim: &str, outcome: ClaimOutcome) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        let Some(position) = inner
            .items
            .iter()
            .position(|item| item.claim.as_deref() == Some(claim))
        else {
            return Err(format!("no claimed prompt for {claim}"));
        };
        let mut item = inner.items.remove(position);
        match outcome {
            ClaimOutcome::Completed => {}
            ClaimOutcome::Failed(reason) => {
                inner.paused = Some(reason);
            }
            ClaimOutcome::NotStarted(reason) => {
                item.claim = None;
                item.dispatch = None;
                inner.items.insert(0, item);
                inner.paused = Some(reason);
            }
        }
        let result = self.persist(&inner);
        drop(inner);
        result
    }

    /// Recover after daemon restart: pausing every non-empty queue and returning
    /// ambiguous claims to the front, never auto-dispatching them.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn recover_after_restart(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("queue lock poisoned"))?;
        if inner.items.is_empty() {
            return Ok(());
        }
        let had_claim = inner.items.iter().any(|item| item.claim.is_some());
        for item in &mut inner.items {
            item.claim = None;
        }
        inner.paused = Some(if had_claim {
            String::from(
                "daemon restarted while a queued prompt was being dispatched; review before resuming",
            )
        } else {
            String::from("daemon restarted; review the queue before resuming")
        });
        let result = self.persist(&inner);
        drop(inner);
        result
    }
}

/// Extract unique 64-hex attachment mentions in order of appearance.
fn attachment_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("@attachment:") {
        let after = &rest[start + "@attachment:".len()..];
        let id_len = after
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .map(char::len_utf8)
            .sum::<usize>();
        let id = &after[..id_len];
        if id.len() == 64 && !refs.iter().any(|existing| existing == id) {
            refs.push(id.to_owned());
        }
        rest = after;
    }
    refs
}

fn parse(text: &str) -> Result<Inner, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("malformed prompt queue: {e}"))?;
    if value.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(String::from("unsupported prompt queue version"));
    }
    let next_seq = value.get("next_seq").and_then(Value::as_u64).unwrap_or(0);
    let paused = value
        .get("paused")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut items = Vec::new();
    for item in value
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or("queue item has no id")?
            .to_owned();
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .ok_or("queue item has no text")?
            .to_owned();
        let created_at_ms = item
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let claim = item.get("claim").and_then(Value::as_str).map(str::to_owned);
        let dispatch = item
            .get("dispatch")
            .filter(|value| !value.is_null())
            .cloned()
            .and_then(|value| serde_json::from_value::<QueueDispatchView>(value).ok());
        let mode = match item.get("mode").and_then(Value::as_str) {
            Some("next_round" | "steer") => QueueMode::NextRound,
            _ => QueueMode::Queue,
        };
        let attachments = item
            .get("attachments")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        items.push(QueuedPrompt {
            id,
            text,
            created_at_ms,
            mode,
            attachments,
            claim,
            dispatch,
        });
    }
    Ok(Inner {
        next_seq,
        paused,
        items,
    })
}

/// Ensure a path is absolute and directed at a per-session queue file.
#[must_use]
#[cfg(test)]
pub fn queue_path(state_root: &Path, session: &str) -> PathBuf {
    state_root
        .join("sessions")
        .join(session)
        .join("prompt-queue.json")
}

#[cfg(test)]
mod tests {
    use super::{ClaimOutcome, PromptQueue, queue_path};
    use std::fs;
    use std::path::PathBuf;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = PathBuf::from("/tmp/opencode").join(format!(
            "replen-queue-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_nanos())
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn cleanup(dir: &PathBuf) -> Result<(), Box<dyn std::error::Error>> {
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn enqueue_claim_and_completion_persist_in_fifo_order() -> TestResult {
        let dir = temp("fifo")?;
        let path = queue_path(&dir, "sess_1");
        let queue = PromptQueue::open(path.clone()).map_err(|error| format!("open: {error}"))?;
        queue
            .enqueue("first", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        queue
            .enqueue("second", 2)
            .map_err(|error| format!("enqueue: {error}"))?;
        let claim = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        assert_eq!(claim.prompt.text, "first");
        assert!(claim.prompt.claim.is_some());
        // A fresh instance must see the write-ahead claim, not a queued item.
        let reopened = PromptQueue::open(path).map_err(|error| format!("reopen: {error}"))?;
        let (items, paused) = reopened.list().map_err(|error| format!("list: {error}"))?;
        assert_eq!(paused, None);
        assert!(items[0].claim.is_some());
        assert!(
            reopened
                .claim_next()
                .map_err(|error| format!("claim: {error}"))?
                .is_none(),
            "one claim at a time per item"
        );
        queue
            .finish_claim(&claim.claim, ClaimOutcome::Completed)
            .map_err(|error| format!("finish: {error}"))?;
        let next = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("second")?;
        assert_eq!(next.prompt.text, "second");
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn failure_pauses_remaining_and_resume_continues() -> TestResult {
        let dir = temp("pause")?;
        let queue =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("open: {error}"))?;
        queue
            .enqueue("one", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        queue
            .enqueue("two", 2)
            .map_err(|error| format!("enqueue: {error}"))?;
        let first = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        queue
            .finish_claim(
                &first.claim,
                ClaimOutcome::Failed(String::from("run failed")),
            )
            .map_err(|error| format!("finish: {error}"))?;
        let (items, paused) = queue.list().map_err(|error| format!("list: {error}"))?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "two");
        assert_eq!(paused.as_deref(), Some("run failed"));
        assert!(
            queue
                .claim_next()
                .map_err(|error| format!("claim: {error}"))?
                .is_none()
        );
        queue.resume().map_err(|error| format!("resume: {error}"))?;
        let second = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        assert_eq!(second.prompt.text, "two");
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn restart_recovery_pauses_and_does_not_auto_redispatch_claims() -> TestResult {
        let dir = temp("recover")?;
        let path = queue_path(&dir, "s");
        let queue = PromptQueue::open(path.clone()).map_err(|error| format!("open: {error}"))?;
        queue
            .enqueue("one", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        let claimed = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        assert!(claimed.prompt.claim.is_some());
        let restarted = PromptQueue::open(path).map_err(|error| format!("reopen: {error}"))?;
        restarted
            .recover_after_restart()
            .map_err(|error| format!("recover: {error}"))?;
        let (items, paused) = restarted.list().map_err(|error| format!("list: {error}"))?;
        assert_eq!(items[0].claim, None);
        assert!(paused.is_some());
        assert!(
            restarted
                .claim_next()
                .map_err(|error| format!("claim: {error}"))?
                .is_none(),
            "paused after restart"
        );
        restarted
            .resume()
            .map_err(|error| format!("resume: {error}"))?;
        assert_eq!(
            restarted
                .claim_next()
                .map_err(|error| format!("claim: {error}"))?
                .ok_or("some")?
                .prompt
                .text,
            "one"
        );
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn take_by_id_removes_only_unclaimed_items() -> TestResult {
        let dir = temp("take")?;
        let queue =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("open: {error}"))?;
        let first = queue
            .enqueue("one", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        let second = queue
            .enqueue("two", 2)
            .map_err(|error| format!("enqueue: {error}"))?;
        let claim = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        assert!(
            queue.take(Some(&first.id)).is_err(),
            "claimed item cannot be taken"
        );
        queue
            .finish_claim(&claim.claim, ClaimOutcome::Completed)
            .map_err(|error| format!("finish: {error}"))?;
        let taken = queue
            .take(Some(&second.id))
            .map_err(|error| format!("take second: {error}"))?;
        assert_eq!(taken.text, "two");
        assert_eq!(
            queue
                .list()
                .map_err(|error| format!("list: {error}"))?
                .0
                .len(),
            0
        );
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn update_edits_unclaimed_items_and_refuses_claimed_ones() -> TestResult {
        use super::QueueMode;
        let dir = temp("update")?;
        let queue =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("open: {error}"))?;
        let first = queue
            .enqueue("one", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        let second = queue
            .enqueue("two", 2)
            .map_err(|error| format!("enqueue: {error}"))?;
        let claim = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        assert!(
            queue.update(&first.id, "edited", None).is_err(),
            "a claimed item cannot be edited"
        );
        let updated = queue
            .update(&second.id, "edited two", Some(QueueMode::NextRound))
            .map_err(|error| format!("update second: {error}"))?;
        assert_eq!(updated.text, "edited two");
        assert_eq!(updated.mode, QueueMode::NextRound);
        assert_eq!(updated.attachments, Vec::<String>::new());
        assert!(queue.update("missing", "x", None).is_err());
        assert!(queue.update(&second.id, "   ", None).is_err());
        let reopened =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("reopen: {error}"))?;
        let (items, _) = reopened.list().map_err(|error| format!("list: {error}"))?;
        let saved = items
            .iter()
            .find(|item| item.id == second.id)
            .ok_or("second saved")?;
        assert_eq!(saved.text, "edited two");
        assert_eq!(saved.mode, QueueMode::NextRound);
        queue
            .finish_claim(&claim.claim, ClaimOutcome::Completed)
            .map_err(|error| format!("finish: {error}"))?;
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn next_round_items_do_not_dispatch_as_new_runs_and_are_claimed_separately() -> TestResult {
        use super::QueueMode;
        let dir = temp("modes")?;
        let queue =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("open: {error}"))?;
        let normal = queue
            .enqueue("next run", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        let round = queue
            .enqueue_with_mode("interject", QueueMode::NextRound, 2)
            .map_err(|error| format!("enqueue round: {error}"))?;
        assert_eq!(normal.mode, QueueMode::Queue);
        assert_eq!(round.mode, QueueMode::NextRound);
        assert!(
            queue
                .has_undelivered_next_round()
                .map_err(|error| format!("query: {error}"))?
        );
        let run_claim = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("run claim")?;
        assert_eq!(
            run_claim.prompt.id, normal.id,
            "claim_next must skip next_round"
        );
        let round_claims = queue
            .claim_next_round()
            .map_err(|error| format!("round claims: {error}"))?;
        assert_eq!(round_claims.len(), 1);
        assert_eq!(round_claims[0].prompt.text, "interject");
        assert!(
            !queue
                .has_undelivered_next_round()
                .map_err(|error| format!("query: {error}"))?
        );
        queue
            .finish_claim(&round_claims[0].claim, ClaimOutcome::Completed)
            .map_err(|error| format!("finish round: {error}"))?;
        queue
            .finish_claim(&run_claim.claim, ClaimOutcome::Completed)
            .map_err(|error| format!("finish run: {error}"))?;
        let reopened =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("reopen: {error}"))?;
        assert_eq!(
            reopened
                .list()
                .map_err(|error| format!("list: {error}"))?
                .0
                .len(),
            0
        );
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn queued_prompts_retain_immutable_attachment_refs_across_reopen() -> TestResult {
        let dir = temp("attachments")?;
        let digest = "a".repeat(64);
        let other = "b".repeat(64);
        let queue =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("open: {error}"))?;
        let item = queue
            .enqueue(
                format!("look @attachment:{digest} (shot.png) and @attachment:{other} and @attachment:{digest}"),
                5,
            )
            .map_err(|error| format!("enqueue: {error}"))?;
        assert_eq!(item.attachments, vec![digest.clone(), other.clone()]);
        let reopened =
            PromptQueue::open(queue_path(&dir, "s")).map_err(|error| format!("reopen: {error}"))?;
        let (items, _) = reopened.list().map_err(|error| format!("list: {error}"))?;
        assert_eq!(items[0].attachments, vec![digest, other]);
        cleanup(&dir)?;
        Ok(())
    }

    #[test]
    fn dispatch_settings_are_persisted_and_cleared_when_not_started() -> TestResult {
        let dir = temp("dispatch-settings")?;
        let path = queue_path(&dir, "sess_1");
        let queue = PromptQueue::open(path.clone()).map_err(|error| format!("open: {error}"))?;
        queue
            .enqueue("first", 1)
            .map_err(|error| format!("enqueue: {error}"))?;
        let claim = queue
            .claim_next()
            .map_err(|error| format!("claim: {error}"))?
            .ok_or("some")?;
        let settings = replen_base::replen_proto::method::QueueDispatchView {
            model: String::from("deepseek-flash"),
            effort: Some(String::from("high")),
            agent: String::from("build"),
            permissions: String::from("2 permission layer(s) evaluated"),
        };
        queue
            .annotate_dispatch(&claim.claim, settings.clone())
            .map_err(|error| format!("annotate: {error}"))?;
        let reopened = PromptQueue::open(path).map_err(|error| format!("reopen: {error}"))?;
        let (items, _) = reopened.list().map_err(|error| format!("list: {error}"))?;
        assert_eq!(items[0].dispatch.as_ref(), Some(&settings));
        reopened
            .finish_claim(
                &claim.claim,
                ClaimOutcome::NotStarted(String::from("refused")),
            )
            .map_err(|error| format!("not started: {error}"))?;
        let (items, paused) = reopened.list().map_err(|error| format!("list: {error}"))?;
        assert!(
            items[0].dispatch.is_none(),
            "returned item drops stale dispatch settings"
        );
        assert!(paused.is_some());
        cleanup(&dir)?;
        Ok(())
    }
}
