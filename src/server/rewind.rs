//! Durable per-session conversation rewind marker.
//!
//! The marker records which conversation message was kept and how many later
//! messages were hidden. It is written atomically before the client hides the
//! suffix, so a reconnect or daemon restart can report what was rewound even
//! though the append-only event log keeps the original events for audit.

use std::fs;
use std::io::Write as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use replen_base::replen_proto::serde_json::{self, Value, json};

/// A persisted rewind marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindRecord {
    /// Identifier of the kept message.
    pub kept_id: String,
    /// Number of later projected messages hidden by the rewind.
    pub hidden: usize,
    /// Time of the rewind decision in milliseconds since the Unix epoch.
    pub rewound_at_ms: i64,
    /// Serialized conversation before the rewind, or None when undo is unavailable.
    pub undo_messages: Option<String>,
    /// Conversation revision immediately after the rewind.
    pub rewound_revision: Option<String>,
}

struct Inner {
    record: Option<RewindRecord>,
}

/// Durable rewind marker backed by one JSON file.
pub struct RewindStore {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for RewindStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RewindStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl RewindStore {
    /// Open an existing marker or start empty.
    ///
    /// # Errors
    /// Returns a message when the file exists but cannot be read or parsed.
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let inner = if path.exists() {
            parse(&fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)?
        } else {
            Inner { record: None }
        };
        Ok(Self {
            path: Some(path),
            inner: Mutex::new(inner),
        })
    }

    /// An in-memory marker for daemons without durable session storage.
    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            inner: Mutex::new(Inner { record: None }),
        }
    }

    fn persist(&self, inner: &Inner) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let body = inner.record.as_ref().map_or_else(
            || json!({"version": 1, "record": null}),
            |record| {
                json!({
                    "version": 1,
                    "kept_id": record.kept_id,
                    "hidden": record.hidden,
                    "rewound_at_ms": record.rewound_at_ms,
                    "undo_messages": record.undo_messages,
                    "rewound_revision": record.rewound_revision,
                })
            },
        );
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

    /// Record a rewind to a kept message.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    #[cfg(test)]
    pub fn mark(
        &self,
        kept_id: String,
        hidden: usize,
        now_ms: i64,
    ) -> Result<RewindRecord, String> {
        self.mark_with_undo(kept_id, hidden, now_ms, None, None)
    }

    /// Record a rewind marker together with the conversation snapshot that an
    /// undo can restore while no new conversation content exists.
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn mark_with_undo(
        &self,
        kept_id: String,
        hidden: usize,
        now_ms: i64,
        undo_messages: Option<String>,
        rewound_revision: Option<String>,
    ) -> Result<RewindRecord, String> {
        let record = RewindRecord {
            kept_id,
            hidden,
            rewound_at_ms: now_ms,
            undo_messages,
            rewound_revision,
        };
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("rewind lock poisoned"))?;
        inner.record = Some(record.clone());
        self.persist(&inner)?;
        drop(inner);
        Ok(record)
    }

    /// Read the current marker, if the conversation has been rewound.
    ///
    /// # Errors
    /// Returns a message when the lock is poisoned.
    pub fn get(&self) -> Result<Option<RewindRecord>, String> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| String::from("rewind lock poisoned"))?;
        Ok(inner.record.clone())
    }

    /// Clear the marker (used before a fork or explicit restore).
    ///
    /// # Errors
    /// Returns a message when persistence fails.
    pub fn clear(&self) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| String::from("rewind lock poisoned"))?;
        inner.record = None;
        let result = self.persist(&inner);
        drop(inner);
        result
    }
}

fn parse(text: &str) -> Result<Inner, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("malformed rewind marker: {e}"))?;
    if value.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(String::from("unsupported rewind marker version"));
    }
    let Some(record) = value.get("kept_id").and_then(Value::as_str) else {
        return Ok(Inner { record: None });
    };
    Ok(Inner {
        record: Some(RewindRecord {
            kept_id: record.to_owned(),
            hidden: value
                .get("hidden")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            rewound_at_ms: value
                .get("rewound_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            undo_messages: value
                .get("undo_messages")
                .and_then(Value::as_str)
                .map(str::to_owned),
            rewound_revision: value
                .get("rewound_revision")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
    })
}

/// Path of a session's durable rewind marker beside its event log.
#[must_use]
#[cfg(test)]
pub fn rewind_path(state_root: &Path, session: &str) -> PathBuf {
    state_root
        .join("sessions")
        .join(session)
        .join("rewind.json")
}

#[cfg(test)]
mod tests {
    use super::{RewindStore, rewind_path};
    use std::fs;
    use std::path::PathBuf;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = PathBuf::from("/tmp/opencode").join(format!(
            "replen-rewind-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_nanos())
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn rewind_marker_persists_and_clears() -> TestResult {
        let dir = temp("persist")?;
        let path = rewind_path(&dir, "sess_1");
        let store = RewindStore::open(path.clone()).map_err(|error| format!("open: {error}"))?;
        assert_eq!(store.get().map_err(|error| format!("get: {error}"))?, None);
        let marked = store
            .mark(String::from("say-12"), 4, 99)
            .map_err(|error| format!("mark: {error}"))?;
        assert_eq!(marked.kept_id, "say-12");
        let reopened = RewindStore::open(path).map_err(|error| format!("reopen: {error}"))?;
        let record = reopened
            .get()
            .map_err(|error| format!("get: {error}"))?
            .ok_or("record")?;
        assert_eq!(record.kept_id, "say-12");
        assert_eq!(record.hidden, 4);
        let marked = reopened
            .mark_with_undo(
                String::from("say-8"),
                2,
                100,
                Some(String::from("[\"saved\"]")),
                Some(String::from("rev-after")),
            )
            .map_err(|error| format!("mark with undo: {error}"))?;
        assert_eq!(marked.undo_messages.as_deref(), Some("[\"saved\"]"));
        let reopened = RewindStore::open(rewind_path(&dir, "sess_1"))
            .map_err(|error| format!("reopen: {error}"))?;
        let record = reopened
            .get()
            .map_err(|error| format!("get: {error}"))?
            .ok_or("record")?;
        assert_eq!(record.rewound_revision.as_deref(), Some("rev-after"));
        assert_eq!(record.undo_messages.as_deref(), Some("[\"saved\"]"));
        reopened
            .clear()
            .map_err(|error| format!("clear: {error}"))?;
        let reopened = RewindStore::open(rewind_path(&dir, "sess_1"))
            .map_err(|error| format!("reopen: {error}"))?;
        assert_eq!(
            reopened.get().map_err(|error| format!("get: {error}"))?,
            None
        );
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }
}
