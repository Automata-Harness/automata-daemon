// SPDX-License-Identifier: MIT OR Apache-2.0
//! Generationed daemon snapshot and hot reload pipeline (T-26).
//!
//! One immutable generation holds the resolved configuration, permission
//! policies, provider catalogue metadata and transport, trust state, extension
//! config and environment metadata. A reload stages a candidate off to the
//! side, validates it, and only then swaps the current snapshot atomically with
//! a new generation number. A failed stage keeps the old generation and
//! publishes a diagnostic naming file, key and component.
//!
//! Provider swaps are drain-aware: a run acquires a lease on the provider slot
//! it starts with, the old slot is marked draining at commit, and it closes
//! only when the last lease drops. New runs resolve the new slot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use automata_config::{ChangeSet, ConfigError, Layers, Resolved, resolve};
use automata_permissions::Policy;
use automata_proto::event::PendingEvent;
use automata_proto::serde_json::{Value, json};
use automata_proto::server::Publisher;
use automata_provider::Provider;

/// Schema tag carried by generation reports and diagnostics.
pub const GENERATION_SCHEMA: &str = "automata.daemon-generation.v1";

/// One reload failure, naming the component, file and key when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Component that refused the stage: config, permissions, trust, provider.
    pub component: String,
    /// The file the failure is about, when known.
    pub file: Option<String>,
    /// The key the failure is about, when known.
    pub key: Option<String>,
    /// Human-readable refusal.
    pub message: String,
    /// The generation that remains in force.
    pub generation: u64,
    /// The generation the failed attempt would have produced.
    pub attempted_generation: u64,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}: {} (file {:?}, key {:?}, generation {})",
            self.component, self.message, self.file, self.key, self.generation
        )
    }
}

impl std::error::Error for Diagnostic {}

impl Diagnostic {
    /// JSON shape published in a config.diagnostic event.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "schema": GENERATION_SCHEMA,
            "component": self.component,
            "file": self.file,
            "key": self.key,
            "message": self.message,
            "generation": self.generation,
            "kept_generation": self.generation,
            "attempted_generation": self.attempted_generation,
            "last_known_good": true,
        })
    }
}

/// Metadata of one staged provider, with no credential value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMetadata {
    /// Catalogue provider name.
    pub name: String,
    /// Active model id.
    pub model: String,
    /// Endpoint base URL.
    pub base_url: String,
    /// Request timeout in milliseconds.
    pub timeout_ms: u64,
    /// Retry count from the resolved provider table.
    pub max_retries: u8,
    /// Whether a credential was resolved for this generation.
    pub credential_resolved: bool,
    /// Generation that owns this metadata.
    pub generation: u64,
    /// Content digest of the metadata fields (never a secret).
    pub digest: String,
}

impl ProviderMetadata {
    /// JSON shape safe for events and journals: no credential value or name.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "model": self.model,
            "base_url": self.base_url,
            "timeout_ms": self.timeout_ms,
            "max_retries": self.max_retries,
            "credential_resolved": self.credential_resolved,
            "generation": self.generation,
            "digest": self.digest,
        })
    }
}

/// A provider built by the host's admission seam for a staged generation.
pub struct ProviderBuild {
    /// Catalogue provider name.
    pub name: String,
    /// Active model id.
    pub model: String,
    /// Endpoint base URL.
    pub base_url: String,
    /// Whether a credential was resolved.
    pub credential_resolved: bool,
    /// The provider transport/adapter.
    pub provider: Arc<dyn Provider + Send + Sync>,
    /// Called once when the slot is closed after draining.
    pub on_close: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ProviderBuild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderBuild")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("credential_resolved", &self.credential_resolved)
            .finish_non_exhaustive()
    }
}

/// Admission seam called while staging a generation.
pub type ProviderBuilder = Arc<
    dyn Fn(&Resolved, &Path, Option<&Path>) -> Result<Option<ProviderBuild>, String> + Send + Sync,
>;

/// Trust record digest and path captured in a generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustState {
    /// Trust record path, when configured.
    pub path: Option<PathBuf>,
    /// Content digest of the record, when it exists and is readable.
    pub digest: Option<String>,
}

impl TrustState {
    /// Capture the current trust record bytes as a digest.
    #[must_use]
    pub fn capture(path: Option<&Path>) -> Self {
        let digest = path
            .and_then(|path| std::fs::read(path).ok())
            .map(|bytes| blake3::hash(&bytes).to_hex().to_string());
        Self {
            path: path.map(Path::to_path_buf),
            digest,
        }
    }

    /// JSON shape for snapshots and events.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path.as_ref().map(|path| path.display().to_string()),
            "digest": self.digest,
        })
    }
}

/// Host environment metadata captured without secret environment values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentMetadata {
    /// Operating system family.
    pub os: String,
    /// CPU architecture.
    pub arch: String,
    /// Workspace root.
    pub root: String,
    /// Derived state directory.
    pub state_dir: String,
}

impl EnvironmentMetadata {
    /// Capture metadata from the resolved workspace.
    #[must_use]
    pub fn capture(root: &Path, resolved: &Resolved) -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            root: root.display().to_string(),
            state_dir: resolved.config().workspace.state_dir.clone(),
        }
    }

    /// JSON shape for snapshots and events.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "os": self.os,
            "arch": self.arch,
            "root": self.root,
            "state_dir": self.state_dir,
        })
    }
}

/// Mutable drain bookkeeping for one provider slot.
struct DrainState {
    active: usize,
    draining: bool,
    closed: bool,
}

/// One generation's provider slot with lease-based drain tracking.
pub struct ProviderSlot {
    metadata: ProviderMetadata,
    provider: Arc<dyn Provider + Send + Sync>,
    state: Mutex<DrainState>,
    ready: Condvar,
    closed: AtomicBool,
    on_close: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ProviderSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderSlot")
            .field("metadata", &self.metadata)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl ProviderSlot {
    /// Build a slot around one provider and its metadata.
    #[must_use]
    pub fn new(
        metadata: ProviderMetadata,
        provider: Arc<dyn Provider + Send + Sync>,
        on_close: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            metadata,
            provider,
            state: Mutex::new(DrainState {
                active: 0,
                draining: false,
                closed: false,
            }),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            on_close,
        })
    }

    /// Metadata for this slot.
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    /// The provider value without a lease, for read-only inspection.
    #[must_use]
    pub fn provider(&self) -> Arc<dyn Provider + Send + Sync> {
        Arc::clone(&self.provider)
    }

    /// Acquire a lease that keeps the slot open until dropped.
    #[must_use]
    pub fn acquire(self: &Arc<Self>) -> ProviderLease {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counted = !state.closed;
        if counted {
            state.active += 1;
        }
        drop(state);
        ProviderLease {
            slot: Arc::clone(self),
            counted,
        }
    }

    /// Mark the slot draining; close immediately when no lease is active.
    pub fn begin_drain(&self) {
        let close = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.draining = true;
            if state.active == 0 && !state.closed {
                state.closed = true;
                true
            } else {
                false
            }
        };
        if close {
            self.finish_close();
        }
    }

    /// Whether the slot is draining.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .draining
    }

    /// Whether the slot has closed after drain.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Number of active leases.
    #[must_use]
    pub fn active_leases(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
    }

    /// Wait until the slot closes, bounded by timeout.
    #[must_use]
    pub fn wait_closed(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if state.closed {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next, _) = match self.ready.wait_timeout(state, remaining) {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = next;
        }
    }

    fn finish_close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.ready.notify_all();
        if let Some(callback) = &self.on_close {
            callback();
        }
    }

    fn release(&self) {
        let close = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active = state.active.saturating_sub(1);
            if state.draining && state.active == 0 && !state.closed {
                state.closed = true;
                true
            } else {
                false
            }
        };
        if close {
            self.finish_close();
        }
    }
}

/// A lease on one provider slot, held for the lifetime of a run/request.
pub struct ProviderLease {
    slot: Arc<ProviderSlot>,
    counted: bool,
}

impl std::fmt::Debug for ProviderLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderLease")
            .field("metadata", self.slot.metadata())
            .field("counted", &self.counted)
            .finish()
    }
}

impl ProviderLease {
    /// The provider this lease holds open.
    #[must_use]
    pub fn provider(&self) -> Arc<dyn Provider + Send + Sync> {
        self.slot.provider()
    }

    /// Metadata of the leased provider generation.
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        self.slot.metadata()
    }

    /// The underlying slot, for drain assertions.
    #[must_use]
    pub fn slot(&self) -> &Arc<ProviderSlot> {
        &self.slot
    }
}

impl Clone for ProviderLease {
    fn clone(&self) -> Self {
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counted = self.counted && !state.closed;
        if counted {
            state.active += 1;
        }
        drop(state);
        Self {
            slot: Arc::clone(&self.slot),
            counted,
        }
    }
}

impl Drop for ProviderLease {
    fn drop(&mut self) {
        if self.counted {
            self.slot.release();
        }
    }
}

/// One immutable accepted daemon generation.
pub struct GenerationSnapshot {
    /// Monotonic generation number; starts at 1.
    pub generation: u64,
    /// Resolved configuration for this generation.
    pub resolved: Resolved,
    /// What changed against the previous generation.
    pub changes: ChangeSet,
    /// Permission policies built from this generation's layers.
    pub permissions: Vec<Policy>,
    /// Provider catalogue metadata by name (no secret values).
    pub provider_catalog: BTreeMap<String, ProviderMetadata>,
    /// Active provider slot, when one was admitted.
    pub provider: Option<Arc<ProviderSlot>>,
    /// Trust record path and digest captured at stage time.
    pub trust: TrustState,
    /// Extension enablement and target narrowing.
    pub extensions: automata_config::EffectiveExtensions,
    /// Host environment metadata.
    pub environment: EnvironmentMetadata,
    /// Content hash of environment profile definitions.
    pub environments_hash: String,
}

impl std::fmt::Debug for GenerationSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenerationSnapshot")
            .field("generation", &self.generation)
            .field("changes", &self.changes)
            .field("provider", &self.provider)
            .field("trust", &self.trust)
            .finish_non_exhaustive()
    }
}

impl GenerationSnapshot {
    /// JSON summary for snapshot/status output; never includes secrets.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let provider = self
            .provider
            .as_ref()
            .map_or(Value::Null, |slot| slot.metadata().to_json());
        json!({
            "schema": GENERATION_SCHEMA,
            "generation": self.generation,
            "changes": {
                "config": self.changes.config,
                "permissions": self.changes.permissions,
                "extensions": self.changes.extensions,
            },
            "provider": provider,
            "provider_catalog": self
                .provider_catalog
                .values()
                .map(ProviderMetadata::to_json)
                .collect::<Vec<_>>(),
            "permissions": self.permissions.len(),
            "trust": self.trust.to_json(),
            "extensions": {
                "tools": self.extensions.tools.len(),
                "plugins": self.extensions.plugins.len(),
            },
            "environment": self.environment.to_json(),
            "environments": { "hash": self.environments_hash },
        })
    }
}

/// Internal staging refusal before it becomes a published diagnostic.
#[derive(Debug, Clone)]
struct StageFailure {
    component: &'static str,
    file: Option<String>,
    key: Option<String>,
    message: String,
}

impl StageFailure {
    fn new(component: &'static str, message: impl Into<String>) -> Self {
        Self {
            component,
            file: None,
            key: None,
            message: message.into(),
        }
    }

    fn with_file(mut self, file: Option<String>) -> Self {
        self.file = file;
        self
    }

    fn with_key(mut self, key: Option<String>) -> Self {
        self.key = key;
        self
    }

    fn diagnostic(&self, generation: u64, attempted_generation: u64) -> Diagnostic {
        Diagnostic {
            component: self.component.to_owned(),
            file: self.file.clone(),
            key: self.key.clone(),
            message: self.message.clone(),
            generation,
            attempted_generation,
        }
    }
}

/// Outcome of one reload attempt.
#[derive(Debug)]
pub enum ReloadReport {
    /// Nothing changed; generation stays the same.
    Unchanged {
        /// Current generation.
        generation: u64,
    },
    /// A new immutable generation committed.
    Updated {
        /// New generation number.
        generation: u64,
        /// The committed snapshot.
        snapshot: Arc<GenerationSnapshot>,
    },
    /// Staging refused; old generation intact.
    Rejected {
        /// Diagnostic naming component, file and key when known.
        diagnostic: Diagnostic,
    },
}

/// Staged candidate before commit; owns no serving state.
struct StagedGeneration {
    resolved: Resolved,
    policies: Vec<Policy>,
    provider: Option<ProviderBuild>,
    trust: TrustState,
    environment: EnvironmentMetadata,
}

fn config_failure(error: &ConfigError) -> StageFailure {
    StageFailure::new("config", error.to_string())
        .with_file(error.path().map(|path| path.display().to_string()))
        .with_key(error.key().map(str::to_owned))
}

fn metadata_digest(
    name: &str,
    model: &str,
    base_url: &str,
    timeout_ms: u64,
    max_retries: u8,
    credential_resolved: bool,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(name.as_bytes());
    hasher.update(&[0]);
    hasher.update(model.as_bytes());
    hasher.update(&[0]);
    hasher.update(base_url.as_bytes());
    hasher.update(&[0]);
    hasher.update(&timeout_ms.to_le_bytes());
    hasher.update(&[max_retries]);
    hasher.update(&[u8::from(credential_resolved)]);
    hasher.finalize().to_hex().to_string()
}

fn provider_metadata(
    build: &ProviderBuild,
    resolved: &Resolved,
    generation: u64,
) -> ProviderMetadata {
    let timeout_ms = resolved.config().providers.timeout_ms;
    let max_retries = resolved.config().providers.max_retries;
    ProviderMetadata {
        name: build.name.clone(),
        model: build.model.clone(),
        base_url: build.base_url.clone(),
        timeout_ms,
        max_retries,
        credential_resolved: build.credential_resolved,
        generation,
        digest: metadata_digest(
            &build.name,
            &build.model,
            &build.base_url,
            timeout_ms,
            max_retries,
            build.credential_resolved,
        ),
    }
}

fn provider_identity_eq(left: &ProviderMetadata, right: &ProviderMetadata) -> bool {
    left.name == right.name
        && left.model == right.model
        && left.base_url == right.base_url
        && left.timeout_ms == right.timeout_ms
        && left.max_retries == right.max_retries
        && left.credential_resolved == right.credential_resolved
        && left.digest == right.digest
}

fn build_provider_catalog(
    resolved: &Resolved,
    active: Option<&ProviderMetadata>,
    generation: u64,
) -> BTreeMap<String, ProviderMetadata> {
    let config = resolved.config();
    let mut catalog = BTreeMap::new();
    for (name, entry) in &config.providers.catalog {
        let model = entry.default_model.clone().unwrap_or_default();
        let base_url = entry.base_url.clone().unwrap_or_default();
        let timeout_ms = config.providers.timeout_ms;
        let max_retries = config.providers.max_retries;
        let credential_resolved = active.is_some_and(|metadata| metadata.name == *name)
            && active.is_some_and(|metadata| metadata.credential_resolved);
        let metadata = active
            .filter(|metadata| metadata.name == *name)
            .cloned()
            .unwrap_or_else(|| ProviderMetadata {
                name: name.clone(),
                model,
                base_url,
                timeout_ms,
                max_retries,
                credential_resolved,
                generation,
                digest: metadata_digest(
                    name,
                    entry.default_model.as_deref().unwrap_or(""),
                    entry.base_url.as_deref().unwrap_or(""),
                    timeout_ms,
                    max_retries,
                    credential_resolved,
                ),
            });
        catalog.insert(name.clone(), metadata);
    }
    catalog
}

/// The generationed daemon reload pipeline.
pub struct GenerationManager {
    layers: Layers,
    root: PathBuf,
    trust_path: Option<PathBuf>,
    builder: ProviderBuilder,
    current: RwLock<Arc<GenerationSnapshot>>,
    reload_lock: Mutex<()>,
    retired: Mutex<Vec<Arc<ProviderSlot>>>,
    publisher: Mutex<Option<Arc<dyn Publisher>>>,
    plugin_runtime: Mutex<Option<Arc<automata_plugins::PluginRuntime>>>,
}

impl std::fmt::Debug for GenerationManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenerationManager")
            .field("layers", &self.layers)
            .field("root", &self.root)
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl GenerationManager {
    /// Resolve and stage the initial generation.
    ///
    /// # Errors
    ///
    /// Returns a stage failure when the initial configuration, permission
    /// policies or provider admission cannot be staged.
    pub fn new(
        layers: Layers,
        root: PathBuf,
        trust_path: Option<PathBuf>,
        builder: ProviderBuilder,
    ) -> Result<Arc<Self>, Diagnostic> {
        let staged = stage_generation(&layers, &root, trust_path.as_deref(), &builder, false)
            .map_err(|failure| failure.diagnostic(0, 1))?;
        let provider_meta = staged
            .provider
            .as_ref()
            .map(|build| provider_metadata(build, &staged.resolved, 1));
        let catalog = build_provider_catalog(&staged.resolved, provider_meta.as_ref(), 1);
        let extensions = staged.resolved.config().extensions.clone();
        let provider = staged.provider.map(|build| {
            ProviderSlot::new(
                provider_meta.clone().unwrap_or_else(|| ProviderMetadata {
                    name: build.name.clone(),
                    model: build.model.clone(),
                    base_url: build.base_url.clone(),
                    timeout_ms: staged.resolved.config().providers.timeout_ms,
                    max_retries: staged.resolved.config().providers.max_retries,
                    credential_resolved: build.credential_resolved,
                    generation: 1,
                    digest: String::new(),
                }),
                build.provider,
                build.on_close,
            )
        });
        let snapshot = Arc::new(GenerationSnapshot {
            generation: 1,
            resolved: staged.resolved,
            changes: ChangeSet {
                config: true,
                permissions: true,
                extensions: true,
            },
            permissions: staged.policies,
            provider_catalog: catalog,
            provider,
            trust: staged.trust,
            extensions,
            environment: staged.environment,
            environments_hash: environments_hash(&root),
        });
        Ok(Arc::new(Self {
            layers,
            root,
            trust_path,
            builder,
            current: RwLock::new(snapshot),
            reload_lock: Mutex::new(()),
            retired: Mutex::new(Vec::new()),
            publisher: Mutex::new(None),
            plugin_runtime: Mutex::new(None),
        }))
    }

    /// Share the workspace plugin runtime for generationed plugin reloads.
    pub fn set_plugin_runtime(&self, runtime: Arc<automata_plugins::PluginRuntime>) {
        *self
            .plugin_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runtime);
    }

    /// Install the event publisher used for reload events and diagnostics.
    pub fn set_publisher(&self, publisher: Arc<dyn Publisher>) {
        *self
            .publisher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(publisher);
    }

    /// Publish one diagnostic event through the installed publisher.
    pub fn publish_diagnostic(&self, diagnostic: &Diagnostic) {
        self.publish_event("config.diagnostic", diagnostic.to_json());
    }

    /// Current immutable snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<GenerationSnapshot> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Current generation number.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.snapshot().generation
    }

    /// Current resolved configuration.
    #[must_use]
    pub fn resolved(&self) -> Resolved {
        self.snapshot().resolved.clone()
    }

    /// Current permission policies.
    #[must_use]
    pub fn policies(&self) -> Vec<Policy> {
        self.snapshot().permissions.clone()
    }

    /// Acquire a lease on the current provider slot, when one is admitted.
    #[must_use]
    pub fn acquire_provider(&self) -> Option<ProviderLease> {
        self.snapshot().provider.as_ref().map(ProviderSlot::acquire)
    }

    /// Retired provider slots that have not closed yet, plus closed ones.
    #[must_use]
    pub fn retired_providers(&self) -> Vec<Arc<ProviderSlot>> {
        self.retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Reload the layers through the staging pipeline.
    pub fn reload(&self, extension_hint: bool) -> ReloadReport {
        let _guard = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = self.snapshot();
        let attempted = previous.generation.saturating_add(1);
        let staged = match stage_generation(
            &self.layers,
            &self.root,
            self.trust_path.as_deref(),
            &self.builder,
            true,
        ) {
            Ok(staged) => staged,
            Err(failure) => {
                let diagnostic = failure.diagnostic(previous.generation, attempted);
                self.publish_event("config.diagnostic", diagnostic.to_json());
                return ReloadReport::Rejected { diagnostic };
            }
        };
        let old_config = previous.resolved.config();
        let new_config = staged.resolved.config();
        let provider_changed = provider_changed(&previous, &staged, attempted);
        let trust_changed = previous.trust != staged.trust;
        let env_changed = previous.environments_hash != environments_hash(&self.root);
        let changes = ChangeSet {
            config: old_config != new_config || trust_changed || env_changed,
            permissions: old_config.permissions != new_config.permissions
                || previous.resolved.permission_layers() != staged.resolved.permission_layers(),
            extensions: old_config.extensions != new_config.extensions,
        };
        if !changes.any() && !provider_changed && !extension_hint {
            return ReloadReport::Unchanged {
                generation: previous.generation,
            };
        }
        if !changes.any() && !provider_changed && extension_hint {
            self.publish_event(
                "extensions.reloaded",
                json!({ "generation": previous.generation }),
            );
            return ReloadReport::Unchanged {
                generation: previous.generation,
            };
        }
        let new_meta = staged
            .provider
            .as_ref()
            .map(|build| provider_metadata(build, &staged.resolved, attempted));
        let provider = staged.provider.map(|build| {
            let metadata = new_meta.clone().unwrap_or_else(|| ProviderMetadata {
                name: build.name.clone(),
                model: build.model.clone(),
                base_url: build.base_url.clone(),
                timeout_ms: staged.resolved.config().providers.timeout_ms,
                max_retries: staged.resolved.config().providers.max_retries,
                credential_resolved: build.credential_resolved,
                generation: attempted,
                digest: String::new(),
            });
            ProviderSlot::new(metadata, build.provider, build.on_close)
        });
        let catalog = build_provider_catalog(&staged.resolved, new_meta.as_ref(), attempted);
        let extensions = staged.resolved.config().extensions.clone();
        let snapshot = Arc::new(GenerationSnapshot {
            generation: attempted,
            resolved: staged.resolved,
            changes,
            permissions: staged.policies,
            provider_catalog: catalog,
            provider,
            trust: staged.trust,
            extensions,
            environment: staged.environment,
            environments_hash: environments_hash(&self.root),
        });
        {
            let mut current = self
                .current
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *current = Arc::clone(&snapshot);
        }
        if let Some(old_provider) = &previous.provider {
            old_provider.begin_drain();
            self.retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(old_provider));
        }
        for warning in snapshot.resolved.warnings() {
            let diagnostic = Diagnostic {
                component: String::from("config"),
                file: None,
                key: None,
                message: warning.clone(),
                generation: attempted,
                attempted_generation: attempted,
            };
            self.publish_event("config.diagnostic", diagnostic.to_json());
        }
        self.publish_reload_events(&snapshot, provider_changed, changes);
        if env_changed {
            self.publish_event(
                "environments.changed",
                json!({
                    "schema": GENERATION_SCHEMA,
                    "generation": snapshot.generation,
                    "id": format!("envgen-{}", &snapshot.environments_hash[..12]),
                    "hash": snapshot.environments_hash,
                }),
            );
        }
        self.reload_plugins(&snapshot);
        self.reload_repl_tools(&snapshot);
        ReloadReport::Updated {
            generation: attempted,
            snapshot,
        }
    }

    fn reload_plugins(&self, snapshot: &GenerationSnapshot) {
        let runtime = self
            .plugin_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(runtime) = runtime else {
            return;
        };
        let report = runtime.reload_staged(snapshot.generation, Duration::from_millis(250));
        self.publish_event(
            "plugins.reloaded",
            json!({
                "schema": GENERATION_SCHEMA,
                "generation": snapshot.generation,
                "reloaded": report.reloaded,
                "unchanged": report.unchanged,
                "failed": report.failed,
                "skipped_backoff": report.skipped_backoff,
                "plugin_generation": runtime.generation(),
            }),
        );
        for failure in &report.failed {
            let diagnostic = Diagnostic {
                component: String::from("plugin"),
                file: None,
                key: Some(failure.plugin.clone()),
                message: failure.cause.clone(),
                generation: snapshot.generation,
                attempted_generation: snapshot.generation,
            };
            self.publish_event("config.diagnostic", diagnostic.to_json());
        }
    }

    fn reload_repl_tools(&self, snapshot: &GenerationSnapshot) {
        let discovery = automata_repl_tools::Discovery::for_workspace(&self.root);
        let catalog = automata_repl_tools::Catalog::load(&discovery);
        let descriptor = catalog.runtime_descriptor();
        let hash = blake3::hash(descriptor.as_bytes()).to_hex().to_string();
        let rejected: Vec<Value> = catalog
            .rejected()
            .iter()
            .map(|error| {
                json!({
                    "component": "repl_tools",
                    "file": error.path().display().to_string(),
                    "message": error.to_string(),
                })
            })
            .collect();
        let packages = catalog.list().len();
        let tools: usize = catalog
            .list()
            .iter()
            .map(|package| package.tools().len())
            .sum();
        self.publish_event(
            "repl_tools.reloaded",
            json!({
                "schema": GENERATION_SCHEMA,
                "generation": snapshot.generation,
                "id": format!("replgen-{}", &hash[..12]),
                "hash": hash,
                "packages": packages,
                "tools": tools,
                "rejected": !rejected.is_empty(),
                "diagnostics": rejected,
            }),
        );
        for error in catalog.rejected() {
            let diagnostic = Diagnostic {
                component: String::from("repl_tools"),
                file: Some(error.path().display().to_string()),
                key: None,
                message: error.to_string(),
                generation: snapshot.generation,
                attempted_generation: snapshot.generation,
            };
            self.publish_event("config.diagnostic", diagnostic.to_json());
        }
    }

    fn publish_reload_events(
        &self,
        snapshot: &GenerationSnapshot,
        provider_changed: bool,
        changes: ChangeSet,
    ) {
        self.publish_event(
            "config.changed",
            json!({
                "schema": GENERATION_SCHEMA,
                "generation": snapshot.generation,
                "config": changes.config,
                "permissions": changes.permissions,
                "extensions": changes.extensions,
            }),
        );
        if changes.permissions {
            self.publish_event(
                "permissions.changed",
                json!({
                    "schema": GENERATION_SCHEMA,
                    "generation": snapshot.generation,
                    "policies": snapshot.permissions.len(),
                }),
            );
        }
        if provider_changed {
            let provider = snapshot
                .provider
                .as_ref()
                .map_or(Value::Null, |slot| slot.metadata().to_json());
            self.publish_event(
                "providers.changed",
                json!({
                    "schema": GENERATION_SCHEMA,
                    "generation": snapshot.generation,
                    "provider": provider,
                    "catalog": snapshot
                        .provider_catalog
                        .values()
                        .map(ProviderMetadata::to_json)
                        .collect::<Vec<_>>(),
                }),
            );
        }
        if changes.extensions {
            self.publish_event(
                "extensions.reloaded",
                json!({
                    "schema": GENERATION_SCHEMA,
                    "generation": snapshot.generation,
                }),
            );
        }
    }

    fn publish_event(&self, kind: &str, data: Value) {
        let publisher = self
            .publisher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(publisher) = publisher
            && let Err(error) = publisher.publish(PendingEvent::workspace(kind).with_data(data))
        {
            eprintln!("automatad: could not publish {kind}: {error}");
        }
    }
}

fn environments_hash(root: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    for relative in [".automata/environments.toml", "shell.nix", "default.nix"] {
        let path = root.join(relative);
        if let Ok(bytes) = std::fs::read(&path) {
            hasher.update(relative.as_bytes());
            hasher.update(&bytes);
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn stage_generation(
    layers: &Layers,
    root: &Path,
    trust_path: Option<&Path>,
    builder: &ProviderBuilder,
    strict_trust: bool,
) -> Result<StagedGeneration, StageFailure> {
    let resolved = resolve(layers).map_err(|error| config_failure(&error))?;
    let policies = crate::permissions::policies(&resolved, layers).map_err(|error| {
        StageFailure::new("permissions", error.to_string())
            .with_file(
                layers
                    .workspace_dir()
                    .map(|dir| dir.join("permissions.toml").display().to_string()),
            )
            .with_key(Some(error.key().to_owned()))
    })?;
    let mut trust_failure: Option<StageFailure> = None;
    for name in &resolved.config().routing.approved {
        match automata_config::provider_refusal(root, trust_path, name) {
            Ok(None) => {}
            Ok(Some(refusal)) => {
                let failure = StageFailure::new("trust", refusal.to_string())
                    .with_file(Some(refusal.path().to_owned()))
                    .with_key(Some(name.clone()));
                if trust_failure.is_none() {
                    trust_failure = Some(failure);
                }
            }
            Err(error) => {
                let failure =
                    StageFailure::new("trust", error.to_string()).with_key(Some(name.clone()));
                if trust_failure.is_none() {
                    trust_failure = Some(failure);
                }
            }
        }
    }
    if strict_trust && let Some(failure) = trust_failure {
        return Err(failure);
    }
    let provider = builder(&resolved, root, trust_path)
        .map_err(|message| StageFailure::new("provider", message))?;
    if let Some(build) = &provider
        && (build.name.is_empty() || build.model.is_empty() || build.base_url.is_empty())
    {
        return Err(StageFailure::new(
            "provider",
            "staged provider is missing name, model or base_url",
        ));
    }
    Ok(StagedGeneration {
        trust: TrustState::capture(trust_path),
        environment: EnvironmentMetadata::capture(root, &resolved),
        policies,
        provider,
        resolved,
    })
}

fn provider_changed(
    previous: &GenerationSnapshot,
    staged: &StagedGeneration,
    generation: u64,
) -> bool {
    let old = previous.provider.as_ref().map(|slot| slot.metadata());
    let new = staged
        .provider
        .as_ref()
        .map(|build| provider_metadata(build, &staged.resolved, generation));
    match (old, new.as_ref()) {
        (None, None) => false,
        (Some(old), Some(new)) => !provider_identity_eq(old, new),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    use automata_config::TrustGate;
    use automata_core::WORKSPACE_MARKER;
    use automata_proto::error::Refusal;
    use automata_provider::{
        Capability, CapabilityTable, CompatibleProvider, CompletionRequest, ScriptedTransport,
    };

    use crate::test_support::{MODEL, answer, scratch};

    #[derive(Default)]
    struct RecordingPublisher {
        events: Mutex<Vec<PendingEvent>>,
    }

    impl RecordingPublisher {
        fn kinds(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|event| event.kind().to_owned())
                .collect()
        }

        fn events(&self) -> Vec<PendingEvent> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl Publisher for RecordingPublisher {
        fn publish(&self, event: PendingEvent) -> Result<u64, Refusal> {
            let mut events = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            events.push(event);
            Ok(events.len() as u64)
        }

        fn head(&self) -> u64 {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len() as u64
        }
    }

    fn write_config_text(path: &Path, history: &str, provider_bytes: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(
            path,
            format!("schema_version = 1\n\n[git]\nhistory = \"{history}\"\n\n{provider_bytes}"),
        )
        .unwrap();
    }

    fn write_config(root: &Path, history: &str, provider_bytes: &str) {
        write_config_text(
            &root.join("global").join("config.toml"),
            history,
            provider_bytes,
        );
    }

    fn write_workspace_config(root: &Path, history: &str, provider_bytes: &str) {
        write_config_text(
            &root.join(WORKSPACE_MARKER).join("config.toml"),
            history,
            provider_bytes,
        );
    }

    fn provider_config(base_url: &str, model: &str) -> String {
        format!(
            "[providers.catalog.mock]\nkind = \"mock\"\nbase_url = \"{base_url}\"\n\
             default_model = \"{model}\"\n\n[routing]\napproved = [\"mock\"]\n"
        )
    }

    fn write_permissions(root: &Path, mode: &str, allow: &str) {
        let layer = root.join(WORKSPACE_MARKER);
        fs::create_dir_all(&layer).unwrap();
        fs::write(
            layer.join("permissions.toml"),
            format!("schema_version = 1\n\n[permissions]\nmode = \"{mode}\"\nallow = [{allow}]\n"),
        )
        .unwrap();
    }

    fn builder_with(closed: Arc<AtomicUsize>) -> ProviderBuilder {
        Arc::new(move |resolved, _root, _trust| {
            let model_id = resolved
                .config()
                .providers
                .catalog
                .get("mock")
                .and_then(|entry| entry.default_model.clone())
                .unwrap_or_else(|| String::from(MODEL));
            let table = CapabilityTable::new().with(&model_id, Capability::reference());
            let provider = CompatibleProvider::new(
                ScriptedTransport::once(answer("ok")),
                "https://mock.invalid/v1",
                table,
            );
            let closed = Arc::clone(&closed);
            Ok(Some(ProviderBuild {
                name: String::from("mock"),
                model: model_id,
                base_url: String::from("https://mock.invalid/v1"),
                credential_resolved: false,
                provider: Arc::new(provider),
                on_close: Some(Arc::new(move || {
                    closed.fetch_add(1, Ordering::SeqCst);
                })),
            }))
        })
    }

    fn layers_for(root: &Path) -> Layers {
        let global = root.join("global");
        Layers::new()
            .with_global(&global)
            .with_workspace(root.join(WORKSPACE_MARKER))
    }

    #[test]
    fn valid_reload_increments_generation_and_emits_typed_events()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = scratch("t26-valid")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        write_permissions(root, "ask", "");
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            None,
            builder_with(Arc::clone(&closed)),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        assert_eq!(manager.generation(), 1);
        assert!(manager.snapshot().provider.is_some());

        write_config(
            root,
            "rebase",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        write_permissions(root, "deny", "");
        let report = manager.reload(false);
        let ReloadReport::Updated {
            generation,
            snapshot,
        } = report
        else {
            return Err(format!("expected update, got {report:?}").into());
        };
        assert_eq!(generation, 2);
        assert_eq!(snapshot.generation, 2);
        assert!(snapshot.changes.config);
        assert!(snapshot.changes.permissions);
        assert_eq!(
            snapshot.resolved.config().git.history,
            automata_config::History::Rebase
        );
        let kinds = publisher.kinds();
        assert!(kinds.contains(&String::from("config.changed")), "{kinds:?}");
        assert!(
            kinds.contains(&String::from("permissions.changed")),
            "{kinds:?}"
        );
        for event in publisher.events() {
            assert_eq!(event.data()["generation"], 2, "{:?}", event.data());
        }
        Ok(())
    }

    #[test]
    fn invalid_toml_and_resolver_refusal_keep_old_generation_with_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = scratch("t26-invalid")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            None,
            builder_with(closed),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        let before = manager.snapshot();

        fs::write(
            root.join("global").join("config.toml"),
            "schema_version = 1\n[git\n",
        )?;
        let report = manager.reload(false);
        let ReloadReport::Rejected { diagnostic } = report else {
            return Err(format!("expected rejection, got {report:?}").into());
        };
        assert_eq!(diagnostic.component, "config");
        assert_eq!(diagnostic.generation, 1);
        assert_eq!(diagnostic.attempted_generation, 2);
        assert!(
            diagnostic
                .file
                .as_deref()
                .is_some_and(|file| file.ends_with("config.toml")),
            "{diagnostic:?}"
        );
        assert!(diagnostic.message.contains("config.toml"), "{diagnostic:?}");
        assert_eq!(manager.generation(), 1);
        assert_eq!(
            manager.snapshot().resolved.config(),
            before.resolved.config()
        );
        let events = publisher.events();
        let last = events.last().ok_or("no diagnostic event")?;
        assert_eq!(last.kind(), "config.diagnostic");
        assert_eq!(last.data()["kept_generation"], 1);
        assert_eq!(last.data()["component"], "config");

        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        fs::write(
            root.join("global").join("config.toml"),
            "schema_version = 1\n\n[git]\nunknown_key = true\n",
        )?;
        let report = manager.reload(false);
        let ReloadReport::Rejected { diagnostic } = report else {
            return Err(format!("expected rejection, got {report:?}").into());
        };
        assert_eq!(diagnostic.component, "config");
        assert_eq!(diagnostic.key.as_deref(), Some("git.unknown_key"));
        assert!(
            diagnostic
                .file
                .as_deref()
                .is_some_and(|file| file.ends_with("config.toml")),
            "{diagnostic:?}"
        );
        assert_eq!(manager.generation(), 1);
        Ok(())
    }

    #[test]
    fn untrusted_provider_change_is_refused_until_trust_accept()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = scratch("t26-trust")?;
        let root = workspace.path();
        let trust_dir = automata_testkit::TempDir::new("t26-trust-record")?;
        let trust_path = trust_dir.path().join("trust.toml");
        write_workspace_config(
            root,
            "merge",
            &provider_config("https://one.invalid/v1", "m1"),
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            Some(trust_path.clone()),
            builder_with(closed),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        let accepted_generation = manager.generation();
        assert_eq!(accepted_generation, 1);

        write_workspace_config(
            root,
            "merge",
            &provider_config("https://two.invalid/v1", "m2"),
        );
        let report = manager.reload(false);
        let ReloadReport::Rejected { diagnostic } = report else {
            return Err(format!("expected trust rejection, got {report:?}").into());
        };
        assert_eq!(diagnostic.component, "trust");
        assert_eq!(diagnostic.key.as_deref(), Some("mock"));
        assert!(
            diagnostic
                .file
                .as_deref()
                .is_some_and(|file| file.ends_with("config.toml")),
            "{diagnostic:?}"
        );
        assert_eq!(manager.generation(), accepted_generation);
        assert_eq!(
            manager
                .snapshot()
                .provider
                .as_ref()
                .map(|slot| slot.metadata().model.clone()),
            Some(String::from("m1"))
        );

        let mut gate = TrustGate::new(root, &trust_path)?;
        for artifact in automata_config::inventory(root)? {
            gate.accept(&artifact, "2026-12-25T00:00:00Z")?;
        }
        let report = manager.reload(false);
        let ReloadReport::Updated {
            generation,
            snapshot,
        } = report
        else {
            return Err(format!("expected update after trust accept, got {report:?}").into());
        };
        assert_eq!(generation, 2);
        assert_eq!(
            snapshot
                .provider
                .as_ref()
                .map(|slot| slot.metadata().model.clone()),
            Some(String::from("m2"))
        );
        assert!(
            publisher
                .kinds()
                .contains(&String::from("providers.changed"))
        );
        assert!(publisher.kinds().contains(&String::from("config.changed")));
        Ok(())
    }

    #[test]
    fn staging_failure_keeps_old_generation_and_names_component()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = scratch("t26-stage")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let builder_calls = Arc::clone(&calls);
        let builder: ProviderBuilder = Arc::new(move |resolved, _root, _trust| {
            let call = builder_calls.fetch_add(1, Ordering::SeqCst);
            if call > 0 {
                return Err(String::from("transport refused during stage"));
            }
            let model = resolved
                .config()
                .providers
                .catalog
                .get("mock")
                .and_then(|entry| entry.default_model.clone())
                .unwrap_or_else(|| String::from("m1"));
            let provider = CompatibleProvider::new(
                ScriptedTransport::once(answer("ok")),
                "https://mock.invalid/v1",
                CapabilityTable::new().with(&model, Capability::reference()),
            );
            let closed = Arc::clone(&closed);
            Ok(Some(ProviderBuild {
                name: String::from("mock"),
                model,
                base_url: String::from("https://mock.invalid/v1"),
                credential_resolved: false,
                provider: Arc::new(provider),
                on_close: Some(Arc::new(move || {
                    closed.fetch_add(1, Ordering::SeqCst);
                })),
            }))
        });
        let manager = GenerationManager::new(layers_for(root), root.to_path_buf(), None, builder)?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        write_config(
            root,
            "rebase",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let report = manager.reload(false);
        let ReloadReport::Rejected { diagnostic } = report else {
            return Err(format!("expected stage rejection, got {report:?}").into());
        };
        assert_eq!(diagnostic.component, "provider");
        assert!(diagnostic.message.contains("transport refused"));
        assert_eq!(manager.generation(), 1);
        assert_eq!(
            manager
                .snapshot()
                .provider
                .as_ref()
                .map(|slot| slot.metadata().model.clone()),
            Some(String::from("m1"))
        );
        assert_eq!(
            publisher.kinds().last().map(String::as_str),
            Some("config.diagnostic")
        );
        Ok(())
    }

    #[test]
    fn provider_swap_keeps_active_lease_on_old_transport_and_drains_after()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::mpsc;
        use std::thread;

        let workspace = scratch("t26-swap")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            None,
            builder_with(Arc::clone(&closed)),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());

        let old_lease = manager.acquire_provider().ok_or("no initial provider")?;
        let old_meta = old_lease.metadata().clone();
        let old_slot = Arc::clone(old_lease.slot());
        let old_provider = old_lease.provider();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let old_model = old_meta.model.clone();
        let request = thread::spawn(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            old_provider
                .complete(&CompletionRequest::new(old_model))
                .map(|completion| completion.text)
        });
        started_rx.recv().unwrap();
        assert_eq!(old_meta.generation, 1);
        assert_eq!(old_meta.model, "m1");

        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m2"),
        );
        let report = manager.reload(false);
        let ReloadReport::Updated {
            generation,
            snapshot,
        } = report
        else {
            return Err(format!("expected provider update, got {report:?}").into());
        };
        assert_eq!(generation, 2);
        let new_meta = snapshot
            .provider
            .as_ref()
            .ok_or("no new provider")?
            .metadata()
            .clone();
        assert_eq!(new_meta.model, "m2");
        assert_eq!(new_meta.generation, 2);
        assert!(old_slot.is_draining());
        assert!(!old_slot.is_closed());
        assert_eq!(old_slot.active_leases(), 1);
        let new_lease = manager.acquire_provider().ok_or("no new provider lease")?;
        assert_ne!(
            new_lease.slot().metadata().digest,
            old_slot.metadata().digest
        );
        assert_eq!(new_lease.metadata().model, "m2");

        release_tx.send(()).unwrap();
        let old_text = request.join().map_err(|_| "old request panicked")??;
        assert_eq!(old_text, "ok");
        assert!(!old_slot.is_closed());
        drop(old_lease);
        assert!(old_slot.wait_closed(Duration::from_secs(2)));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(old_slot.active_leases(), 0);
        let kinds = publisher.kinds();
        assert!(
            kinds.contains(&String::from("providers.changed")),
            "{kinds:?}"
        );
        let provider_event = publisher
            .events()
            .into_iter()
            .find(|event| event.kind() == "providers.changed")
            .ok_or("no providers.changed event")?;
        assert_eq!(provider_event.data()["generation"], 2);
        assert_eq!(provider_event.data()["provider"]["model"], "m2");
        let serialized = provider_event.data().to_string();
        assert!(!serialized.contains("api_key"));
        Ok(())
    }

    #[test]
    fn permission_tightening_applies_to_next_call_inside_existing_run()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::mpsc;
        use std::thread;

        use automata_permissions::Decision;
        use automata_tools::fs::Workspace;

        let workspace = scratch("t26-perm")?;
        let root = workspace.path();
        let trust_dir = automata_testkit::TempDir::new("t26-perm-trust")?;
        let trust_path = trust_dir.path().join("trust.toml");
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        write_permissions(root, "allow", "");
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            Some(trust_path.clone()),
            builder_with(closed),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        let shared = Arc::clone(&manager);
        let ws = Workspace::open(root)?.with_dynamic_policies(Arc::new(move || shared.policies()));
        let before = ws.broker().check(
            "fs.write",
            "notes.md",
            0,
            &automata_permissions::Consumed::none(),
        );
        assert_eq!(before.decision(), Decision::Allow);
        let old_allowed = before.is_allowed();

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let old_ws = ws.clone();
        let old_call = thread::spawn(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let decision = old_ws.broker().check(
                "fs.write",
                "notes.md",
                0,
                &automata_permissions::Consumed::none(),
            );
            (old_allowed, decision.decision())
        });
        started_rx.recv().unwrap();

        write_permissions(root, "deny", "");
        let report = manager.reload(false);
        let ReloadReport::Updated { generation, .. } = report else {
            return Err(format!("expected permission update, got {report:?}").into());
        };
        assert_eq!(generation, 2);
        let after = ws.broker().check(
            "fs.write",
            "notes.md",
            0,
            &automata_permissions::Consumed::none(),
        );
        assert_eq!(
            after.decision(),
            Decision::Deny,
            "the next call in the existing run must use the current generation"
        );
        release_tx.send(()).unwrap();
        let (captured, _) = old_call.join().map_err(|_| "old call panicked")?;
        assert!(
            captured,
            "the old tool implementation finished under the old decision"
        );

        let workflows = root.join(WORKSPACE_MARKER).join("workflows");
        fs::create_dir_all(&workflows)?;
        fs::write(
            workflows.join("board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let mut gate = TrustGate::new(root, &trust_path)?;
        for artifact in automata_config::inventory(root)? {
            gate.accept(&artifact, "2026-12-25T00:00:00Z")?;
        }
        let trust_report = manager.reload(false);
        let ReloadReport::Updated {
            generation,
            snapshot,
        } = trust_report
        else {
            return Err(format!("expected trust update, got {trust_report:?}").into());
        };
        assert_eq!(generation, 3);
        assert!(snapshot.trust.digest.is_some());
        assert!(
            publisher
                .kinds()
                .contains(&String::from("permissions.changed"))
        );
        Ok(())
    }

    #[test]
    fn reload_under_load_never_splits_generation_or_deadlocks()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::mpsc;
        use std::thread;

        let workspace = scratch("t26-load")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            None,
            builder_with(Arc::clone(&closed)),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        let old_lease = manager.acquire_provider().ok_or("no initial provider")?;
        let old_slot = Arc::clone(old_lease.slot());
        let drain_started = Instant::now();

        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let stop_rx = Arc::new(Mutex::new(stop_rx));
        let mut handles = Vec::new();
        for worker in 0..4usize {
            let root = root.to_path_buf();
            let manager = Arc::clone(&manager);
            handles.push(thread::spawn(move || {
                for step in 0..12usize {
                    let history = if (worker + step) % 2 == 0 {
                        "merge"
                    } else {
                        "rebase"
                    };
                    let model = if (worker + step) % 3 == 0 { "m3" } else { "m2" };
                    let config_path = root.join("global").join("config.toml");
                    let temp = root
                        .join("global")
                        .join(format!("config-{worker}-{step}.tmp"));
                    write_config_text(
                        &temp,
                        history,
                        &provider_config("https://mock.invalid/v1", model),
                    );
                    let _ = fs::rename(&temp, &config_path);
                    let _ = manager.reload(false);
                }
            }));
        }
        let observer_manager = Arc::clone(&manager);
        let observer_stop = Arc::clone(&stop_rx);
        let observer = thread::spawn(move || {
            let mut checks = 0usize;
            loop {
                if observer_stop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .try_recv()
                    .is_ok()
                {
                    break;
                }
                let snapshot = observer_manager.snapshot();
                if let Some(provider) = &snapshot.provider {
                    let meta = provider.metadata();
                    assert_eq!(meta.generation, snapshot.generation);
                    let catalog_model = snapshot
                        .resolved
                        .config()
                        .providers
                        .catalog
                        .get(&meta.name)
                        .and_then(|entry| entry.default_model.clone())
                        .unwrap_or_default();
                    assert_eq!(meta.model, catalog_model);
                }
                for metadata in snapshot.provider_catalog.values() {
                    assert_eq!(metadata.generation, snapshot.generation);
                }
                checks += 1;
            }
            checks
        });
        for handle in handles {
            handle.join().map_err(|_| "reload worker panicked")?;
        }
        stop_tx.send(()).unwrap();
        let checks = observer.join().map_err(|_| "observer panicked")?;
        assert!(checks > 0);
        let final_generation = manager.generation();
        assert!(final_generation >= 2, "expected at least one commit");
        let events = publisher.events();
        let changed: Vec<&PendingEvent> = events
            .iter()
            .filter(|event| event.kind() == "config.changed")
            .collect();
        assert_eq!(changed.len() as u64, final_generation - 1);
        let mut generations: Vec<u64> = changed
            .iter()
            .map(|event| event.data()["generation"].as_u64().unwrap_or(0))
            .collect();
        generations.sort_unstable();
        assert_eq!(generations, (2..=final_generation).collect::<Vec<_>>());
        for generation in 2..=final_generation {
            let indices: Vec<usize> = events
                .iter()
                .enumerate()
                .filter(|(_, event)| event.data()["generation"].as_u64() == Some(generation))
                .map(|(index, _)| index)
                .collect();
            let first = indices.first().copied().unwrap_or(usize::MAX);
            assert_eq!(events[first].kind(), "config.changed");
        }
        assert!(old_slot.is_draining());
        assert!(!old_slot.is_closed());
        drop(old_lease);
        let elapsed = drain_started.elapsed();
        assert!(old_slot.wait_closed(Duration::from_secs(2)));
        assert!(closed.load(Ordering::SeqCst) >= 1);
        eprintln!(
            "reload-under-load: generation={final_generation} checks={checks} events={} drain_ms={}",
            events.len(),
            elapsed.as_millis()
        );
        Ok(())
    }
    #[test]
    fn plugin_reload_event_records_generation_and_audit() -> Result<(), Box<dyn std::error::Error>>
    {
        let workspace = scratch("t26-plugins")?;
        let root = workspace.path();
        write_config(
            root,
            "merge",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let manager = GenerationManager::new(
            layers_for(root),
            root.to_path_buf(),
            None,
            builder_with(closed),
        )?;
        let publisher = Arc::new(RecordingPublisher::default());
        manager.set_publisher(publisher.clone());
        let plugin_runtime = Arc::new(automata_plugins::PluginRuntime::load_with_options(
            root,
            Some(&root.join(".automata").join("state")),
            200,
            None,
        ));
        manager.set_plugin_runtime(Arc::clone(&plugin_runtime));
        let env_dir = root.join(".automata");
        std::fs::create_dir_all(&env_dir)?;
        std::fs::write(
            env_dir.join("environments.toml"),
            "[profiles.dev]\npackages = [\"hello\"]\n",
        )?;
        write_config(
            root,
            "rebase",
            &provider_config("https://mock.invalid/v1", "m1"),
        );
        let report = manager.reload(false);
        let ReloadReport::Updated { generation, .. } = report else {
            return Err(format!("expected update, got {report:?}").into());
        };
        assert_eq!(generation, 2);
        let events = publisher.events();
        let reloaded = events
            .iter()
            .find(|event| event.kind() == "plugins.reloaded")
            .ok_or("no plugins.reloaded event")?;
        assert_eq!(reloaded.data()["generation"], 2);
        assert_eq!(reloaded.data()["plugin_generation"], 2);
        assert!(
            plugin_runtime
                .audit_records()
                .iter()
                .any(|record| { record.kind == "reload" && record.action == "generation=2" })
        );
        let repl = events
            .iter()
            .find(|event| event.kind() == "repl_tools.reloaded")
            .ok_or("no repl_tools.reloaded event")?;
        assert_eq!(repl.data()["generation"], 2);
        assert_eq!(repl.data()["rejected"], false);
        assert_eq!(repl.data()["hash"].as_str().map(str::len), Some(64));
        assert!(
            repl.data()["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("replgen-"))
        );
        let environment = events
            .iter()
            .find(|event| event.kind() == "environments.changed")
            .ok_or("no environments.changed event")?;
        assert_eq!(environment.data()["generation"], 2);
        assert_eq!(environment.data()["hash"].as_str().map(str::len), Some(64));
        Ok(())
    }
}
