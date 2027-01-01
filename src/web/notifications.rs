// SPDX-License-Identifier: MIT OR Apache-2.0
//! Notification settings, credential resolution and audit for the web backend.

use std::path::{Path, PathBuf};

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_net::notify::{
    DispatchReport, Dispatcher, NotificationEvent, NotificationSettings, NotifyError,
    load_settings, read_audit, save_settings,
};
use replen_base::replen_secrets::{Broker, ProviderEntry, Secret};
use serde_json::{Value, json};

/// Workspace state directory used by notifications.
pub fn workspace_state_dir(workspace: &Path) -> PathBuf {
    workspace.join(WORKSPACE_MARKER).join("state")
}

/// Owned notification dispatcher and persisted settings for one backend.
pub struct NotificationCenter {
    pub dispatcher: Dispatcher,
    pub state_dir: PathBuf,
    pub last_error: Option<String>,
}

impl NotificationCenter {
    /// Load settings from the workspace state directory, defaulting to opt-in off.
    pub fn open(workspace: &Path) -> Self {
        let state_dir = workspace_state_dir(workspace);
        match load_settings(&state_dir) {
            Ok(settings) => match Dispatcher::new(settings, state_dir.clone()) {
                Ok(dispatcher) => Self {
                    dispatcher,
                    state_dir,
                    last_error: None,
                },
                Err(error) => Self::fallback(state_dir, error.to_string()),
            },
            Err(error) => Self::fallback(state_dir, error.to_string()),
        }
    }

    fn fallback(state_dir: PathBuf, error: String) -> Self {
        let dispatcher = Dispatcher::new(NotificationSettings::default(), state_dir.clone())
            .unwrap_or_else(|_| unreachable!("the default notification settings are valid"));
        Self {
            dispatcher,
            state_dir,
            last_error: Some(error),
        }
    }

    /// Persist and apply validated settings.
    pub fn update_settings(&mut self, settings: NotificationSettings) -> Result<(), NotifyError> {
        save_settings(&self.state_dir, &settings)?;
        self.dispatcher.replace_settings(settings)?;
        self.last_error = None;
        Ok(())
    }

    /// JSON projection for snapshots and action responses (no secret values).
    pub fn snapshot(&self) -> Value {
        let settings = self.dispatcher.settings();
        let audit = read_audit(&self.state_dir, 20).unwrap_or_default();
        json!({
            "schema_version": settings.schema_version,
            "enabled": settings.enabled,
            "quiet_hours": settings.quiet_hours,
            "channels": settings.channels,
            "rules": settings.rules,
            "audit": audit,
            "last_error": self.last_error,
        })
    }

    /// Dispatch one event through the owned dispatcher.
    pub fn dispatch(&self, event: &NotificationEvent) -> DispatchReport {
        self.dispatcher
            .dispatch(event, &|name, env| resolve_channel_credential(name, env))
    }
}

fn resolve_channel_credential(name: &str, env: Option<&str>) -> Result<Secret, String> {
    let mut entry = ProviderEntry::new(name);
    if let Some(env) = env {
        entry = entry.with_env(env);
    }
    Broker::new()
        .resolve(&entry)
        .map(|resolved| Secret::new(resolved.expose().to_owned()))
        .map_err(|error| error.code().to_owned())
}
