// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pre-spend enforcement for live model calls.
//!
//! Every live provider call passes through [`SpendGate`] before the adapter can
//! build or send an HTTP request. The gate asks the workspace broker about
//! `model.call` and `net.http` through the same `authorize_action` path every
//! capability uses, so an `ask` with no client, a denied rule or a missing
//! grant refuses with a typed `Error::Denied` and zero outbound requests. The
//! agent loop reserves the budget before calling the provider and releases it
//! when `stream` returns an error, so a denied call also refunds its
//! reservation. Audit entries carry action, resource, decision and code only:
//! never prompt text, credentials or provider bodies.

use std::sync::{Arc, Mutex};

use automata_errors::ErrorCode;
use automata_permissions::Action;
use automata_provider::{Capability, CompletionRequest, Error, EventStream, Provider};
use automata_tools::fs::Workspace;

/// One audited pre-spend decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpendAudit {
    /// Action name (`model.call` or `net.http`).
    pub action: String,
    /// Resource matched by the policy (model id or query-free network target).
    pub resource: String,
    /// `allow` or `deny`.
    pub decision: String,
    /// Closed-set refusal code when denied.
    pub code: Option<String>,
}

impl SpendAudit {
    /// JSON form for events/tests; contains no prompt or secret.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "action": self.action,
            "resource": self.resource,
            "decision": self.decision,
            "code": self.code,
        })
        .to_string()
    }
}

type AuditSink = Arc<dyn Fn(&SpendAudit) + Send + Sync>;

/// The pre-spend gate for one provider endpoint and workspace policy.
#[derive(Clone)]
pub struct SpendGate {
    workspace: Workspace,
    provider: String,
    base_url: String,
    audit: Arc<Mutex<Vec<SpendAudit>>>,
    sink: Option<AuditSink>,
}

impl SpendGate {
    /// Build a gate over a workspace with its policy (and asker, if any).
    #[must_use]
    pub fn new(
        workspace: Workspace,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            workspace,
            provider: provider.into(),
            base_url: base_url.into(),
            audit: Arc::new(Mutex::new(Vec::new())),
            sink: None,
        }
    }

    /// Emit each decision to `sink` as it happens (daemon event audit).
    #[must_use]
    pub fn with_sink(mut self, sink: AuditSink) -> Self {
        self.sink = Some(sink);
        self
    }

    /// The decisions recorded so far.
    #[must_use]
    pub fn audit(&self) -> Vec<SpendAudit> {
        self.audit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Check permission and network policy before a model call.
    ///
    /// # Errors
    ///
    /// [`Error::Denied`] carrying the broker's closed-set code and a
    /// remediation hint naming the grant no prompt or secret is included.
    pub fn check(&self, model: &str) -> Result<(), Error> {
        self.check_action(Action::ModelCall, model)?;
        let target = automata_net::Target::parse(&self.base_url).map_err(|error| {
            Error::Denied {
                code: ErrorCode::NetBlocked,
                message: format!(
                    "provider endpoint is not a valid network target: {error}; fix providers.catalog.{} base_url",
                    self.provider
                ),
            }
        })?;
        let resource = target.resource().to_string();
        self.check_action(Action::NetHttp, &resource)
    }

    fn check_action(&self, action: Action, resource: &str) -> Result<(), Error> {
        match self.workspace.authorize_action(action, resource) {
            Ok(()) => {
                self.record(action.as_str(), resource, "allow", None);
                Ok(())
            }
            Err(refusal) => {
                let code = refusal.code();
                self.record(
                    action.as_str(),
                    resource,
                    "deny",
                    Some(code.as_str().to_owned()),
                );
                let hint = match action {
                    Action::ModelCall => {
                        let endpoint = automata_net::Target::parse(&self.base_url).map_or_else(
                            |_| self.base_url.clone(),
                            |target| target.resource().to_string(),
                        );
                        format!(
                            "grant `--allow model.call:*` and `--allow net.http:{endpoint}`, or add `model.call`/`net.http` allow rules; model `{resource}` on provider `{}`",
                            self.provider
                        )
                    }
                    Action::NetHttp => format!(
                        "grant `--allow net.http:{resource}` or add a `net.http` allow rule"
                    ),
                    other => format!("grant `--allow {}:*` or add a policy rule", other.as_str()),
                };
                Err(Error::Denied {
                    code,
                    message: format!("{}; {hint}", refusal.message()),
                })
            }
        }
    }

    fn record(&self, action: &str, resource: &str, decision: &str, code: Option<String>) {
        let entry = SpendAudit {
            action: action.to_owned(),
            resource: resource.to_owned(),
            decision: decision.to_owned(),
            code,
        };
        self.audit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry.clone());
        if let Some(sink) = &self.sink {
            sink(&entry);
        }
    }
}

/// A provider wrapped with the pre-spend gate.
pub struct GatedProvider {
    inner: Arc<dyn Provider + Send + Sync>,
    gate: SpendGate,
}

impl GatedProvider {
    /// Wrap `inner` behind `gate`.
    #[must_use]
    pub fn new(inner: Arc<dyn Provider + Send + Sync>, gate: SpendGate) -> Self {
        Self { inner, gate }
    }
}

impl Provider for GatedProvider {
    fn capabilities(&self, model: &str) -> Result<Capability, Error> {
        self.inner.capabilities(model)
    }

    fn stream(&self, request: &CompletionRequest) -> Result<EventStream, Error> {
        self.gate.check(&request.model)?;
        self.inner.stream(request)
    }

    fn requires_spend_gate(&self) -> bool {
        true
    }
}

/// Marker wrapper for a live provider, used until the per-run workspace gate
/// is attached in the daemon turn.
pub struct LiveProvider {
    inner: Arc<dyn Provider + Send + Sync>,
    provider: String,
    base_url: String,
}

impl LiveProvider {
    /// Mark `inner` as requiring the spend gate with its provider name and URL.
    #[must_use]
    pub fn new(
        inner: Arc<dyn Provider + Send + Sync>,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            provider: provider.into(),
            base_url: base_url.into(),
        }
    }
}

impl Provider for LiveProvider {
    fn capabilities(&self, model: &str) -> Result<Capability, Error> {
        self.inner.capabilities(model)
    }

    fn stream(&self, request: &CompletionRequest) -> Result<EventStream, Error> {
        self.inner.stream(request)
    }

    fn requires_spend_gate(&self) -> bool {
        true
    }

    fn spend_endpoint(&self) -> Option<(&str, &str)> {
        Some((&self.provider, &self.base_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use automata_agent::{Agent, FakeClock, StopReason};
    use automata_budget::{Attribution, Ledger, PoolConfig};
    use automata_core::SessionId;
    use automata_permissions::{Decision, Pattern, Policy, Rule, Scope};
    use automata_provider::Error;
    use automata_testkit::TempDir;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    /// A provider that records how often it was asked to stream; it never
    /// builds a request or opens a socket.
    struct CountingProvider {
        calls: Arc<AtomicUsize>,
    }

    impl Provider for CountingProvider {
        fn capabilities(&self, _model: &str) -> Result<Capability, Error> {
            Ok(Capability::minimal())
        }

        fn stream(&self, _request: &CompletionRequest) -> Result<EventStream, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(Error::Server {
                status: 500,
                message: String::from("counting provider has no wire"),
            })
        }
    }

    fn request(model: &str) -> CompletionRequest {
        CompletionRequest::new(model)
    }

    fn allowed_workspace(root: &std::path::Path, allow: &[&str]) -> Result<Workspace, String> {
        crate::capability::workspace_with_allow(
            root,
            &allow
                .iter()
                .map(|rule| (*rule).to_owned())
                .collect::<Vec<_>>(),
        )
        .map_err(|error| error.to_string())
    }

    #[test]
    fn default_headless_policy_denies_model_and_network_with_zero_outbound() -> Fallible {
        let dir = TempDir::new("spend-deny")?;
        let workspace = crate::capability::workspace(dir.path())?;
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let gate = SpendGate::new(workspace, "openai", "https://api.example/v1");
        let gated = GatedProvider::new(inner, gate.clone());
        let error = gated
            .stream(&request("gpt-4"))
            .err()
            .ok_or("denied model call")?;
        match error {
            Error::Denied { code, message } => {
                assert_eq!(code.as_str(), "permission.denied");
                assert!(message.contains("--allow model.call:*"), "{message}");
                assert!(
                    message.contains("--allow net.http:https://api.example:443/v1"),
                    "{message}"
                );
            }
            other => return Err(format!("expected Denied, got {other:?}").into()),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "zero outbound requests");
        let audit = gate.audit();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, "model.call");
        assert_eq!(audit[0].decision, "deny");
        assert_eq!(audit[0].code.as_deref(), Some("permission.denied"));
        assert!(!audit[0].to_json().contains("prompt"));
        Ok(())
    }

    #[test]
    fn model_allow_does_not_allow_a_denied_network_target() -> Fallible {
        let dir = TempDir::new("spend-net-deny")?;
        let workspace = allowed_workspace(dir.path(), &["model.call:*"])?;
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let gate = SpendGate::new(workspace, "openai", "https://api.example/v1");
        let gated = GatedProvider::new(inner, gate.clone());
        let error = gated
            .stream(&request("gpt-4"))
            .err()
            .ok_or("denied network call")?;
        match error {
            Error::Denied { code, .. } => assert_eq!(code.as_str(), "permission.denied"),
            other => return Err(format!("expected Denied, got {other:?}").into()),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let audit = gate.audit();
        assert_eq!(audit[0].decision, "allow");
        assert_eq!(audit[1].action, "net.http");
        assert_eq!(audit[1].decision, "deny");
        Ok(())
    }

    #[test]
    fn ask_without_a_client_is_a_typed_timeout_refusal() -> Fallible {
        let dir = TempDir::new("spend-ask")?;
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::ModelCall,
                Pattern::any(),
                Decision::Ask,
                Scope::Session,
            )],
        )?;
        let workspace = Workspace::open(dir.path())?.with_policy(policy);
        let gate = SpendGate::new(workspace, "openai", "https://api.example/v1");
        let error = gate.check("gpt-4").expect_err("ask must deny");
        match error {
            Error::Denied { code, message } => {
                assert_eq!(code.as_str(), "permission.ask_timeout");
                assert!(message.contains("needs a human answer"), "{message}");
            }
            other => return Err(format!("expected Denied, got {other:?}").into()),
        }
        assert_eq!(
            gate.audit()[0].code.as_deref(),
            Some("permission.ask_timeout")
        );
        Ok(())
    }

    #[test]
    fn allowed_call_audits_both_actions_and_reaches_inner_provider() -> Fallible {
        let dir = TempDir::new("spend-allow")?;
        let workspace = allowed_workspace(
            dir.path(),
            &["model.call:*", "net.http:https://api.example:443/v1"],
        )?;
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let gate = SpendGate::new(workspace, "openai", "https://api.example/v1").with_sink(
            Arc::new(move |audit: &SpendAudit| {
                sink_seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(audit.clone());
            }),
        );
        let gated = GatedProvider::new(inner, gate.clone());
        let error = gated
            .stream(&request("gpt-4"))
            .err()
            .ok_or("inner provider error")?;
        assert!(matches!(error, Error::Server { .. }), "{error:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(gate.audit().len(), 2);
        assert_eq!(seen.lock().expect("sink").len(), 2);
        assert!(gate.audit().iter().all(|audit| audit.decision == "allow"));
        Ok(())
    }

    #[test]
    fn exhausted_budget_refuses_before_the_gated_provider_is_called() -> Fallible {
        let dir = TempDir::new("spend-budget")?;
        let workspace = allowed_workspace(
            dir.path(),
            &["model.call:*", "net.http:https://api.example:443/v1"],
        )?;
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingProvider {
            calls: Arc::clone(&calls),
        });
        let gate = SpendGate::new(workspace, "openai", "https://api.example/v1");
        let provider = GatedProvider::new(inner, gate);
        let ledger = Ledger::new(PoolConfig::new(1, 100)?);
        let clock = FakeClock::zero();
        let who = Attribution::new(SessionId::parse("sess_0000000000000000000000000a")?, "test")?;
        let agent = Agent::new(&provider, &ledger, &clock, who, "gpt-4");
        let mut conversation = automata_provider::Conversation::new();
        conversation.user("spend nothing");
        let run = agent.run(&mut conversation)?;
        assert!(
            matches!(run.stop(), StopReason::Budget { .. }),
            "{:?}",
            run.stop()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "zero outbound requests");
        assert_eq!(ledger.snapshot().reserved, 0);
        assert_eq!(ledger.snapshot().spent, 0);
        Ok(())
    }
}
