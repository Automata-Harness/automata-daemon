//! The application surface: the registry, the gate over the broker, the verbs.
//!
//! `automata-app` owns the protocol's behaviour and this module owns the two things
//! the daemon brings to it:
//!
//! - **the gate**, which is the workspace's [`Broker`] over every layer's typed
//!   `[permissions]` table. It is the same construction `permissions.explain`
//!   uses, and that is the point: a decision made here is the decision the pane
//!   shows and the rule a refusal names, because there is one resolver and it is
//!   the broker.
//! - **the wiring**: a desktop adapter over the session bus, and the artifact
//!   directory its bytes land in.
//!
//! # An adapter is a capability surface
//!
//! Whatever an adapter can ask of a target it can ask of somebody's desktop, so
//! every verb is gated on `app.control` with the target as the resource. The
//! class is `Remote` and its default is `deny`: a workspace that has written no
//! rule drives nothing, and `[permissions] allow = ["app.control:fixture"]` is
//! what names one target.
//!
//! # An `ask` is a denial here
//!
//! The protocol method is answered inside one call, and there is no client
//! sitting in that call to answer a question. `permissions.answer` is refused
//! today for the same reason, so an `ask` resolves to a refusal whose sentence
//! says a decision is needed and none can be taken here. That is the same rule
//! as `a_headless_ask_is_a_denial`: an unanswered ask is never an implicit yes.
//!
//! # Where the bytes go
//!
//! `<workspace>/<marker>/sessions/app/out`, which is the same derived tree a cell's
//! `out/<n>/` lives under and is gitignored with it. An artifact's `path` is
//! workspace-relative, so a client resolves the same name against the same root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use automata_app::CONTROL_ACTION;
use automata_app::apps::{Apps, Clock, Denial, Gate, SystemClock};
use automata_app::artifact::ArtifactStore;
use automata_app::browser::BrowserAdapter;
use automata_app::browser::policy::{NetworkPolicy, PolicyError};
use automata_app::browser::profile::{Profile, ProfileError};
use automata_app::browser::session::BrowserSession;
use automata_app::desktop::{Bus, DesktopAdapter, NoBus};
use automata_config::{ConfigError, Layers, resolve};
use automata_core::WORKSPACE_MARKER;
use automata_permissions::{Broker, Consumed, Decision};
use automata_proto::Refusal;
use automata_proto::app::{
    AppAct, AppActed, AppDescribed, AppInspect, AppListResult, AppObserve, AppObserved,
    AppSnapshot, AppSnapshotTaken, AppStep, AppStepped, AppTree, AppWaitFor, AppWaited,
};

use crate::permissions::policies;

/// The directory an adapter's artifacts land in, relative to the workspace.
///
/// It sits under `sessions/` because that tree is derived, gitignored and
/// already the place a run's bytes live; a second derived root would be a second
/// rule about what to delete.
/// A function rather than a constant because a `const` cannot concatenate
/// [`WORKSPACE_MARKER`] with the rest of the path.
#[must_use]
pub fn artifact_dir() -> PathBuf {
    Path::new(WORKSPACE_MARKER).join("sessions/app/out")
}

/// The directory a browser session's profile lands in, relative to the
/// workspace. It is derived and gitignored with the rest of `sessions/`, and
/// the profile is deleted when the adapter is dropped.
#[allow(
    dead_code,
    reason = "the session host that launches a browser is a later item; this is the wiring point it will call"
)]
#[must_use]
pub fn browser_profile_dir() -> PathBuf {
    Path::new(WORKSPACE_MARKER).join("sessions/browser")
}

/// The application surface one daemon serves.
pub struct AppHost {
    apps: Apps,
    root: PathBuf,
    layers: Layers,
    clock: Arc<dyn Clock>,
}

impl AppHost {
    /// A host with a desktop adapter over `bus`.
    ///
    /// # Errors
    ///
    /// The artifact store's refusal when the directory is not inside `root`,
    /// which cannot happen for a workspace that exists.
    pub fn with_bus(
        root: impl Into<PathBuf>,
        layers: Layers,
        bus: Arc<dyn Bus>,
    ) -> Result<Self, ArtifactStoreError> {
        let root = root.into();
        let store = ArtifactStore::new(&root, root.join(artifact_dir()))?;
        let mut apps = Apps::new();
        apps.register(Arc::new(DesktopAdapter::new(bus, store)));
        Ok(Self {
            apps,
            root,
            layers,
            clock: Arc::new(SystemClock),
        })
    }

    /// A host whose desktop adapter has no session bus.
    ///
    /// `app.list` then answers with a refusal naming the missing bus rather than
    /// an empty list: a client must be able to tell "no applications" from "no
    /// way to ask".
    ///
    /// # Errors
    ///
    /// The artifact store's refusal when the directory is not inside `root`.
    pub fn with_root(root: impl Into<PathBuf>, layers: Layers) -> Result<Self, ArtifactStoreError> {
        Self::with_bus(root, layers, Arc::new(NoBus))
    }

    /// The same host replaying a recorded bus.
    ///
    /// This is what the offline proof uses: the desktop adapter, the gate and
    /// the methods are the production ones, and only the bus is recorded. It is
    /// test-only because a release binary has no cassette to replay, and a
    /// constructor nothing calls is a door nothing has walked through.
    ///
    /// # Errors
    ///
    /// The artifact store's refusal, and the cassette's.
    #[cfg(test)]
    pub fn with_cassette(
        root: impl Into<PathBuf>,
        layers: Layers,
        cassette: Arc<automata_app::cassette::CassetteBus>,
    ) -> Result<Self, ArtifactStoreError> {
        Self::with_bus(root, layers, cassette)
    }

    /// A host with a desktop adapter and one live browser session.
    ///
    /// The browser's profile is fresh under
    /// [`browser_profile_dir`], and its network grant is the workspace's
    /// `[browser] net_allow`, resolved from the same layers the gate reads.
    /// A daemon binary has no browser to hand it yet - launching one is the
    /// session lifecycle's decision, not this constructor's - so `serve.rs`
    /// keeps the desktop-only host and this is the seam a session host calls.
    ///
    /// # Errors
    ///
    /// [`HostError`] when the artifact directory, the configuration, the
    /// allowlist, the profile or the browser session cannot be built.
    #[allow(
        dead_code,
        reason = "the session host that launches a browser is a later item; the daemon binary has no live session to hand it yet"
    )]
    pub fn with_browser(
        root: impl Into<PathBuf>,
        layers: &Layers,
        bus: Arc<dyn Bus>,
        browser: Arc<dyn BrowserSession>,
    ) -> Result<Self, HostError> {
        let root = root.into();
        let mut host = Self::with_bus(&root, layers.clone(), bus)?;
        let resolved = resolve(layers)?;
        let policy = NetworkPolicy::new(&resolved.config().browser.net_allow)?;
        let store = ArtifactStore::new(&root, root.join(artifact_dir()))?;
        let session = format!("daemon-{}", std::process::id());
        let profile = Profile::fresh(&root.join(browser_profile_dir()), &session)?;
        let adapter = BrowserAdapter::new(browser, None, store, profile, policy)?;
        host.apps.register(Arc::new(adapter));
        Ok(host)
    }

    /// `app.list`.
    ///
    /// # Errors
    ///
    /// The adapter's refusal, mapped to the protocol's vocabulary.
    pub fn list(&self) -> Result<AppListResult, Refusal> {
        let targets = self.apps.targets().map_err(|error| error.refusal())?;
        Ok(AppListResult { targets })
    }

    /// `app.describe`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, or when it does not exist.
    pub fn describe(&self, target: &str) -> Result<AppDescribed, Refusal> {
        self.apps
            .describe(self, target)
            .map_err(|error| error.refusal())
    }

    /// `app.inspect`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, or when it does not exist.
    pub fn inspect(&self, params: &AppInspect) -> Result<AppTree, Refusal> {
        self.apps
            .inspect(self, params)
            .map_err(|error| error.refusal())
    }

    /// `app.act`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, when the action is not one the
    /// target declares, or when the adapter cannot deliver it.
    pub fn act(&self, params: &AppAct) -> Result<AppActed, Refusal> {
        self.apps.act(self, params).map_err(|error| error.refusal())
    }

    /// `app.observe`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, or when the target cannot
    /// produce the observation.
    pub fn observe(&self, params: &AppObserve) -> Result<AppObserved, Refusal> {
        self.apps
            .observe(self, params)
            .map_err(|error| error.refusal())
    }

    /// `app.step`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, or when the target cannot be
    /// advanced.
    pub fn step(&self, params: &AppStep) -> Result<AppStepped, Refusal> {
        self.apps
            .step(self, params)
            .map_err(|error| error.refusal())
    }

    /// `app.snapshot`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, or when the state cannot be
    /// written.
    pub fn snapshot(&self, params: &AppSnapshot) -> Result<AppSnapshotTaken, Refusal> {
        self.apps
            .snapshot(self, params)
            .map_err(|error| error.refusal())
    }

    /// `app.wait_for`.
    ///
    /// # Errors
    ///
    /// A refusal when the gate denies the target, when the deadline is zero, or
    /// when the adapter overran it.
    pub fn wait_for(&self, params: &AppWaitFor) -> Result<AppWaited, Refusal> {
        self.apps
            .wait_for(self, params)
            .map_err(|error| error.refusal())
    }
}

impl Gate for AppHost {
    fn control(&self, target: &str) -> Result<(), Denial> {
        // The broker is built the way `permissions.explain` builds it: every
        // layer's own typed table, met and never replaced. A cached broker would
        // answer with a rule a `config.set` from another client had already
        // changed, which is the stale decision this construction exists to
        // avoid.
        let resolved =
            resolve(&self.layers).map_err(|error| Denial::new(target, error.to_string()))?;
        let policies = policies(&resolved, &self.layers)
            .map_err(|error| Denial::new(target, error.to_string()))?;
        let mut broker =
            Broker::new(&self.root).map_err(|error| Denial::new(target, error.to_string()))?;
        for policy in policies {
            broker = broker.with_policy(policy);
        }
        let explanation = broker.check(
            CONTROL_ACTION,
            target,
            self.clock.now_ms(),
            // No grant is installed: `permissions.answer` is refused today, so
            // the used set is empty rather than guessed.
            &Consumed::none(),
        );
        // The reason is the broker's own: its summary, and the sentence that
        // explains a decision no rule made. A denial that re-worded either would
        // be a second explanation of one decision, and the `capability-security`
        // rule is that a refusal names the decision that was taken.
        let reason = explanation.refusal().map_or_else(
            || explanation.summary(),
            |refusal| format!("{} ({refusal})", explanation.summary()),
        );
        match explanation.decision() {
            Decision::Allow => Ok(()),
            // An `ask` inside a protocol call has no operator attached to answer
            // it, so it is a denial and the refusal says why. That is the same
            // rule as `a_headless_ask_is_a_denial`: silence is never a yes.
            Decision::Ask | Decision::Deny => Err(Denial::new(target, reason)),
        }
    }
}

/// Why the artifact directory could not be built.
#[derive(Debug)]
pub struct ArtifactStoreError {
    /// The store's own refusal.
    pub source: automata_app::ArtifactError,
}

impl std::fmt::Display for ArtifactStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the artifact directory is unusable: {}",
            self.source
        )
    }
}

impl std::error::Error for ArtifactStoreError {}

impl From<automata_app::ArtifactError> for ArtifactStoreError {
    fn from(source: automata_app::ArtifactError) -> Self {
        Self { source }
    }
}

/// Why an application host could not be built with a browser session.
#[allow(
    dead_code,
    reason = "the return type of the session host's wiring point"
)]
#[derive(Debug)]
pub enum HostError {
    /// The artifact directory is unusable.
    Artifact(ArtifactStoreError),
    /// The configuration could not be resolved.
    Config(ConfigError),
    /// A `browser.net` allowlist entry is not usable.
    Policy(PolicyError),
    /// The browser profile could not be created.
    Profile(ProfileError),
    /// The browser adapter could not name its session.
    App(automata_app::AppError),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostError::Artifact(error) => error.fmt(formatter),
            HostError::Config(error) => error.fmt(formatter),
            HostError::Policy(error) => error.fmt(formatter),
            HostError::Profile(error) => error.fmt(formatter),
            HostError::App(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for HostError {}

impl From<ArtifactStoreError> for HostError {
    fn from(source: ArtifactStoreError) -> Self {
        Self::Artifact(source)
    }
}

impl From<automata_app::ArtifactError> for HostError {
    fn from(source: automata_app::ArtifactError) -> Self {
        Self::Artifact(ArtifactStoreError::from(source))
    }
}

impl From<ConfigError> for HostError {
    fn from(source: ConfigError) -> Self {
        Self::Config(source)
    }
}

impl From<PolicyError> for HostError {
    fn from(source: PolicyError) -> Self {
        Self::Policy(source)
    }
}

impl From<ProfileError> for HostError {
    fn from(source: ProfileError) -> Self {
        Self::Profile(source)
    }
}

impl From<automata_app::AppError> for HostError {
    fn from(source: automata_app::AppError) -> Self {
        Self::App(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use automata_app::adapter::AppError;
    use automata_app::apps::Gate;
    use automata_app::browser::cassette::{BrowserCassette, CassetteSession};
    use automata_proto::Code;
    use std::collections::BTreeMap;
    use std::fs;

    /// A workspace with `[permissions]` written into it, and the layers over it.
    fn workspace(
        label: &str,
        table: &str,
    ) -> Result<(automata_testkit::TempDir, PathBuf, Layers), Box<dyn std::error::Error>> {
        let directory = automata_testkit::TempDir::new(label)?;
        let root = directory.path().join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        fs::write(root.join(WORKSPACE_MARKER).join("permissions.toml"), table)?;
        let layers = Layers::new().with_workspace(root.join(WORKSPACE_MARKER));
        Ok((directory, root, layers))
    }

    #[test]
    fn an_adapter_request_is_refused_when_it_is_not_granted()
    -> Result<(), Box<dyn std::error::Error>> {
        // The item's security half: driving an application is a capability, and
        // a workspace that wrote no rule drives nothing. The refusal names the
        // class and the target, and the decision is the broker's - the same
        // construction `permissions.explain` answers from, so the two cannot
        // disagree about who refused what.
        let (_directory, root, layers) = workspace("app-gate-deny", "")?;
        let host = AppHost::with_root(&root, layers)?;
        let denial = host
            .control("fixture")
            .err()
            .ok_or("an unruled target was allowed")?;
        assert_eq!(denial.action, CONTROL_ACTION);
        assert_eq!(denial.resource, "fixture");
        assert!(
            denial.reason.contains("app.control fixture"),
            "the refusal quotes the decision: {}",
            denial.reason
        );
        let refusal = AppError::Denied {
            action: denial.action,
            resource: denial.resource,
            reason: denial.reason,
        }
        .refusal();
        assert_eq!(refusal.code, Code::PermissionDenied);
        let details = match refusal.details {
            Some(automata_proto::Value::Object(map)) => map,
            other => panic!("expected an object, got {other:?}"),
        };
        assert_eq!(
            details.get("action").and_then(|value| value.as_str()),
            Some("app.control")
        );
        Ok(())
    }

    #[test]
    fn a_mode_of_ask_does_not_allow_a_target_either() -> Result<(), Box<dyn std::error::Error>> {
        // `mode = "ask"` writes one `any` rule per action, and an ask inside a
        // protocol call has nobody attached to answer it. The decision stays a
        // denial: silence is never a yes.
        let (_directory, root, layers) =
            workspace("app-gate-ask", "[permissions]\nmode = \"ask\"\n")?;
        let host = AppHost::with_root(&root, layers)?;
        assert!(
            host.control("fixture").is_err(),
            "an ask was treated as an allow"
        );
        Ok(())
    }

    #[test]
    fn a_workspace_with_no_bus_refuses_the_list_rather_than_answering_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, root, layers) = workspace("app-no-bus", "")?;
        let host = AppHost::with_root(&root, layers)?;
        let refusal = host
            .list()
            .err()
            .ok_or("a daemon with no bus answered a list")?;
        assert_eq!(refusal.code, Code::ToolFailed);
        assert!(
            refusal.message.contains("session bus"),
            "the refusal names what is missing: {}",
            refusal.message
        );
        Ok(())
    }

    /// The recorded bus every socket test replays: one window with a text entry,
    /// a button and a password field.
    const CASSETTE: &str = r#"{
      "version": 1,
      "applications": [{"app": "fixture", "name": "Fixture Window"}],
      "trees": {
        "fixture": {
          "path": "/",
          "role": "frame",
          "name": "Fixture",
          "children": [
            {"path": "/entry", "role": "text entry", "name": "Amount",
             "states": [], "actions": ["set_text"], "text": "0"},
            {"path": "/ok", "role": "push button", "name": "OK",
             "states": [], "actions": ["click"]},
            {"path": "/secret", "role": "password text", "name": "hunter2",
             "states": [], "actions": []}
          ]
        }
      },
      "invocations": [
        {"app": "fixture", "path": "/ok", "action": "click",
         "effect": {"add_state": "pressed"}}
      ],
      "screenshots": {"fixture": "89504e470d0a1a0a"}
    }"#;

    /// A cassette bus for the fixture window.
    fn cassette() -> Result<Arc<automata_app::cassette::CassetteBus>, Box<dyn std::error::Error>> {
        Ok(Arc::new(automata_app::cassette::CassetteBus::new(
            automata_app::cassette::Cassette::parse(CASSETTE)?,
        )?))
    }

    #[test]
    fn the_app_methods_ride_the_client_socket_and_are_refused_without_a_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        // One protocol: the eight application methods are methods of the client
        // protocol, answered on the same socket, with the same handshake and the
        // same refusal vocabulary. `app.list` answers - listing targets is not
        // driving one - and `app.inspect` is refused, because no rule grants
        // `app.control` for this target.
        use crate::test_support;
        use automata_proto::method::Method;

        let directory = test_support::scratch("app-gate-socket")?;
        let root = directory.join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        let layers = Layers::new().with_workspace(root.join(WORKSPACE_MARKER));
        let socket = test_support::socket_in(&directory);
        let bus = cassette()?;
        let backend = test_support::registry_with_apps(&root, layers, Arc::clone(&bus))?;
        let acceptor = test_support::listen(&socket, backend, 1)?;
        let mut client = test_support::connect(&socket)?;
        test_support::hello(&mut client)?;

        let listed: automata_proto::app::AppListResult =
            client.call(Method::AppList, &automata_proto::app::AppList {})?;
        assert_eq!(listed.targets.len(), 1);
        assert_eq!(listed.targets[0].target, "fixture");
        assert_eq!(
            listed.targets[0].step_mode,
            automata_proto::app::StepMode::Realtime,
            "a desktop window is real time and cannot be stepped"
        );

        let denied = test_support::refusal_code::<automata_proto::app::AppTree>(client.call(
            Method::AppInspect,
            &automata_proto::app::AppInspect {
                target: String::from("fixture"),
                ..automata_proto::app::AppInspect::default()
            },
        ))?;
        assert_eq!(
            denied,
            Code::PermissionDenied,
            "an unruled workspace drives nothing"
        );
        let denied_act = test_support::refusal_code::<automata_proto::app::AppActed>(client.call(
            Method::AppAct,
            &automata_proto::app::AppAct {
                target: String::from("fixture"),
                action: String::from("click"),
                args: std::collections::BTreeMap::from([(
                    String::from("path"),
                    automata_proto::Value::String(String::from("/ok")),
                )]),
            },
        ))?;
        assert_eq!(denied_act, Code::PermissionDenied);

        // And the recording says the bus was never asked: the one invocation the
        // cassette holds - the click on `/ok` - is still unconsumed, so the
        // refusal happened before an adapter could deliver it. `finish` is the
        // drift check the flow test also runs; here its answer is the proof that
        // a denied call reaches no bus at all.
        let drift = bus
            .finish()
            .err()
            .ok_or("a denied call consumed an invocation")?;
        assert!(
            matches!(
                drift,
                automata_app::cassette::CassetteError::Unconsumed {
                    ref app,
                    ref path,
                    ref action,
                } if app == "fixture" && path == "/ok" && action == "click"
            ),
            "unexpected: {drift:?}"
        );

        acceptor.join().map_err(|_| "the accept thread panicked")?;
        test_support::cleanup(&directory);
        Ok(())
    }

    #[test]
    fn a_daemon_with_no_application_surface_names_the_method()
    -> Result<(), Box<dyn std::error::Error>> {
        // A registry built without a host is not a daemon whose targets
        // vanished: it never had an adapter, and the refusal says so rather than
        // sending a client to look for the wrong problem.
        use crate::test_support;
        use automata_proto::method::Method;

        let directory = test_support::scratch("app-no-host")?;
        let root = directory.join("workspace");
        fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        let layers = Layers::new().with_workspace(root.join(WORKSPACE_MARKER));
        let socket = test_support::socket_in(&directory);
        let backend = test_support::registry_with_layers(&root, layers);
        let acceptor = test_support::listen(&socket, backend, 1)?;
        let mut client = test_support::connect(&socket)?;
        test_support::hello(&mut client)?;
        let code = test_support::refusal_code::<automata_proto::app::AppListResult>(
            client.call(Method::AppList, &automata_proto::app::AppList {}),
        )?;
        assert_eq!(code, Code::UnsupportedMethod);
        acceptor.join().map_err(|_| "the accept thread panicked")?;
        test_support::cleanup(&directory);
        Ok(())
    }

    /// The smallest recorded browser page: one root and nothing else.
    const BROWSER_CASSETTE: &str = r#"{
      "version": 1,
      "browser": {"target": "browser", "name": "chromium",
                  "version": "141", "webdriver": "bidi"},
      "page": {
        "url": "http://127.0.0.1:8080/",
        "dom": "<html></html>",
        "tree": {"reference": "r1", "role": "RootWebArea", "name": "Page"}
      }
    }"#;

    fn browser_session() -> Result<Arc<dyn BrowserSession>, Box<dyn std::error::Error>> {
        let cassette = BrowserCassette::parse(BROWSER_CASSETTE)?;
        Ok(Arc::new(CassetteSession::new(cassette)?) as Arc<dyn BrowserSession>)
    }

    /// A gate that allows every target, so a test can reach the adapter and
    /// watch the adapter's own policy decide.
    struct AllowAll;

    impl Gate for AllowAll {
        fn control(&self, _target: &str) -> Result<(), Denial> {
            Ok(())
        }
    }

    #[test]
    fn a_browser_session_is_registered_with_the_workspaces_network_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        // The daemon's wiring point for A6.33: the browser target is on the
        // same `app.list`, its profile is under the session tree, and its
        // `browser.net` allowlist is the workspace's `[browser] net_allow`.
        // The gate is still the one chokepoint: `app.control` has no row in
        // the closed action set, so the target is listed and not drivable.
        let (_directory, root, layers) = workspace("app-browser", "")?;
        std::fs::write(
            root.join(WORKSPACE_MARKER).join("browser.toml"),
            "[browser]\nnet_allow = [\"127.0.0.1:8080\"]\n",
        )?;
        let bus = cassette()?;
        let host = AppHost::with_browser(
            &root,
            &layers,
            Arc::clone(&bus) as Arc<dyn Bus>,
            browser_session()?,
        )?;
        let listed = host.list()?;
        let names: Vec<&str> = listed
            .targets
            .iter()
            .map(|target| target.target.as_str())
            .collect();
        assert_eq!(names, ["browser", "fixture"], "one surface, two targets");
        let browser = listed
            .targets
            .iter()
            .find(|target| target.target == "browser")
            .ok_or("the browser target is listed")?;
        assert_eq!(browser.kind, "browser");
        assert_eq!(browser.step_mode, automata_proto::app::StepMode::Realtime);
        assert!(
            host.control("browser").is_err(),
            "app.control has no row, so the target is deny-only"
        );

        // The profile is a fresh directory under the derived session tree,
        // and it is deleted when the host - and with it the adapter - drops.
        let profile = root
            .join(browser_profile_dir())
            .join(format!("automata-browser-daemon-{}", std::process::id()));
        assert!(
            profile.is_dir(),
            "the session profile is under the workspace's session tree"
        );

        // The allowlist is the workspace's, proven in both directions: a
        // granted authority reaches the session (and the minimal cassette has
        // no line for it), while an unlisted one is refused by the policy
        // before the session is asked.
        let navigate = |url: &str| AppAct {
            target: String::from("browser"),
            action: String::from("navigate"),
            args: BTreeMap::from([(
                String::from("url"),
                automata_proto::Value::String(url.to_owned()),
            )]),
        };

        let granted = host
            .apps
            .act(&AllowAll, &navigate("http://127.0.0.1:8080/form"));
        assert!(
            !matches!(
                &granted,
                Err(AppError::Denied { action, .. }) if action == "browser.net"
            ),
            "the workspace grant did not reach the adapter: {granted:?}"
        );

        let refused = host
            .apps
            .act(&AllowAll, &navigate("http://evil.test/"))
            .err()
            .ok_or("an unlisted URL reached the session")?;
        match refused {
            AppError::Denied { action, reason, .. } => {
                assert_eq!(action, "browser.net");
                assert!(reason.contains("evil.test"), "{reason}");
            }
            other => panic!("expected a browser.net refusal, got {other:?}"),
        }

        drop(host);
        assert!(!profile.exists(), "the profile outlived its session");
        Ok(())
    }
}
