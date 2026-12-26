//! The capability host a headless `automata run` answers through.
//!
//! `automata run` used to start its kernel with `NoCapabilities`: a cell that asked
//! for `ai.fs.read` was told `internal.unexpected`, and the stable instruction
//! could not name a catalog the run could not reach (`A6.37`). The daemon was
//! different - it answered through a [`Bridge`] assembled per run - so the two
//! entry points disagreed about what `ai` was. This module is the host the verb
//! was missing.
//!
//! # One registry, the daemon's list
//!
//! The bridge is [`automata_bridge::Bridge`], the only owner of a capability
//! registry in the tree, and every namespace arrives by its owner's `declare`
//! function: `ai.fs`, `ai.search` and `ai.proc` from `automata-tools`, `ai.knowledge`
//! from `automata-knowledge`, `ai.lsp` from `automata-lsp`, `ai.vault` from
//! `automata-vault-tools`, and `skill.call` from this host's own handler. There is no
//! table restated here, no second resolver and no second tool surface; a schema
//! written anywhere else would be a schema that drifts from the one the daemon
//! and the generated Python stubs use.
//!
//! # The skill worker
//!
//! A non-pure skill runs in a process of its own, and this host owns that
//! process: [`bridge_with_skills`] installs `skill.call`, the handler reads the
//! tool entry from the skill's own manifest, meets the skill's declared
//! permissions with the calling profile, and starts one `automata_runtime.skills`
//! worker under `automata-sandbox-exec`. The profile grants the interpreter, the
//! runtime, a pinned copy of the skill directory and the worker's own scratch
//! root to the host, and only the grants the caller actually holds to the
//! skill; a cancel reaches the worker's process group, and the group is killed
//! and reaped when the call ends. The result carries `value` and `narrowings`,
//! so a declared permission the caller reduced is named where the model reads
//! the answer or the refusal.
//!
//! Purity is checked, not believed: `automata_skills::worker::classify` reads every
//! `.py` the skill ships and a pure declaration that imports a blocked module at
//! import time is refused with the file, the line and the reason. A pure skill
//! that is genuinely pure is imported in the cell instead and `skill.call`
//! refuses to run it through a worker.
//!
//! # Authoring, through the same broker
//!
//! `skills.scaffold`, `skills.validate`, `skills.promote` and `skills.reject`
//! are declared beside `skill.call` and call [`automata_skills::Author`], which owns
//! the draft directory and the ledger. The handler adds no authoring rule: it
//! checks that a named draft exists so a typo is a lookup failure, asks the
//! broker about the same `skill.call` action `skill.call` asks about, and calls
//! the library. A policy that denies that action refuses each verb with
//! `permission.denied`; a headless `ask` settles to `permission.ask_timeout`,
//! so no verb is a silent allow. A promotion is visible at the next kernel
//! start and never mid-session, because the worker catalog is read when the
//! bridge is built.
//!
//! `ai.vault` is declared here the way the daemon declares it (A6.40): the
//! nine annotation tools come from `automata-vault-tools`, the crate that owns the
//! table, so a headless cell answers `vault.note_read` with the same codes the
//! daemon's handler produces. A workspace with no `<marker>/vault` declares nothing,
//! and a vault call is then `tool.unknown` with the listing that was consulted -
//! a typed reason that names what the host does declare, not
//! `internal.unexpected` and not silence.
//!
//! # The policy the run declares
//!
//! A headless run has no modal. An `ask` cannot be shown to a person, and
//! `docs/permissions.md` rule 8 says what a caller with nobody to answer it
//! gets: a denial. [`headless_policy`] allows `read` and `release`, denies
//! `network`, `spend` and `remote`, and leaves `mutate`, whose class default is
//! `ask`, to the broker's no-client rule. That rule turns the question into
//! `permission.ask_timeout`, the code whose documented action is "resolve ask
//! to deny; record the timeout", so a human-required decision is a typed
//! refusal by name and never a silent allow. Leaving the class at `ask` also
//! keeps the code the daemon produces for the same call while it has no client
//! attached; a `deny` rule here would answer `permission.denied` and lose the
//! fact that the action needed a person.
//!
//! The source is this file, compiled into the binary. `automata run` does not read
//! the workspace's `[permissions]` table, so a repository cannot widen the
//! policy that judges its own capability calls; and the policy is applied as a
//! broker layer, so even a future caller that met the workspace's layers would
//! find that a narrower layer can only restrict (`SPEC.md` section 4: the meet
//! is restrictive across scopes). The containment that lets the model work is
//! not this policy and is not widened here: the kernel's landlock profile still
//! grants the workspace and the runtime exactly what
//! `automata_sandbox::Profile::kernel_with_roots` gives them, and the bridge is a
//! capability boundary rather than a way around the sandbox.
//!
//! # A workspace that cannot back a namespace
//!
//! `ai.fs`, `ai.search` and `ai.proc` need only the workspace root. `ai.knowledge`
//! opens its derived graph lazily, so a workspace with no index still starts and
//! its first question is `tool.failed` naming the missing graph - a typed
//! reason, not a host that refuses to run.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};

use automata_bridge::{
    Bridge, CapabilitySchema, ErrorCode, ErrorEnvelope, NativeHandler, SchemaError, ValueKind,
};
use automata_core::SessionId;
use automata_events::{
    Actor, EventDraft, Payload, Seq, SkillTestRefusal, SkillTestStatus, SkillTestSuite, Timestamp,
};
use automata_kernel::capability::{CallContext, Deferral, Determinism, JobBackend};
use automata_kernel::process::{self, Launcher, SpawnSpec};
use automata_permissions::{
    Action, ActionClass, Consumed, Decision, Pattern, Policy, Request, Resource, Rule, Scope, Shape,
};
use automata_sandbox::{Access as SandboxAccess, NetworkMode, Profile};
use automata_skills::worker::{self, BlockedImport, PermissionSet, Purity};
use automata_skills::{
    Access as WorkerAccess, Author, AuthorError, Catalog, CleanRoomError, DraftState, Finding,
    Layer, Layers, Linter, NoOpinion, Refusal, ReservedNamespaces, RoomReport, RoomResult,
    RoomSpec, Skill, TestRefusal, TestStatus, Trust, run_with,
};
use automata_store::Store;
use automata_tools::fs::{PermissionAsker, PermissionOutcome, Workspace};
use serde_json::{Value, json};

use crate::run::RunError;
use crate::run_schema::Events;

/// The permission profile a headless run selects with `--permission-profile`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PermissionProfile {
    /// The documented default: read/release allowed, network/spend/remote
    /// denied, and mutate left at `ask` (which a headless run fails closed).
    #[default]
    Standard,
    /// Reads only: every mutate action is an explicit deny instead of an ask.
    ReadOnly,
    /// Workspace mutations are allowed in this session layer; network, spend
    /// and remote remain denied.
    WorkspaceWrite,
}

impl PermissionProfile {
    /// Parse the value of `--permission-profile`.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "standard" => Ok(Self::Standard),
            "read-only" => Ok(Self::ReadOnly),
            "workspace-write" => Ok(Self::WorkspaceWrite),
            other => Err(format!(
                "`--permission-profile {other}` is not `standard`, `read-only` or `workspace-write`"
            )),
        }
    }

    /// The spelling the CLI and docs use.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

/// How a headless run answers a permission `ask` decision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApproverMode {
    /// No approver: an ask settles to `permission.ask_timeout` (fail closed).
    #[default]
    Fail,
    /// A configured deny approver answers `permission.denied`.
    Deny,
    /// A configured allow approver answers `allow_once`.
    Allow,
}

impl ApproverMode {
    /// Parse the value of `--approver`.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "fail" => Ok(Self::Fail),
            "deny" => Ok(Self::Deny),
            "allow" => Ok(Self::Allow),
            other => Err(format!(
                "`--approver {other}` is not `fail`, `deny` or `allow`"
            )),
        }
    }

    /// The spelling the CLI and docs use.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Deny => "deny",
            Self::Allow => "allow",
        }
    }
}

/// The non-interactive approver: one typed policy answer for every ask.
struct HeadlessApprover {
    mode: ApproverMode,
    events: Option<Arc<Events>>,
}

impl PermissionAsker for HeadlessApprover {
    fn ask(&self, action: &str, resource: &str, _request: &Request) -> PermissionOutcome {
        if let Some(events) = &self.events {
            events.emit(
                "permission.asked",
                json!({"tool": action, "reason": resource}),
            );
        }
        let outcome = match self.mode {
            ApproverMode::Fail => PermissionOutcome::Timeout,
            ApproverMode::Deny => PermissionOutcome::Deny,
            ApproverMode::Allow => PermissionOutcome::Once,
        };
        if let Some(events) = &self.events {
            events.emit(
                "permission.answered",
                json!({
                    "tool": action,
                    "allowed": matches!(
                        outcome,
                        PermissionOutcome::Once | PermissionOutcome::Session
                    ),
                    "outcome": match outcome {
                        PermissionOutcome::Once => "allow_once",
                        PermissionOutcome::Session => "allow_session",
                        PermissionOutcome::Deny => "deny",
                        PermissionOutcome::Timeout => "timeout",
                    },
                }),
            );
        }
        outcome
    }
}

/// The policy a headless run declares, one rule per class it can decide.
///
/// `read` and `release` are allowed; `network`, `spend` and `remote` are
/// denied. `mutate` is left to the class table on purpose: its default is
/// `ask`, and `ask` is the one decision a headless run must not decide for
/// itself. The broker's no-client rule (`Workspace` keeps `has_client = false`)
/// turns it into `permission.ask_timeout`, the code `docs/errors.md` documents
/// as "resolve ask to deny; record the timeout" and the code the daemon also
/// produces for the same call while it has no client attached. Writing a
/// `deny` rule here instead would change the code to `permission.denied` and
/// lose the fact that the action needed a human.
///
/// `Policy::build` cannot fail for rules built here - every action is a real
/// one and every pattern is `any` - so a failure is reported as a host bug
/// rather than swallowed.
///
/// `allow` is the operator's own grants, from the command line only. A
/// workspace file is never read for them: a repository holds the files the
/// model edits, so a table the repository can write must not be what grants
/// the model power over it. The command line is outside the repository, is
/// visible to the operator who typed it, and is named in the run's report.
fn headless_policy(allow: &[String], profile: PermissionProfile) -> Result<Policy, RunError> {
    let mut rules = Vec::with_capacity(Action::ALL.len() + allow.len());
    for action in Action::ALL {
        let decision = match action.class() {
            ActionClass::Read | ActionClass::Release => Decision::Allow,
            ActionClass::Network | ActionClass::Spend | ActionClass::Remote => Decision::Deny,
            // The class whose default is `ask`. In the standard profile no
            // built-in rule is written for it: an operator's `--allow` is the
            // only way one is answered, and the configured approver is the
            // only way an ask is answered. The other two profiles make their
            // choice explicit rather than leaving it to a question.
            ActionClass::Mutate => match profile {
                PermissionProfile::Standard => continue,
                PermissionProfile::ReadOnly => Decision::Deny,
                PermissionProfile::WorkspaceWrite => Decision::Allow,
            },
        };
        rules.push(Rule::new(action, Pattern::any(), decision, Scope::Session));
    }
    for entry in allow {
        // The same grammar a settings table uses, parsed rather than trusted:
        // an unknown action or a pattern the resource can never carry is
        // refused by name instead of becoming a rule that matches nothing.
        rules.push(
            Rule::from_setting(entry, Decision::Allow, Scope::Session)
                .map_err(|error| RunError::Capability(format!("--allow `{entry}`: {error}")))?,
        );
    }
    Policy::build(Scope::Session, rules)
        .map_err(|error| RunError::Capability(format!("the headless policy: {error}")))
}

/// The workspace a headless run's capabilities answer against, with the policy
/// above in force.
///
/// The root is resolved once, by the broker, and every later check compares
/// against that value. `has_client` keeps its default (`false`): there is no
/// client in a headless run, and the absence of one is never a yes.
///
/// # Errors
///
/// [`RunError::Capability`] when the root is not a directory the broker can
/// anchor to, or when the policy cannot be built.
// The grant-free workspace, which the tests drive: production goes through
// `workspace_with_allow` so the operator's grants are never optional to miss.
#[cfg(test)]
pub fn workspace(root: &Path) -> Result<Workspace, RunError> {
    workspace_with_allow(root, &[])
}

/// The workspace a headless run answers against, with the operator's grants.
///
/// `allow` is `--allow <action>:<pattern>` from the command line, and nothing
/// else: no settings file is read for a grant, so a repository a model edits
/// cannot widen its own policy by writing one.
///
/// # Errors
///
/// As [`workspace`], plus [`RunError::Capability`] naming a grant that does not
/// parse.
#[cfg(test)]
pub fn workspace_with_allow(root: &Path, allow: &[String]) -> Result<Workspace, RunError> {
    workspace_with_options(
        root,
        allow,
        PermissionProfile::Standard,
        ApproverMode::Fail,
        None,
    )
}

/// The workspace a headless run answers against with an explicit permission
/// profile and approver mode.
///
/// `profile` selects which class rules the run declares, `approver` selects
/// the non-interactive answer for `ask`, and `events` (when present) receives
/// one `permission.asked`/`permission.answered` pair for each ask the approver
/// settles. A default run attaches a timeout asker so the refusal code stays
/// `permission.ask_timeout` and the stream still shows the question.
///
/// # Errors
///
/// As [`workspace`], plus [`RunError::Capability`] naming a bad grant.
pub fn workspace_with_options(
    root: &Path,
    allow: &[String],
    profile: PermissionProfile,
    approver: ApproverMode,
    events: Option<Arc<Events>>,
) -> Result<Workspace, RunError> {
    let workspace = Workspace::open(root)
        .map_err(|refusal| RunError::Capability(format!("the workspace root: {refusal}")))?;
    let mut workspace = workspace.with_policy(headless_policy(allow, profile)?);
    if events.is_some() || approver != ApproverMode::Fail {
        workspace = workspace.with_permission_asker(Arc::new(HeadlessApprover {
            mode: approver,
            events,
        }));
    }
    if approver != ApproverMode::Fail {
        workspace = workspace.with_client(true);
    }
    Ok(workspace)
}

/// The bridge a headless run answers through: `fs`, `search`, `proc`,
/// `vault`, `knowledge`, `lsp` and the skill worker, each by its owner's own
/// `declare`.
///
/// `vault` is declared only when the workspace has a vault, from the same crate
/// the daemon declares it from (A6.40). Everything else is the same declaration
/// table the daemon composes, so a code that the daemon's handlers produce is
/// the code a headless cell receives. The order is for readability: the
/// registry refuses a name declared twice, so a namespace added here and there
/// would be a red run rather than one host silently replacing the other.
///
/// # Errors
///
/// [`RunError::Capability`] when a namespace's own `declare` refuses, which
/// means the schema constants and the registry disagree, or when the knowledge
/// namespace cannot open its root.
pub fn bridge(workspace: &Workspace) -> Result<Bridge, RunError> {
    bridge_with_skills(workspace, SkillHost::for_workspace(workspace.root()))
}

/// The hand-written prompt for the headless `skills` namespace.
const SKILLS_PROMPT: &str = r"### ai.skills
Namespace: ai.skills
Available tools: activate, deactivate, scaffold, validate, promote, reject, test

Purpose:
  Activate or deactivate installed skills, and author drafts into the catalog.

When to use / when not to use:
  Use activate/deactivate to change what the next request carries. Use
  scaffold, validate, promote, reject and test only when authoring a skill; do
  not use them as a general-purpose code runner.

How to use:
  activate(skill)/deactivate(skill) change the active set and answer skill,
  active, was_active. scaffold creates a draft; validate runs the static checks
  on one draft; promote moves a clean draft into the catalog; reject records a
  reason; test runs a clean-room check. Every authoring verb asks the broker's
  skill.call action for the skill name and refuses by name when the draft or
  catalog entry is missing.

Good practices:
- Activate a skill only for the task that needs it and deactivate afterwards.
- Validate a draft before promote; read the refusal instead of retrying it
  blindly.

Bad practices:
- Do not treat skills.scaffold as a way to bypass the catalog.
- Do not activate an unknown skill; tool.unknown lists the installed names.";

/// The hand-written prompt for the headless `skill` namespace.
const SKILL_PROMPT: &str = r"### ai.skill
Namespace: ai.skill
Available tools: call

Purpose:
  Call one tool declared by an installed skill in its own worker process.

When to use / when not to use:
  Use call to run a skill's declared tool with its declared permissions. Do not
  use it to activate a skill; that is ai.skills.activate. Do not use it as a
  substitute for a core capability when one exists.

How to use:
  call(skill, tool, arguments) starts a worker job and returns a handle; wait()
  on the handle in a later cell returns the value. The result carries value and
  narrowings, every declared permission the caller reduced or removed. An
  unknown skill or tool is tool.unknown with the declared names.

Good practices:
- Name the exact skill and tool, and pass only arguments the tool declares.
- Wait on the job handle rather than assuming the call finished in the cell.
- Read narrowings when a permission was reduced or removed.

Bad practices:
- Do not call a tool in a skill that is not installed or activated.
- Do not assume the worker shares the cell's namespace or files.";

/// The same bridge, with the skills and interpreter a `skill.call` may use
/// named explicitly.
///
/// The catalog is read once, when the bridge is built: an unchanged skill set
/// costs one directory walk per run, and a skill added mid-run is picked up by
/// the next run rather than changing what a live cell may call. A malformed
/// skill is kept in the set with its refusal so `skill.call` can name the
/// reason; a catalog conflict is kept as one refusal because no skill in it is
/// unambiguous.
///
/// # Errors
///
/// [`RunError::Capability`] as [`bridge`].
pub fn bridge_with_skills(workspace: &Workspace, host: SkillHost) -> Result<Bridge, RunError> {
    check_repl_tool_trust(workspace)?;
    let mut bridge = Bridge::new()
        .map_err(|error| RunError::Capability(format!("the default capability table: {error}")))?;
    automata_tools::fs::declare(&mut bridge, workspace)
        .map_err(|error| RunError::Capability(format!("`ai.fs`: {error}")))?;
    automata_tools::search::declare(&mut bridge, workspace)
        .map_err(|error| RunError::Capability(format!("`ai.search`: {error}")))?;
    automata_tools::proc::declare(&mut bridge, workspace)
        .map_err(|error| RunError::Capability(format!("`ai.proc`: {error}")))?;
    // `ai.vault` is the crate both entry points declare it from (A6.40). It
    // was a module of the daemon binary, which is why a headless vault call was
    // `tool.unknown`; the declaration is the daemon's own table, so a code the
    // daemon's handler produces is the code a headless cell receives. A
    // workspace with no vault declares nothing here, and the bridge refuses
    // `vault.*` by name.
    automata_vault_tools::declare_workspace(&mut bridge, workspace.root(), workspace.broker())
        .map_err(|error| RunError::Capability(format!("`ai.vault`: {error}")))?;
    // The workspace's policies are put in force so the namespace asks the same
    // broker the other capabilities do. Opening the source reads no graph, so
    // a workspace with no index still starts and its first query is refused by
    // name instead.
    let mut knowledge = automata_knowledge::tools::Knowledge::open(workspace.root())
        .map_err(|error| RunError::Capability(format!("`ai.knowledge`: {error}")))?;
    for policy in workspace.broker().policies() {
        knowledge = knowledge.with_policy(policy.clone());
    }
    automata_knowledge::tools::declare(&mut bridge, &knowledge)
        .map_err(|error| RunError::Capability(format!("`ai.knowledge`: {error}")))?;
    // `ai.lsp` is the language-server namespace X7.7 declares. A headless run
    // has no daemon to ask, so it builds the same client (one per workspace)
    // and declares the same schema table. Opening it reads no server; the
    // first position question pays for the process, if one is installed.
    let lsp = std::sync::Arc::new(
        automata_lsp::Lsp::open(workspace.root())
            .map_err(|error| RunError::Capability(format!("`ai.lsp`: {error}")))?,
    );
    automata_lsp::tools::declare(&mut bridge, &lsp)
        .map_err(|error| RunError::Capability(format!("`ai.lsp`: {error}")))?;
    // REPL-MCP: a workspace with `.automata/repl-mcp.toml` gets the same
    // `ai.mcp.list/search/schema/call` surface the daemon declares, with every
    // declared stdio server attached and discovered before a cell can run. A
    // workspace with no declarations keeps the daemon-only namespace absent.
    let mcp_catalog = automata_repl_mcp::Config::load(
        &automata_repl_mcp::Discovery::for_workspace(workspace.root()),
    );
    if !mcp_catalog.list().is_empty() {
        let mcp = automata_tools::mcp::Mcp::for_workspace(workspace);
        mount_repl_mcp(&mcp, workspace, &mcp_catalog)?;
        automata_tools::mcp::declare(&mut bridge, &mcp)
            .map_err(|error| RunError::Capability(format!("`ai.mcp`: {error}")))?;
    }
    let authoring_layers = host.layers.clone();
    let skills = Arc::new(SkillSet::load(workspace, &host));
    // The active set the two activation verbs share. A headless run has no
    // turn loop to read it: the verbs are declared so the surface and the
    // broker ask are the same as the daemon's, and a policy that allows one
    // can still be exercised here.
    let active = Arc::new(Mutex::new(BTreeSet::new()));
    let handler = worker_handler(workspace.clone(), Arc::clone(&skills), host.clone());
    let schema = worker_tool_schema()
        .map_err(|error| RunError::Capability(format!("the skill worker tool: {error}")))?;
    bridge
        .declare(schema, handler)
        .map_err(|error| RunError::Capability(format!("`skill.call`: {error}")))?;
    for (verb, activate) in [("skills.activate", true), ("skills.deactivate", false)] {
        let schema = activation_schema(verb, activate)
            .map_err(|error| RunError::Capability(format!("`{verb}`: {error}")))?;
        let handler = activation_handler(
            workspace.clone(),
            Arc::clone(&skills),
            Arc::clone(&active),
            activate,
        );
        bridge
            .declare(schema, handler)
            .map_err(|error| RunError::Capability(format!("`{verb}`: {error}")))?;
    }
    // The authoring verbs are the same skill action, so they sit beside
    // `skill.call` and ask the same broker. The layers are the ones the catalog
    // above was read from, so a name taken in a layer this host sees is refused.
    for verb in AuthorVerb::ALL {
        let capability = verb.capability();
        let schema = verb
            .schema()
            .map_err(|error| RunError::Capability(format!("`{capability}`: {error}")))?;
        let handler = authoring_handler(workspace.clone(), authoring_layers.clone(), verb);
        bridge
            .declare(schema, handler)
            .map_err(|error| RunError::Capability(format!("`{capability}`: {error}")))?;
    }
    // `skills.test` is the authoring surface's fifth verb and the clean room's
    // only caller. It sits beside the four that write a draft because it asks
    // the same broker row and runs on the same skill name, and it is declared
    // after them so a catalog conflict is the authoring verbs' answer first.
    let schema = skill_test_schema()
        .map_err(|error| RunError::Capability(format!("`skills.test`: {error}")))?;
    let handler = skill_test_handler(workspace.clone(), Arc::clone(&skills), host);
    bridge
        .declare(schema, handler)
        .map_err(|error| RunError::Capability(format!("`skills.test`: {error}")))?;
    bridge
        .declare_namespace_prompt("skills", SKILLS_PROMPT)
        .map_err(|error| RunError::Capability(format!("the `skills` prompt: {error}")))?;
    bridge
        .declare_namespace_prompt("skill", SKILL_PROMPT)
        .map_err(|error| RunError::Capability(format!("the `skill` prompt: {error}")))?;
    Ok(bridge)
}

/// How a host chooses the skills `skill.call` may run and starts their workers.
///
/// The layers are explicit so a test never reads `~/.config`;
/// [`SkillHost::for_workspace`] reads the workspace's layers and the
/// environment, and [`SkillHost::for_session`] is the production constructor
/// after `automata run` prepared the session's skills: it adds S5.2's pinned
/// overlays and the session's private scratch root. The launcher is resolved
/// lazily: a run with no skill calls must not need a sandbox binary it never
/// uses. The interpreter defaults to `python3`, and the runtime path follows
/// the kernel's rule - `AUTOMATA_PYTHON_PATH` or nothing, never a directory the
/// workspace can write.
#[derive(Debug, Clone)]
pub struct SkillHost {
    layers: Layers,
    launcher: Option<PathBuf>,
    python: PathBuf,
    runtime: Option<PathBuf>,
    temp: Option<PathBuf>,
    overlays: BTreeMap<String, PathBuf>,
    linters: BTreeMap<Linter, PathBuf>,
    events: Option<Arc<EventSink>>,
}

impl SkillHost {
    /// The constructor for a run that names no installed overlay and no scratch
    /// root: the workspace's layers and the environment.
    ///
    /// A non-pure `skill.call` is refused by this host before a worker exists,
    /// because a worker with no private root and no pin has nowhere to write and
    /// nothing to import. Production uses it only when `automata run` prepared no
    /// skills.
    #[must_use]
    pub fn for_workspace(root: &Path) -> Self {
        Self {
            layers: Layers::for_workspace(root),
            launcher: None,
            python: PathBuf::from("python3"),
            runtime: std::env::var_os("AUTOMATA_PYTHON_PATH").map(PathBuf::from),
            temp: None,
            overlays: BTreeMap::new(),
            // Both linters are configured by name on the host's `PATH`; the
            // clean room skips the one that is not installed, with the reason,
            // rather than reporting it clean.
            linters: Linter::ALL
                .into_iter()
                .map(|linter| (linter, PathBuf::from(linter.as_str())))
                .collect(),
            events: None,
        }
    }

    /// The production constructor for a session whose skills were prepared.
    ///
    /// `overlays` is S5.2's pin, one entry per skill naming the `overlay/`
    /// directory `uv` installed; the worker puts it on its import path and is
    /// granted read. `scratch` is the session's private scratch root: every
    /// worker directory is created under it and removed when the call ends.
    /// It must be outside the workspace, because a cell holds the workspace
    /// read-write and a root there would be a root the cell can rewrite.
    ///
    /// # Errors
    ///
    /// [`RunError::Capability`] when `root` cannot be resolved, or when
    /// `scratch` resolves inside it.
    pub fn for_session(
        root: &Path,
        overlays: BTreeMap<String, PathBuf>,
        scratch: impl Into<PathBuf>,
    ) -> Result<Self, RunError> {
        let scratch = scratch.into();
        let workspace = root
            .canonicalize()
            .map_err(|error| RunError::Capability(format!("the workspace root: {error}")))?;
        let absolute = std::path::absolute(&scratch).map_err(|error| {
            RunError::Capability(format!(
                "the worker scratch root {}: {error}",
                scratch.display()
            ))
        })?;
        if absolute.starts_with(&workspace) || workspace.starts_with(&absolute) {
            return Err(RunError::Capability(format!(
                "the worker scratch root {} is inside the workspace {} or contains it; a cell \
                 holds that directory read-write, so it is not a private root",
                absolute.display(),
                workspace.display()
            )));
        }
        Ok(Self {
            overlays,
            temp: Some(absolute),
            ..Self::for_workspace(root)
        })
    }

    /// Write every `skills.test` result to the session's existing event log.
    ///
    /// The sink is the log `automata run` already owns, opened once for the run; a
    /// host without one refuses `skills.test` rather than reporting a suite
    /// whose results nobody recorded. The store sits behind a mutex because a
    /// capability handler is `Sync` and `rusqlite::Connection` is not.
    #[must_use]
    pub fn with_events(mut self, events: Arc<EventSink>) -> Self {
        self.events = Some(events);
        self
    }
}

/// The session's existing event log, as a `skills.test` handler writes it.
///
/// One log and one store: this is a handle to the file `automata run` opened for the
/// session, not a second log and not a second event store. Each append is
/// caused by the fact before it - the log's head, or the last result this sink
/// wrote - because only a session creation may start a chain, and a test result
/// never does.
///
/// The log is opened on the first result, not when the host is built: a run
/// that never reaches a cell must not leave an event log behind, which is the
/// same rule `automata run`'s own recording follows.
///
/// A `skills.test` may run before the run has written its own first fact: on a
/// fresh session the creation is appended by the run's one writer at the end.
/// A result that arrives with no head to chain to is held in `pending`, and
/// [`EventSink::flush`] writes it once the log has a root. The facts are then
/// after the run's own, which is why each carries its own timestamp.
///
/// A `skills.test` is synchronous in the cell, so the lock is taken for one
/// append at a time and never held across a room run.
pub struct EventSink {
    state: Mutex<SinkState>,
    /// How the log is opened, when the sink was built without one.
    open: Option<Arc<dyn Fn() -> Result<Store, String> + Send + Sync>>,
}

impl fmt::Debug for EventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("EventSink")
            .field("session", &state.session)
            .field("cause", &state.cause)
            .field("pending", &state.pending.len())
            .finish_non_exhaustive()
    }
}

struct SinkState {
    /// The log, once it has been opened.
    store: Option<Store>,
    session: SessionId,
    /// The last fact this sink wrote, once it has written one.
    cause: Option<Seq>,
    /// Results that arrived before the log had a fact to chain to.
    pending: Vec<Payload>,
}

impl EventSink {
    /// A sink over the store holding `session`'s facts.
    #[cfg(test)]
    #[must_use]
    pub fn new(store: Store, session: SessionId) -> Self {
        Self {
            state: Mutex::new(SinkState {
                store: Some(store),
                session,
                cause: None,
                pending: Vec::new(),
            }),
            open: None,
        }
    }

    /// A sink that opens the session's log the first time a result arrives.
    ///
    /// `open` is `automata run`'s verified open of the log, so the file is created
    /// only when a `skills.test` actually has something to record.
    #[must_use]
    pub fn lazy(
        session: SessionId,
        open: impl Fn() -> Result<Store, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Mutex::new(SinkState {
                store: None,
                session,
                cause: None,
                pending: Vec::new(),
            }),
            open: Some(Arc::new(open)),
        }
    }

    /// The session every fact this sink writes names.
    #[must_use]
    pub fn session(&self) -> SessionId {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.session
    }

    /// Open the log, when this sink was built without one.
    fn ensure(&self, state: &mut SinkState) -> Result<(), String> {
        if state.store.is_some() {
            return Ok(());
        }
        let open = self
            .open
            .as_ref()
            .ok_or_else(|| String::from("the sink names no session log to open"))?;
        state.store = Some(open()?);
        Ok(())
    }

    /// Append one fact, caused by the log's head.
    ///
    /// # Errors
    ///
    /// The store's own refusal. A log with no head yet is not a refusal: the
    /// fact waits in `pending` for [`EventSink::flush`].
    fn append(&self, payload: Payload) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure(&mut state)?;
        let head = state
            .store
            .as_ref()
            .ok_or_else(|| String::from("the sink's log is not open"))?
            .head()
            .map_err(|error| error.to_string())?;
        let cause = match (state.cause, head) {
            (Some(cause), _) => Some(cause),
            (None, Some(head)) => Some(head),
            (None, None) => None,
        };
        let Some(cause) = cause else {
            state.pending.push(payload);
            drop(state);
            return Ok(());
        };
        write(&mut state, payload, cause)?;
        drop(state);
        Ok(())
    }

    /// Write every held result once the log has a fact to chain to.
    ///
    /// The run calls this after its own facts are appended, which is when a
    /// fresh session's creation exists. A log that still has no fact is an
    /// error, not a silent drop: a result nobody recorded is a suite nobody
    /// can audit.
    ///
    /// # Errors
    ///
    /// The store's own refusal, or the sentence that names why nothing could be
    /// chained.
    pub fn flush(&self) -> Result<u64, String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.pending.is_empty() {
            return Ok(0);
        }
        self.ensure(&mut state)?;
        let head = state
            .store
            .as_ref()
            .ok_or_else(|| String::from("the sink's log is not open"))?
            .head()
            .map_err(|error| error.to_string())?;
        let Some(head) = head else {
            return Err(String::from(
                "the session's log holds no fact yet, and only a session creation may start a \
                 chain",
            ));
        };
        let mut cause = state.cause.unwrap_or(head);
        let pending = std::mem::take(&mut state.pending);
        let written = u64::try_from(pending.len()).unwrap_or(0);
        for payload in pending {
            write(&mut state, payload, cause)?;
            cause = state.cause.unwrap_or(cause);
        }
        drop(state);
        Ok(written)
    }
}

/// Append one draft caused by `cause`, and remember the position it landed at.
fn write(state: &mut SinkState, payload: Payload, cause: Seq) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(0));
    let draft =
        EventDraft::new(Timestamp::from_millis(now), Actor::System, payload).caused_by(cause);
    let store = state
        .store
        .as_mut()
        .ok_or_else(|| String::from("the sink's log is not open"))?;
    let receipt = store.append(&draft).map_err(|error| error.to_string())?;
    state.cause = Some(receipt.seq);
    Ok(())
}

/// The builders a test uses to name a host without the environment.
///
/// `automata run` names no launcher, interpreter or runtime of its own; the
/// production paths are [`SkillHost::for_workspace`] and
/// [`SkillHost::for_session`]. These are the seams that let a test choose each
/// path.
#[cfg(test)]
impl SkillHost {
    /// Read skills from `layers` instead of the production set.
    #[must_use]
    pub fn with_layers(mut self, layers: Layers) -> Self {
        self.layers = layers;
        self
    }

    /// Use `launcher` instead of resolving `automata-sandbox-exec` at call time.
    #[must_use]
    pub fn with_launcher(mut self, launcher: impl Into<PathBuf>) -> Self {
        self.launcher = Some(launcher.into());
        self
    }

    /// Run `python` instead of the `python3` on `PATH`.
    #[must_use]
    pub fn with_python(mut self, python: impl Into<PathBuf>) -> Self {
        self.python = python.into();
        self
    }

    /// Name the runtime package the worker imports, as `AUTOMATA_PYTHON_PATH` does.
    #[must_use]
    pub fn with_runtime(mut self, runtime: impl Into<PathBuf>) -> Self {
        self.runtime = Some(runtime.into());
        self
    }

    /// Name the private scratch root a worker may write.
    ///
    /// Production names the session's root through [`SkillHost::for_session`];
    /// a test names its own.
    #[must_use]
    pub fn with_temp(mut self, temp: impl Into<PathBuf>) -> Self {
        self.temp = Some(temp.into());
        self
    }

    /// Name one installed overlay for a skill.
    ///
    /// The overlay is `<session>/skills/<name>` or a pinned copy of it; a
    /// caller that installed requirements puts it on the worker's import path
    /// with this method. The worker host itself never runs `uv`.
    #[must_use]
    pub fn with_overlay(mut self, skill: impl Into<String>, overlay: impl Into<PathBuf>) -> Self {
        self.overlays.insert(skill.into(), overlay.into());
        self
    }

    /// Run exactly `linters` instead of both configured by name on `PATH`.
    ///
    /// A test names a program that answers deterministically instead of
    /// depending on which linters the host happens to have installed; the
    /// production set is [`Linter::ALL`], and a program that is not there is a
    /// `skipped` result with the path the room looked at.
    #[must_use]
    pub fn with_linters(mut self, linters: impl IntoIterator<Item = (Linter, PathBuf)>) -> Self {
        self.linters = linters.into_iter().collect();
        self
    }
}

/// One skill, reduced to what the worker host needs.
#[derive(Debug)]
struct SkillView {
    skill: Skill,
    directory: PathBuf,
    overlay: Option<PathBuf>,
    tools: BTreeMap<String, ToolEntry>,
    permissions: PermissionSet,
    refusal: Option<SkillRefusal>,
}

/// One `[tools.<name>]` entry, already resolved by the manifest reader.
#[derive(Debug, Clone)]
struct ToolEntry {
    module: String,
    attribute: String,
}

/// Why a skill is not callable through `skill.call`.
#[derive(Debug, Clone)]
enum SkillRefusal {
    /// A checkout skill, which S5.6 has not accepted.
    Untrusted { layer: Layer },
    /// Declared pure: it is imported in the cell instead.
    Pure,
    /// No `[python]` table, so there is no tool to run.
    NoPython,
    /// A pure declaration the shipped source contradicts.
    Blocked(Vec<BlockedImport>),
    /// The declaration itself could not be read into a permission set.
    Invalid(String),
    /// A `[[mcp]]` declaration the session cannot meet.
    ///
    /// It is the load-time refusal `Skill::effective_mcp` answers with: the
    /// skill asks for a server whose capability the session does not hold, so
    /// it is not a skill this host installs or calls. The typed refusal is kept
    /// rather than flattened, so the message and the envelope name the server
    /// and the capability without parsing a sentence.
    Mcp(Refusal),
}

impl SkillRefusal {
    /// The sentence a refusal carries.
    fn message(&self, skill: &str) -> String {
        match self {
            Self::Untrusted { layer } => format!(
                "`{skill}` was declared in the {layer} layer; a checkout skill is not trusted \
                 until the trust lifecycle accepts it, and `skill.call` runs only a trusted skill"
            ),
            Self::Pure => format!(
                "`{skill}` declares `pure = true`, so it is imported in the cell; `skill.call` \
                 runs a non-pure skill in a worker"
            ),
            Self::NoPython => format!("`{skill}` ships no Python, so it has no worker tool"),
            Self::Blocked(imports) => {
                let reasons = imports
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                format!(
                    "`{skill}` declares `pure = true`, but the module it ships reaches the host \
                     at import time: {reasons}"
                )
            }
            Self::Invalid(reason) => {
                format!("`{skill}` cannot be run in a worker: {reason}")
            }
            Self::Mcp(refusal) => refusal.capability_needed().map_or_else(
                || format!("`{skill}` cannot be installed in this session: {refusal}"),
                |capability| {
                    format!(
                        "`{skill}` cannot be installed in this session: server `{}` needs \
                         `{capability}`, which the caller does not hold",
                        refusal.subject()
                    )
                },
            ),
        }
    }

    /// The stable code for the refusal.
    fn code(&self) -> ErrorCode {
        match self {
            Self::Untrusted { .. } | Self::Mcp(_) => ErrorCode::PermissionDenied,
            Self::Pure => ErrorCode::ToolInvalidArgument,
            Self::NoPython => ErrorCode::ToolFailed,
            Self::Blocked(_) | Self::Invalid(_) => ErrorCode::SchemaInvalid,
        }
    }

    /// The structured detail, including the blocked imports when there are any.
    fn details(&self, skill: &str) -> Value {
        let mut details = json!({
            "skill": skill,
            "reason": self.message(skill),
        });
        if let Self::Untrusted { layer } = self {
            details["layer"] = json!(layer.as_str());
        }
        if let Self::Mcp(refusal) = self {
            details["server"] = json!(refusal.subject());
            if let Some(capability) = refusal.capability_needed() {
                details["capability"] = json!(capability.as_str());
            }
        }
        if let Self::Blocked(imports) = self {
            details["blocked"] = Value::Array(
                imports
                    .iter()
                    .map(|blocked| {
                        json!({
                            "module": blocked.module(),
                            "category": blocked.category(),
                            "file": blocked.file().display().to_string(),
                            "line": blocked.line(),
                            "why": blocked.why(),
                        })
                    })
                    .collect(),
            );
        }
        details
    }

    /// The envelope the handler answers with.
    fn envelope(&self, skill: &str) -> ErrorEnvelope {
        ErrorEnvelope::new(self.code(), self.message(skill), self.details(skill), "")
    }
}

/// The skills one bridge knows, and the one refusal a catalog conflict becomes.
#[derive(Debug)]
struct SkillSet {
    error: Option<String>,
    skills: BTreeMap<String, SkillView>,
}

impl SkillSet {
    /// Read the catalog and reduce every declaration the host may call.
    ///
    /// `workspace` is the session's policy as well as its root: a skill whose
    /// `[[mcp]]` declaration asks for a capability the session does not hold is
    /// refused here, when the catalog is read, rather than at the first
    /// `skill.call`. The refusal is stored in the [`SkillView`] so the lookup
    /// answers it before the broker is asked and no tool ever runs.
    fn load(workspace: &Workspace, host: &SkillHost) -> Self {
        let catalog = match Catalog::load(&host.layers) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Self {
                    error: Some(error.to_string()),
                    skills: BTreeMap::new(),
                };
            }
        };
        let mut skills = BTreeMap::new();
        for skill in catalog.list() {
            let view = SkillView::of(skill, workspace, host);
            skills.insert(skill.name().to_string(), view);
        }
        Self {
            error: None,
            skills,
        }
    }
}

impl SkillView {
    /// Reduce one parsed skill.
    fn of(skill: &Skill, workspace: &Workspace, host: &SkillHost) -> Self {
        let name = skill.name().as_str();
        let directory = skill.directory().to_path_buf();
        let overlay = host.overlays.get(name).cloned();
        let tools = skill
            .tools()
            .iter()
            .map(|(tool, entry)| {
                (
                    tool.clone(),
                    ToolEntry {
                        module: entry.entry().module().to_owned(),
                        attribute: entry.entry().attribute().to_owned(),
                    },
                )
            })
            .collect();
        let mut refusal = if Trust::for_layer(skill.layer()).is_trusted() {
            None
        } else {
            Some(SkillRefusal::Untrusted {
                layer: skill.layer(),
            })
        };
        let permissions = match PermissionSet::from_skill(skill.permissions(), workspace.root()) {
            Ok(permissions) => permissions,
            Err(error) => {
                refusal.get_or_insert_with(|| SkillRefusal::Invalid(error.to_string()));
                PermissionSet::empty()
            }
        };
        // The MCP half meets the session's set at the same moment the Python
        // half does. No server has been started, so `listed` is empty and only
        // a server's capability can refuse; the refusal is kept typed so
        // `skill.call` names the server and the capability, not a call-time
        // `Deny`.
        if refusal.is_none()
            && let Err(mcp) = skill.effective_mcp(&session_capabilities(workspace), &[], &NoOpinion)
        {
            refusal = Some(SkillRefusal::Mcp(mcp));
        }
        match worker::classify(skill) {
            Ok(Purity::Worker) => {}
            Ok(Purity::Pure) => {
                refusal.get_or_insert(SkillRefusal::Pure);
            }
            Ok(Purity::NoPython) => {
                refusal.get_or_insert(SkillRefusal::NoPython);
            }
            Ok(Purity::Refused(imports)) => {
                refusal.get_or_insert(SkillRefusal::Blocked(imports));
            }
            Err(error) => {
                refusal.get_or_insert_with(|| SkillRefusal::Invalid(error.to_string()));
            }
        }
        Self {
            skill: skill.clone(),
            directory,
            overlay,
            tools,
            permissions,
            refusal,
        }
    }
}

/// The handler behind `skill.call`: look up the declared tool, meet its
/// permissions with the caller's, and start one worker.
fn worker_handler(workspace: Workspace, skills: Arc<SkillSet>, host: SkillHost) -> NativeHandler {
    Box::new(move |arguments: &Value, context: &CallContext| {
        if context.expired() {
            return Err(expired("skill.call"));
        }
        let skill = string_argument(arguments, "skill")?;
        let tool = string_argument(arguments, "tool")?;
        let tool_arguments = object_argument(arguments, "arguments")?;
        if let Some(error) = &skills.error {
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolFailed,
                format!("the skill catalog could not be read: {error}"),
                json!({"catalog": error}),
                "",
            ));
        }
        let Some(view) = skills.skills.get(skill) else {
            let declared = skills.skills.keys().cloned().collect::<Vec<_>>();
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolUnknown,
                format!(
                    "`{skill}` is not a skill this host can call; it knows [{}]",
                    declared.join(", ")
                ),
                json!({"skill": skill, "declared": declared}),
                "",
            ));
        };
        // The name is known before the policy is asked. A typo is a lookup
        // failure with the declared list, not a question for a human who is
        // not there: `skill.call` would otherwise turn every unknown name into
        // `permission.ask_timeout` and hide what the host actually knows.
        if let Some(refusal) = &view.refusal {
            // A pure, blocked or malformed skill is refused for that reason
            // before the policy is asked. A headless ask would otherwise mask
            // the purity or blocked-import reason the model needs.
            return Err(refusal.envelope(skill));
        }
        authorize_skill_call(&workspace, skill)?;
        let Some(entry) = view.tools.get(tool) else {
            let declared = view.tools.keys().cloned().collect::<Vec<_>>();
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolInvalidArgument,
                format!(
                    "`{skill}` declares no tool `{tool}`; it declares [{}]",
                    declared.join(", ")
                ),
                json!({"skill": skill, "tool": tool, "declared": declared}),
                "",
            ));
        };
        let caller = caller_permissions(&workspace, &view.permissions).map_err(|error| {
            ErrorEnvelope::new(
                ErrorCode::PermissionDenied,
                format!("the caller's permissions for `{skill}` could not be derived: {error}"),
                json!({"skill": skill, "reason": error.to_string()}),
                "",
            )
        })?;
        let effective = view.permissions.intersect(&caller).map_err(|error| {
            ErrorEnvelope::new(
                ErrorCode::SchemaInvalid,
                format!("`{skill}` declares a permission the host cannot resolve: {error}"),
                json!({"skill": skill, "reason": error.to_string()}),
                "",
            )
        })?;
        let subset = effective.granted().is_subset_of(&caller).map_err(|error| {
            ErrorEnvelope::new(
                ErrorCode::SchemaInvalid,
                format!("`{skill}` declares a permission the host cannot compare: {error}"),
                json!({"skill": skill, "reason": error.to_string()}),
                "",
            )
        })?;
        if !subset {
            return Err(ErrorEnvelope::new(
                ErrorCode::PermissionDenied,
                format!(
                    "`{skill}` would hold a grant its caller does not; the worker was not started"
                ),
                json!({"skill": skill}),
                "",
            ));
        }
        let call = WorkerCall {
            workspace: &workspace,
            view,
            entry,
            skill,
            tool,
            arguments: tool_arguments,
            effective: &effective,
            caller: &caller,
            host: &host,
            context,
        };
        let narrowings = narrowings_value(&effective);
        match run_worker(&call) {
            Ok(value) => Ok(json!({"value": value, "narrowings": narrowings})),
            Err(mut error) => {
                if let Value::Object(details) = &mut error.details {
                    details.insert("narrowings".to_owned(), narrowings);
                }
                Err(error)
            }
        }
    })
}

/// The handler behind `skills.test`: ask the broker, run the room, and record
/// one fact per result.
///
/// The order is the one every skill verb uses - look the name up, refuse a
/// skill that cannot run before the policy is asked, then ask
/// [`authorize_skill_action`] - so a denial writes nothing, no room runs, and
/// a typo is a lookup failure rather than a question for a person who is not
/// there.
///
/// The room runs with the caller's session scratch root, one fresh
/// subdirectory per call, and the cell's remaining wall clock as the per-test
/// bound. Every result is appended to the session's existing log before the
/// call answers, so a failing suite is recorded in full and still reds the
/// call with the first non-passing result's typed refusal.
fn skill_test_handler(
    workspace: Workspace,
    skills: Arc<SkillSet>,
    host: SkillHost,
) -> NativeHandler {
    Box::new(move |arguments: &Value, context: &CallContext| {
        if context.expired() {
            return Err(expired("skills.test"));
        }
        let name = string_argument(arguments, "name")?;
        if let Some(error) = &skills.error {
            return Err(skill_test_unavailable(
                name,
                &format!("the skill catalog could not be read: {error}"),
            ));
        }
        let Some(view) = skills.skills.get(name) else {
            let declared = skills.skills.keys().cloned().collect::<Vec<_>>();
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolUnknown,
                format!(
                    "`{name}` is not a skill this host can test; it knows [{}]",
                    declared.join(", ")
                ),
                json!({"capability": "skills.test", "name": name, "declared": declared}),
                "",
            ));
        };
        if let Some(refusal) = &view.refusal {
            return Err(refusal.envelope(name));
        }
        authorize_skill_action(&workspace, "skills.test", name)?;
        let Some(events) = &host.events else {
            return Err(skill_test_unavailable(
                name,
                "the host was built without the session's log, so a result would be recorded \
                 nowhere",
            ));
        };
        let Some(base) = &host.temp else {
            return Err(skill_test_unavailable(
                name,
                "the host names no private scratch root, and the clean room never invents a \
                 temporary directory",
            ));
        };
        let report = run_room(&view.skill, base, &host, context, name)?;
        let results = record_results(events, name, &report)?;
        skill_test_answer(name, &report, &results)
    })
}

/// The refusal for a host that cannot run the room at all.
fn skill_test_unavailable(name: &str, reason: &str) -> ErrorEnvelope {
    ErrorEnvelope::new(
        ErrorCode::ToolFailed,
        format!("`skills.test` for `{name}` cannot run: {reason}"),
        json!({"capability": "skills.test", "name": name, "reason": reason}),
        "",
    )
}

/// Run the clean room for one skill under the caller's private scratch root.
///
/// The root is one fresh subdirectory per call - the room refuses a root that
/// already exists and removes what it creates - and the bound is the cell's
/// remaining wall clock, so a test that hangs cannot outlive the call that
/// asked for it. The configured linters run with the skill.
fn run_room(
    skill: &Skill,
    base: &Path,
    host: &SkillHost,
    context: &CallContext,
    name: &str,
) -> Result<RoomReport, ErrorEnvelope> {
    let sequence = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = base.join(format!(
        "automata-skill-test-{}-{sequence}",
        std::process::id()
    ));
    let mut spec = RoomSpec::new().with_root(root).with_python(&host.python);
    for (linter, program) in &host.linters {
        spec = spec.with_linter(*linter, program);
    }
    let remaining = context.deadline().remaining();
    if !remaining.is_zero() {
        spec = spec.with_timeout(remaining);
    }
    run_with(skill, &spec).map_err(|error| clean_room_error("skills.test", name, &error))
}

/// Append one `skill.test` fact per result, and answer with the same list.
///
/// One result, one fact: the tests first, then the configured linters. The
/// whole suite is recorded before the call reds, so a failing run leaves the
/// log saying exactly which results failed and why.
fn record_results(
    events: &EventSink,
    name: &str,
    report: &RoomReport,
) -> Result<Value, ErrorEnvelope> {
    let mut recorded = Vec::new();
    for (suite, result) in report
        .tests()
        .iter()
        .map(|result| (SkillTestSuite::Tests, result))
        .chain(
            report
                .linters()
                .iter()
                .map(|result| (SkillTestSuite::Linters, result)),
        )
    {
        let payload = Payload::SkillTest {
            session: events.session(),
            skill: name.to_owned(),
            suite,
            name: result.name().to_owned(),
            status: skill_test_status(result.status()),
            duration_ms: result.duration_ms(),
            refusal: result.refusal().map(skill_test_refusal),
        };
        events.append(payload).map_err(|error| {
            ErrorEnvelope::new(
                ErrorCode::InternalUnexpected,
                format!(
                    "`skills.test` for `{name}` could not record its results in the session's \
                     log: {error}"
                ),
                json!({"capability": "skills.test", "name": name, "reason": error}),
                "",
            )
        })?;
        recorded.push(result_value(suite, result));
    }
    Ok(Value::Array(recorded))
}

/// The answer a recorded suite earns.
///
/// A result that did not pass reds the call with its own code and class, so a
/// cell branches on the same refusal the harness uses everywhere else. A report
/// with no test result is refused rather than reported clean: the room refuses
/// a zero-test suite itself (S5.5g), and this is the same rule at the verb.
fn skill_test_answer(
    name: &str,
    report: &RoomReport,
    results: &Value,
) -> Result<Value, ErrorEnvelope> {
    if let Some(failed) = report.results().find(|result| !result.is_passed()) {
        let refusal = failed.refusal();
        let (code, class, message) = refusal.map_or_else(
            || {
                (
                    "gate.failed",
                    "terminal",
                    String::from("the result did not pass"),
                )
            },
            |refusal| (refusal.code(), refusal.class(), refusal.message()),
        );
        return Err(ErrorEnvelope::new(
            ErrorCode::parse(code).unwrap_or(ErrorCode::ToolFailed),
            format!("`skills.test` for `{name}` did not pass: {message}"),
            json!({
                "capability": "skills.test",
                "name": name,
                "code": code,
                "class": class,
                "result": failed.name(),
                "results": results,
            }),
            "",
        ));
    }
    if report.tests().is_empty() {
        return Err(ErrorEnvelope::new(
            ErrorCode::SchemaInvalid,
            format!(
                "`skills.test` for `{name}` collected no test; a suite of zero tests is not \
                 evidence"
            ),
            json!({
                "capability": "skills.test",
                "name": name,
                "class": "terminal",
                "results": results,
            }),
            "",
        ));
    }
    Ok(json!({
        "skill": name,
        "clean": report.is_clean(),
        "results": results,
    }))
}

/// The event status one clean-room result carries.
///
/// The two vocabularies are the same four words; the mapping is written out
/// rather than derived so a change to either enum is a compile error here
/// instead of a silent wire change.
fn skill_test_status(status: TestStatus) -> SkillTestStatus {
    match status {
        TestStatus::Pass => SkillTestStatus::Pass,
        TestStatus::Fail => SkillTestStatus::Fail,
        TestStatus::Error => SkillTestStatus::Error,
        TestStatus::Skipped => SkillTestStatus::Skipped,
    }
}

/// The typed refusal one `skill.test` fact carries.
fn skill_test_refusal(refusal: &TestRefusal) -> SkillTestRefusal {
    SkillTestRefusal {
        code: refusal.code().to_owned(),
        class: refusal.class().to_owned(),
        message: refusal.message(),
        bound_ms: match refusal {
            TestRefusal::Timeout { bound_ms } => Some(*bound_ms),
            TestRefusal::Failed { .. }
            | TestRefusal::Error { .. }
            | TestRefusal::Unavailable { .. } => None,
        },
    }
}

/// One recorded result, as the call answers with it.
fn result_value(suite: SkillTestSuite, result: &RoomResult) -> Value {
    json!({
        "suite": suite.as_wire(),
        "name": result.name(),
        "status": result.status().as_str(),
        "duration_ms": result.duration_ms(),
        "refusal": result.refusal().map(|refusal| json!({
            "code": refusal.code(),
            "class": refusal.class(),
            "message": refusal.message(),
            "bound_ms": match refusal {
                TestRefusal::Timeout { bound_ms } => Some(*bound_ms),
                TestRefusal::Failed { .. }
                | TestRefusal::Error { .. }
                | TestRefusal::Unavailable { .. } => None,
            },
        })),
    })
}

/// The envelope for a clean-room refusal.
///
/// The code and the class are the room's, not a table restated here: the
/// `CleanRoomError` already answers both from `docs/errors.md`, and a second
/// mapping would be a second rule to keep in step. The tested variants are the
/// ones a fixture can reach - `NoPython`, `NoTest`, `EmptySuite`, `Setup`,
/// `Spawn`, `SessionBound`, `Captured`, `Undeclared`, `Broken`, `NoRoot` and
/// `MissingDependency`. `Catalog`, `Permission`, `Overlay`, `Install` and
/// `Cleanup` stay untested here because constructing them needs a mock; they
/// are named rather than silently absent. `Crashed` is covered at the class
/// level: `kernel.crashed` is `retryable` there and in `automata_errors`.
fn clean_room_error(capability: &str, name: &str, error: &CleanRoomError) -> ErrorEnvelope {
    let code = ErrorCode::parse(error.code()).unwrap_or(ErrorCode::InternalUnexpected);
    ErrorEnvelope::new(
        code,
        format!("`{capability}` for `{name}` was refused: {error}"),
        json!({
            "capability": capability,
            "name": name,
            "reason": error.to_string(),
            "code": error.code(),
            "class": error.class(),
        }),
        "",
    )
}

/// The handler behind `skills.activate` and `skills.deactivate`.
///
/// The name is looked up before the policy is asked, so a typo is a lookup
/// failure with the declared list rather than a question for a person who is
/// not there - the same order `skill.call` uses. The active set is the
/// bridge's: a headless run has no turn loop reading it, while the daemon's
/// copy is shared with its turn loop.
fn activation_handler(
    workspace: Workspace,
    skills: Arc<SkillSet>,
    active: Arc<Mutex<BTreeSet<String>>>,
    activate: bool,
) -> NativeHandler {
    let verb = if activate {
        "skills.activate"
    } else {
        "skills.deactivate"
    };
    Box::new(move |arguments: &Value, context: &CallContext| {
        if context.expired() {
            return Err(expired(verb));
        }
        let skill = string_argument(arguments, "skill")?;
        if let Some(error) = &skills.error {
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolFailed,
                format!("the skill catalog could not be read: {error}"),
                json!({"catalog": error, "verb": verb}),
                "",
            ));
        }
        if !skills.skills.contains_key(skill) {
            let declared = skills.skills.keys().cloned().collect::<Vec<_>>();
            return Err(ErrorEnvelope::new(
                ErrorCode::ToolUnknown,
                format!(
                    "`{skill}` is not an installed skill; the catalog holds [{}]",
                    declared.join(", ")
                ),
                json!({"skill": skill, "declared": declared, "verb": verb}),
                "",
            ));
        }
        authorize_skill_action(&workspace, verb, skill)?;
        let mut active = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_active = if activate {
            !active.insert(skill.to_owned())
        } else {
            active.remove(skill)
        };
        Ok(json!({
            "skill": skill,
            "active": activate,
            "was_active": was_active,
        }))
    })
}

/// The narrowings the model reads beside a worker result or refusal.
fn narrowings_value(effective: &worker::EffectivePermissions) -> Value {
    Value::Array(
        effective
            .narrowings()
            .iter()
            .map(|narrowing| {
                json!({
                    "subject": narrowing.subject(),
                    "reason": narrowing.reason(),
                })
            })
            .collect(),
    )
}

/// Ask the broker about a `skill.call` action for one skill.
///
/// `docs/permissions.md` puts `skill.call` in `mutate`, whose class default is
/// `ask`. A headless host has nobody to answer, so an ask settles to a denial;
/// dispatching first and asking never would make the capability an allow the
/// policy never gave. The resource is the skill name, which is what the action
/// takes.
fn authorize_skill_call(workspace: &Workspace, skill: &str) -> Result<(), ErrorEnvelope> {
    authorize_skill_action(workspace, "skill.call", skill).map_err(|mut error| {
        // The shared authorization names every verb by `capability` and `name`.
        // `skill.call`'s refusal has carried `skill` since the verb existed, and
        // a cell consumer reads that key; keep it beside the new ones rather
        // than let a shared helper break the reader silently.
        if let Value::Object(details) = &mut error.details {
            details.insert("skill".to_owned(), json!(skill));
        }
        error
    })
}

/// Ask the broker about one capability that acts on a skill name.
///
/// The four authoring verbs and the two activation verbs are skill actions on
/// the same resource, so they ask the same `skill.call` row of
/// `docs/permissions.md`. There is no second action, no second resolver and no
/// class default of their own: a policy that allows, asks or denies
/// `skill.call` decides them too, and a headless `ask` is
/// `permission.ask_timeout` for every one of them.
fn authorize_skill_action(
    workspace: &Workspace,
    capability: &str,
    skill: &str,
) -> Result<(), ErrorEnvelope> {
    let resource = Resource::name(Action::SkillCall, skill).map_err(|error| {
        ErrorEnvelope::new(
            ErrorCode::ToolInvalidArgument,
            format!("`{skill}` is not a name `{capability}` can take: {error}"),
            json!({"capability": capability, "name": skill}),
            "",
        )
    })?;
    let request = Request::new(Action::SkillCall, resource).map_err(|error| {
        ErrorEnvelope::new(
            ErrorCode::InternalUnexpected,
            format!("the `{capability}` request: {error}"),
            json!({"capability": capability, "name": skill}),
            "",
        )
    })?;
    let explanation = workspace.broker().decide(&request, 0, &Consumed::none());
    let decision = explanation.decision();
    match explanation.settled(false) {
        Decision::Allow => Ok(()),
        Decision::Ask => Err(ask_settled(capability, skill)),
        Decision::Deny if decision == Decision::Ask => Err(ask_settled(capability, skill)),
        Decision::Deny => Err(ErrorEnvelope::new(
            ErrorCode::PermissionDenied,
            format!("`{capability}` for `{skill}` is denied by the policy"),
            json!({
                "capability": capability,
                "name": skill,
                "decision": "deny",
                "why": explanation.refusal(),
            }),
            "",
        )),
    }
}

/// The refusal an `ask` earns from a host that has no client to answer it.
fn ask_settled(capability: &str, skill: &str) -> ErrorEnvelope {
    ErrorEnvelope::new(
        ErrorCode::PermissionAskTimeout,
        format!(
            "`{capability}` for `{skill}` needs a person and this host has no client; \
             the ask settles to a denial"
        ),
        json!({"capability": capability, "name": skill, "decision": "ask"}),
        "",
    )
}

/// The four authoring verbs, each a capability in the `skills` namespace.
///
/// The names are the epic's words (`ai.skills.scaffold`, `validate`, `promote`,
/// `reject`); `skills.test` is declared beside them by [`skill_test_schema`],
/// because it runs the clean room rather than writing a draft. The enum exists
/// so the schema, the handler and the refusal message read one name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthorVerb {
    /// `skills.scaffold`: create a draft outside the catalog.
    Scaffold,
    /// `skills.validate`: the static checks over one draft.
    Validate,
    /// `skills.promote`: move a clean draft into the catalog.
    Promote,
    /// `skills.reject`: record a reason and leave the draft unlisted.
    Reject,
}

impl AuthorVerb {
    /// Every verb, in the order an author meets them.
    const ALL: [Self; 4] = [Self::Scaffold, Self::Validate, Self::Promote, Self::Reject];

    /// The capability name the bridge declares and a cell calls.
    fn capability(self) -> &'static str {
        match self {
            Self::Scaffold => "skills.scaffold",
            Self::Validate => "skills.validate",
            Self::Promote => "skills.promote",
            Self::Reject => "skills.reject",
        }
    }

    /// Whether the verb names an existing draft before it may ask the broker.
    ///
    /// Only `scaffold` creates the directory, so only it has nothing to look
    /// up. The other three answer a typo with the declared list, exactly as
    /// `skill.call` does, rather than turning it into a question for a person
    /// who is not there.
    fn needs_draft(self) -> bool {
        !matches!(self, Self::Scaffold)
    }

    /// The one-sentence summary `capability.list` publishes.
    fn summary(self) -> &'static str {
        match self {
            Self::Scaffold => {
                "Create a draft skill outside the catalog, with a manifest, a module and a test."
            }
            Self::Validate => {
                "Run the authoring surface's static checks over a draft and report every finding."
            }
            Self::Promote => {
                "Move a validated draft into the catalog, where the next kernel start reads it."
            }
            Self::Reject => {
                "Record a reason on a draft and leave it unlisted; a later promote needs a new draft."
            }
        }
    }

    /// The long description `help()` shows.
    fn description(self) -> &'static str {
        match self {
            Self::Scaffold => {
                "The draft lives in the workspace's `skill-drafts/<name>/` directory, \
                 beside the catalog and not inside it, so no session lists it. `name` is \
                 a lowercase kebab-case slug and `description` is one sentence that says \
                 when to use the skill (`Use when ...`). The call asks the broker before \
                 it writes; a policy that does not allow it writes nothing."
            }
            Self::Validate => {
                "Every finding carries its file, its line and the rule it broke. A clean report \
                 is what `skills.promote` requires; a rejected draft can still be validated, \
                 because the report is what the next draft has to fix. The call asks the broker \
                 first, like every authoring verb."
            }
            Self::Promote => {
                "The draft must be clean and not rejected. The rename into the \
                 workspace's `skills/<name>/` directory is the only moment a catalog can \
                 see it, and nothing installs mid-session: the skill is callable at the \
                 next kernel start. The call asks the broker before the rename."
            }
            Self::Reject => {
                "The reason is durable and `skills.promote` refuses the draft until \
                 `skills.scaffold` replaces it with a new one. The draft stays unlisted. The \
                 call asks the broker before it records the reason."
            }
        }
    }

    /// The capability declaration, with the arguments the verb reads.
    fn schema(self) -> Result<CapabilitySchema, SchemaError> {
        let schema = CapabilitySchema::new(
            self.capability(),
            Determinism::Nondeterministic,
            self.summary(),
        )?
        .described(self.description());
        let schema = match self {
            Self::Scaffold => schema
                .parameter(
                    "name",
                    ValueKind::String,
                    "The draft's lowercase kebab-case name.",
                )?
                .parameter(
                    "description",
                    ValueKind::String,
                    "One sentence that says when to use the skill.",
                )?
                .returns(
                    "dict",
                    "`name`, `draft` and `manifest` are the files written; `state` is `draft` \
                     and `listed` is false.",
                ),
            Self::Validate => schema
                .parameter("name", ValueKind::String, "The draft's name.")?
                .returns(
                    "dict",
                    "`clean` says whether the draft may promote; `findings` names every file, \
                     line, rule and message.",
                ),
            Self::Promote => schema
                .parameter("name", ValueKind::String, "The draft's name.")?
                .returns(
                    "dict",
                    "`from` and `to` are the draft and catalog directories; `state` is \
                     `promoted` and `visible_at` is `next_kernel_start`.",
                ),
            Self::Reject => schema
                .parameter("name", ValueKind::String, "The draft's name.")?
                .parameter(
                    "reason",
                    ValueKind::String,
                    "Why the draft cannot promote; the next author acts on it.",
                )?
                .returns(
                    "dict",
                    "`reason` is recorded, `draft` is the directory left in place, and `state` \
                     is `rejected`.",
                ),
        };
        Ok(schema)
    }
}

/// The handler behind one authoring verb.
///
/// It reads the arguments, resolves the draft lookup before the broker (a typo
/// is not a question for a person), asks [`authorize_skill_action`], and calls
/// [`Author`]. The draft directory, the ledger and every rule about them stay
/// in `automata-skills::author`; this function only decides the order of the three
/// steps and turns the library's typed error into the envelope.
fn authoring_handler(workspace: Workspace, layers: Layers, verb: AuthorVerb) -> NativeHandler {
    Box::new(move |arguments: &Value, context: &CallContext| {
        let capability = verb.capability();
        if context.expired() {
            return Err(expired(capability));
        }
        let name = string_argument(arguments, "name")?;
        let author = Author::new(workspace.root().to_path_buf(), layers.clone());
        if verb.needs_draft()
            && let Err(error) = author.draft(name)
        {
            return Err(match error {
                AuthorError::NoDraft { .. } | AuthorError::NameInvalid { .. } => {
                    unknown_draft(&author, capability, name)
                }
                other => authoring_error(capability, name, &other),
            });
        }
        authorize_skill_action(&workspace, capability, name)?;
        match verb {
            AuthorVerb::Scaffold => {
                let description = string_argument(arguments, "description")?;
                let draft = author
                    .scaffold(name, description)
                    .map_err(|error| authoring_error(capability, name, &error))?;
                Ok(json!({
                    "name": draft.name().as_str(),
                    "draft": workspace_relative(author.root(), draft.directory()),
                    "manifest": workspace_relative(author.root(), draft.manifest()),
                    "state": DraftState::Draft.as_str(),
                    "listed": false,
                }))
            }
            AuthorVerb::Validate => {
                let report = author
                    .validate(name)
                    .map_err(|error| authoring_error(capability, name, &error))?;
                Ok(json!({
                    "name": report.name().as_str(),
                    "clean": report.is_clean(),
                    "findings": report.findings().iter().map(finding_value).collect::<Vec<_>>(),
                }))
            }
            AuthorVerb::Promote => {
                let promotion = author
                    .promote(name)
                    .map_err(|error| authoring_error(capability, name, &error))?;
                Ok(json!({
                    "name": promotion.name().as_str(),
                    "from": workspace_relative(author.root(), promotion.from()),
                    "to": workspace_relative(author.root(), promotion.to()),
                    "state": DraftState::Promoted.as_str(),
                    "visible_at": "next_kernel_start",
                }))
            }
            AuthorVerb::Reject => {
                let reason = string_argument(arguments, "reason")?;
                let rejection = author
                    .reject(name, reason)
                    .map_err(|error| authoring_error(capability, name, &error))?;
                Ok(json!({
                    "name": rejection.name().as_str(),
                    "reason": rejection.reason(),
                    "draft": workspace_relative(author.root(), rejection.directory()),
                    "state": DraftState::Rejected.as_str(),
                }))
            }
        }
    })
}

/// The refusal for a draft name the workspace does not hold.
///
/// The listing is for the refusal only. Whether a draft exists is
/// [`Author::draft`]'s answer, and the ledger and the lifecycle stay in
/// `automata-skills::author`; this function does not read either.
fn unknown_draft(author: &Author, capability: &str, name: &str) -> ErrorEnvelope {
    let declared = declared_drafts(author);
    let listed = if declared.is_empty() {
        "none".to_owned()
    } else {
        declared.join(", ")
    };
    ErrorEnvelope::new(
        ErrorCode::ToolUnknown,
        format!("`{name}` is not a draft this workspace holds; `{capability}` knows [{listed}]"),
        json!({"capability": capability, "name": name, "declared": declared}),
        "",
    )
}

/// The draft directories under the marker's `skill-drafts`, sorted, for a
/// refusal's list.
fn declared_drafts(author: &Author) -> Vec<String> {
    let Ok(entries) = fs::read_dir(author.drafts_root()) else {
        return Vec::new();
    };
    let mut names = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// The envelope for one [`AuthorError`], carrying the code the library chose.
///
/// The code is read from the error rather than matched again here: `author.rs`
/// is the one place that decides whether a refusal is `schema.invalid`,
/// `path.not_found` or `state.invalid_transition`, and a second table in the
/// host would be a second rule to keep in step.
fn authoring_error(capability: &str, name: &str, error: &AuthorError) -> ErrorEnvelope {
    let reason = error.to_string();
    let code = ErrorCode::parse(error.code()).unwrap_or(ErrorCode::InternalUnexpected);
    let findings = error
        .findings()
        .iter()
        .map(finding_value)
        .collect::<Vec<_>>();
    ErrorEnvelope::new(
        code,
        format!("`{capability}` for `{name}` was refused: {reason}"),
        json!({
            "capability": capability,
            "name": name,
            "reason": reason,
            "class": error.class(),
            "findings": findings,
        }),
        "",
    )
}

/// One static finding, as a model reads it.
fn finding_value(finding: &Finding) -> Value {
    json!({
        "path": finding.path().display().to_string(),
        "line": finding.line(),
        "rule": finding.rule().as_str(),
        "message": finding.message(),
    })
}

/// `path` relative to the workspace root when it is under it.
///
/// The authoring library reports the paths it wrote; a model reads them better
/// relative to the workspace it is working in than as an absolute host path.
fn workspace_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// The caller's own permissions, derived from the concrete resources the
/// worker will be granted.
///
/// A probe on the workspace root is not an answer: a policy that allows
/// `fs.read` on the root and denies one file would be read as "the whole root".
/// Every declared path is therefore asked of [`Workspace::authorize`], and a
/// directory whose caller has denials inside it is walked so the denied entries
/// are left out. A tree too large to walk is refused rather than widened.
///
/// Network and subprocess are booleans in `SKILL.toml`, with no origin, port or
/// program to name. They are granted only when the caller's rules allow every
/// action in the class with no ask or deny rule; a partial class is narrowed to
/// nothing and named in the intersection's narrowings, never expanded to every
/// socket or every binary.
///
/// # Errors
///
/// [`CallerError`] when a declared directory cannot be read or is larger than
/// the walk budget. The caller then refuses the worker call instead of starting
/// one whose grants are wider than the policy.
fn caller_permissions(
    workspace: &Workspace,
    declared: &PermissionSet,
) -> Result<PermissionSet, CallerError> {
    // A skill's `network` and `subprocess` are booleans, but a policy grants
    // each class through several actions. `net.http` alone is not a socket and
    // `proc.exec` alone is not a spawn: granting the bool on one action opens
    // every TCP/UDP socket or every binary directory. The bool is therefore
    // true only when every action in the class is allow-any with no ask or
    // deny; a partial class grants neither, and `intersect` names the class.
    let mut caller = session_capabilities(workspace);
    for grant in declared.filesystem() {
        for path in concrete_grants(workspace, grant.path(), grant.access())? {
            caller = match grant.access() {
                WorkerAccess::Read => caller.read(path),
                WorkerAccess::Write => caller.write(path),
            };
        }
    }
    Ok(caller)
}

/// The session's capabilities, as the MCP layer asks them.
///
/// [`Skill::effective_mcp`](automata_skills::Skill::effective_mcp) needs the same
/// two booleans the worker intersection needs, and no filesystem grant: a
/// declared server asks about `subprocess` or `network` only. This is the base
/// [`caller_permissions`] extends with the declared paths, so one policy read
/// feeds both halves of a skill and the two answers cannot disagree about a
/// class.
fn session_capabilities(workspace: &Workspace) -> PermissionSet {
    PermissionSet::empty()
        .with_network(caller_allows_every(
            workspace,
            &[Action::NetHttp, Action::NetRaw],
        ))
        .with_subprocess(caller_allows_every(
            workspace,
            &[Action::ProcExec, Action::ProcSpawn],
        ))
}

/// Whether the caller's rules allow every action in a class and deny none.
///
/// A class boolean is only a concrete grant when the whole class is allowed:
/// `network` covers `net.http` and `net.raw`, and `subprocess` covers
/// `proc.exec` and `proc.spawn`. If any of those actions has an ask or deny
/// rule, or lacks an allow-any rule, the class is narrower than "everything".
fn caller_allows_every(workspace: &Workspace, actions: &[Action]) -> bool {
    actions
        .iter()
        .all(|action| caller_allows_action(workspace, *action))
}

/// Whether the caller's rules allow every resource of one action and deny none.
///
/// This is the only reading under which a boolean declaration names a concrete
/// grant: if any deny rule exists for the action, or no allow-any rule does, the
/// action is narrower than "everything" and the worker gets nothing rather than
/// a widening.
fn caller_allows_action(workspace: &Workspace, action: Action) -> bool {
    let mut allows_any = false;
    for policy in workspace.broker().policies() {
        for rule in policy.rules() {
            if rule.action() != action {
                continue;
            }
            match rule.decision() {
                // An ask is not an allow: with no client it settles to a denial,
                // so treating it as authority here would widen the caller.
                Decision::Ask | Decision::Deny => return false,
                Decision::Allow if rule.pattern().shape() == Shape::Any => allows_any = true,
                Decision::Allow => {}
            }
        }
    }
    allows_any
}

/// The concrete grants a caller holds for one declared path.
fn concrete_grants(
    workspace: &Workspace,
    declared: &Path,
    access: WorkerAccess,
) -> Result<Vec<PathBuf>, CallerError> {
    let root = workspace
        .root()
        .canonicalize()
        .map_err(|error| CallerError::Walk {
            path: workspace.root().to_path_buf(),
            reason: error.to_string(),
        })?;
    let Ok(path) = declared.canonicalize() else {
        // A path that does not exist has no caller resource to ask about; the
        // profile refuses it at grant time if it was a declared write target.
        return Ok(Vec::new());
    };
    if !path.starts_with(&root) {
        return Ok(Vec::new());
    }
    let action = match access {
        WorkerAccess::Read => Action::FsRead,
        WorkerAccess::Write => Action::FsWrite,
    };
    if !authorized(workspace, action, &root, &path) {
        return Ok(Vec::new());
    }
    if !path.is_dir() {
        return Ok(vec![path]);
    }
    if caller_allows_action(workspace, action) {
        return Ok(vec![path]);
    }
    let mut budget = 0usize;
    Ok(walk(workspace, &root, &path, action, &mut budget, 0)?.grants)
}

/// One directory's concrete result: either the whole directory, or the allowed
/// entries when a denial somewhere below it means it cannot be granted whole.
struct Concrete {
    grants: Vec<PathBuf>,
    whole: bool,
}

/// Walk one directory without following a symlink, asking the broker per entry.
fn walk(
    workspace: &Workspace,
    root: &Path,
    directory: &Path,
    action: Action,
    budget: &mut usize,
    depth: usize,
) -> Result<Concrete, CallerError> {
    if depth > MAX_WALK_DEPTH {
        return Err(CallerError::TooDeep {
            path: directory.to_path_buf(),
            limit: MAX_WALK_DEPTH,
        });
    }
    let entries = fs::read_dir(directory).map_err(|error| CallerError::Walk {
        path: directory.to_path_buf(),
        reason: error.to_string(),
    })?;
    let mut whole = true;
    let mut grants = Vec::new();
    for entry in entries {
        *budget += 1;
        if *budget > MAX_CONCRETE_ENTRIES {
            return Err(CallerError::TooMany {
                path: directory.to_path_buf(),
                limit: MAX_CONCRETE_ENTRIES,
            });
        }
        let entry = entry.map_err(|error| CallerError::Walk {
            path: directory.to_path_buf(),
            reason: error.to_string(),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| CallerError::Walk {
            path: path.clone(),
            reason: error.to_string(),
        })?;
        if file_type.is_symlink() {
            // A link to a file is granted as the file it reaches. A link to a
            // directory is not followed: a denial inside it would be invisible
            // here, so the directory is left out and the parent is not whole.
            let Ok(target) = path.canonicalize() else {
                whole = false;
                continue;
            };
            if target.starts_with(root)
                && target.is_file()
                && authorized(workspace, action, root, &target)
            {
                grants.push(target);
            } else {
                whole = false;
            }
            continue;
        }
        let canonical = path.canonicalize().map_err(|error| CallerError::Walk {
            path: path.clone(),
            reason: error.to_string(),
        })?;
        if !canonical.starts_with(root) || !authorized(workspace, action, root, &canonical) {
            whole = false;
            continue;
        }
        if file_type.is_dir() {
            let sub = walk(workspace, root, &canonical, action, budget, depth + 1)?;
            if sub.whole {
                grants.push(canonical);
            } else {
                whole = false;
                grants.extend(sub.grants);
            }
        } else if file_type.is_file() {
            grants.push(canonical);
        } else {
            // A fifo, socket or device is not a path the sandbox grants.
            whole = false;
        }
    }
    if whole {
        Ok(Concrete {
            grants: vec![directory.to_path_buf()],
            whole: true,
        })
    } else {
        Ok(Concrete {
            grants,
            whole: false,
        })
    }
}

/// Ask the workspace's own authorization path about one concrete resource.
fn authorized(workspace: &Workspace, action: Action, root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let spec = if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        relative.to_string_lossy().into_owned()
    };
    workspace.authorize(action, &spec).is_ok()
}

/// The most entries one declared directory may cost before the host refuses.
const MAX_CONCRETE_ENTRIES: usize = 10_000;

/// The deepest directory tree the caller walk enters before it refuses.
///
/// The walk is recursive so that a partly denied tree can be described by its
/// allowed entries. A depth bound keeps a hostile deep tree from exhausting the
/// host stack; a tree deeper than this is refused rather than widened.
const MAX_WALK_DEPTH: usize = 64;

/// Why the caller's concrete permissions could not be derived.
#[derive(Debug)]
enum CallerError {
    /// A declared directory could not be read.
    Walk {
        /// The directory.
        path: PathBuf,
        /// The operating system's reason.
        reason: String,
    },
    /// A declared directory has more entries than the walk budget.
    TooMany {
        /// The directory.
        path: PathBuf,
        /// The budget.
        limit: usize,
    },
    /// A declared tree is deeper than the walk may recurse.
    TooDeep {
        /// The directory at the limit.
        path: PathBuf,
        /// The depth limit.
        limit: usize,
    },
}

impl fmt::Display for CallerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Walk { path, reason } => {
                write!(f, "{} could not be read: {reason}", path.display())
            }
            Self::TooMany { path, limit } => write!(
                f,
                "{} has more than {limit} entries, too many to subtract the caller's denials",
                path.display()
            ),
            Self::TooDeep { path, limit } => write!(
                f,
                "{} is deeper than {limit} directories, too deep to subtract the caller's denials",
                path.display()
            ),
        }
    }
}

impl std::error::Error for CallerError {}

/// One resolved worker call.
struct WorkerCall<'a> {
    workspace: &'a Workspace,
    view: &'a SkillView,
    entry: &'a ToolEntry,
    skill: &'a str,
    tool: &'a str,
    arguments: &'a Value,
    effective: &'a worker::EffectivePermissions,
    caller: &'a PermissionSet,
    host: &'a SkillHost,
    context: &'a CallContext,
}

/// Start one worker, write the request, read the answer, and end the group.
fn run_worker(call: &WorkerCall) -> Result<Value, ErrorEnvelope> {
    if call.context.cancelled() {
        return Err(cancelled(call));
    }
    ensure_subset(call)?;
    let Some(job) = call.context.job() else {
        return Err(ErrorEnvelope::new(
            ErrorCode::ToolFailed,
            "`skill.call` is only a job; a foreground call has no worker to own".to_owned(),
            json!({"skill": call.skill}),
            "",
        ));
    };
    let control = WorkerJob::new();
    job.attach_backend(control.clone());
    let Some(temp) = &call.host.temp else {
        return Err(ErrorEnvelope::new(
            ErrorCode::ToolFailed,
            "the worker has no private scratch root; a non-pure skill needs one".to_owned(),
            json!({"skill": call.skill, "reason": "no private scratch root"}),
            "",
        ));
    };
    let scratch = Scratch::new(temp).map_err(|error| {
        ErrorEnvelope::new(
            ErrorCode::ToolFailed,
            format!("the worker's scratch directory: {error}"),
            json!({"skill": call.skill}),
            "",
        )
    })?;
    let stderr = scratch.path().join("worker.stderr");
    let prepared = prepare_worker(call, scratch.path(), &stderr).map_err(|error| {
        ErrorEnvelope::new(
            ErrorCode::ToolFailed,
            format!("`{}` cannot start a worker: {error}", call.skill),
            json!({"skill": call.skill, "tool": call.tool, "reason": error}),
            "",
        )
    })?;
    let mut spawned = process::spawn(&prepared).map_err(|error| {
        ErrorEnvelope::new(
            ErrorCode::ToolFailed,
            format!(
                "the skill worker for `{}` could not start: {error}",
                call.skill
            ),
            json!({"skill": call.skill, "tool": call.tool, "stderr": stderr_value(&stderr)}),
            "",
        )
    })?;
    control.register(spawned.pgid);
    if control.cancelled() {
        reap(&mut spawned.child, spawned.pgid);
        return Err(cancelled(call));
    }
    let request = json!({
        "skill": call.skill,
        "tool": call.tool,
        "module": call.entry.module,
        "attribute": call.entry.attribute,
        "arguments": call.arguments,
    });
    let mut stdin = spawned.stdin;
    if let Err(error) = write_request(&mut stdin, &request) {
        drop(stdin);
        reap(&mut spawned.child, spawned.pgid);
        return Err(worker_error(
            call,
            &format!("the worker's stdin could not be written: {error}"),
            &stderr,
            &json!({"stage": "request"}),
        ));
    }
    drop(stdin);
    let stdout = spawned.stdout;
    let outcome = await_answer(call, stdout, &stderr);
    let pgid = spawned.pgid;
    let reaped = finish(&mut spawned.child, pgid);
    if control.cancelled() {
        return Err(cancelled(call));
    }
    match (outcome, reaped) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(worker_error(
            call,
            &format!("the worker exited but could not be reaped: {error}"),
            &stderr,
            &json!({"stage": "reap"}),
        )),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(reap)) => {
            report_reap(pgid, &reap);
            Err(error)
        }
    }
}

/// Refuse before spawning if the effective grant is not one the caller holds.
///
/// This repeats the check `worker_profile` makes, before a scratch directory or
/// a process exists: a mismatch here is a host bug, and a host bug must not
/// leave a process group to reap.
fn ensure_subset(call: &WorkerCall) -> Result<(), ErrorEnvelope> {
    let subset = call
        .effective
        .granted()
        .is_subset_of(call.caller)
        .map_err(|error| {
            ErrorEnvelope::new(
                ErrorCode::PermissionDenied,
                format!("the worker's permissions could not be compared: {error}"),
                json!({"skill": call.skill, "reason": error.to_string()}),
                "",
            )
        })?;
    if subset {
        return Ok(());
    }
    Err(ErrorEnvelope::new(
        ErrorCode::PermissionDenied,
        format!(
            "`{}` would hold a grant its caller does not; the worker was not started",
            call.skill
        ),
        json!({"skill": call.skill}),
        "",
    ))
}

/// Write the one request line and close the worker's stdin.
fn write_request(stdin: &mut std::process::ChildStdin, request: &Value) -> std::io::Result<()> {
    writeln!(stdin, "{request}")?;
    stdin.flush()
}

/// Read the one answer line, bounded by the cell's deadline.
fn await_answer(
    call: &WorkerCall,
    stdout: std::process::ChildStdout,
    stderr: &Path,
) -> Result<Value, ErrorEnvelope> {
    let (sender, receiver) = mpsc::channel();
    let _reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let result = reader.read_line(&mut line);
        let _ = sender.send((result, line));
    });
    let arrival = receiver.recv_timeout(call.context.deadline().remaining());
    match arrival {
        Ok((Ok(0), _)) => Err(worker_error(
            call,
            "the worker exited without an answer",
            stderr,
            &json!({"stage": "exit"}),
        )),
        Ok((Ok(_), line)) => parse_reply(call, &line),
        Ok((Err(error), _)) => Err(worker_error(
            call,
            &format!("the worker's stdout could not be read: {error}"),
            stderr,
            &json!({"stage": "answer"}),
        )),
        Err(RecvTimeoutError::Timeout) => Err(ErrorEnvelope::new(
            ErrorCode::KernelTimeout,
            format!(
                "the skill worker for `{}` did not answer before the cell's deadline",
                call.skill
            ),
            json!({"skill": call.skill, "tool": call.tool}),
            "",
        )),
        Err(RecvTimeoutError::Disconnected) => Err(worker_error(
            call,
            "the worker's answer channel closed",
            stderr,
            &json!({"stage": "answer"}),
        )),
    }
}

/// Build the sandbox profile and spawn spec for one worker.
fn prepare_worker(call: &WorkerCall, scratch: &Path, stderr: &Path) -> Result<SpawnSpec, String> {
    let layout = worker_layout(call, scratch)?;
    let profile = worker_profile(&layout, call.effective.granted(), call.caller)?;
    worker_spec(call, &layout, &profile, stderr)
}

/// The paths one worker is built from, all resolved and checked against the
/// workspace.
struct WorkerLayout {
    interpreter: PathBuf,
    runtime: Option<PathBuf>,
    skill: PathBuf,
    overlay: Option<PathBuf>,
    scratch: PathBuf,
}

/// Resolve and check every path a worker profile needs.
fn worker_layout(call: &WorkerCall, scratch: &Path) -> Result<WorkerLayout, String> {
    let scratch = scratch
        .canonicalize()
        .map_err(|error| format!("the worker scratch root: {error}"))?;
    let interpreter = resolve_program(&call.host.python)?;
    let workspace = call
        .workspace
        .root()
        .canonicalize()
        .map_err(|error| format!("the workspace root: {error}"))?;
    if interpreter.starts_with(&workspace) {
        return Err(format!(
            "the interpreter {} is inside the workspace {}; a cell holds the workspace \
             read-write, so it is not a program a worker may run",
            interpreter.display(),
            workspace.display()
        ));
    }
    let runtime = match &call.host.runtime {
        Some(runtime) => {
            let runtime = runtime
                .canonicalize()
                .map_err(|error| format!("AUTOMATA_PYTHON_PATH: {error}"))?;
            if runtime.starts_with(&workspace) {
                return Err(format!(
                    "the runtime {} is inside the workspace {}; a cell holds the workspace \
                     read-write, so it is not a runtime a worker may import",
                    runtime.display(),
                    workspace.display()
                ));
            }
            Some(runtime)
        }
        None => None,
    };
    // The skill directory is inside the workspace for a project skill, and a
    // cell holds the workspace read-write. Pinning a private copy first means a
    // cell cannot rewrite the module between the purity scan and the import;
    // the profile grants the copy, never the path the cell can write.
    let source = call
        .view
        .directory
        .canonicalize()
        .map_err(|error| format!("the skill directory: {error}"))?;
    let pinned = scratch.join("skill");
    let skill = pin_skill(&source, &pinned)
        .map_err(|error| format!("the skill directory {}: {error}", source.display()))?;
    if skill.starts_with(&workspace) {
        return Err(format!(
            "the pinned skill directory {} is inside the workspace {}; a cell holds the \
             workspace read-write, so it is not a private root",
            skill.display(),
            workspace.display()
        ));
    }
    let overlay = call
        .view
        .overlay
        .as_ref()
        .map(|path| path.canonicalize())
        .transpose()
        .map_err(|error| format!("the skill overlay: {error}"))?;
    if let Some(overlay) = &overlay
        && overlay.starts_with(&workspace)
    {
        return Err(format!(
            "the skill overlay {} is inside the workspace {}; a cell holds the workspace \
             read-write, so an overlay a cell can rewrite is not a private root",
            overlay.display(),
            workspace.display()
        ));
    }
    Ok(WorkerLayout {
        interpreter,
        runtime,
        skill,
        overlay,
        scratch,
    })
}

/// Copy a skill directory into the worker's scratch root.
///
/// The source is read once, before the sandbox starts. Bytecode caches are
/// skipped because they are derived and may name the original path.
fn pin_skill(source: &Path, destination: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(destination)?;
    copy_skill_tree(source, destination, source)?;
    destination.canonicalize()
}

/// Copy one skill tree, refusing a symlink that leaves the tree.
fn copy_skill_tree(source: &Path, destination: &Path, root: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name == "__pycache__" || name_text.ends_with(".pyc") || name_text.ends_with(".pyo") {
            continue;
        }
        let file_type = entry.file_type()?;
        let target = destination.join(&name);
        if file_type.is_symlink() {
            let resolved = entry.path().canonicalize()?;
            if !resolved.starts_with(root) || !resolved.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "the skill symlink {} does not point at a file inside the skill",
                        entry.path().display()
                    ),
                ));
            }
            fs::copy(&resolved, &target)?;
        } else if file_type.is_dir() {
            fs::create_dir_all(&target)?;
            copy_skill_tree(&entry.path(), &target, root)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Build the profile: the host's own code paths plus the declared grants the
/// caller actually holds.
fn worker_profile(
    layout: &WorkerLayout,
    granted: &PermissionSet,
    caller: &PermissionSet,
) -> Result<Profile, String> {
    let subset = granted
        .is_subset_of(caller)
        .map_err(|error| format!("the effective permissions: {error}"))?;
    if !subset {
        let offending = granted
            .filesystem()
            .iter()
            .find(|grant| !caller.covers_grant(grant))
            .map_or_else(|| "the effective set".to_owned(), ToString::to_string);
        return Err(format!(
            "the effective grant {offending} is not one the caller holds; the worker was not started"
        ));
    }
    let mut profile = Profile::new("skill-worker", &layout.skill)
        .map_err(|error| format!("the worker profile: {error}"))?;
    profile = profile
        .grant(&layout.skill, SandboxAccess::Read)
        .map_err(|error| format!("the skill directory: {error}"))?;
    // The worker's own root, read-write. This is a host baseline, not a skill
    // grant: it is outside the workspace, the cell that called the worker cannot
    // reach it, and it is removed when the call ends. A worker that could not
    // write here would have nowhere to put a file its caller asked for; the
    // declared grants below only ever narrow what the caller's policy allows.
    profile = profile
        .grant(&layout.scratch, SandboxAccess::ReadWrite)
        .map_err(|error| format!("the worker scratch root: {error}"))?;
    if let Some(overlay) = &layout.overlay {
        profile = profile
            .grant(overlay, SandboxAccess::Read)
            .map_err(|error| format!("the skill overlay: {error}"))?;
    }
    if let Some(runtime) = &layout.runtime {
        profile = profile
            .grant(runtime, SandboxAccess::Read)
            .map_err(|error| format!("the runtime: {error}"))?;
    }
    // Only the interpreter file itself is executable. `subprocess = false` is
    // then a real narrowing: the worker can run the interpreter the host chose
    // and no other program on the machine.
    profile = profile
        .grant(&layout.interpreter, SandboxAccess::ReadExecute)
        .map_err(|error| format!("the interpreter: {error}"))?;
    // Host baseline, not a skill grant: every worker needs CPython's stdlib
    // and the dynamic loader to start, whether or not the skill declared
    // anything. These paths are not counted against, and not widened by, the
    // caller's permissions; `subprocess` below is what adds executable dirs.
    for path in ["/usr", "/etc"] {
        profile = profile
            .grant_if_present(path, SandboxAccess::Read)
            .map_err(|error| format!("the system directory {path}: {error}"))?;
    }
    for path in ["/usr/lib", "/usr/lib64", "/lib64", "/lib"] {
        profile = profile
            .grant_if_present(path, SandboxAccess::ReadExecute)
            .map_err(|error| format!("the system directory {path}: {error}"))?;
    }
    for path in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        profile = profile
            .grant_if_present(path, SandboxAccess::ReadWrite)
            .map_err(|error| format!("the device {path}: {error}"))?;
    }
    if granted.subprocess() {
        for path in ["/usr/bin", "/usr/sbin", "/usr/local", "/bin", "/sbin"] {
            profile = profile
                .grant_if_present(path, SandboxAccess::ReadExecute)
                .map_err(|error| format!("the executable directory {path}: {error}"))?;
        }
    }
    for grant in granted.filesystem() {
        let access = match grant.access() {
            WorkerAccess::Read => SandboxAccess::Read,
            WorkerAccess::Write => SandboxAccess::ReadWrite,
        };
        profile = profile
            .grant(grant.path(), access)
            .map_err(|error| format!("the declared grant {}: {error}", grant.path().display()))?;
    }
    let network = if granted.network() {
        NetworkMode::On
    } else {
        NetworkMode::Off
    };
    profile = profile.network(network);
    profile
        .validate()
        .map_err(|error| format!("the worker profile: {error}"))?;
    Ok(profile)
}

/// Build the spawn spec: the interpreter, the private import path, and the
/// launcher in front.
fn worker_spec(
    call: &WorkerCall,
    layout: &WorkerLayout,
    profile: &Profile,
    stderr: &Path,
) -> Result<SpawnSpec, String> {
    let launcher = match &call.host.launcher {
        Some(launcher) => launcher.clone(),
        None => automata_sandbox::launcher::path()?,
    };
    let mut pythonpath = Vec::new();
    if let Some(runtime) = &layout.runtime {
        pythonpath.push(runtime.clone());
    }
    pythonpath.push(layout.skill.clone());
    if let Some(overlay) = &layout.overlay {
        pythonpath.push(overlay.clone());
    }
    let pythonpath = std::env::join_paths(&pythonpath)
        .map_err(|error| format!("the worker PYTHONPATH: {error}"))?;
    Ok(SpawnSpec::new(&layout.interpreter)
        .arg("-P")
        .arg("-m")
        .arg("automata_runtime.skills.worker")
        .cwd(&layout.skill)
        .stderr_log(stderr)
        .env_var("PYTHONPATH", pythonpath)
        .env_var("PYTHONSAFEPATH", "1")
        .env_var("PYTHONDONTWRITEBYTECODE", "1")
        .env_var("AUTOMATA_SKILL_ROOT", layout.skill.as_os_str().to_owned())
        .launcher(Launcher {
            program: launcher,
            args: profile.launcher_args(),
        }))
}

fn check_repl_tool_trust(workspace: &Workspace) -> Result<(), RunError> {
    let catalog = automata_repl_tools::Catalog::load(
        &automata_repl_tools::Discovery::for_workspace(workspace.root()),
    );
    for error in catalog.rejected() {
        eprintln!("automata run: repl-tool refused: {error}");
    }
    let Some(trust_path) = automata_config::default_trust_path() else {
        return Ok(());
    };
    let gate = automata_config::TrustGate::new(workspace.root(), &trust_path)
        .map_err(|error| RunError::Capability(format!("the trust record: {error}")))?;
    for package in catalog.list() {
        // Bundled packages ship with the harness itself, so they have the
        // harness's provenance; project and user packages still pass the gate.
        if package.source().scope() == automata_repl_tools::Scope::Bundled {
            continue;
        }
        let bytes = std::fs::read_to_string(package.path())
            .unwrap_or_default()
            .into_bytes();
        let artifact = gate
            .artifact_for_file(
                automata_config::ArtifactKind::ReplTool,
                package.name(),
                package.path(),
                &bytes,
            )
            .map_err(|error| {
                RunError::Capability(format!(
                    "REPL-Tool {} trust artifact: {error}",
                    package.name()
                ))
            })?;
        if let Err(refusal) = gate.refuse(&artifact) {
            return Err(RunError::Capability(format!(
                "REPL-Tool {} is not trusted: {refusal}",
                package.name()
            )));
        }
    }
    Ok(())
}

/// Attach every declared stdio REPL-MCP server to the headless `ai.mcp` surface.
///
/// The config is already validated by `automata-repl-mcp`. Each stdio child is
/// started under `automata-sandbox-exec` with the workspace readable and the
/// system runtime read-executable; HTTP endpoints are reported as unmounted
/// rather than silently dropped.
fn mcp_lifecycle(workspace: &Workspace, server: &str, transport: &str, event: &str, detail: &str) {
    let dir = workspace.root().join(".automata").join("mcp");
    let _ = std::fs::create_dir_all(&dir);
    let line = format!(
        "{{\"server\":\"{}\",\"transport\":\"{}\",\"event\":\"{}\",\"detail\":\"{}\"}}\n",
        server.replace('"', ""),
        transport,
        event,
        detail.replace('"', " ").replace('\n', " ")
    );
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("lifecycle.log"))
        .and_then(|mut file| std::io::Write::write_all(&mut file, line.as_bytes()));
}

fn mount_repl_mcp(
    mcp: &automata_tools::mcp::Mcp,
    workspace: &Workspace,
    catalog: &automata_repl_mcp::Config,
) -> Result<(), RunError> {
    for error in catalog.rejected() {
        eprintln!("automata run: repl-mcp declaration refused: {error}");
        mcp_lifecycle(workspace, "config", "config", "refused", &error.to_string());
    }
    let launcher_path = automata_sandbox::launcher::path()
        .map_err(|error| RunError::Capability(format!("the MCP sandbox launcher: {error}")))?;
    let launcher = automata_mcp::Launcher::at(launcher_path)
        .map_err(|error| RunError::Capability(format!("the MCP sandbox launcher: {error}")))?;
    let managed = automata_config::managed_policy_for_root(workspace.root())
        .map_err(|error| RunError::Capability(format!("managed policy: {error}")))?;
    for server in catalog.list() {
        if !managed.allows_mcp_server(server.name()) {
            continue;
        }
        match server.transport() {
            automata_repl_mcp::Transport::Stdio => {
                let command = server.command().ok_or_else(|| {
                    RunError::Capability(format!(
                        "repl-mcp server `{}` has no command",
                        server.name()
                    ))
                })?;
                let program = resolve_mcp_program(workspace.root(), command).map_err(|error| {
                    RunError::Capability(format!("repl-mcp server `{}`: {error}", server.name()))
                })?;
                let mut profile = automata_sandbox::Profile::new("mcp-server", workspace.root())
                    .map_err(|error| RunError::Capability(format!("the MCP profile: {error}")))?;
                for path in ["/usr", "/etc"] {
                    profile = profile
                        .grant_if_present(path, automata_sandbox::Access::Read)
                        .map_err(|error| {
                            RunError::Capability(format!("the MCP profile: {error}"))
                        })?;
                }
                for path in [
                    "/usr/bin",
                    "/usr/sbin",
                    "/usr/local",
                    "/bin",
                    "/sbin",
                    "/usr/lib",
                    "/usr/lib64",
                    "/lib64",
                    "/lib",
                ] {
                    profile = profile
                        .grant_if_present(path, automata_sandbox::Access::ReadExecute)
                        .map_err(|error| {
                            RunError::Capability(format!("the MCP profile: {error}"))
                        })?;
                }
                for path in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
                    profile = profile
                        .grant_if_present(path, automata_sandbox::Access::ReadWrite)
                        .map_err(|error| {
                            RunError::Capability(format!("the MCP profile: {error}"))
                        })?;
                }
                profile = profile
                    .grant(workspace.root(), automata_sandbox::Access::Read)
                    .map_err(|error| RunError::Capability(format!("the MCP profile: {error}")))?;
                if let Some(parent) = program.parent() {
                    profile = profile
                        .grant(parent, automata_sandbox::Access::Read)
                        .map_err(|error| {
                            RunError::Capability(format!("the MCP profile: {error}"))
                        })?;
                }
                profile = profile
                    .grant(&program, automata_sandbox::Access::ReadExecute)
                    .map_err(|error| RunError::Capability(format!("the MCP profile: {error}")))?;
                let log_dir = workspace.root().join(".automata").join("mcp");
                std::fs::create_dir_all(&log_dir).map_err(|error| {
                    RunError::Capability(format!("the MCP log directory: {error}"))
                })?;
                profile = profile
                    .grant(&log_dir, automata_sandbox::Access::ReadWrite)
                    .map_err(|error| RunError::Capability(format!("the MCP profile: {error}")))?;
                profile
                    .validate()
                    .map_err(|error| RunError::Capability(format!("the MCP profile: {error}")))?;
                let stderr = log_dir.join(format!("{}.stderr.log", server.name()));
                let args: Vec<std::ffi::OsString> =
                    server.args().iter().map(std::ffi::OsString::from).collect();
                let env_names: Vec<&str> = server.env().iter().map(String::as_str).collect();
                let plan = automata_mcp::Plan::stdio(
                    server.name(),
                    &launcher,
                    profile.launcher_args(),
                    program.as_os_str().to_owned(),
                )
                .and_then(|plan| plan.with_args(args))
                .and_then(|plan| plan.with_env(&env_names))
                .and_then(|plan| plan.with_stderr(&stderr))
                .and_then(|plan| plan.with_cwd(workspace.root()))
                .map_err(|error| {
                    RunError::Capability(format!("repl-mcp server `{}`: {error}", server.name()))
                })?;
                let transport = plan.transport(None, None).map_err(|error| {
                    RunError::Capability(format!("repl-mcp server `{}`: {error}", server.name()))
                })?;
                mcp.attach(automata_tools::mcp::Route::Stdio { stderr }, transport)
                    .map_err(|error| {
                        mcp_lifecycle(
                            workspace,
                            server.name(),
                            "stdio",
                            "failed",
                            &error.to_string(),
                        );
                        RunError::Capability(format!(
                            "repl-mcp server `{}`: {error}",
                            server.name()
                        ))
                    })?;
                mcp_lifecycle(workspace, server.name(), "stdio", "mounted", "");
            }
            automata_repl_mcp::Transport::Http => {
                let url = server.url().ok_or_else(|| {
                    RunError::Capability(format!("repl-mcp server `{}` has no url", server.name()))
                })?;
                let target = automata_net::Target::parse(url).map_err(|error| {
                    RunError::Capability(format!("repl-mcp server `{}`: {error}", server.name()))
                })?;
                let rule = automata_net::AllowRule::host(target.host())
                    .map_err(|error| {
                        RunError::Capability(format!(
                            "repl-mcp server `{}`: {error}",
                            server.name()
                        ))
                    })?
                    .port(target.port());
                let mut policy = automata_net::Policy::deny_all()
                    .allow_method(automata_net::Method::Post)
                    .allow(rule);
                if target.scheme() == "http" {
                    policy = policy.allow_http();
                }
                let mode = if workspace
                    .broker()
                    .decide(
                        &automata_permissions::Request::parse(
                            "net.http",
                            &format!(
                                "{}://{}:{}{}",
                                target.scheme(),
                                target.host(),
                                target.port(),
                                target.path()
                            ),
                            workspace.root(),
                        )
                        .map_err(|error| {
                            RunError::Capability(format!(
                                "repl-mcp server `{}`: {error}",
                                server.name()
                            ))
                        })?,
                        0,
                        &automata_permissions::Consumed::none(),
                    )
                    .decision()
                    == automata_permissions::Decision::Allow
                {
                    automata_net::NetworkMode::On
                } else {
                    automata_net::NetworkMode::Off
                };
                let artifacts = workspace
                    .root()
                    .join(".automata")
                    .join("mcp")
                    .join("http")
                    .join(server.name());
                let mut client =
                    automata_net::Client::new(policy, mode, &artifacts).map_err(|error| {
                        RunError::Capability(format!(
                            "repl-mcp server `{}`: {error}",
                            server.name()
                        ))
                    })?;
                if target.host() == "127.0.0.1" || target.host() == "localhost" {
                    client = client.with_ip_policy(automata_net::IpPolicy::with_loopback());
                }
                let mut plan = automata_mcp::Plan::http(server.name(), url).map_err(|error| {
                    RunError::Capability(format!("repl-mcp server `{}`: {error}", server.name()))
                })?;
                if let Some(key) = server.credential() {
                    plan = plan
                        .with_credential(automata_mcp::Credential::new(key))
                        .map_err(|error| {
                            RunError::Capability(format!(
                                "repl-mcp server `{}`: {error}",
                                server.name()
                            ))
                        })?;
                }
                let broker = Box::new(automata_mcp::SecretStore::new(
                    automata_secrets::Broker::new(),
                ));
                let transport = plan
                    .transport(Some(Box::new(client)), Some(broker))
                    .map_err(|error| {
                        RunError::Capability(format!(
                            "repl-mcp server `{}`: {error}",
                            server.name()
                        ))
                    })?;
                mcp.attach(automata_tools::mcp::Route::Http, transport)
                    .map_err(|error| {
                        mcp_lifecycle(
                            workspace,
                            server.name(),
                            "http",
                            "failed",
                            &error.to_string(),
                        );
                        RunError::Capability(format!(
                            "repl-mcp server `{}`: {error}",
                            server.name()
                        ))
                    })?;
                mcp_lifecycle(workspace, server.name(), "http", "mounted", "");
            }
        }
    }
    Ok(())
}

/// Resolve a configured MCP stdio command against the workspace and the host PATH.
fn resolve_mcp_program(workspace_root: &Path, command: &str) -> Result<PathBuf, String> {
    let written = Path::new(command);
    let candidate = if written.is_absolute() {
        written.to_path_buf()
    } else if written.components().count() > 1 {
        workspace_root.join(written)
    } else {
        let Some(path) = std::env::var_os("PATH") else {
            return Err(format!("`{command}` is a bare name and PATH is not set"));
        };
        std::env::split_paths(&path)
            .map(|directory| directory.join(command))
            .find(|probe| is_executable(probe))
            .ok_or_else(|| format!("`{command}` is not an executable on PATH"))?
    };
    if !is_executable(&candidate) {
        return Err(format!(
            "`{command}` is not an executable file at {}",
            candidate.display()
        ));
    }
    candidate
        .canonicalize()
        .map_err(|error| format!("`{command}` cannot be resolved: {error}"))
}

/// Resolve a program name to an executable path.
fn resolve_program(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() || program.components().count() > 1 {
        return program
            .canonicalize()
            .map_err(|error| format!("`{}` cannot be resolved: {error}", program.display()));
    }
    let Some(path) = std::env::var_os("PATH") else {
        return Err(format!(
            "`{}` is a bare name and PATH is not set",
            program.display()
        ));
    };
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(program);
        if is_executable(&candidate) {
            return candidate
                .canonicalize()
                .map_err(|error| format!("`{}` cannot be resolved: {error}", candidate.display()));
        }
    }
    Err(format!(
        "`{}` is not an executable on PATH",
        program.display()
    ))
}

/// Whether a path is an executable file.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// A unique scratch directory removed when the call ends.
struct Scratch {
    path: PathBuf,
}

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    fn new(base: &Path) -> std::io::Result<Self> {
        let sequence = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "automata-skill-worker-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            crate::output::err(&format!(
                "automata skill worker: scratch directory {} could not be removed: {error}\n",
                self.path.display()
            ));
        }
    }
}

/// The worker's process group, so a cancelled call reaches every child.
#[derive(Debug, Default)]
struct WorkerJob {
    state: Mutex<WorkerJobState>,
}

#[derive(Debug, Default)]
struct WorkerJobState {
    pgid: Option<u32>,
    cancelled: bool,
}

impl WorkerJob {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record the group id, and kill it at once if the cancel won the race.
    fn register(&self, pgid: u32) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pgid = Some(pgid);
        if state.cancelled {
            kill_worker_group(pgid);
        }
    }

    fn cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }
}

impl JobBackend for WorkerJob {
    fn cancel(&self) {
        let pgid = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.cancelled = true;
            state.pgid
        };
        if let Some(pgid) = pgid {
            kill_worker_group(pgid);
        }
    }

    fn describe(&self) -> String {
        "a skill worker process group".to_owned()
    }
}

/// Kill the group and reap it, so no worker outlives the call.
fn finish(child: &mut std::process::Child, pgid: u32) -> std::io::Result<()> {
    kill_worker_group(pgid);
    child.wait().map(|_| ())
}

/// Kill one worker group, reporting a failure that is not "already gone".
///
/// A group whose last process exited answers `ESRCH`; that is the state the
/// caller wanted, not a failure. Any other error means a process may outlive
/// the call and is printed rather than dropped.
fn kill_worker_group(pgid: u32) {
    if let Err(error) = process::kill_group(pgid) {
        if error.detail.contains("No such process") || error.detail.contains("ESRCH") {
            return;
        }
        crate::output::err(&format!(
            "automata skill worker: process group {pgid} could not be killed: {}\n",
            error.detail
        ));
    }
}

/// Reap one early-exit path, reporting a failure instead of dropping it.
fn reap(child: &mut std::process::Child, pgid: u32) {
    if let Err(error) = finish(child, pgid) {
        report_reap(pgid, &error);
    }
}

/// Make a failed reap visible on stderr rather than silently leaking a child.
fn report_reap(pgid: u32, error: &std::io::Error) {
    crate::output::err(&format!(
        "automata skill worker: process group {pgid} could not be reaped: {error}\n"
    ));
}

/// Parse the worker's one answer line.
fn parse_reply(call: &WorkerCall, line: &str) -> Result<Value, ErrorEnvelope> {
    let reply: Value = serde_json::from_str(line.trim()).map_err(|error| {
        worker_error(
            call,
            &format!("the worker's answer is not JSON: {error}"),
            Path::new(""),
            &json!({"stage": "answer", "line": line}),
        )
    })?;
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => reply.get("value").cloned().ok_or_else(|| {
            worker_error(
                call,
                "the worker answered `ok` without a value",
                Path::new(""),
                &json!({"stage": "answer"}),
            )
        }),
        Some(false) => {
            let error = reply.get("error").cloned().unwrap_or(Value::Null);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the tool refused");
            Err(ErrorEnvelope::new(
                ErrorCode::ToolFailed,
                format!("`{}.{}` failed: {message}", call.skill, call.tool),
                json!({
                    "skill": call.skill,
                    "tool": call.tool,
                    "worker": error,
                }),
                "",
            ))
        }
        None => Err(worker_error(
            call,
            "the worker's answer is not `ok: true` or `ok: false`",
            Path::new(""),
            &json!({"stage": "answer", "line": line}),
        )),
    }
}

/// The envelope for a worker that could not answer, with its stderr tail.
fn worker_error(call: &WorkerCall, message: &str, stderr: &Path, detail: &Value) -> ErrorEnvelope {
    ErrorEnvelope::new(
        ErrorCode::ToolFailed,
        format!("the skill worker for `{}` failed: {message}", call.skill),
        json!({
            "skill": call.skill,
            "tool": call.tool,
            "detail": detail,
            "stderr": stderr_value(stderr),
        }),
        "",
    )
}

/// The last few thousand characters of the worker's stderr, if there are any.
fn stderr_value(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return String::new();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let tail: String = text.chars().rev().take(4000).collect();
    tail.chars().rev().collect()
}

/// The refusal a cancelled worker call earns.
fn cancelled(call: &WorkerCall) -> ErrorEnvelope {
    ErrorEnvelope::new(
        ErrorCode::ToolCancelled,
        format!("the skill worker for `{}` was cancelled", call.skill),
        json!({"skill": call.skill, "tool": call.tool}),
        "",
    )
}

/// The refusal a call made after its deadline earns.
fn expired(capability: &str) -> ErrorEnvelope {
    ErrorEnvelope::new(
        ErrorCode::KernelTimeout,
        format!("`{capability}` was called after the cell's deadline"),
        json!({"capability": capability}),
        "",
    )
}

/// A required string argument, checked again after the schema.
fn string_argument<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, ErrorEnvelope> {
    arguments.get(name).and_then(Value::as_str).ok_or_else(|| {
        ErrorEnvelope::new(
            ErrorCode::ToolInvalidArgument,
            format!("`{name}` is required and must be a string"),
            json!({"parameter": name}),
            "",
        )
    })
}

/// A required object argument, checked again after the schema.
fn object_argument<'a>(arguments: &'a Value, name: &str) -> Result<&'a Value, ErrorEnvelope> {
    arguments
        .get(name)
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            ErrorEnvelope::new(
                ErrorCode::ToolInvalidArgument,
                format!("`{name}` is required and must be an object"),
                json!({"parameter": name}),
                "",
            )
        })
}

/// The declaration of one skill worker tool.
///
/// `R2.11` owns the worker process: a non-pure skill runs outside the cell, with
/// its declared permissions and its own lifecycle. This is the capability
/// declaration that worker installs, held beside the bridge the worker will
/// answer through so the deferral class has one home.
///
/// The class is `always`: a worker tool is a process boundary and the host
/// cannot answer it in the cell without being the worker. It is cancellable
/// because the host can end the worker's process group.
/// [`bridge_with_skills`] declares the schema and installs the handler in one
/// step, so a host cannot publish a capability it does not answer.
///
/// # Errors
///
/// [`SchemaError`] when the constant declaration is not a valid capability: a
/// name that is not `namespace.member`, or a parameter that is not a Python
/// identifier or is declared twice. The declaration is a constant, so a failure
/// is a bug in it.
pub fn worker_tool_schema() -> Result<CapabilitySchema, SchemaError> {
    Ok(CapabilitySchema::new(
        "skill.call",
        Determinism::Nondeterministic,
        "Call one tool in a skill worker process, or join the job that does.",
    )?
    .deferring(Deferral::Always)
    .cancellable(true)
    .described(
        "A skill worker runs outside the cell with the skill's declared permissions. \
         `skill` names the installed skill, `tool` names one identifier in its manifest, \
         and `arguments` is the object the tool receives. The result has `value`, the \
         tool's JSON value bounded like any capability result, and `narrowings`, every \
         declared permission the caller reduced or removed, each with `subject` and \
         `reason`. A refusal carries the same list in its details. The call is only a \
         job; `wait()` on the returned handle in a later cell.",
    )
    .parameter("skill", ValueKind::String, "The installed skill name.")?
    .parameter(
        "tool",
        ValueKind::String,
        "The tool identifier the manifest declares.",
    )?
    .parameter(
        "arguments",
        ValueKind::Object,
        "The keyword arguments the tool receives.",
    )?
    .returns(
        "dict",
        "`value` is the tool's value or an artifact when it is too large; `narrowings` names reduced or removed permissions.",
    ))
}

/// The declaration of one skill activation verb.
///
/// `skills.activate` and `skills.deactivate` are the two verbs the dynamic
/// `ai.skills` namespace reaches; there is no generated stub and no second
/// protocol. Both ask the broker's `skill.call` action for the skill name,
/// which `docs/permissions.md` already defines as "activating or calling a
/// skill", so a denied policy is the same typed refusal a call gets.
///
/// # Errors
///
/// [`SchemaError`] when the constant declaration is not a valid capability: a
/// name that is not `namespace.member`, or a parameter that is not a Python
/// identifier or is declared twice. The declaration is a constant, so a
/// failure is a bug in it.
pub fn activation_schema(verb: &str, activate: bool) -> Result<CapabilitySchema, SchemaError> {
    let (summary, described) = if activate {
        (
            "Activate one installed skill for the next turn.",
            "`skills.activate` adds an installed skill to the active set. The next request \
             carries its full `instructions` block and names its `references/` and `assets/` \
             paths; a path is read through `ai.fs` when the model asks for it, never inlined. \
             The verb asks the broker's `skill.call` action for the skill name, so a denied \
             policy is a typed refusal. It is reached through the existing dynamic `ai.skills` \
             namespace: there is no second protocol and no generated stub.",
        )
    } else {
        (
            "Deactivate one installed skill, freeing its instructions.",
            "`skills.deactivate` removes an installed skill from the active set. The next \
             request no longer carries its `instructions` block, so the tokens leave the \
             prompt. The verb asks the broker's `skill.call` action for the skill name, the \
             same way activation does, and reports `was_active` so a caller can tell an \
             already-free skill from one it freed.",
        )
    };
    Ok(CapabilitySchema::new(verb, Determinism::Nondeterministic, summary)?
        .described(described)
        .parameter("skill", ValueKind::String, "The installed skill name.")?
        .returns(
            "dict",
            "`skill` and `active`; `was_active` says whether a deactivation removed an active skill.",
        ))
}

/// The declaration for `skills.test`, the clean room's one verb.
///
/// It is nondeterministic for the same reason the room is: a test that reads a
/// clock or a temporary path answers differently on a second run, and the
/// declaration says so rather than claiming a determinism the harness cannot
/// prove.
pub fn skill_test_schema() -> Result<CapabilitySchema, SchemaError> {
    Ok(CapabilitySchema::new(
        "skills.test",
        Determinism::Nondeterministic,
        "Run one installed skill's tests and linters in the clean room, one event per result.",
    )?
    .described(
        "`skills.test` runs `name`'s tests in the clean room and records one `skill.test` \
             fact per test and per configured linter in the session's existing event log. A \
             failing test or linter reds the call with its typed refusal, and the results are \
             still recorded; a missing linter is `skipped` with the reason; a suite of zero \
             tests is refused rather than reported clean. The call is synchronous in the cell - \
             there is no poll loop and no background job. It asks the broker's `skill.call` \
             action for the skill name, the same row the authoring verbs ask.",
    )
    .parameter("name", ValueKind::String, "The installed skill to test.")?
    .returns(
        "dict",
        "`skill`, `clean` and `results`: one entry per test and per linter, each with \
             `suite`, `name`, `status`, `duration_ms` and the typed `refusal` when it did not \
             pass.",
    ))
}

/// The namespace names the bridge declares, as the skill installer's reserved
/// set.
///
/// A skill named `fs` would shadow the native namespace in the cell, so the
/// names this host declares are refused as skill names exactly as the daemon
/// refuses them. The set is read from the table rather than written out here:
/// a namespace added to the bridge after this crate was compiled is still
/// reserved.
pub fn reserved(bridge: &Bridge) -> ReservedNamespaces {
    let mut reserved = ReservedNamespaces::new();
    for schema in bridge.schemas() {
        reserved = reserved.with_native(schema.namespace().to_owned());
    }
    reserved
}

/// The determinism of the capabilities this host declares, for the module's
/// tests to read the table without a kernel.
#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use std::sync::Arc;
    use std::time::Duration;

    use automata_core::WORKSPACE_MARKER;
    use automata_kernel::capability::{CallCancels, CallContext, Deferral, Determinism};
    use automata_kernel::deadline::Deadline;
    use automata_kernel::protocol::{CallEvent, CallId, CellId, RESULT_INLINE_CAP_CHARS};
    use automata_permissions::{Broker, Request};
    use automata_testkit::TempDir;
    use serde_json::json;

    use super::*;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    /// The declaration for one capability, or `None` when the table lacks it.
    fn declared_determinism(bridge: &Bridge, name: &str) -> Option<Determinism> {
        bridge
            .descriptors()
            .find(|descriptor| descriptor.name == name)
            .map(|descriptor| descriptor.determinism)
    }

    /// The namespaces `docs/tools.md` gives to `automatad` alone.
    ///
    /// A namespace, not a member: the filter in
    /// [`the_headless_bridge_declares_the_daemons_namespaces`] reads this
    /// bridge's own descriptors, so a member added under one of these is
    /// caught without anybody maintaining a list of member names. That is the
    /// correction A6.40's second review asked for - a list of three names out
    /// of six left the other three unasserted.
    const DAEMON_ONLY: [&str; 2] = ["mcp", "operator"];

    /// The namespace half of a capability name.
    ///
    /// `CapabilityDescriptor` carries the whole `namespace.member` name and no
    /// accessor for either half, and `CapabilityDescriptor::new` has already
    /// refused anything that is not exactly one dot, so the split here cannot
    /// be ambiguous.
    fn namespace_of(name: &str) -> &str {
        name.split_once('.')
            .map_or(name, |(namespace, _)| namespace)
    }

    /// Every capability name this bridge declares under `namespaces`, sorted.
    ///
    /// Sorted so the assertion is over the set rather than the registration
    /// order: a namespace's declaration order is an implementation detail, and
    /// a test that pinned it would red on a harmless reordering.
    fn member_names(bridge: &Bridge, namespaces: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = bridge
            .descriptors()
            .filter(|descriptor| namespaces.contains(&namespace_of(&descriptor.name)))
            .map(|descriptor| descriptor.name)
            .collect();
        names.sort_unstable();
        names
    }

    /// The deferral class for one capability, or `None` when the table lacks it.
    fn declared_deferral(bridge: &Bridge, name: &str) -> Option<Deferral> {
        bridge
            .descriptors()
            .find(|descriptor| descriptor.name == name)
            .map(|descriptor| descriptor.deferral)
    }

    /// A policy decision, asked directly of the broker that produced it, so a
    /// change to the class mapping reddens before a kernel is ever started.
    fn decision(workspace: &Workspace, action: &str, resource: &str) -> String {
        let Ok(request) = Request::parse(action, resource, workspace.root()) else {
            return String::from("<not a request>");
        };
        let broker = workspace.broker();
        format!(
            "{}",
            broker
                .decide(&request, 0, &automata_permissions::Consumed::none())
                .decision()
        )
    }

    /// The decision a caller with no client actually acts on, for the class
    /// whose default is `ask`.
    fn settled(workspace: &Workspace, action: &str, resource: &str) -> String {
        let Ok(request) = Request::parse(action, resource, workspace.root()) else {
            return String::from("<not a request>");
        };
        format!(
            "{}",
            workspace
                .broker()
                .decide(&request, 0, &automata_permissions::Consumed::none())
                .settled(false)
        )
    }

    #[test]
    fn the_headless_policy_allows_reads_and_leaves_the_human_class_to_ask() -> Fallible {
        let root = TempDir::new("capability-policy")?;
        let workspace = workspace(root.path())?;
        assert_eq!(decision(&workspace, "fs.read", "a.txt"), "allow");
        assert_eq!(decision(&workspace, "fs.list", "a.txt"), "allow");
        assert_eq!(decision(&workspace, "agent.cancel", "run-1"), "allow");
        // `mutate` is the class the table answers with `ask`, and the run does
        // not replace that question with an answer of its own.
        assert_eq!(decision(&workspace, "fs.write", "a.txt"), "ask");
        assert_eq!(decision(&workspace, "fs.edit", "a.txt"), "ask");
        assert_eq!(decision(&workspace, "proc.exec", "/bin/true"), "ask");
        // With no client, the question is a denial - never a yes.
        assert_eq!(settled(&workspace, "fs.write", "a.txt"), "deny");
        assert_eq!(
            decision(&workspace, "net.http", "http://example.test/"),
            "deny"
        );
        assert_eq!(decision(&workspace, "model.call", "mock-model"), "deny");
        assert_eq!(decision(&workspace, "git.push", "origin"), "deny");
        Ok(())
    }

    #[test]
    fn permission_profiles_and_configured_approvers_change_decisions_explicitly() -> Fallible {
        let root = TempDir::new("capability-profiles")?;
        let standard = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::Standard,
            ApproverMode::Fail,
            None,
        )?;
        assert_eq!(decision(&standard, "fs.write", "a.txt"), "ask");

        let read_only = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::ReadOnly,
            ApproverMode::Fail,
            None,
        )?;
        assert_eq!(decision(&read_only, "fs.read", "a.txt"), "allow");
        assert_eq!(decision(&read_only, "fs.write", "a.txt"), "deny");

        let write = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::WorkspaceWrite,
            ApproverMode::Fail,
            None,
        )?;
        assert_eq!(decision(&write, "fs.write", "a.txt"), "allow");
        assert_eq!(decision(&write, "net.http", "http://example.test/"), "deny");
        assert_eq!(decision(&write, "model.call", "m"), "deny");

        let fail = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::Standard,
            ApproverMode::Fail,
            None,
        )?;
        let refused = fail
            .authorize_action(Action::FsWrite, "a.txt")
            .err()
            .ok_or("the default approver must fail closed")?;
        assert_eq!(refused.code().as_str(), "permission.ask_timeout");

        let allow = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::Standard,
            ApproverMode::Allow,
            None,
        )?;
        allow
            .authorize_action(Action::FsWrite, "a.txt")
            .map_err(|error| error.to_string())?;

        let deny = workspace_with_options(
            root.path(),
            &[],
            PermissionProfile::Standard,
            ApproverMode::Deny,
            None,
        )?;
        let refused = deny
            .authorize_action(Action::FsWrite, "a.txt")
            .err()
            .ok_or("the deny approver must refuse")?;
        assert_eq!(refused.code().as_str(), "permission.denied");
        assert_eq!(
            PermissionProfile::parse("read-only")?,
            PermissionProfile::ReadOnly
        );
        assert_eq!(
            PermissionProfile::parse("standard")?,
            PermissionProfile::Standard
        );
        assert_eq!(
            PermissionProfile::parse("workspace-write")?,
            PermissionProfile::WorkspaceWrite
        );
        assert_eq!(ApproverMode::parse("fail")?, ApproverMode::Fail);
        assert_eq!(ApproverMode::parse("deny")?, ApproverMode::Deny);
        assert_eq!(ApproverMode::parse("allow")?, ApproverMode::Allow);
        assert!(PermissionProfile::parse("root").is_err());
        assert!(ApproverMode::parse("auto").is_err());
        Ok(())
    }

    /// Every capability the headless bridge declares documents itself.
    ///
    /// The same text powers `help()` and the documentation a usage error
    /// carries, so a missing summary, long help, parameter description or
    /// return description is a tool the model cannot call from its own error.
    #[test]
    fn every_headless_capability_documents_itself() -> Fallible {
        let root = TempDir::new("capability-docs")?;
        fs::create_dir_all(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("vault")
                .join("public"),
        )?;
        let workspace = workspace(root.path())?;
        let bridge = bridge(&workspace)?;
        let violations: Vec<String> = bridge
            .schemas()
            .flat_map(automata_bridge::schema::documentation_violations)
            .collect();
        assert!(
            violations.is_empty(),
            "headless capability documentation gaps:\n{}",
            violations.join("\n")
        );
        Ok(())
    }

    #[test]
    fn the_headless_bridge_declares_the_daemons_namespaces() -> Fallible {
        let root = TempDir::new("capability-bridge")?;
        // A vault, because the namespace is declared only where one exists and
        // this test is the headless host's composition proof (A6.40).
        fs::create_dir_all(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("vault")
                .join("public"),
        )?;
        let workspace = workspace(root.path())?;
        let bridge = bridge(&workspace)?;
        let vault_members = bridge
            .descriptors()
            .filter(|descriptor| descriptor.name.starts_with("vault."))
            .count();
        assert_eq!(
            vault_members, 9,
            "the headless host does not declare the nine vault tools"
        );
        for name in [
            "fs.read",
            "fs.write",
            "search.grep",
            "proc.run",
            "vault.note_read",
            "vault.note_create",
            "vault.note_update",
            "vault.section_update",
            "vault.frontmatter_update",
            "vault.note_link",
            "vault.note_unlink",
            "vault.note_move",
            "vault.note_delete",
            "knowledge.context_for_task",
            "lsp.definition",
            "lsp.server_status",
            "capability.list",
            "error.catalog",
        ] {
            assert!(
                declared_determinism(&bridge, name).is_some(),
                "the headless bridge does not declare {name}: {:?}",
                bridge
                    .descriptors()
                    .map(|descriptor| descriptor.name)
                    .collect::<Vec<_>>()
            );
        }
        // The split `docs/tools.md` states, asserted as a set difference over
        // this bridge's own descriptors rather than as a list of member names.
        //
        // A namespace the page gives to `automatad` alone may not appear here at
        // all, so `mcp.call` or `operator.notify` declared on this host reds
        // without anybody editing a list of members: the filter reads the
        // bridge, and the bridge is the thing the page describes.
        for descriptor in bridge.descriptors() {
            let namespace = namespace_of(&descriptor.name);
            assert!(
                !DAEMON_ONLY.contains(&namespace),
                "the headless bridge declares {}, and docs/tools.md gives `{namespace}` \
                 to `automatad` alone",
                descriptor.name
            );
        }
        // The other direction, the same way: every `skill.*` and `skills.*`
        // name is one the page gives to this host, so the whole observed set
        // is asserted. A verb added here without the page changing reds, and a
        // name the page lists but the bridge dropped reds too.
        assert_eq!(
            member_names(&bridge, &["skill", "skills"]),
            [
                "skill.call",
                "skills.activate",
                "skills.deactivate",
                "skills.promote",
                "skills.reject",
                "skills.scaffold",
                "skills.test",
                "skills.validate",
            ],
            "the headless skill surface is not the one docs/tools.md names"
        );
        Ok(())
    }

    /// A6.40: `automata run` answers `ai.vault.note_read` over a workspace's vault.
    ///
    /// The call is made through the bridge the verb assembles, not the daemon's,
    /// and the note is on disk, so the answer is the file's bytes and hash.
    #[test]
    fn the_headless_bridge_answers_vault_note_read() -> Fallible {
        let root = TempDir::new("capability-vault-read")?;
        let public = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("vault")
            .join("public");
        fs::create_dir_all(&public)?;
        fs::write(public.join("a.md"), "the headless vault\n")?;
        let workspace = workspace(root.path())?;
        let mut bridge = bridge(&workspace)?;

        let cell = CellId::new("cell-headless-vault")?;
        let context = CallContext::new(
            cell.clone(),
            Deadline::after(Duration::from_secs(30)),
            Arc::new(CallCancels::new()),
        );
        let request = CallEvent {
            id: cell,
            call: CallId::new("call-headless-vault")?,
            capability: "vault.note_read".to_owned(),
            arguments: json!({"path": "public/a.md"}),
            background: false,
        };
        let value = bridge.call(&request, &context)?;
        assert_eq!(value["path"], "public/a.md", "{value}");
        assert_eq!(value["source"], "the headless vault\n", "{value}");
        assert!(
            value["hash"].as_str().is_some_and(|hash| !hash.is_empty()),
            "the read carries no hash: {value}"
        );
        println!("headless vault.note_read: {}", value["hash"]);
        Ok(())
    }

    #[test]
    fn a_headless_cell_reaches_lsp_server_status() -> Fallible {
        let root = TempDir::new("capability-lsp")?;
        let workspace = workspace(root.path())?;
        let mut bridge = bridge(&workspace)?;
        let cell = CellId::new("cell-headless-lsp")?;
        let context = CallContext::new(
            cell.clone(),
            Deadline::after(Duration::from_secs(30)),
            Arc::new(CallCancels::new()),
        );
        let request = CallEvent {
            id: cell,
            call: CallId::new("call-headless-lsp")?,
            capability: "lsp.server_status".to_owned(),
            arguments: json!({}),
            background: false,
        };
        let value = bridge.call(&request, &context)?;
        assert!(
            value["languages"]
                .as_array()
                .is_some_and(|languages| languages.iter().any(|entry| entry["language"] == "rust")),
            "the headless status reports the registry: {value}"
        );
        assert!(
            value["registry"]["builtin"]
                .as_array()
                .is_some_and(|entries| !entries.is_empty()),
            "the built-in registry is the daemon's: {value}"
        );
        println!(
            "headless lsp.server_status: languages={} builtin_entries={}",
            value["languages"].as_array().map_or(0, Vec::len),
            value["registry"]["builtin"].as_array().map_or(0, Vec::len),
        );
        Ok(())
    }

    #[test]
    fn the_three_deferrable_declarations_are_present_and_fs_read_is_never() -> Fallible {
        // The slice's three declarations, read from the tables that publish
        // them: the process and the language server from the bridge, the worker
        // tool from the declaration `R2.11` installs. `fs.read` is the control:
        // a file read answers in the cell and must never grow a handle.
        let root = TempDir::new("capability-deferral")?;
        let workspace = workspace(root.path())?;
        let bridge = bridge(&workspace)?;
        assert_eq!(
            declared_deferral(&bridge, "proc.bash"),
            Some(Deferral::Optional)
        );
        assert_eq!(
            declared_deferral(&bridge, "lsp.diagnostics"),
            Some(Deferral::Optional)
        );
        assert_eq!(declared_deferral(&bridge, "fs.read"), Some(Deferral::Never));
        assert_eq!(
            declared_deferral(&bridge, "skill.call"),
            Some(Deferral::Always)
        );
        assert!(
            bridge
                .descriptors()
                .filter(|descriptor| {
                    descriptor.deferral.allows_background() && !descriptor.name.starts_with("proc.")
                })
                .count()
                >= 2,
            "at least two non-bash capabilities must be deferrable: {:?}",
            bridge
                .descriptors()
                .map(|descriptor| (descriptor.name, descriptor.deferral))
                .collect::<Vec<_>>()
        );
        let worker = worker_tool_schema()?;
        assert_eq!(worker.deferral, Deferral::Always);
        assert!(worker.cancellable);
        assert_eq!(worker.name, "skill.call");
        Ok(())
    }

    #[test]
    fn the_declared_namespaces_are_reserved_against_a_skill_name() -> Fallible {
        let root = TempDir::new("capability-reserved")?;
        // A vault, so `vault` is one of the names this host declares (A6.40).
        fs::create_dir_all(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("vault")
                .join("public"),
        )?;
        let workspace = workspace(root.path())?;
        let bridge = bridge(&workspace)?;
        let reserved = reserved(&bridge);
        for name in [
            "fs",
            "search",
            "proc",
            "vault",
            "knowledge",
            "lsp",
            "capability",
            "skill",
            "skills",
        ] {
            assert!(reserved.contains(name), "{name} is not reserved");
        }
        // The runtime names were already reserved and are not the bridge's.
        assert!(reserved.contains("automata"));
        Ok(())
    }

    /// The real launcher cargo built beside the test binary.
    fn real_launcher() -> Result<PathBuf, Box<dyn std::error::Error>> {
        if let Some(named) = std::env::var_os("AUTOMATA_SANDBOX_EXEC") {
            let path = PathBuf::from(named);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!(
                "AUTOMATA_SANDBOX_EXEC names {}, which is not a file",
                path.display()
            )
            .into());
        }
        let executable = std::env::current_exe()?;
        for ancestor in executable.ancestors().skip(1) {
            let candidate = ancestor.join("automata-sandbox-exec");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(format!(
            "the sandbox launcher is not built beside {}; run \
             `cargo build -p automata-sandbox-exec --locked` before this test",
            executable.display()
        )
        .into())
    }

    /// A Python 3.14 interpreter, which the runtime's syntax needs.
    fn python_314() -> PathBuf {
        if let Some(named) = std::env::var_os("AUTOMATA_PYTHON") {
            return PathBuf::from(named);
        }
        for candidate in [Path::new("/usr/bin/python3"), Path::new("python3")] {
            let modern = std::process::Command::new(candidate)
                .arg("-c")
                .arg("import sys; raise SystemExit(0 if sys.version_info >= (3, 14) else 1)")
                .status();
            if modern.is_ok_and(|status| status.success()) {
                return candidate.to_path_buf();
            }
        }
        PathBuf::from("python3")
    }

    /// Write one global skill fixture and answer its directory.
    fn worker_skill(
        root: &Path,
        name: &str,
        tool: &str,
        pure: bool,
        permissions: &str,
        source: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let directory = root.join(name);
        fs::create_dir_all(&directory)?;
        let module = name.replace('-', "_");
        let mut manifest = format!(
            "[skill]\n\
             name = \"{name}\"\n\
             version = \"0.1.0\"\n\
             description = \"Exercise one worker property.\"\n\
             category = \"test\"\n\
             visibility = \"internal\"\n\
             activation = \"manual\"\n\
             instructions = \"Call {tool} with one object.\"\n\
             \n\
             [python]\n\
             module = \"{module}\"\n\
             pure = {pure}\n\
             \n\
             [tools.{tool}]\n\
             entry = \"{module}:{tool}\"\n\
             description = \"Run the fixture.\"\n"
        );
        if !permissions.is_empty() {
            manifest.push_str("\n[permissions]\n");
            manifest.push_str(permissions);
            manifest.push('\n');
        }
        fs::write(directory.join("SKILL.toml"), manifest)?;
        fs::write(directory.join(format!("{module}.py")), source)?;
        Ok(directory)
    }

    /// A manifest-only skill that declares one `stdio` server and no Python.
    ///
    /// The server's `[permissions] subprocess = true` is the declaration's own
    /// half; what the session holds is the other, and the fixture exists to let
    /// a test narrow the second without touching the first.
    fn mcp_skill(root: &Path, name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let directory = root.join(name);
        fs::create_dir_all(&directory)?;
        let manifest = format!(
            "[skill]\n\
             name = \"{name}\"\n\
             version = \"0.1.0\"\n\
             description = \"Declare one server the session may not run.\"\n\
             category = \"test\"\n\
             visibility = \"internal\"\n\
             activation = \"manual\"\n\
             instructions = \"Read one note.\"\n\
             \n\
             [[mcp]]\n\
             name = \"notes\"\n\
             transport = \"stdio\"\n\
             command = \"notes-mcp\"\n\
             tools = [\"read_note\"]\n\
             \n\
             [permissions]\n\
             subprocess = true\n"
        );
        fs::write(directory.join("SKILL.toml"), manifest)?;
        Ok(directory)
    }

    /// A workspace whose policy allows `skill.call` for the fixture.
    ///
    /// `skill.call` is a `mutate` action, so the headless policy leaves it at
    /// `ask` and a caller with no client is denied. The worker tests are about
    /// the worker, so they grant the action explicitly; the headless-ask test
    /// uses the plain `workspace` constructor.
    fn worker_workspace(root: &Path) -> Result<Workspace, Box<dyn std::error::Error>> {
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Allow,
                Scope::Session,
            )],
        )?;
        Ok(Workspace::open(root)?.with_policy(policy))
    }

    #[test]
    fn capability_a_class_bool_needs_every_action_in_its_class() -> Fallible {
        // A policy can allow `net.http` and `proc.exec` while asking or denying
        // `net.raw` and `proc.spawn`. The booleans must not turn those partial
        // grants into every socket and every binary.
        let root = TempDir::new("capability-worker-class")?;
        let policy = Policy::build(
            Scope::Session,
            vec![
                Rule::new(
                    Action::SkillCall,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::new(
                    Action::NetHttp,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::new(
                    Action::ProcExec,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::new(
                    Action::NetRaw,
                    Pattern::any(),
                    Decision::Deny,
                    Scope::Session,
                ),
                Rule::new(
                    Action::ProcSpawn,
                    Pattern::any(),
                    Decision::Ask,
                    Scope::Session,
                ),
            ],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let declared = PermissionSet::empty()
            .with_network(true)
            .with_subprocess(true);
        let caller = caller_permissions(&workspace, &declared)?;
        assert!(
            !caller.network(),
            "net.http alone must not grant the network class"
        );
        assert!(
            !caller.subprocess(),
            "proc.exec alone must not grant the subprocess class"
        );
        let effective = declared.intersect(&caller)?;
        assert!(!effective.granted().network(), "{effective:?}");
        assert!(!effective.granted().subprocess(), "{effective:?}");
        assert!(
            effective
                .narrowings()
                .iter()
                .any(|narrowing| narrowing.subject() == "network"),
            "{effective:?}"
        );
        assert!(
            effective
                .narrowings()
                .iter()
                .any(|narrowing| narrowing.subject() == "subprocess"),
            "{effective:?}"
        );

        // The same call through the worker: it runs, but with neither class,
        // and the result names both narrowings so the model can see why.
        worker_skill(
            &root.path().join("skills"),
            "class-worker",
            "run",
            false,
            "network = true\nsubprocess = true",
            "def run(args):\n    return {\"ok\": True}\n",
        )?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let envelope = call_skill_envelope(
            &mut bridge,
            json!({"skill": "class-worker", "tool": "run", "arguments": {}}),
        )?;
        assert_eq!(envelope["value"]["ok"], true);
        let subjects = envelope["narrowings"]
            .as_array()
            .ok_or("the result must carry narrowings")?
            .iter()
            .filter_map(|narrowing| narrowing["subject"].as_str())
            .collect::<Vec<_>>();
        assert!(subjects.contains(&"network"), "{envelope}");
        assert!(subjects.contains(&"subprocess"), "{envelope}");
        Ok(())
    }

    /// A `[[mcp]]` declaration the session cannot meet is refused when the
    /// catalog is read, and the rest of the session is still there.
    ///
    /// This is the capability path's half of S5.4b: `Skill::effective_mcp` is
    /// asked once in [`SkillSet::load`], against the same class booleans
    /// [`caller_permissions`] derives, so a `stdio` server without `subprocess`
    /// is a typed [`SkillRefusal::Mcp`] before any `skill.call` and not a
    /// call-time `Deny`. The refusal keeps the [`Refusal`] rather than a
    /// sentence, and `skill.call` answers it before the broker is asked.
    ///
    /// Removing the `effective_mcp` call in `SkillView::of` reds this test at
    /// the `Mcp` pattern: the same fixture then answers `NoPython`, which is the
    /// reason the check has to precede the purity classification.
    #[test]
    fn effective_mcp_a_narrowed_session_refuses_the_skill_at_load() -> Fallible {
        let root = TempDir::new("capability-effective-mcp")?;
        mcp_skill(&root.path().join("skills"), "server-skill")?;
        worker_skill(
            &root.path().join("skills"),
            "plain-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        // `skill.call` is allowed; `proc.exec` and `proc.spawn` are not, so the
        // session's set has no `subprocess`.
        let workspace = worker_workspace(root.path())?;
        let set = SkillSet::load(&workspace, &worker_host(root.path())?);
        let view = set
            .skills
            .get("server-skill")
            .ok_or("the catalog did not load the fixture")?;
        let SkillRefusal::Mcp(refusal) = view
            .refusal
            .as_ref()
            .ok_or("a caller with no `subprocess` was handed a `stdio` server")?
        else {
            return Err(format!(
                "the skill was refused for another reason: {:?}",
                view.refusal
            )
            .into());
        };
        assert_eq!(refusal.subject(), "server-skill.notes");
        assert_eq!(
            refusal
                .capability_needed()
                .map(automata_skills::Capability::as_str),
            Some("subprocess")
        );
        // The session continues: the other skill is loaded and callable.
        assert!(
            set.skills
                .get("plain-worker")
                .is_some_and(|view| view.refusal.is_none()),
            "the refusal took the rest of the session with it"
        );

        // The refusal is answered where the skill is looked up, before the
        // broker's `skill.call` action is asked and before any tool runs.
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "server-skill", "tool": "read_note", "arguments": {}}),
        )
        .err()
        .ok_or("a refused skill was dispatched")?;
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["server"], "server-skill.notes");
        assert_eq!(error.details["capability"], "subprocess");
        assert!(
            error.message.contains("subprocess") && error.message.contains("notes"),
            "the refusal names neither the server nor the capability: {}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn capability_a_narrowed_permission_is_named_in_the_result() -> Fallible {
        let root = TempDir::new("capability-worker-narrow")?;
        worker_skill(
            &root.join("skills"),
            "narrow-worker",
            "run",
            false,
            "filesystem = [\"read:.\", \"write:.\"]",
            "def run(args):\n    return {\"ok\": True}\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let envelope = call_skill_envelope(
            &mut bridge,
            json!({"skill": "narrow-worker", "tool": "run", "arguments": {}}),
        )?;
        assert_eq!(envelope["value"]["ok"], true);
        let narrowings = envelope["narrowings"]
            .as_array()
            .ok_or("the result must carry a narrowings array")?;
        assert!(
            narrowings.iter().any(|narrowing| narrowing["subject"]
                .as_str()
                .is_some_and(|subject| subject.starts_with("write:"))),
            "{envelope}"
        );
        Ok(())
    }

    #[test]
    fn capability_a_large_caller_set_does_not_overflow_the_frame() -> Fallible {
        let root = TempDir::new("capability-worker-scale")?;
        for index in 0..1000 {
            fs::write(root.path().join(format!("file-{index:04}.txt")), "x")?;
        }
        fs::write(root.path().join("denied.txt"), "no")?;
        worker_skill(
            &root.join("skills"),
            "scale-worker",
            "run",
            false,
            "filesystem = [\"read:.\"]",
            "def run(args):\n    return {\"ok\": True}\n",
        )?;
        let policy = Policy::build(
            Scope::Session,
            vec![
                Rule::new(
                    Action::SkillCall,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::new(
                    Action::FsRead,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                // One deny makes the caller walk produce concrete files
                // instead of granting the root whole, so the declared `read:.`
                // meets a thousand caller grants.
                Rule::exact(Action::FsRead, "denied.txt", Decision::Deny, Scope::Session),
            ],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let envelope = call_skill_envelope(
            &mut bridge,
            json!({"skill": "scale-worker", "tool": "run", "arguments": {}}),
        )?;
        assert_eq!(envelope["value"]["ok"], true);
        let narrowings = envelope["narrowings"]
            .as_array()
            .ok_or("the result must carry narrowings")?;
        assert_eq!(
            narrowings.len(),
            1,
            "one narrowing per declaration: {narrowings:?}"
        );
        let encoded = serde_json::to_string(&envelope)?.chars().count();
        assert!(
            encoded < RESULT_INLINE_CAP_CHARS,
            "{encoded} characters exceeds the frame cap of {RESULT_INLINE_CAP_CHARS}"
        );
        Ok(())
    }

    #[test]
    fn capability_a_too_deep_caller_tree_is_refused() -> Fallible {
        let root = TempDir::new("capability-worker-depth")?;
        let mut deep = root.path().join("deep");
        for level in 0..80 {
            deep = deep.join(format!("level-{level}"));
        }
        fs::create_dir_all(&deep)?;
        let policy = Policy::build(
            Scope::Session,
            vec![
                Rule::new(
                    Action::SkillCall,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::new(
                    Action::FsRead,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                // The deny makes the whole root un-grantable, so the caller
                // walk descends into the deep tree instead of taking the root.
                Rule::exact(Action::FsRead, "secret.txt", Decision::Deny, Scope::Session),
            ],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let declared = PermissionSet::empty().read(root.path().canonicalize()?);
        let error = caller_permissions(&workspace, &declared)
            .err()
            .ok_or("a tree deeper than the walk bound must be refused")?;
        assert!(matches!(error, CallerError::TooDeep { .. }), "{error:?}");
        assert!(error.to_string().contains("too deep"), "{error}");
        Ok(())
    }

    /// The host a worker test uses: explicit layers and paths, no environment.
    fn worker_host(root: &Path) -> Result<SkillHost, Box<dyn std::error::Error>> {
        let runtime = crate::python_runtime_for_tests();
        Ok(SkillHost::for_workspace(root)
            .with_layers(Layers::new().with_global(root.join("skills")))
            .with_launcher(real_launcher()?)
            .with_python(python_314())
            .with_runtime(runtime)
            .with_temp(automata_testkit::tempdir::root()?))
    }

    /// The host the activation tests use: explicit layers and no launcher.
    ///
    /// Activation reads the catalog and asks the broker; it never starts a
    /// worker, so the test does not need an `automata-sandbox-exec` built beside
    /// the harness. The launcher is resolved lazily for `skill.call`, and
    /// these tests do not call it.
    fn activation_host(root: &Path) -> SkillHost {
        SkillHost::for_workspace(root).with_layers(Layers::new().with_global(root.join("skills")))
    }

    /// Call one synchronous capability directly, with the cell's deadline.
    fn call_capability(
        bridge: &mut Bridge,
        capability: &str,
        arguments: Value,
    ) -> Result<Value, ErrorEnvelope> {
        let cell = CellId::new("cell-skills-activation")
            .map_err(|error| internal(format!("the cell id: {error}")))?;
        let invocation = CallId::new("call-skills-activation")
            .map_err(|error| internal(format!("the call id: {error}")))?;
        let context = CallContext::new(
            cell.clone(),
            Deadline::after(Duration::from_secs(10)),
            Arc::new(CallCancels::new()),
        );
        let request = CallEvent {
            id: cell,
            call: invocation,
            capability: capability.to_owned(),
            arguments,
            background: false,
        };
        bridge.call(&request, &context)
    }

    #[test]
    fn skills_activate_and_deactivate_are_declared_beside_skill_call() -> Fallible {
        let root = TempDir::new("skills-activate-declared")?;
        let workspace = workspace(root.path())?;
        let bridge = bridge(&workspace)?;
        for name in ["skill.call", "skills.activate", "skills.deactivate"] {
            assert!(
                declared_determinism(&bridge, name).is_some(),
                "the headless bridge does not declare {name}: {:?}",
                bridge
                    .descriptors()
                    .map(|descriptor| descriptor.name)
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            declared_determinism(&bridge, "skills.activate"),
            Some(Determinism::Nondeterministic),
            "activation changes the next request, so it is not deterministic"
        );
        Ok(())
    }

    #[test]
    fn skills_activate_a_known_skill_when_the_policy_allows() -> Fallible {
        let root = TempDir::new("skills-activate-allow")?;
        worker_skill(
            &root.join("skills"),
            "activate-probe",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, activation_host(root.path()))?;

        let value = call_capability(
            &mut bridge,
            "skills.activate",
            json!({"skill": "activate-probe"}),
        )?;
        assert_eq!(value["skill"], "activate-probe");
        assert_eq!(value["active"], true);
        assert_eq!(
            value["was_active"], false,
            "the first activation is not a re-activation"
        );

        let value = call_capability(
            &mut bridge,
            "skills.deactivate",
            json!({"skill": "activate-probe"}),
        )?;
        assert_eq!(value["active"], false);
        assert_eq!(value["was_active"], true);

        // Deactivating an inactive skill is not an error; the answer says
        // there was nothing to free.
        let value = call_capability(
            &mut bridge,
            "skills.deactivate",
            json!({"skill": "activate-probe"}),
        )?;
        assert_eq!(value["was_active"], false);
        Ok(())
    }

    #[test]
    fn skills_activate_is_a_headless_ask() -> Fallible {
        let root = TempDir::new("skills-activate-ask")?;
        worker_skill(
            &root.join("skills"),
            "ask-activate",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        // The plain headless workspace leaves `skill.call` at ask; with no
        // client the ask settles to a denial rather than a silent allow.
        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, activation_host(root.path()))?;
        let error = call_capability(
            &mut bridge,
            "skills.activate",
            json!({"skill": "ask-activate"}),
        )
        .err()
        .ok_or("a headless skills.activate must settle to a denial")?;
        assert_eq!(error.code, ErrorCode::PermissionAskTimeout);
        assert!(
            error.message.contains("needs a person"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn skills_activate_a_denied_policy_is_typed() -> Fallible {
        let root = TempDir::new("skills-activate-deny")?;
        worker_skill(
            &root.join("skills"),
            "deny-activate",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Deny,
                Scope::Session,
            )],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&workspace, activation_host(root.path()))?;
        let error = call_capability(
            &mut bridge,
            "skills.activate",
            json!({"skill": "deny-activate"}),
        )
        .err()
        .ok_or("a denied skills.activate must not activate")?;
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert!(
            error.message.contains("denied by the policy"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn skills_activate_an_unknown_name_lists_the_catalog() -> Fallible {
        let root = TempDir::new("skills-activate-unknown")?;
        worker_skill(
            &root.join("skills"),
            "known-activate",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        // A typo is a lookup failure before the policy is asked, the same
        // order `skill.call` uses: an ask would hide the names the host knows.
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, activation_host(root.path()))?;
        let error = call_capability(
            &mut bridge,
            "skills.activate",
            json!({"skill": "typo-activate"}),
        )
        .err()
        .ok_or("an unknown activation must be a lookup failure")?;
        assert_eq!(error.code, ErrorCode::ToolUnknown);
        assert_eq!(error.details["declared"][0], "known-activate");
        assert!(
            error.message.contains("not an installed skill"),
            "{}",
            error.message
        );
        Ok(())
    }

    /// Call `skill.call` as a job and collect the tool's value.
    fn call_skill(bridge: &mut Bridge, arguments: Value) -> Result<Value, ErrorEnvelope> {
        let envelope = call_skill_envelope(bridge, arguments)?;
        Ok(envelope.get("value").cloned().unwrap_or(envelope))
    }

    /// Call `skill.call` and collect the whole result envelope.
    fn call_skill_envelope(bridge: &mut Bridge, arguments: Value) -> Result<Value, ErrorEnvelope> {
        let cell = CellId::new("cell-skill-worker")
            .map_err(|error| internal(format!("the cell id: {error}")))?;
        let job = CallId::new("call-skill-worker")
            .map_err(|error| internal(format!("the call id: {error}")))?;
        let context = CallContext::new(
            cell.clone(),
            Deadline::after(Duration::from_secs(120)),
            Arc::new(CallCancels::new()),
        );
        let request = CallEvent {
            id: cell,
            call: job.clone(),
            capability: "skill.call".to_owned(),
            arguments,
            background: true,
        };
        let handle = bridge.call(&request, &context)?;
        assert_eq!(handle["job"], job.as_str());
        bridge.wait(&job, Deadline::after(Duration::from_secs(120)))
    }

    /// An envelope for a test-side construction failure.
    fn internal(message: String) -> ErrorEnvelope {
        ErrorEnvelope::new(ErrorCode::InternalUnexpected, message, json!({}), "")
    }

    #[test]
    fn capability_a_non_pure_skill_runs_sandboxed_and_its_call_succeeds() -> Fallible {
        let root = TempDir::new("capability-worker-run")?;
        let source = concat!(
            "def read_file(args):\n",
            "    with open(args[\"path\"], encoding=\"utf-8\") as handle:\n",
            "        return {\"text\": handle.read()}\n",
        );
        worker_skill(
            &root.join("skills"),
            "echo-worker",
            "read_file",
            false,
            "filesystem = [\"read:.\"]\nnetwork = false\nsubprocess = false",
            source,
        )?;
        let input = root.join("input.txt");
        fs::write(&input, "worker-ok")?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let value = call_skill(
            &mut bridge,
            json!({
                "skill": "echo-worker",
                "tool": "read_file",
                "arguments": {"path": input.display().to_string()},
            }),
        )?;
        assert_eq!(value["text"], "worker-ok");
        println!("sandboxed skill worker returned {value}");
        Ok(())
    }

    #[test]
    fn capability_a_worker_answers_when_the_skill_prints() -> Fallible {
        let root = TempDir::new("capability-worker-print")?;
        let source = concat!(
            "print(\"import noise\")\n",
            "\n\n",
            "def run(args):\n",
            "    print(\"call noise\")\n",
            "    return {\"value\": \"the answer\"}\n",
        );
        worker_skill(
            &root.join("skills"),
            "print-worker",
            "run",
            false,
            "",
            source,
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let value = call_skill(
            &mut bridge,
            json!({"skill": "print-worker", "tool": "run", "arguments": {}}),
        )?;
        assert_eq!(value["value"], "the answer");
        Ok(())
    }

    #[test]
    fn capability_a_worker_imports_its_pinned_overlay() -> Fallible {
        // A pinned overlay is where S5.2 installs a skill's requirements. The
        // worker host does not run `uv`; it puts the overlay the caller names
        // on the import path and grants it read, which is what this proves.
        let root = TempDir::new("capability-worker-overlay")?;
        let source = "import overlay_helper\n\n\ndef run(args):\n    return {\"value\": overlay_helper.VALUE}\n";
        worker_skill(
            &root.join("skills"),
            "overlay-worker",
            "run",
            false,
            "",
            source,
        )?;
        // The overlay is outside the workspace: a cell holds the workspace
        // read-write, so an overlay there would be a root the cell can rewrite.
        let overlay_root = TempDir::new("capability-worker-overlay-pinned")?;
        let overlay = overlay_root.path().join("overlay");
        fs::create_dir_all(&overlay)?;
        fs::write(
            overlay.join("overlay_helper.py"),
            "VALUE = \"from-overlay\"\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let host = worker_host(root.path())?.with_overlay("overlay-worker", &overlay);
        let mut bridge = bridge_with_skills(&workspace, host)?;
        let value = call_skill(
            &mut bridge,
            json!({"skill": "overlay-worker", "tool": "run", "arguments": {}}),
        )?;
        assert_eq!(value["value"], "from-overlay");
        Ok(())
    }

    #[test]
    fn capability_an_overlay_inside_the_workspace_is_refused() -> Fallible {
        let root = TempDir::new("capability-worker-overlay-inside")?;
        worker_skill(
            &root.join("skills"),
            "inside-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let overlay = root.join("overlay");
        fs::create_dir_all(&overlay)?;
        let workspace = worker_workspace(root.path())?;
        let host = worker_host(root.path())?.with_overlay("inside-worker", &overlay);
        let mut bridge = bridge_with_skills(&workspace, host)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "inside-worker", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("an overlay inside the workspace must be refused")?;
        assert_eq!(error.code, ErrorCode::ToolFailed);
        assert!(
            error.message.contains("inside the workspace"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn capability_a_worker_runs_a_pinned_skill_copy() -> Fallible {
        let root = TempDir::new("capability-worker-pin")?;
        worker_skill(
            &root.join("skills"),
            "pin-worker",
            "run",
            false,
            "",
            "import os\n\n\ndef run(args):\n    return {\"root\": os.environ[\"AUTOMATA_SKILL_ROOT\"]}\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let value = call_skill(
            &mut bridge,
            json!({"skill": "pin-worker", "tool": "run", "arguments": {}}),
        )?;
        let pinned = value["root"]
            .as_str()
            .ok_or("the worker must report AUTOMATA_SKILL_ROOT")?;
        let workspace = root.path().canonicalize()?;
        assert!(
            !Path::new(pinned).starts_with(&workspace),
            "the worker ran the cell-writable skill directory {pinned}"
        );
        assert!(pinned.contains("automata-skill-worker"), "{pinned}");
        Ok(())
    }

    #[test]
    fn capability_a_worker_without_a_scratch_root_is_refused() -> Fallible {
        let root = TempDir::new("capability-worker-no-scratch")?;
        worker_skill(
            &root.join("skills"),
            "no-scratch-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        // `for_workspace` names no scratch root, and `with_temp` is not called.
        let runtime = crate::python_runtime_for_tests();
        let host = SkillHost::for_workspace(root.path())
            .with_layers(Layers::new().with_global(root.join("skills")))
            .with_launcher(real_launcher()?)
            .with_python(python_314())
            .with_runtime(runtime);
        let mut bridge = bridge_with_skills(&workspace, host)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "no-scratch-worker", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a worker with no scratch root must be refused")?;
        assert_eq!(error.code, ErrorCode::ToolFailed);
        assert!(
            error.message.contains("no private scratch root"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("non-pure skill needs one"),
            "{}",
            error.message
        );
        assert_eq!(error.details["reason"], "no private scratch root");
        Ok(())
    }

    #[test]
    fn capability_a_worker_cannot_read_what_the_callers_policy_denies() -> Fallible {
        let root = TempDir::new("capability-worker-deny")?;
        let source = concat!(
            "def read_file(args):\n",
            "    with open(args[\"path\"], encoding=\"utf-8\") as handle:\n",
            "        return {\"text\": handle.read()}\n",
        );
        worker_skill(
            &root.join("skills"),
            "read-worker",
            "read_file",
            false,
            "filesystem = [\"read:.\"]\nnetwork = false\nsubprocess = false",
            source,
        )?;
        let input = root.join("input.txt");
        let secret = root.join("secret.txt");
        fs::write(&input, "allowed")?;
        fs::write(&secret, "denied")?;
        let policy = Policy::build(
            Scope::Session,
            vec![
                Rule::new(
                    Action::FsRead,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
                Rule::exact(Action::FsRead, "secret.txt", Decision::Deny, Scope::Session),
                Rule::new(
                    Action::SkillCall,
                    Pattern::any(),
                    Decision::Allow,
                    Scope::Session,
                ),
            ],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;

        let value = call_skill(
            &mut bridge,
            json!({
                "skill": "read-worker",
                "tool": "read_file",
                "arguments": {"path": input.display().to_string()},
            }),
        )?;
        assert_eq!(value["text"], "allowed");

        let error = call_skill(
            &mut bridge,
            json!({
                "skill": "read-worker",
                "tool": "read_file",
                "arguments": {"path": secret.display().to_string()},
            }),
        )
        .err()
        .ok_or("the worker must not read a file the caller's policy denies")?;
        assert_eq!(error.code, ErrorCode::ToolFailed);
        assert_eq!(error.details["worker"]["type"], "PermissionError");
        println!("denied read refused: {}", error.message);
        Ok(())
    }

    #[test]
    fn capability_a_skill_call_is_a_headless_ask() -> Fallible {
        let root = TempDir::new("capability-worker-ask")?;
        worker_skill(
            &root.join("skills"),
            "ask-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "ask-worker", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a headless skill.call must settle to a denial")?;
        assert_eq!(error.code, ErrorCode::PermissionAskTimeout);
        assert!(
            error.message.contains("needs a person"),
            "{}",
            error.message
        );
        // The shared authorization names every verb by `capability`/`name`; the
        // `skill` key `skill.call` has always carried stays, so a cell consumer
        // that reads it is not broken by the helper.
        assert_eq!(error.details["skill"], "ask-worker");
        assert_eq!(error.details["capability"], "skill.call");
        assert_eq!(error.details["decision"], "ask");
        Ok(())
    }

    #[test]
    fn capability_an_unknown_skill_is_not_found_not_an_ask() -> Fallible {
        let root = TempDir::new("capability-worker-unknown")?;
        worker_skill(
            &root.join("skills"),
            "known-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        // The plain headless workspace leaves `skill.call` at ask, so this
        // would be `permission.ask_timeout` if authorization ran first.
        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "typo-worker", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("an unknown skill must be a lookup failure")?;
        assert_eq!(error.code, ErrorCode::ToolUnknown);
        assert_eq!(error.details["declared"][0], "known-worker");
        assert!(
            error.message.contains("not a skill this host can call"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn capability_a_denied_skill_call_is_refused() -> Fallible {
        let root = TempDir::new("capability-worker-call-deny")?;
        worker_skill(
            &root.join("skills"),
            "denied-worker",
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Deny,
                Scope::Session,
            )],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "denied-worker", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a denied skill.call must not dispatch")?;
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert!(
            error.message.contains("denied by the policy"),
            "{}",
            error.message
        );
        assert_eq!(error.details["skill"], "denied-worker");
        assert_eq!(error.details["capability"], "skill.call");
        assert_eq!(error.details["decision"], "deny");
        Ok(())
    }

    #[test]
    fn capability_a_worker_cannot_write_what_the_caller_cannot() -> Fallible {
        let root = TempDir::new("capability-worker-write")?;
        let source = concat!(
            "def write_file(args):\n",
            "    with open(args[\"path\"], \"w\", encoding=\"utf-8\") as handle:\n",
            "        handle.write(args[\"text\"])\n",
            "    return {\"written\": True}\n",
        );
        worker_skill(
            &root.join("skills"),
            "write-worker",
            "write_file",
            false,
            "filesystem = [\"read:.\", \"write:.\"]\nnetwork = true\nsubprocess = true",
            source,
        )?;
        let out = root.join("out.txt");
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({
                "skill": "write-worker",
                "tool": "write_file",
                "arguments": {"path": out.display().to_string(), "text": "no"},
            }),
        )
        .err()
        .ok_or("a write the caller cannot make must be refused")?;

        assert_eq!(error.code, ErrorCode::ToolFailed);
        assert_eq!(error.details["worker"]["type"], "PermissionError");
        assert!(
            error.details["narrowings"]
                .as_array()
                .is_some_and(|narrowings| !narrowings.is_empty()),
            "{}",
            error.details
        );
        assert!(
            !out.exists(),
            "the worker wrote a file the caller could not"
        );
        println!("worker write refused: {}", error.message);
        Ok(())
    }

    #[test]
    fn capability_a_blocked_import_is_refused_with_its_reason() -> Fallible {
        let root = TempDir::new("capability-worker-blocked")?;
        worker_skill(
            &root.join("skills"),
            "lying-pure",
            "run",
            true,
            "",
            "import os\n\n\ndef run(args):\n    return {\"cwd\": os.getcwd()}\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "lying-pure", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a pure skill that imports a blocked module must be refused")?;

        assert_eq!(error.code, ErrorCode::SchemaInvalid);
        assert_eq!(error.details["blocked"][0]["module"], "os");
        assert_eq!(error.details["blocked"][0]["category"], "filesystem");
        assert!(error.message.contains("pure = true"), "{}", error.message);
        Ok(())
    }

    #[test]
    fn capability_a_declared_symlink_is_refused_by_the_worker_profile() -> Fallible {
        use std::os::unix::fs::symlink;

        let root = TempDir::new("capability-worker-symlink")?;
        let workspace = root.join("workspace");
        let outside = TempDir::new("capability-worker-symlink-outside")?;
        fs::create_dir_all(&workspace)?;
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "the secret")?;
        symlink(&secret, workspace.join("data"))?;

        // The lexical declaration is inside the caller; the file it reaches is
        // not. `worker_profile` is handed the unresolved declaration, which is
        // exactly the bug a lexical meet would have blessed.
        let granted = PermissionSet::empty().read(secret.canonicalize()?);
        let caller = PermissionSet::empty().read(workspace.canonicalize()?);
        let layout = WorkerLayout {
            interpreter: PathBuf::from("/usr/bin/python3"),
            runtime: None,
            skill: workspace.clone(),
            overlay: None,
            scratch: workspace,
        };
        let error = worker_profile(&layout, &granted, &caller)
            .err()
            .ok_or("the profile must refuse a grant outside the caller")?;
        assert!(error.contains("not one the caller holds"), "{error}");
        Ok(())
    }

    #[test]
    fn capability_a_pure_skill_is_refused_before_the_headless_ask() -> Fallible {
        let root = TempDir::new("capability-worker-pure-headless")?;
        worker_skill(
            &root.join("skills"),
            "headless-pure",
            "run",
            true,
            "",
            "import json\n\n\ndef run(args):\n    return json.loads(json.dumps(args))\n",
        )?;
        // The headless policy leaves `skill.call` at ask, so an authorization
        // first would answer permission.ask_timeout instead of the refusal.
        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "headless-pure", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a pure skill must be refused before authorization")?;
        assert_eq!(error.code, ErrorCode::ToolInvalidArgument);
        assert!(
            error.message.contains("imported in the cell"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn capability_a_pure_skill_is_imported_not_worker_called() -> Fallible {
        let root = TempDir::new("capability-worker-pure")?;
        worker_skill(
            &root.join("skills"),
            "plain-pure",
            "run",
            true,
            "",
            "import json\n\n\ndef run(args):\n    return json.loads(json.dumps(args))\n",
        )?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, worker_host(root.path())?)?;
        let error = call_skill(
            &mut bridge,
            json!({"skill": "plain-pure", "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a pure skill must not be called through the worker")?;

        assert_eq!(error.code, ErrorCode::ToolInvalidArgument);
        assert!(
            error.message.contains("imported in the cell"),
            "{}",
            error.message
        );
        Ok(())
    }

    /// The broker a workspace carries is the one the handlers ask, and its
    /// policies are the run's. A second `Broker::new` would be a second
    /// resolver; this asserts the policy travels with the workspace instead.
    #[test]
    fn the_workspaces_broker_carries_the_headless_policy() -> Fallible {
        let root = TempDir::new("capability-broker")?;
        let workspace = workspace(root.path())?;
        assert_eq!(workspace.broker().policies().len(), 1);
        assert_eq!(workspace.broker().policies()[0].scope(), Scope::Session);
        // And the root the broker resolved is the one the capabilities use.
        let expected = Broker::new(root.path())?.root().to_path_buf();
        assert_eq!(Path::new(workspace.root()), expected);
        Ok(())
    }

    // ------------------------------------------------------------- authoring

    /// The description every authoring test scaffolds with: one line, one
    /// sentence, says when, and stays under the catalog bound.
    const AUTHORING_DESCRIPTION: &str =
        "Use when the authoring verbs are exercised, so a draft becomes a skill.";

    /// A workspace whose policy allows the skill action the four verbs ask.
    ///
    /// `skill.call` is a `mutate` action, so the headless policy leaves it at
    /// `ask`; an authoring test that writes grants it explicitly, and the
    /// headless-ask test uses the plain [`workspace`] constructor.
    fn authoring_workspace(root: &Path) -> Result<Workspace, Box<dyn std::error::Error>> {
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Allow,
                Scope::Session,
            )],
        )?;
        Ok(Workspace::open(root)?.with_policy(policy))
    }

    /// A host whose layers are the test's, so no authoring test reads
    /// `~/.config` while the author asks whether a name is taken.
    fn authoring_host(workspace: &Workspace) -> SkillHost {
        SkillHost::for_workspace(workspace.root()).with_layers(
            Layers::new().with_workspace(workspace.root().join(WORKSPACE_MARKER).join("skills")),
        )
    }

    /// Call one authoring verb synchronously and collect its value.
    fn call_authoring(
        bridge: &mut Bridge,
        capability: &str,
        arguments: Value,
    ) -> Result<Value, ErrorEnvelope> {
        let cell = CellId::new("cell-authoring")
            .map_err(|error| internal(format!("the cell id: {error}")))?;
        let call_id = CallId::new(format!("call-{capability}"))
            .map_err(|error| internal(format!("the call id: {error}")))?;
        let context = CallContext::new(
            cell.clone(),
            Deadline::after(Duration::from_secs(30)),
            Arc::new(CallCancels::new()),
        );
        let request = CallEvent {
            id: cell,
            call: call_id,
            capability: capability.to_owned(),
            arguments,
            background: false,
        };
        bridge.call(&request, &context)
    }

    /// The record the authoring ledger holds for `name`, read without a bridge.
    fn authoring_record(
        root: &Path,
        name: &str,
    ) -> Result<Option<DraftState>, Box<dyn std::error::Error>> {
        let author = Author::new(root.to_path_buf(), Layers::new());
        Ok(author.record(name)?.map(|record| record.state()))
    }

    #[test]
    fn authoring_scaffold_validate_promote_and_reject_are_reachable() -> Fallible {
        let root = TempDir::new("capability-authoring-allow")?;
        let workspace = authoring_workspace(root.path())?;
        let host = authoring_host(&workspace);
        let mut bridge = bridge_with_skills(&workspace, host)?;

        let scaffold = call_authoring(
            &mut bridge,
            "skills.scaffold",
            json!({"name": "authoring-probe", "description": AUTHORING_DESCRIPTION}),
        )?;
        assert_eq!(scaffold["name"], "authoring-probe");
        assert_eq!(scaffold["state"], "draft");
        assert_eq!(scaffold["listed"], false);
        assert_eq!(
            scaffold["draft"],
            format!("{WORKSPACE_MARKER}/skill-drafts/authoring-probe")
        );
        assert_eq!(
            scaffold["manifest"],
            format!("{WORKSPACE_MARKER}/skill-drafts/authoring-probe/SKILL.toml")
        );
        assert!(
            root.join(WORKSPACE_MARKER)
                .join("skill-drafts/authoring-probe/SKILL.toml")
                .is_file()
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skills/authoring-probe")
                .exists(),
            "a draft is not in the catalog"
        );

        let report = call_authoring(
            &mut bridge,
            "skills.validate",
            json!({"name": "authoring-probe"}),
        )?;
        assert_eq!(report["clean"], true, "{report}");
        assert_eq!(report["findings"], json!([]));

        let promotion = call_authoring(
            &mut bridge,
            "skills.promote",
            json!({"name": "authoring-probe"}),
        )?;
        assert_eq!(promotion["state"], "promoted");
        assert_eq!(
            promotion["to"],
            format!("{WORKSPACE_MARKER}/skills/authoring-probe")
        );
        assert_eq!(promotion["visible_at"], "next_kernel_start");
        assert!(
            root.join(WORKSPACE_MARKER)
                .join("skills/authoring-probe/SKILL.toml")
                .is_file(),
            "promote moves the manifest into the catalog"
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skill-drafts/authoring-probe")
                .exists(),
            "promote moves the draft rather than copying it"
        );

        // The fourth verb, on its own draft: a rejection leaves the directory
        // in place and the name unlisted.
        call_authoring(
            &mut bridge,
            "skills.scaffold",
            json!({"name": "rejected-probe", "description": AUTHORING_DESCRIPTION}),
        )?;
        let rejection = call_authoring(
            &mut bridge,
            "skills.reject",
            json!({"name": "rejected-probe", "reason": "The instructions name no trap."}),
        )?;
        assert_eq!(rejection["state"], "rejected");
        assert_eq!(rejection["reason"], "The instructions name no trap.");
        assert_eq!(
            rejection["draft"],
            format!("{WORKSPACE_MARKER}/skill-drafts/rejected-probe")
        );
        assert!(
            root.join(WORKSPACE_MARKER)
                .join("skill-drafts/rejected-probe")
                .is_dir()
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skills/rejected-probe")
                .exists()
        );
        assert_eq!(
            authoring_record(root.path(), "rejected-probe")?,
            Some(DraftState::Rejected)
        );
        Ok(())
    }

    #[test]
    fn authoring_a_headless_ask_is_a_typed_denial_for_every_verb() -> Fallible {
        let root = TempDir::new("capability-authoring-ask")?;
        // Scaffold with an allowing policy; the verbs under test then meet the
        // plain headless policy, whose `mutate` default is `ask` with no client.
        let allowed = authoring_workspace(root.path())?;
        let host = authoring_host(&allowed);
        let mut setup = bridge_with_skills(&allowed, host.clone())?;
        call_authoring(
            &mut setup,
            "skills.scaffold",
            json!({"name": "ask-probe", "description": AUTHORING_DESCRIPTION}),
        )?;

        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, host)?;
        for (capability, arguments) in [
            (
                "skills.scaffold",
                json!({"name": "ask-new", "description": AUTHORING_DESCRIPTION}),
            ),
            ("skills.validate", json!({"name": "ask-probe"})),
            ("skills.promote", json!({"name": "ask-probe"})),
            (
                "skills.reject",
                json!({"name": "ask-probe", "reason": "The ask settles to a denial."}),
            ),
        ] {
            let error = call_authoring(&mut bridge, capability, arguments)
                .err()
                .ok_or_else(|| format!("a headless {capability} must settle to a denial"))?;
            assert_eq!(error.code, ErrorCode::PermissionAskTimeout, "{capability}");
            assert!(
                error.message.contains("needs a person"),
                "{capability}: {}",
                error.message
            );
        }
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skill-drafts/ask-new")
                .exists(),
            "an ask that settles to a denial writes no draft"
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skills/ask-probe")
                .exists(),
            "an ask that settles to a denial promotes nothing"
        );
        assert_eq!(
            authoring_record(root.path(), "ask-probe")?,
            Some(DraftState::Draft),
            "an ask that settles to a denial records no rejection"
        );
        Ok(())
    }

    #[test]
    fn authoring_a_denied_policy_refuses_every_verb() -> Fallible {
        let root = TempDir::new("capability-authoring-deny")?;
        let allowed = authoring_workspace(root.path())?;
        let host = authoring_host(&allowed);
        let mut setup = bridge_with_skills(&allowed, host.clone())?;
        call_authoring(
            &mut setup,
            "skills.scaffold",
            json!({"name": "denied-probe", "description": AUTHORING_DESCRIPTION}),
        )?;

        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Deny,
                Scope::Session,
            )],
        )?;
        let denied = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&denied, host)?;
        for (capability, arguments) in [
            (
                "skills.scaffold",
                json!({"name": "denied-new", "description": AUTHORING_DESCRIPTION}),
            ),
            ("skills.validate", json!({"name": "denied-probe"})),
            ("skills.promote", json!({"name": "denied-probe"})),
            (
                "skills.reject",
                json!({"name": "denied-probe", "reason": "The policy refuses it."}),
            ),
        ] {
            let error = call_authoring(&mut bridge, capability, arguments)
                .err()
                .ok_or_else(|| format!("a denied {capability} must be refused"))?;
            assert_eq!(error.code, ErrorCode::PermissionDenied, "{capability}");
            assert!(
                error.message.contains("denied by the policy"),
                "{capability}: {}",
                error.message
            );
        }
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skill-drafts/denied-new")
                .exists(),
            "a denied scaffold writes nothing"
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skills/denied-probe")
                .exists(),
            "a denied promote moves nothing"
        );
        assert_eq!(
            authoring_record(root.path(), "denied-probe")?,
            Some(DraftState::Draft),
            "a denied reject records nothing"
        );
        Ok(())
    }

    #[test]
    fn authoring_an_unknown_draft_is_a_lookup_failure_with_the_declared_names() -> Fallible {
        let root = TempDir::new("capability-authoring-unknown")?;
        let allowed = authoring_workspace(root.path())?;
        let host = authoring_host(&allowed);
        let mut setup = bridge_with_skills(&allowed, host.clone())?;
        call_authoring(
            &mut setup,
            "skills.scaffold",
            json!({"name": "known-draft", "description": AUTHORING_DESCRIPTION}),
        )?;

        // The plain headless policy leaves the action at ask; the lookup runs
        // first, so a typo is the lookup failure and not `permission.ask_timeout`.
        let workspace = workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, host)?;
        let error = call_authoring(&mut bridge, "skills.promote", json!({"name": "typo-draft"}))
            .err()
            .ok_or("an unknown draft must be a lookup failure")?;
        assert_eq!(error.code, ErrorCode::ToolUnknown);
        assert_eq!(error.details["declared"], json!(["known-draft"]));
        assert_eq!(error.details["name"], "typo-draft");
        assert!(
            error.message.contains("known-draft"),
            "the refusal names the declared drafts: {}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn authoring_a_draft_is_unlisted_and_a_promotion_is_visible_at_the_next_start() -> Fallible {
        let root = TempDir::new("capability-authoring-listed")?;
        let workspace = authoring_workspace(root.path())?;
        let host = authoring_host(&workspace);
        let mut bridge = bridge_with_skills(&workspace, host.clone())?;
        let name = "listed-probe";

        call_authoring(
            &mut bridge,
            "skills.scaffold",
            json!({"name": name, "description": AUTHORING_DESCRIPTION}),
        )?;
        // A draft is not a skill this host knows: the name is not in the catalog
        // the bridge read, so `skill.call` is a lookup failure, not a worker.
        let error = call_skill_envelope(
            &mut bridge,
            json!({"skill": name, "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a drafted skill must not be callable")?;
        assert_eq!(error.code, ErrorCode::ToolUnknown);

        call_authoring(&mut bridge, "skills.validate", json!({"name": name}))?;
        call_authoring(&mut bridge, "skills.promote", json!({"name": name}))?;

        // Nothing installs mid-session: the bridge that was built before the
        // promote still answers the lookup.
        let error = call_skill_envelope(
            &mut bridge,
            json!({"skill": name, "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("a promotion must not install into a live kernel")?;
        assert_eq!(error.code, ErrorCode::ToolUnknown);

        // The next kernel start reads the catalog again and now holds the name.
        // The scaffolded skill landed in the workspace layer, which S5.6's trust
        // lifecycle has not accepted yet, so the hit is its trust refusal rather
        // than the lookup failure that says the name is absent.
        let mut next = bridge_with_skills(&workspace, host)?;
        let error = call_skill_envelope(
            &mut next,
            json!({"skill": name, "tool": "run", "arguments": {}}),
        )
        .err()
        .ok_or("the next kernel start must list the promoted skill")?;
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert!(
            error.message.contains(name) && error.message.contains("not trusted"),
            "{}",
            error.message
        );
        Ok(())
    }

    #[test]
    fn authoring_a_rejected_draft_refuses_promote_until_a_new_draft_exists() -> Fallible {
        let root = TempDir::new("capability-authoring-rejected")?;
        let workspace = authoring_workspace(root.path())?;
        let host = authoring_host(&workspace);
        let mut bridge = bridge_with_skills(&workspace, host)?;
        let name = "rejected-promote";

        call_authoring(
            &mut bridge,
            "skills.scaffold",
            json!({"name": name, "description": AUTHORING_DESCRIPTION}),
        )?;
        call_authoring(
            &mut bridge,
            "skills.reject",
            json!({"name": name, "reason": "The instructions name no trap."}),
        )?;
        let error = call_authoring(&mut bridge, "skills.promote", json!({"name": name}))
            .err()
            .ok_or("a rejected draft must not promote")?;
        assert_eq!(error.code, ErrorCode::StateInvalidTransition);
        assert!(
            error.message.contains("scaffold a new draft"),
            "{}",
            error.message
        );
        assert!(
            !root
                .join(WORKSPACE_MARKER)
                .join("skills")
                .join(name)
                .exists(),
            "a refused promote leaves the catalog unchanged"
        );

        // A new scaffold replaces the rejected draft, which is what "until a
        // new draft exists" means.
        let replaced = call_authoring(
            &mut bridge,
            "skills.scaffold",
            json!({"name": name, "description": AUTHORING_DESCRIPTION}),
        )?;
        assert_eq!(replaced["state"], "draft");
        assert_eq!(
            authoring_record(root.path(), name)?,
            Some(DraftState::Draft)
        );
        call_authoring(&mut bridge, "skills.validate", json!({"name": name}))?;
        let promotion = call_authoring(&mut bridge, "skills.promote", json!({"name": name}))?;
        assert_eq!(promotion["state"], "promoted");
        assert!(
            root.join(WORKSPACE_MARKER)
                .join("skills")
                .join(name)
                .join("SKILL.toml")
                .is_file()
        );
        Ok(())
    }

    // ---------------------------------------------------------- skills.test

    /// A skill with one module and one test file, in the fixture's catalog.
    fn testable_skill(
        root: &Path,
        name: &str,
        tests: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let directory = worker_skill(
            &root.join("skills"),
            name,
            "run",
            false,
            "",
            "def run(args):\n    return args\n",
        )?;
        fs::write(directory.join("test_skill.py"), tests)?;
        Ok(directory)
    }

    /// A session log holding only its creation, and the sink over it.
    ///
    /// The creation is the root of the chain: a `skill.test` never starts one,
    /// so the log a `skills.test` writes into is one a session already owns.
    fn session_log(root: &Path) -> Result<(Arc<EventSink>, PathBuf), Box<dyn std::error::Error>> {
        let session = SessionId::parse("sess_0000000000000000000000000a")?;
        let path = root.join("events.sqlite");
        let mut store = Store::open(&path)?;
        store.append(&EventDraft::new(
            Timestamp::from_millis(1),
            Actor::User,
            Payload::SessionCreated {
                session,
                title: String::from("a skill test"),
            },
        ))?;
        Ok((Arc::new(EventSink::new(store, session)), path))
    }

    /// The host a `skills.test` test runs through: no launcher, one linter that
    /// answers deterministically, and the session log.
    fn test_host(
        root: &Path,
        events: Arc<EventSink>,
    ) -> Result<SkillHost, Box<dyn std::error::Error>> {
        Ok(SkillHost::for_workspace(root)
            .with_layers(Layers::new().with_global(root.join("skills")))
            .with_python(python_314())
            .with_temp(automata_testkit::tempdir::root()?)
            .with_linters([(Linter::Ruff, PathBuf::from("/bin/true"))])
            .with_events(events))
    }

    /// Call `skills.test` as a synchronous capability.
    fn call_skill_test(bridge: &mut Bridge, name: &str) -> Result<Value, ErrorEnvelope> {
        call_capability(bridge, "skills.test", json!({"name": name}))
    }

    /// One recorded result as the log holds it: suite, name, status, duration.
    type RecordedTest = (String, String, String, u64);

    /// Every `skill.test` fact in the log, in the order it was appended.
    fn recorded_tests(path: &Path) -> Result<Vec<RecordedTest>, Box<dyn std::error::Error>> {
        let store = Store::open(path)?;
        Ok(store
            .read_all()?
            .into_iter()
            .filter_map(|event| match event.payload {
                Payload::SkillTest {
                    suite,
                    name,
                    status,
                    duration_ms,
                    ..
                } => Some((
                    suite.as_wire().to_owned(),
                    name,
                    status.as_wire().to_owned(),
                    duration_ms,
                )),
                _ => None,
            })
            .collect())
    }

    #[test]
    fn skill_test_an_allowed_call_records_one_event_per_result() -> Fallible {
        let root = TempDir::new("skill-test-allow")?;
        testable_skill(
            root.path(),
            "probe-skill",
            "def test_one():\n    assert True\n\n\ndef test_two():\n    assert True\n",
        )?;
        let (events, log) = session_log(root.path())?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, test_host(root.path(), events)?)?;

        let value = call_skill_test(&mut bridge, "probe-skill")?;
        assert_eq!(value["clean"], true, "{value}");
        let results = value["results"]
            .as_array()
            .ok_or("the answer must carry its results")?;
        assert_eq!(results.len(), 3, "one entry per result: {value}");
        assert_eq!(results[0]["suite"], "tests");
        assert_eq!(results[0]["status"], "pass");
        assert_eq!(results[1]["name"], "test_skill.py::test_two");
        assert_eq!(results[2]["suite"], "linters");
        assert_eq!(results[2]["name"], "ruff");

        // The results are in the session's one log: the creation, then one fact
        // per test and per configured linter.
        let recorded = recorded_tests(&log)?;
        assert_eq!(recorded.len(), 3, "one event per result: {recorded:?}");
        assert_eq!(recorded[0].0, "tests");
        assert_eq!(recorded[0].1, "test_skill.py::test_one");
        assert_eq!(recorded[0].2, "pass");
        assert_eq!(recorded[1].1, "test_skill.py::test_two");
        assert_eq!(recorded[1].2, "pass");
        assert_eq!(recorded[2].0, "linters");
        assert_eq!(recorded[2].1, "ruff");
        assert_eq!(recorded[2].2, "pass");
        let store = Store::open(&log)?;
        assert_eq!(
            store.len()?,
            4,
            "the log holds the creation and the three results, and nothing else"
        );
        Ok(())
    }

    #[test]
    fn skill_test_a_denied_policy_writes_no_event() -> Fallible {
        let root = TempDir::new("skill-test-deny")?;
        testable_skill(
            root.path(),
            "deny-skill",
            "def test_one():\n    assert True\n",
        )?;
        let (events, log) = session_log(root.path())?;
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Deny,
                Scope::Session,
            )],
        )?;
        let workspace = Workspace::open(root.path())?.with_policy(policy);
        let mut bridge = bridge_with_skills(&workspace, test_host(root.path(), events)?)?;

        let error = call_skill_test(&mut bridge, "deny-skill")
            .err()
            .ok_or("a denied skills.test must not run the room")?;
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert!(
            error.message.contains("denied by the policy"),
            "{}",
            error.message
        );
        assert!(
            recorded_tests(&log)?.is_empty(),
            "a denial writes no result"
        );
        assert_eq!(
            Store::open(&log)?.len()?,
            1,
            "the log holds only its creation"
        );
        Ok(())
    }

    #[test]
    fn skill_test_a_failing_test_reds_the_call_and_is_recorded() -> Fallible {
        let root = TempDir::new("skill-test-fail")?;
        testable_skill(
            root.path(),
            "fail-skill",
            "def test_green():\n    assert True\n\n\ndef test_red():\n    assert False, \"two\"\n",
        )?;
        let (events, log) = session_log(root.path())?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, test_host(root.path(), events)?)?;

        let error = call_skill_test(&mut bridge, "fail-skill")
            .err()
            .ok_or("a failing test must red the call")?;
        assert_eq!(error.code, ErrorCode::GateFailed, "{:?}", error.code);
        assert_eq!(error.details["code"], "gate.failed");
        assert_eq!(error.details["class"], "terminal");
        assert_eq!(
            error.details["result"], "test_skill.py::test_red",
            "the refusal names the result that failed"
        );

        // The whole suite is recorded, the passing test included, so the log
        // answers what ran and not only what failed.
        let recorded = recorded_tests(&log)?;
        assert_eq!(recorded.len(), 3, "{recorded:?}");
        assert_eq!(recorded[0].2, "pass");
        assert_eq!(recorded[1].2, "fail");
        assert_eq!(recorded[1].1, "test_skill.py::test_red");
        assert_eq!(recorded[2].0, "linters");
        Ok(())
    }

    #[test]
    fn skill_test_a_missing_linter_is_skipped_and_reds_the_call() -> Fallible {
        let root = TempDir::new("skill-test-linter")?;
        testable_skill(
            root.path(),
            "linter-skill",
            "def test_one():\n    assert True\n",
        )?;
        let (events, log) = session_log(root.path())?;
        let missing = root.path().join("no-such-ruff");
        let workspace = worker_workspace(root.path())?;
        let host = test_host(root.path(), events)?.with_linters([(Linter::Ruff, missing)]);
        let mut bridge = bridge_with_skills(&workspace, host)?;

        let error = call_skill_test(&mut bridge, "linter-skill")
            .err()
            .ok_or("a skipped linter is not a pass")?;
        assert_eq!(error.code, ErrorCode::GateCannotRun, "{:?}", error.code);
        assert_eq!(error.details["class"], "needs-human");
        let recorded = recorded_tests(&log)?;
        assert_eq!(
            recorded.len(),
            2,
            "the test and the linter are both recorded"
        );
        assert_eq!(recorded[1].0, "linters");
        assert_eq!(recorded[1].2, "skipped");
        Ok(())
    }

    #[test]
    fn skill_test_an_empty_suite_is_refused_as_schema_invalid() -> Fallible {
        // S5.5g's rule, through the verb: a test file with no `test_*`
        // function measures nothing, so the room refuses it rather than
        // reporting a suite of zero tests clean. The two edges S5.5g pinned are
        // asserted here as the envelope a cell reads: the code is
        // `schema.invalid` and the class is `terminal`.
        let root = TempDir::new("skill-test-empty")?;
        testable_skill(root.path(), "empty-skill", "def helper():\n    return 1\n")?;
        let (events, log) = session_log(root.path())?;
        let workspace = worker_workspace(root.path())?;
        let mut bridge = bridge_with_skills(&workspace, test_host(root.path(), events)?)?;

        let error = call_skill_test(&mut bridge, "empty-skill")
            .err()
            .ok_or("a suite of zero tests must be refused")?;
        assert_eq!(error.code, ErrorCode::SchemaInvalid, "{:?}", error.code);
        assert_eq!(error.details["code"], "schema.invalid");
        assert_eq!(error.details["class"], "terminal");
        assert!(error.message.contains("zero tests"), "{}", error.message);
        assert!(
            recorded_tests(&log)?.is_empty(),
            "a refused room writes no result"
        );
        Ok(())
    }

    #[test]
    fn every_headless_namespace_has_a_module_prompt() -> Fallible {
        let root = TempDir::new("headless-module-prompts")?;
        let workspace = Workspace::open(root.path())?;
        let bridge = bridge_with_skills(&workspace, activation_host(root.path()))?;
        let prompts: std::collections::BTreeMap<&str, &str> = bridge.module_prompts().collect();
        for schema in bridge.schemas() {
            let namespace = schema.namespace();
            let Some(prompt) = prompts.get(namespace) else {
                return Err(format!("namespace `{namespace}` has no module prompt").into());
            };
            assert!(
                prompt.starts_with(&format!("### ai.{namespace}\n")),
                "namespace `{namespace}` prompt heading is wrong: {prompt:?}"
            );
        }
        assert!(prompts.contains_key("skills"), "{prompts:?}");
        assert!(prompts.contains_key("skill"), "{prompts:?}");
        Ok(())
    }
}
