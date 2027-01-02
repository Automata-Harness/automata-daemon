// SPDX-License-Identifier: MIT OR Apache-2.0
//! Workspace-scoped session search index and opt-in persistent memory services.
//!
//! Search index state is derived under .replen/state/search/ and rebuilt from
//! verified session event logs. Memory state is explicit opt-in under
//! .replen/state/memory/state.json with mode-0600 atomic writes.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use replen_base::replen_session::memory::{
    MemoryEntry, MemoryMatch, MemoryPolicy, MemoryScope, MemoryStore,
};
use replen_base::replen_session::search::{SearchFilter, SearchHit, SessionSearchIndex};
use replen_base::replen_store::Store;
use serde::{Deserialize, Serialize};

/// Memory state file schema.
pub const MEMORY_STATE_SCHEMA: &str = "replen.memory-state.v1";

/// Persisted memory policy and store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryState {
    /// State schema identifier.
    pub schema: String,
    /// Explicit opt-in policy.
    pub policy: MemoryPolicy,
    /// Persisted entries.
    pub store: MemoryStore,
}

impl Default for MemoryState {
    fn default() -> Self {
        Self {
            schema: MEMORY_STATE_SCHEMA.to_owned(),
            policy: MemoryPolicy::default(),
            store: MemoryStore::new(),
        }
    }
}

fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| String::from("state path has no parent"))?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state"),
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|error| error.to_string())?;
        file.write_all(text.as_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(b"\n").map_err(|error| error.to_string())?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&temp, format!("{text}\n")).map_err(|error| error.to_string())?;
    }
    fs::rename(&temp, path).map_err(|error| error.to_string())
}

/// Workspace session search index service.
#[derive(Clone, Debug)]
pub struct SearchService {
    root: PathBuf,
}

impl SearchService {
    /// Create a service rooted at one workspace.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// Workspace label used in indexed documents and filters.
    #[must_use]
    pub fn workspace(&self) -> String {
        self.root.display().to_string()
    }

    /// Persisted search index path.
    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        self.root.join(".replen/state/search/index.json")
    }

    /// Load the persisted index, or an empty index when absent.
    ///
    /// # Errors
    ///
    /// Returns parse/schema errors for malformed persisted state.
    pub fn load_index(&self) -> Result<SessionSearchIndex, String> {
        let path = self.index_path();
        match fs::read_to_string(&path) {
            Ok(text) => SessionSearchIndex::from_json(&text).map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(SessionSearchIndex::new())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Persist the search index atomically with owner-only permissions.
    ///
    /// # Errors
    ///
    /// Returns serialization or filesystem errors.
    pub fn save_index(&self, index: &SessionSearchIndex) -> Result<(), String> {
        let text = index.to_json().map_err(|error| error.to_string())?;
        atomic_write(&self.index_path(), &text)
    }

    /// Rebuild the workspace index from verified session event logs.
    ///
    /// # Errors
    ///
    /// Returns store or schema errors while reading a session log or saving the
    /// resulting index.
    pub fn backfill(&self) -> Result<SessionSearchIndex, String> {
        let mut index = SessionSearchIndex::new();
        let sessions_dir = self.root.join(".replen/sessions");
        let scratch = self.root.join(".replen/state/search/scratch");
        fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
        if sessions_dir.is_dir() {
            let mut directories: Vec<PathBuf> = fs::read_dir(&sessions_dir)
                .map_err(|error| error.to_string())?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            directories.sort();
            for directory in directories {
                let log = directory.join("events.sqlite");
                if !log.is_file() {
                    continue;
                }
                let session_id = directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| String::from("session directory has non-UTF-8 name"))?
                    .to_owned();
                let store = Store::open_verified_read_only(&log, &scratch)
                    .map_err(|error| error.to_string())?;
                index
                    .backfill_store(&self.workspace(), &session_id, &store, None)
                    .map_err(|error| error.to_string())?;
                store.close().map_err(|error| error.to_string())?;
            }
        }
        self.save_index(&index)?;
        Ok(index)
    }

    /// Drop documents older than a retention cutoff and persist the index.
    ///
    /// # Errors
    ///
    /// Returns load/save errors.
    pub fn prune_before(&self, cutoff_ms: u64) -> Result<usize, String> {
        let mut index = self.load_index()?;
        let removed = index.prune_before(cutoff_ms);
        self.save_index(&index)?;
        Ok(removed)
    }

    /// Search the persisted index with the provided filter.
    ///
    /// # Errors
    ///
    /// Returns persisted index errors.
    pub fn search(&self, query: &str, filter: &SearchFilter) -> Result<Vec<SearchHit>, String> {
        let index = self.load_index()?;
        Ok(index.search(query, filter))
    }
}

/// Whether a configure call enables or disables memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryToggle {
    /// Disable memory.
    Disable,
    /// Enable memory.
    Enable,
}

/// Workspace opt-in persistent memory service.
#[derive(Clone, Debug)]
pub struct MemoryService {
    root: PathBuf,
}

impl MemoryService {
    /// Create a service rooted at one workspace.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// Persisted memory state path.
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.root.join(".replen/state/memory/state.json")
    }

    /// Load persisted memory state, defaulting to disabled empty state.
    ///
    /// # Errors
    ///
    /// Returns JSON/schema errors for malformed state.
    pub fn load(&self) -> Result<MemoryState, String> {
        let path = self.state_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MemoryState::default());
            }
            Err(error) => return Err(error.to_string()),
        };
        let state: MemoryState = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if state.schema != MEMORY_STATE_SCHEMA {
            return Err(format!(
                "unsupported memory state schema {:?}",
                state.schema
            ));
        }
        Ok(state)
    }

    /// Persist memory state atomically with owner-only permissions.
    ///
    /// # Errors
    ///
    /// Returns serialization or filesystem errors.
    pub fn save(&self, state: &MemoryState) -> Result<(), String> {
        let text = serde_json::to_string_pretty(state).map_err(|error| error.to_string())?;
        atomic_write(&self.state_path(), &text)
    }

    /// Enable or disable memory, optionally replacing allowed scopes.
    ///
    /// # Errors
    ///
    /// Returns load/save errors.
    pub fn configure(
        &self,
        toggle: MemoryToggle,
        allowed_scopes: Option<BTreeSet<MemoryScope>>,
    ) -> Result<MemoryState, String> {
        let mut state = self.load()?;
        state.policy.enabled = matches!(toggle, MemoryToggle::Enable);
        if let Some(scopes) = allowed_scopes {
            state.policy.allowed_scopes = scopes;
        }
        self.save(&state)?;
        Ok(state)
    }

    /// Remember one entry under the persisted opt-in policy.
    ///
    /// # Errors
    ///
    /// Returns load, policy, validation or save errors.
    pub fn remember(&self, entry: MemoryEntry, now_ms: u64) -> Result<bool, String> {
        let mut state = self.load()?;
        let changed = state
            .store
            .remember(entry, &state.policy, now_ms)
            .map_err(|error| error.to_string())?;
        self.save(&state)?;
        Ok(changed)
    }

    /// Retrieve matching memories scoped to the caller workspace/session.
    ///
    /// # Errors
    ///
    /// Returns load errors.
    pub fn retrieve(
        &self,
        query: &str,
        workspace: &str,
        session_id: &str,
        now_ms: u64,
    ) -> Result<Vec<MemoryMatch>, String> {
        let state = self.load()?;
        Ok(state
            .store
            .retrieve(query, &state.policy, workspace, session_id, now_ms))
    }

    /// Clear entries in one scope, optionally narrowed by workspace/session.
    ///
    /// # Errors
    ///
    /// Returns load/save errors.
    pub fn clear(
        &self,
        scope: MemoryScope,
        workspace: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<usize, String> {
        let mut state = self.load()?;
        let removed = state.store.clear(scope, workspace, session_id);
        self.save(&state)?;
        Ok(removed)
    }

    /// Delete one entry by id.
    ///
    /// # Errors
    ///
    /// Returns load/save errors.
    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let mut state = self.load()?;
        let removed = state.store.delete(id);
        self.save(&state)?;
        Ok(removed)
    }
}
