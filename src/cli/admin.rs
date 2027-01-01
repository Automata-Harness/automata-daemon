// SPDX-License-Identifier: MIT OR Apache-2.0
//! Persistent organization/admin state backed by the identity policy model.
//!
//! State lives under .replen/state/admin/state.json with owner-only
//! permissions and atomic replace. The policy itself lives in
//! `replen_base::replen_proto::identity`; this store only persists and mutates it.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use replen_base::replen_proto::identity::{
    IdentityError, OidcProvider, Organization, ScimUser, verify_oidc_claims,
};
use serde::{Deserialize, Serialize};

/// Admin state schema identifier.
pub const ADMIN_STATE_SCHEMA: &str = "replen.admin.v1";

/// Persisted organization, OIDC provider and admin state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminState {
    /// State schema identifier.
    pub schema: String,
    /// Organization policy, when bootstrapped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<Organization>,
    /// Configured mock/live OIDC provider settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_provider: Option<OidcProvider>,
}

impl Default for AdminState {
    fn default() -> Self {
        Self {
            schema: ADMIN_STATE_SCHEMA.to_owned(),
            organization: None,
            oidc_provider: None,
        }
    }
}

/// Admin-state refusal.
#[derive(Debug)]
pub enum AdminError {
    /// Filesystem error.
    Io(std::io::Error),
    /// Malformed persisted JSON or schema mismatch.
    State(String),
    /// Organization was already bootstrapped.
    AlreadyBootstrapped,
    /// Organization is not bootstrapped.
    NotBootstrapped,
    /// Identity policy refusal.
    Identity(IdentityError),
}

impl fmt::Display for AdminError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "admin state I/O error: {error}"),
            Self::State(detail) => write!(formatter, "admin state error: {detail}"),
            Self::AlreadyBootstrapped => {
                write!(formatter, "organization is already bootstrapped")
            }
            Self::NotBootstrapped => write!(formatter, "organization is not bootstrapped"),
            Self::Identity(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for AdminError {}

impl From<std::io::Error> for AdminError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<IdentityError> for AdminError {
    fn from(error: IdentityError) -> Self {
        Self::Identity(error)
    }
}

/// Workspace-scoped admin state store.
#[derive(Clone, Debug)]
pub struct AdminStore {
    root: PathBuf,
}

impl AdminStore {
    /// Open a store rooted at one workspace.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// Persisted state file path.
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.root.join(".replen/state/admin/state.json")
    }

    /// Load state, defaulting to an unbootstrapped organization.
    ///
    /// # Errors
    ///
    /// Returns state errors for unreadable or malformed JSON and unsupported
    /// schema versions.
    pub fn load(&self) -> Result<AdminState, AdminError> {
        let path = self.state_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AdminState::default());
            }
            Err(error) => return Err(AdminError::Io(error)),
        };
        let state: AdminState = serde_json::from_str(&text)
            .map_err(|error| AdminError::State(format!("invalid admin JSON: {error}")))?;
        if state.schema != ADMIN_STATE_SCHEMA {
            return Err(AdminError::State(format!(
                "unsupported admin schema {:?}",
                state.schema
            )));
        }
        Ok(state)
    }

    /// Atomically replace persisted state with mode 0600.
    ///
    /// # Errors
    ///
    /// Returns state or I/O errors when serialization or write fails.
    pub fn save(&self, state: &AdminState) -> Result<(), AdminError> {
        let path = self.state_path();
        let parent = path
            .parent()
            .ok_or_else(|| AdminError::State(String::from("state path has no parent")))?;
        fs::create_dir_all(parent)?;
        let temp = parent.join(format!(".state-{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(state)
            .map_err(|error| AdminError::State(format!("cannot encode admin state: {error}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.write_all(b"\n")?;
        }
        #[cfg(not(unix))]
        {
            fs::write(&temp, text + "\n")?;
        }
        fs::rename(&temp, &path)?;
        Ok(())
    }

    /// Load, mutate and atomically save organization state.
    ///
    /// # Errors
    ///
    /// Returns admin state, identity policy or I/O errors.
    pub fn update<T>(
        &self,
        mutate: impl FnOnce(&mut AdminState) -> Result<T, IdentityError>,
    ) -> Result<T, AdminError> {
        let mut state = self.load()?;
        let output = mutate(&mut state)?;
        self.save(&state)?;
        Ok(output)
    }

    /// Bootstrap the organization once with an optional OIDC provider.
    ///
    /// # Errors
    ///
    /// Refuses an already-bootstrapped organization or malformed input.
    pub fn bootstrap(
        &self,
        org_id: &str,
        name: &str,
        owner_id: &str,
        provider: Option<OidcProvider>,
    ) -> Result<AdminState, AdminError> {
        if org_id.trim().is_empty() || name.trim().is_empty() || owner_id.trim().is_empty() {
            return Err(AdminError::Identity(IdentityError::InvalidIdentity(
                String::from("organization id, name and owner id are required"),
            )));
        }
        let mut state = self.load()?;
        if state.organization.is_some() {
            return Err(AdminError::AlreadyBootstrapped);
        }
        state.organization = Some(Organization::new(org_id, name, owner_id));
        state.oidc_provider = provider;
        self.save(&state)?;
        Ok(state)
    }

    /// Verify OIDC claims against persisted provider and sync the SCIM user.
    ///
    /// # Errors
    ///
    /// Refuses a missing provider or organization, invalid claims and identity
    /// policy refusals.
    pub fn oidc_login(
        &self,
        actor_id: &str,
        claims: &replen_base::replen_proto::identity::OidcClaims,
        now_ms: u64,
    ) -> Result<ScimUser, AdminError> {
        let mut state = self.load()?;
        let provider = state
            .oidc_provider
            .as_ref()
            .ok_or_else(|| AdminError::State(String::from("OIDC provider is not configured")))?;
        let scim = verify_oidc_claims(provider, claims)?;
        let organization = state
            .organization
            .as_mut()
            .ok_or(AdminError::NotBootstrapped)?;
        organization.sync_scim_user(actor_id, &scim, now_ms)?;
        self.save(&state)?;
        Ok(scim)
    }
}
