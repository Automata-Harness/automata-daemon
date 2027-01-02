//! `replen run`: one task, one turn loop, one kernel, no TUI.
//!
//! `P1.10`'s third work bullet, and the thing that makes the harness
//! end-to-end: a task typed at the command line reaches a model, the model's
//! Python runs in a real interpreter, the result comes back, and the whole run
//! is written to the event log rather than only to stdout.
//!
//! # What actually happens, in order
//!
//! 1. The provider is admitted. `ADR-0011` splits the question from the
//!    conformance table: admission asks whether the `[providers.catalog]` entry
//!    declares a `kind` this build has an adapter for, and whether
//!    `[routing.approved]` lists the provider. A provider nobody has written a
//!    fixture for is admitted with the conservative capability record, and the
//!    name is a label rather than a permission. The conformance table's one
//!    remaining refusal is a row whose fixtures **fail**, because a failing
//!    fixture is evidence against a provider rather than an absence of evidence
//!    for it.
//! 2. The transport for the admitted kind is built. `mock` plays a recorded
//!    script; every other kind sends through the one live transport, which is
//!    `replen-net`'s client behind an endpoint policy derived from the entry's
//!    `base_url`. A live kind whose entry names no endpoint is refused **naming
//!    the missing field**, because "this entry has no `base_url`" is actionable
//!    and "the provider is not runnable" does not say what to write. R2.7 built
//!    the client; R2.15 is the seam that sends through it; this item makes the
//!    call authenticated and puts the network mode under configuration.
//! 3. A budget ledger is opened with one credit per model call the run may
//!    make, so the loop cannot spend what nobody promised.
//! 4. The capability host is built: the workspace, the bridge (`replen-bridge`,
//!    the daemon's registry) and the reserved namespace names a skill may not
//!    take. `replen run` used to answer a cell with `NoCapabilities`; a cell can
//!    now call `ai.fs.read` and `ai.capability.list()`, and a class the run
//!    denies is a `permission.denied` rather than an `internal.unexpected`
//!    (`crates/replen-cli/src/capability.rs` states the policy and its source).
//! 5. A kernel is spawned: `python3 -m replen_runtime`, in its own process group,
//!    with an allowlisted environment. It is the only tool the model gets. The
//!    `replen-sandbox-exec` launcher stands in front of the interpreter and applies
//!    the kernel profile before the interpreter runs; a launcher that is not
//!    built, or cannot apply the ruleset, is a refusal that exits 2 and starts no
//!    cell. There is no fall-through to an unconfined kernel.
//! 6. [`replen_base::replen_agent::Agent`] runs the turn loop. A turn that asks for `repl` has
//!    its cell executed by that kernel, and the digest of the cell - not the
//!    bytes - is what the model is told.
//! 7. The run's facts are appended to
//!    `<root>/<marker>/sessions/<id>/events.sqlite`: the prompt, one model call
//!    per turn with its usage and settlement, one tool call per dispatch - with
//!    the cell it ran, or with the error that stopped it - and one `context.compacted` per repair the loop made, with
//!    the boundary `replen-context` recorded. A dispatch that failed is still a
//!    dispatch: a log that said the model never asked is a log that disagrees
//!    with the transcript the model is reasoning over. A compaction is the same
//!    argument one step earlier: it changed what the model would read, so a log
//!    without it cannot explain the request that followed. The events are
//!    written in one pass after the run - every model call, then every
//!    dispatch - and each is caused by the line before it, so the cause chain
//!    is the report's order rather than a wall-clock one.
//! 8. A digest is printed and the exit code says what happened.
//!
//! Steps 2 to 7 write the run's names under `<root>/<marker>/sessions/<id>/`: the
//! provider's response bodies in `http/<run>/`, the cells' artifacts in
//! `out/`, the kernel's stderr log, and the event log. That directory is
//! inside the workspace a cell's `bash()` can write, so a previous run can
//! leave a link at any of them. The run opens the session path once from the
//! workspace descriptor with `O_NOFOLLOW` at every component and keeps the
//! descriptor: the body directory, the stderr log and the event log are
//! created through it. A link at a body file, the stderr log or the event log
//! is dropped and the file is created fresh; a link at the `http` directory is
//! `AncestorSymlink`, and a link on the session path is `AncestorSymlink` too
//! (`RootMoved` at `out/`), which is exit 2.
//!
//! The event log is then reopened for writing through
//! [`Store::open_verified`], not by handing SQLite the anchored path. SQLite
//! derives its `-wal` and `-shm` siblings from the name it is given, and its
//! Unix VFS opens them with `O_NOFOLLOW`: that cannot refuse a hardlink, and
//! the probes in this item show the anchored path did not refuse a symlink at
//! `-wal` either. A cell could leave `events.sqlite-wal` naming a file outside
//! the session and the writer had no refusal for the name. The verified open
//! resolves the log and both siblings once through the session directory's
//! descriptor, refuses a symlink, a non-regular file or a file with more than
//! one name at any of them with the store's typed error naming the path, and
//! only then hands SQLite a path that re-enters that descriptor.
//!
//! # One run, one body directory
//!
//! `<run>` is the run id this run writes into its own event log, so a reader
//! holding the log can name the directory instead of guessing which run wrote
//! which body. It has to be there: `replen-net`'s client starts its body counter
//! at zero, and this verb builds one client per run, so a shared directory had
//! every run's first body at `body-0.bin` and the second run replaced the
//! first, while the first run's `body-1..N` survived beside a shorter set and
//! looked current.
//!
//! The directory is created and the run's id is minted **before** the
//! transport exists, and [`collect_body_runs`] removes every older run's set
//! except the newest `RETAINED_RUN_LOGS` - 1 at the same point. The policy, and
//! why three runs, is stated in `docs/providers.md`; the count lives in
//! `replen_base::replen_kernel::artifact`, because the daemon applies the same rule to its
//! per-run logs and two copies of one count drift. This verb passes only the
//! shape of its own names. A collection that cannot remove a directory is a
//! refusal that exits 2, not a warning: a cleanup that fails silently is how a
//! disk fills.
//!
//! # One run at a time per session, across both entry points
//!
//! "Older runs" is a rule about finished runs, so this verb takes the session's
//! run lock before it mints an id: [`run_lock`] opens `<id>/run.lock` through
//! the session descriptor and holds an exclusive `flock` on it for the length
//! of the run. A second run in the same session is refused with exit 2 and the
//! holder's name, which is what keeps a live set from being a collection
//! candidate.
//!
//! The daemon's session writer takes the same file for the same session, so a
//! daemon run and a headless run are not two writers over the session directory
//! and its artifact tree: the second entry is refused, and `docs/protocol.md`
//! states the rule (`protocol.invalid_request` for the daemon, exit 2 for this
//! verb). The lock records who holds it (`daemon <pid>` or `replen-run <pid>`), so
//! a refusal names the first entry rather than "another run". The kernel
//! releases the lock when the process exits, so a crashed writer blocks nothing
//! that follows it.
//! A session the daemon created is named by its identifier, which `--session`
//! accepts and spells canonically, so this verb writes that same directory and
//! takes the same `run.lock`: the identifier's accepted spellings are more than
//! one, and the daemon writes the canonical one.
//!
//! # One credential, resolved once, sent and registered
//!
//! A live run asks `replen-secrets` for the provider's credential once. That one
//! value does both jobs: the adapter's header carries it on every request
//! (`Authorization: Bearer` for the `[OI]` shape, `x-api-key` for messages), and
//! it is registered with `replen-net`'s client and with the Context compiler's
//! filter, so a refusal, a log line or a summary that quotes it is redacted.
//! The value is never passed on a command line, written to an environment
//! variable, put in an event or printed: `replen auth set` owns the writing half.
//!
//! A hosted provider with no credential in any source is a refusal naming the
//! provider and the command that fixes it, not a request that reaches the wire
//! without one. `local` is the exception: a server on this machine may be
//! configured without a credential, so a missing value there means "no header"
//! rather than a refusal. An empty stored value is refused for every kind,
//! because `replen auth set` refuses an empty input and an empty bearer token is a
//! malformed request, not an unauthenticated one. `mock` is exempt by
//! construction: it answers from a script and authenticates nothing.
//!
//! # The network mode is a setting
//!
//! `[providers] network` defaults to `on` and takes the layer precedence
//! `replen-config` defines; `--network off` (or `--offline`) overrides every layer
//! and `--set providers.network=off` is the session layer. `off` refuses a live
//! provider **by name**, before an endpoint policy, a credential or a socket
//! exists, and says what it refused. `NetworkMode::On` does not widen the
//! target policy: `replen-net` still checks the host, the port, the path scheme and
//! every resolved address.
//!
//! # The audit trail is inside the grant it records
//!
//! Step 6's log lives at `<root>/<marker>/sessions/<id>/events.sqlite`, and the
//! kernel profile grants the workspace read-write. A cell can therefore open,
//! rewrite or delete its own event log, its artifact tree and its kernel log.
//! The separate grant on the session state adds nothing while the state sits
//! inside the workspace, because landlock is an allowlist and has no "allow the
//! workspace except this directory". So the log this verb writes is a record of
//! what happened, not a record the code it records cannot alter, and nothing
//! here claims otherwise. Closing the gap means keeping the session directory
//! outside the workspace grant; `Profile::kernel` already takes it as a
//! separate grant for that reason, and `crates/replen-sandbox/src/profile.rs`
//! states the residual where the profile is built. `SPEC.md` section 3 puts
//! `sessions/` under the marker, so moving it is a layout decision rather than a
//! local edit.
//!
//! The runtime package and the venv are the same shape: this checkout keeps
//! them inside the workspace, so the profile records them as writable through
//! the workspace grant instead of writing a read-only grant that landlock would
//! absorb. A runtime outside the workspace (`REPLEN_PYTHON_PATH`) is granted
//! read-only for real, and `spawn_kernel` passes it to the profile so the
//! launcher can let the interpreter read it.
//!
//! # What is scripted, and what is not
//!
//! The scripted transport plays a recorded two-turn script when the provider is
//! `mock`: one `repl` call, then one answer. The *model* is therefore a fixture;
//! the kernel, the ledger, the loop, the cancellation path and the event log are
//! real. That is the honest split: the offline gate has no key and no model.
//!
//! Every other kind runs the same loop over `replen-net`, and that path is proved
//! without the internet: the tests point a `local` entry at a listener on
//! `127.0.0.1`, which answers with a recorded body. The request goes through the
//! real client and the real socket, so what is proved is the boundary rather
//! than a call to a double. A private address is refused before the socket,
//! naming the host. `docs/providers.md` says the same thing about the two
//! transports.
//!
//! # The permission every live call asks
//!
//! A live turn is an outbound provider request, and `docs/permissions.md`
//! classifies that as `model.call` under the `spend` class (default `deny`)
//! plus `net.http` for the endpoint. Every live provider is wrapped in the
//! pre-spend gate (`crate::cli::spend`) before the agent loop can call it: the gate
//! asks the same workspace broker for `model.call` and `net.http` before the
//! adapter builds a request. A missing grant, a denied rule or an `ask` with no
//! client is a typed `Error::Denied` with remediation and an audited
//! `permission.asked`/`permission.answered` pair; the request never leaves and
//! the budget reservation is released. The scripted mock path is unchanged.
//!
//! # The capability policy the run declares
//!
//! A cell's `ai.*` calls are a different question, and there the run does ask.
//! `crates/replen-cli/src/capability.rs` declares one policy over the whole action
//! vocabulary: `read` and `release` allowed, `network`, `spend` and `remote`
//! denied, and `mutate` - whose class default is `ask` - left to the broker's
//! no-client rule, which turns it into `permission.ask_timeout`. That is the
//! code whose documented action is "resolve ask to deny; record the timeout",
//! so a decision that would need a person is a typed refusal by name. The
//! source is that file, compiled into the binary - not the workspace's
//! the marker's `permissions.toml`, which a headless run does not read. That is
//! deliberate: a repository holds the files the model edits, so a table the
//! repository can write must not be what grants the model power over it. The
//! policy is applied as a broker layer, and a broker meets its layers
//! restrictively (`SPEC.md` section 4), so even a later caller that did apply
//! the workspace's tables would find they can only narrow this one.
//!
//! The sandbox grants are not changed by any of this: the kernel profile is
//! still `Profile::kernel_with_roots`, the cell still holds only its workspace
//! and its session, and the bridge is the audited surface over that kernel
//! rather than a way around it. A model that needs to change a file uses
//! `bash()` in the cell, where the landlock grant is the boundary and every
//! write stays inside the workspace; the `ai.fs` write capabilities stay the
//! broker's to refuse, which is what makes the refusal mean something.
//!
//! # Exit codes
//!
//! 0 when the model answered and every call it dispatched succeeded, 1 when it
//! did not: a stop that is not an answer (a limit, the budget, a cancellation, a
//! truncation), or an answer reached after a tool call failed. A run whose only
//! tool call failed did not do the work, and a digest that reported it as a
//! success would be the same lie as a log with no tool call in it. 2 is a run
//! that could not start at all: a usage error, a refused provider, or a kernel
//! that would not come up. The three are the same three every verb here uses.
//!
//! # What the digest covers, and what `replen replay` covers
//!
//! The digest is a summary of this run: the stop reason, the token totals, the
//! cells, the calls, and what the model said. It is not a fingerprint of the log.
//! `replen replay --assert-identical` folds the log twice and compares the
//! *projection* counts, which is a determinism check: it would still say
//! `identical` if a payload had been rewritten to a falsehood, because the
//! fingerprint does not read payload text. The payloads themselves are asserted
//! by `crates/replen-cli/tests/run.rs`, which reads the log and checks the nine
//! facts of a run one by one (the last saves the redacted conversation for
//! resume and fork).
//!
//! # What a cancellation does, and does not, stop
//!
//! [`replen_base::replen_agent::Tools::abort`] tears the kernel down, which kills its process
//! group, so a cell that was running when the token fired does not outlive the
//! run. What is not wired yet is *interrupting* a cell from another thread
//! through [`replen_base::replen_kernel::CancelHandle`]: the loop is single-threaded here, so a
//! cancel arriving during a cell is observed when the cell returns. That is a
//! gap in this verb, not in the kernel, and it is reported rather than papered
//! over.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use replen_base::replen_agent::{
    Agent, Cancel, Clock, Context, Limits, Millis, ModulePrompt, Sink, SystemClock, ToolError,
    ToolOutput, ToolRequest, Tools,
};
use replen_base::replen_bridge::Bridge;
use replen_base::replen_budget::{Attribution, Ledger, PoolConfig};
use replen_base::replen_config::{
    EffectiveProviders, Layers, Network, ProviderKind, TrustGate, WorkflowLayers, resolve,
};
use replen_base::replen_core::{RunId, SessionId, WORKSPACE_MARKER};
use replen_base::replen_errors::ErrorCode;
use replen_base::replen_events::{
    Actor, CredentialOutcome, CredentialSource, EventDraft, Payload, Timestamp,
};
use replen_base::replen_kernel::artifact::{RunLogKind, RunLogName, collect_run_logs};
use replen_base::replen_kernel::{
    ArtifactStore, CellOutcome, CellResult, CellStatus, Deadline, Kernel, Launcher, SessionDir,
    SessionFile, SpawnSpec,
};
use replen_base::replen_permissions::{Decision, Rule, Scope};
use replen_base::replen_provider::{
    AdapterKind, Admitted, Content, Conversation, Error, HttpRequest, Message, NetTransport,
    NetworkMode, Part, Provider, ReasoningBlock, ReasoningEffort, Refusal, Response, Role, Routed,
    Scripted, ScriptedTransport, ToolCall, ToolDefinition, Transport, admit,
};
use replen_base::replen_sandbox::Profile;
use replen_base::replen_secrets::{
    AuditRecord, Broker, ProviderEntry, Redactor, Resolved, Secret, SecretError,
};
use replen_base::replen_skills::{
    Catalog, Layers as SkillLayers, OverlaySpec, PreparedOverlays, ReservedNamespaces,
};
use replen_base::replen_store::{LogIdentity, Store};

use crate::cli::capability::PermissionProfile;
use crate::cli::output;
use crate::cli::run_schema::{Events, OutputMode};
use crate::cli::session::session_component;

/// The usage text.
pub const USAGE: &str = "\
usage: replen run <task> [options]

Run one task with no terminal UI: the model is asked once, the tool calls it
makes are executed by a real Python kernel, and the run's facts are appended to
the session's event log.

options:
  --provider <name>    the provider to run against (default: mock); its
                       `[providers.catalog]` entry declares the kind and
                       `[routing.approved]` must list it
  --model <name>       the model id the provider registers (default: the
                       entry's `default_model`)
  --root <dir>         the workspace root (default: the current directory)
  --session <id>       the session whose log the run appends to (at most 15
                       bytes: the identifier is derived from the name)
  --workflow <name>    start this workflow document for the run, before the
                       turn loop (default: none); `--item` is required with it
  --item <id>          the board item the workflow runs for; its `workflow:`
                       line is written by the workflow host, not by this verb
  --turns <n>          how many model calls the run may make (default: 24)
  --allow-failed-calls exit 0 when the model answered even if a cell failed;
                       by default any failed call exits 1
  --network <on|off>   whether a live provider may open a socket (default:
                       `providers.network`, which defaults to on)
  --offline            shorthand for `--network off`
  --set <key>=<value>  a session setting, the highest configuration layer;
                       repeatable (for example `--set providers.network=off`)
  --allow <action>:<pattern>
                       grant one capability on the command line, for this run
                       only; repeatable (for example `--allow fs.write:src/**`).
                       Never read from a workspace file: a repository cannot
                       grant a model power over itself by writing one
  --effort <level>     reasoning effort for every model call: low, medium,
                       high or max (default: the provider's own default)
  --output <mode>      text (default), json (one result object) or
                       stream-json (one versioned event per line)
  --config <dir>       use `<dir>` as the explicit global configuration layer
  --cwd <dir>          explicit working directory and workspace root (same as
                       `--root`; the last one given wins)
  --permission-profile <profile>
                       standard (default), read-only or workspace-write: the
                       policy the cell's capability host declares for this run
  --attach <path|url>  attach a prompt file (text is bounded and embedded;
                       image files become data URLs; http/data image URLs are
                       kept) or image URL; repeatable
  --create             require this session to be new; refuse an existing one
  --resume <session>   resume an existing session and carry its saved
                       conversation into this run
  --continue           resume the most recent session in the workspace
  --fork <session>     copy an existing session's conversation into a new
                       session named by `--session` (which must differ)
  --fallback-model <m> retry a pre-response provider failure once on model `m`
                       and continue on it after a fallback
  --max-time <ms>      wall-clock bound for the whole run
  --max-tokens <n>     weighted-token bound for the whole run
  --max-tool-calls <n> tool-dispatch bound for the whole run
  --cancel-after <ms>  cancel the run's cancel token after `ms` milliseconds
  -h, --help           this text

exit codes:
  0  the model answered and every call it dispatched succeeded
  1  the run did not: a stop that is not an answer, a limit/cancel, or a call
     that failed
  2  the run could not start or was refused: usage, config, trust, provider
     admission, lock, kernel, or a pre-spend permission refusal
";

/// The model the scripted transport registers when neither `--model` nor the
/// catalogue entry names one.
const MOCK_MODEL: &str = "mock-model";

/// The base URL the scripted transport pretends to live at.
const MOCK_BASE_URL: &str = "https://mock.invalid/v1";

/// The one tool the model is offered, which is the whole capability surface.
const REPL: &str = "repl";

/// What the model reads about `repl` on every request.
///
/// One line, and the rule in miniature: batching, the digest, and a `bash()`
/// that is awaited rather than polled. The argument schema is not here - it
/// travels once, in the request's tool list - so this line cannot grow with the
/// capability surface (`SPEC.md` section 6 mechanisms 1 and 2). The discovery
/// clause is the daemon's: `replen run` now assembles the same capability host, so
/// `ai.capability.list()` is a catalog the headless run can reach (`A6.37`).
const REPL_DESCRIPTION: &str = "run Python in the session's kernel; one cell is one step, so \
                                 stack the calls; the reply is a digest with a byte count and \
                                 the artifact path; wait() bash() in the cell; \
                                 ai.capability.list() names the catalog";

/// The session a run appends to when `--session` is not given.
const DEFAULT_SESSION: &str = "headless";

/// The default bound on the run's model calls.
const DEFAULT_TURNS: u32 = 24;

/// Options of the production headless surface: output, sessions, policy and
/// guards. Grouped so `Invocation`'s original fields and their tests stay
/// readable and a new automation knob is one member here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// The result/event output format.
    pub output: OutputMode,
    /// An explicit global configuration layer, when `--config` named one.
    pub config: Option<PathBuf>,
    /// The capability policy profile for the cell.
    pub permission_profile: PermissionProfile,
    /// Prompt attachments: local files or image URLs.
    pub attachments: Vec<String>,
    /// Require the session to be new.
    pub create: bool,
    /// Resume this existing session.
    pub resume: Option<String>,
    /// Resume the most recent session in the workspace.
    pub continue_session: bool,
    /// Fork this existing session into `Invocation::session`.
    pub fork: Option<String>,
    /// Fallback model for a pre-response provider failure.
    pub fallback_model: Option<String>,
    /// Wall-clock bound in milliseconds.
    pub max_time_ms: Option<u64>,
    /// Weighted-token bound.
    pub max_tokens: Option<u64>,
    /// Tool-call bound.
    pub max_tool_calls: Option<u32>,
    /// Cancel the token after this many milliseconds.
    pub cancel_after_ms: Option<u64>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            output: OutputMode::Text,
            config: None,
            permission_profile: PermissionProfile::Standard,
            attachments: Vec::new(),
            create: false,
            resume: None,
            continue_session: false,
            fork: None,
            fallback_model: None,
            max_time_ms: None,
            max_tokens: None,
            max_tool_calls: None,
            cancel_after_ms: None,
        }
    }
}

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The task, verbatim.
    pub task: String,
    /// The provider name.
    pub provider: String,
    /// The model id, when `--model` named one.
    pub model: Option<String>,
    /// The workspace root.
    pub root: PathBuf,
    /// The session whose log the run appends to.
    pub session: String,
    /// How many model calls the run may make.
    pub turns: u32,
    /// Whether an answered run exits 0 despite failed calls.
    pub allow_failed_calls: bool,
    /// The direct network flag, when `--network` or `--offline` named one. It
    /// wins over `providers.network` in every layer.
    pub network: Option<Network>,
    /// Session settings (`--set key=value`), the highest configuration layer.
    pub flags: Vec<(String, String)>,
    /// The operator's own grants (`--allow <action>:<pattern>`), this run only.
    ///
    /// Command-line only by design: the headless policy is compiled into the
    /// binary and a workspace table is never read for a grant, because a
    /// repository holds the files the model edits. Each entry is the same
    /// grammar a settings table uses, parsed when the flag is read.
    pub allow: Vec<String>,
    /// The workflow document the run starts before its turn loop, when
    /// `--workflow` named one.
    pub workflow: Option<String>,
    /// The board item the workflow runs for, when `--item` named one.
    pub item: Option<String>,
    /// The reasoning effort (`low`, `medium`, `high`, `max`) for every model call.
    pub effort: Option<ReasoningEffort>,
    /// The production surface options (output, session mode, policy, guards).
    pub options: RunOptions,
}

/// The entry point, so `main` stays one line per verb.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    match parse(args) {
        Ok(Some(invocation)) => run(&invocation),
        Ok(None) => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("replen run: {error}\n\n{USAGE}"));
            ExitCode::from(2)
        }
    }
}

/// Parse the arguments after `replen run`.
///
/// `Ok(None)` is `--help`. A run with no task is an error rather than a help
/// screen: a verb that was named without the thing it runs did nothing, and it
/// must not exit 0.
fn parse<I, S>(args: I) -> Result<Option<Invocation>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let mut task: Option<String> = None;
    let mut provider = String::from("mock");
    let mut model: Option<String> = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut session = String::from(DEFAULT_SESSION);
    let mut turns = DEFAULT_TURNS;
    let mut allow_failed_calls = false;
    let mut network: Option<Network> = None;
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut allow: Vec<String> = Vec::new();
    let mut workflow: Option<String> = None;
    let mut item: Option<String> = None;
    let mut effort: Option<ReasoningEffort> = None;
    let mut options = RunOptions::default();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        if apply_option(&mut options, arg, &mut args)? {
            continue;
        }
        match arg {
            "-h" | "--help" => return Ok(None),
            "--provider" => provider = value(&mut args, "--provider")?,
            "--model" => model = Some(value(&mut args, "--model")?),
            "--root" | "--cwd" => root = PathBuf::from(value(&mut args, arg)?),
            "--session" => session = value(&mut args, "--session")?,
            "--workflow" => workflow = Some(value(&mut args, "--workflow")?),
            "--item" => item = Some(value(&mut args, "--item")?),
            "--effort" => {
                let text = value(&mut args, "--effort")?;
                effort = Some(
                    ReasoningEffort::from_catalogue(&text).map_err(|error| error.to_string())?,
                );
            }
            "--turns" => {
                let text = value(&mut args, "--turns")?;
                turns = text
                    .parse::<u32>()
                    .map_err(|_| format!("`--turns {text}` is not a count of model calls"))?;
            }
            "--allow-failed-calls" => allow_failed_calls = true,
            "--network" => network = Some(parse_network(&value(&mut args, "--network")?)?),
            "--offline" => network = Some(Network::Off),
            "--set" => flags.push(parse_setting(&value(&mut args, "--set")?)?),
            "--allow" => {
                let text = value(&mut args, "--allow")?;
                // Parsed now, at the flag, so a bad grant is a usage error
                // (exit 2) before any provider is reached - not a run that
                // starts and then refuses to build its policy.
                check_allow(&text)?;
                allow.push(text);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => {
                if task.is_some() {
                    return Err(format!(
                        "`{other}` is a second task; `replen run` runs one, and a second \
                         argument is never what was meant"
                    ));
                }
                task = Some(other.to_owned());
            }
        }
    }

    let task =
        task.ok_or_else(|| String::from("run needs a task; a run of nothing would prove nothing"))?;
    check_session_name(&session)?;
    check_session_options(&session, &options)?;
    if turns == 0 {
        return Err(String::from("`--turns 0` would make no model call at all"));
    }
    check_workflow_item(workflow.as_deref(), item.as_deref())?;

    Ok(Some(Invocation {
        task,
        provider,
        model,
        root,
        session,
        turns,
        allow_failed_calls,
        network,
        flags,
        allow,
        workflow,
        item,
        effort,
        options,
    }))
}

/// Apply one option that only fills in the `RunOptions` table.
///
/// Returns false when the argument is not one of those options, so the caller
/// can keep matching the flags that bind a top-level field.
fn apply_option<I, S>(options: &mut RunOptions, arg: &str, args: &mut I) -> Result<bool, String>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    match arg {
        "--output" => {
            options.output = OutputMode::parse(&value(args, "--output")?)?;
        }
        "--config" => options.config = Some(PathBuf::from(value(args, "--config")?)),
        "--permission-profile" => {
            options.permission_profile =
                PermissionProfile::parse(&value(args, "--permission-profile")?)?;
        }
        "--attach" => {
            let attachment = value(args, "--attach")?;
            if attachment.is_empty() {
                return Err(String::from("`--attach` needs a non-empty path or URL"));
            }
            options.attachments.push(attachment);
        }
        "--create" => options.create = true,
        "--resume" => options.resume = Some(value(args, "--resume")?),
        "--continue" => options.continue_session = true,
        "--fork" => options.fork = Some(value(args, "--fork")?),
        "--fallback-model" => {
            options.fallback_model = Some(value(args, "--fallback-model")?);
        }
        "--max-time" => {
            let text = value(args, "--max-time")?;
            options.max_time_ms = Some(
                text.parse::<u64>()
                    .map_err(|_| format!("`--max-time {text}` is not a number of milliseconds"))?,
            );
        }
        "--max-tokens" => {
            let text = value(args, "--max-tokens")?;
            options.max_tokens =
                Some(text.parse::<u64>().map_err(|_| {
                    format!("`--max-tokens {text}` is not a count of weighted tokens")
                })?);
        }
        "--max-tool-calls" => {
            let text = value(args, "--max-tool-calls")?;
            options.max_tool_calls =
                Some(text.parse::<u32>().map_err(|_| {
                    format!("`--max-tool-calls {text}` is not a count of dispatches")
                })?);
        }
        "--cancel-after" => {
            let text = value(args, "--cancel-after")?;
            options.cancel_after_ms =
                Some(text.parse::<u64>().map_err(|_| {
                    format!("`--cancel-after {text}` is not a number of milliseconds")
                })?);
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Validate the workflow and board item pair before a run.
fn check_workflow_item(workflow: Option<&str>, item: Option<&str>) -> Result<(), String> {
    match (workflow, item) {
        (Some(name), Some(id)) => {
            replen_base::replen_plan::workflow::WorkflowName::parse(name)
                .map_err(|error| format!("`--workflow {name}` is not a workflow name: {error}"))?;
            check_item_id(id)?;
        }
        (Some(_), None) => {
            return Err(String::from(
                "`--workflow` names a graph and `--item` names the board item it runs for; \
                 this run has no item",
            ));
        }
        (None, Some(_)) => {
            return Err(String::from(
                "`--item` names a board item for `--workflow`; without a workflow it would \
                 start nothing",
            ));
        }
        (None, None) => {}
    }

    Ok(())
}

/// Validate the session and automation option combination before a run.
///
/// The four session operations are mutually exclusive where they mean
/// different things: create, resume, continue, fork, or the default append.
/// Fork needs a distinct new target; the rest are checked here so a conflict
/// is a usage error (exit 2) and never a half-created session directory.
fn check_session_options(session: &str, options: &RunOptions) -> Result<(), String> {
    let selected = usize::from(options.resume.is_some())
        + usize::from(options.continue_session)
        + usize::from(options.fork.is_some());
    if selected > 1 {
        return Err(String::from(
            "`--resume`, `--continue` and `--fork` are different ways to pick a session;              give at most one",
        ));
    }
    if options.create && selected > 0 {
        return Err(String::from(
            "`--create` requires a new session and cannot be combined with `--resume`,              `--continue` or `--fork`",
        ));
    }
    if options.continue_session && session != DEFAULT_SESSION {
        return Err(String::from(
            "`--continue` picks the most recent session; do not also name `--session`",
        ));
    }
    if let Some(source) = &options.resume {
        check_session_name(source)?;
        if session != DEFAULT_SESSION && session != source {
            return Err(format!(
                "`--resume {source}` names the session to resume; drop `--session {session}`"
            ));
        }
    }
    if let Some(source) = &options.fork {
        check_session_name(source)?;
        if session_component(source) == session_component(session) {
            return Err(format!(
                "`--fork {source}` copies a session into a new one; name a new target with                  `--session <new>`"
            ));
        }
    }
    if options.fallback_model.as_deref().is_some_and(str::is_empty) {
        return Err(String::from("`--fallback-model` needs a model id"));
    }
    for attachment in &options.attachments {
        if attachment.contains('\0') {
            return Err(String::from(
                "`--attach` names a path or URL; it cannot contain a NUL byte",
            ));
        }
    }
    Ok(())
}

/// Which session operation a run performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionMode {
    /// Append to an existing session or create it when absent.
    Append,
    /// Require a new session.
    Create,
    /// Continue an existing session.
    Resume,
    /// Continue the newest existing session.
    Continue,
    /// Copy an existing session's conversation into a new session.
    Fork,
}

impl SessionMode {
    const fn label(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Create => "create",
            Self::Resume => "resume",
            Self::Continue => "continue",
            Self::Fork => "fork",
        }
    }
}

/// The session a run resolved to, its mode and the history it inherited.
struct SessionPlan {
    name: String,
    mode: SessionMode,
    source: Option<String>,
    history: Option<Conversation>,
}

/// The directory one session's state lives in.
fn session_dir_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session_component(session))
}

/// Open a session log read-only, with the verified copy the replay verb uses.
fn open_log_read_only(root: &Path, session: &str) -> Result<Store, String> {
    let path = log_path(root, session);
    let scratch = root.join(WORKSPACE_MARKER).join("sessions");
    Store::open_verified_read_only(&path, scratch).map_err(|error| {
        if let replen_base::replen_store::StoreError::Io { error: cause, .. } = &error
            && cause.kind() == std::io::ErrorKind::NotFound
        {
            return format!("session `{session}` has no event log at {}", path.display());
        }
        format!("the session `{session}` event log: {error}")
    })
}

/// The newest session directory with an event log.
fn latest_session(root: &Path) -> Result<Option<String>, String> {
    let directory = root.join(WORKSPACE_MARKER).join("sessions");
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "list the session directory {}: {error}",
                directory.display()
            ));
        }
    };
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "read a session directory entry in {}: {error}",
                directory.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "inspect a session directory entry in {}: {error}",
                directory.display()
            )
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if check_session_name(&name).is_err() {
            continue;
        }
        let log = entry.path().join(LOG_FILE);
        let Ok(metadata) = std::fs::metadata(&log) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((when, current)) => modified > *when || (modified == *when && name > *current),
        };
        if replace {
            best = Some((modified, name));
        }
    }
    Ok(best.map(|(_, name)| name))
}

/// Rebuild a conversation from a session log. The latest saved conversation
/// wins; a log that never saved one (an older or daemon-only session) folds its
/// prompts into user messages so a resume still has the operator's words.
fn load_history(root: &Path, session: &str) -> Result<Conversation, String> {
    let store = open_log_read_only(root, session)?;
    let events = store
        .read_all()
        .map_err(|error| format!("read the session `{session}` event log: {error}"))?;
    let _ = store.close();
    if let Some(saved) = events.iter().rev().find_map(|event| match &event.payload {
        Payload::ConversationSaved { messages, .. } => Some(messages.clone()),
        _ => None,
    }) {
        return conversation_from_saved(&saved).map_err(|error| {
            format!("the saved conversation in session `{session}` is invalid: {error}")
        });
    }
    let mut conversation = Conversation::new();
    for event in events {
        if let Payload::PromptSubmitted { text, .. } = event.payload {
            conversation.user(text);
        }
    }
    Ok(conversation)
}

/// Resolve the invocation's session flags into a concrete target and history.
fn resolve_session_plan(invocation: &Invocation) -> Result<SessionPlan, String> {
    let root = &invocation.root;
    if invocation.options.continue_session {
        let Some(name) = latest_session(root)? else {
            return Err(format!(
                "no session with an event log exists under {}",
                root.join(WORKSPACE_MARKER).join("sessions").display()
            ));
        };
        let history = load_history(root, &name)?;
        return Ok(SessionPlan {
            name,
            mode: SessionMode::Continue,
            source: None,
            history: Some(history),
        });
    }
    if let Some(source) = &invocation.options.resume {
        let history = load_history(root, source)?;
        return Ok(SessionPlan {
            name: session_component(source),
            mode: SessionMode::Resume,
            source: Some(source.clone()),
            history: Some(history),
        });
    }
    if let Some(source) = &invocation.options.fork {
        let history = load_history(root, source)?;
        let target = session_component(&invocation.session);
        if session_dir_path(root, &invocation.session).exists() {
            return Err(format!(
                "`--fork {source}` needs a new target session, but `{target}` already exists"
            ));
        }
        return Ok(SessionPlan {
            name: target,
            mode: SessionMode::Fork,
            source: Some(source.clone()),
            history: Some(history),
        });
    }
    if invocation.options.create && session_dir_path(root, &invocation.session).exists() {
        return Err(format!(
            "`--create` requires a new session, but `{}` already exists",
            invocation.session
        ));
    }
    Ok(SessionPlan {
        name: invocation.session.clone(),
        mode: if invocation.options.create {
            SessionMode::Create
        } else {
            SessionMode::Append
        },
        source: None,
        history: None,
    })
}

/// The saved conversation envelope written as `conversation.saved`.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedConversation {
    schema: String,
    version: u32,
    messages: Vec<SavedMessage>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedMessage {
    role: String,
    content: SavedContent,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    reasoning: Vec<ReasoningBlock>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SavedContent {
    Text { text: String },
    Parts { parts: Vec<SavedPart> },
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SavedPart {
    Text { text: String },
    Image { url: String },
}

/// Serialize a conversation in the stable `replen.conversation.v1` form.
fn conversation_to_saved(conversation: &Conversation) -> Result<String, RunError> {
    let messages = conversation
        .messages()
        .iter()
        .map(|message| SavedMessage {
            role: match message.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            }
            .to_owned(),
            content: match &message.content {
                Content::Text(text) => SavedContent::Text { text: text.clone() },
                Content::Parts(parts) => SavedContent::Parts {
                    parts: parts
                        .iter()
                        .map(|part| match part {
                            Part::Text(text) => SavedPart::Text { text: text.clone() },
                            Part::Image { url } => SavedPart::Image { url: url.clone() },
                        })
                        .collect(),
                },
            },
            tool_calls: message.tool_calls.clone(),
            tool_call_id: message.tool_call_id.clone(),
            name: message.name.clone(),
            reasoning: message.reasoning.clone(),
        })
        .collect();
    let envelope = SavedConversation {
        schema: String::from("replen.conversation.v1"),
        version: 1,
        messages,
    };
    serde_json::to_string(&envelope)
        .map_err(|error| RunError::Log(format!("serialize the saved conversation: {error}")))
}

/// Parse a saved conversation, refusing an unknown schema or version rather
/// than guessing what an incompatible producer meant.
fn conversation_from_saved(text: &str) -> Result<Conversation, String> {
    let saved: SavedConversation =
        serde_json::from_str(text).map_err(|error| format!("not conversation JSON: {error}"))?;
    if saved.schema != "replen.conversation.v1" {
        return Err(format!(
            "schema `{}` is not `replen.conversation.v1`",
            saved.schema
        ));
    }
    if saved.version != 1 {
        return Err(format!(
            "version {} is not the supported version 1",
            saved.version
        ));
    }
    let mut messages = Vec::with_capacity(saved.messages.len());
    for message in saved.messages {
        let role = match message.role.as_str() {
            "system" => Role::System,
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            other => return Err(format!("unknown message role `{other}`")),
        };
        let content = match message.content {
            SavedContent::Text { text } => Content::Text(text),
            SavedContent::Parts { parts } => Content::Parts(
                parts
                    .into_iter()
                    .map(|part| match part {
                        SavedPart::Text { text } => Part::Text(text),
                        SavedPart::Image { url } => Part::Image { url },
                    })
                    .collect(),
            ),
        };
        messages.push(Message {
            role,
            content,
            tool_calls: message.tool_calls,
            tool_call_id: message.tool_call_id,
            name: message.name,
            reasoning: message.reasoning,
        });
    }
    Ok(Conversation::from_messages(messages))
}

/// The most prompt files one run may attach.
const MAX_ATTACHMENTS: usize = 16;
/// The most bytes one text attachment may carry into the prompt.
const ATTACH_TEXT_MAX: u64 = 64 * 1024;
/// The most bytes one image attachment may carry as a data URL.
const ATTACH_IMAGE_MAX: u64 = 1024 * 1024;

/// One text attachment embedded in the prompt.
#[derive(Clone)]
struct AttachmentText {
    name: String,
    text: String,
}

/// Resolved prompt attachments and the report written to the result.
#[derive(Clone, Default)]
struct PreparedAttachments {
    images: Vec<String>,
    texts: Vec<AttachmentText>,
    report: Vec<serde_json::Value>,
}

/// Read and classify the attachments named on the command line.
fn prepare_attachments(raw: &[String]) -> Result<PreparedAttachments, String> {
    if raw.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "at most {MAX_ATTACHMENTS} prompt attachments are supported; got {}",
            raw.len()
        ));
    }
    let mut prepared = PreparedAttachments {
        images: Vec::new(),
        texts: Vec::new(),
        report: Vec::new(),
    };
    for value in raw {
        if value.starts_with("http://")
            || value.starts_with("https://")
            || value.starts_with("data:image/")
        {
            prepared.images.push(value.clone());
            prepared
                .report
                .push(serde_json::json!({"kind": "image", "source": value}));
            continue;
        }
        let path = Path::new(value);
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("`--attach {value}` cannot be read: {error}"))?;
        if !metadata.is_file() {
            return Err(format!("`--attach {value}` is not a regular file"));
        }
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let image_mime = match extension.as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "gif" => Some("image/gif"),
            "webp" => Some("image/webp"),
            _ => None,
        };
        if let Some(mime) = image_mime {
            if metadata.len() > ATTACH_IMAGE_MAX {
                return Err(format!(
                    "`--attach {value}` is {} bytes; an image attachment is capped at {ATTACH_IMAGE_MAX}",
                    metadata.len()
                ));
            }
            let bytes = std::fs::read(path)
                .map_err(|error| format!("`--attach {value}` cannot be read: {error}"))?;
            prepared
                .images
                .push(format!("data:{mime};base64,{}", base64_encode(&bytes)));
            prepared.report.push(serde_json::json!({
                "kind": "image",
                "source": value,
                "bytes": bytes.len(),
            }));
        } else {
            if metadata.len() > ATTACH_TEXT_MAX {
                return Err(format!(
                    "`--attach {value}` is {} bytes; a text attachment is capped at {ATTACH_TEXT_MAX}",
                    metadata.len()
                ));
            }
            let bytes = std::fs::read(path)
                .map_err(|error| format!("`--attach {value}` cannot be read: {error}"))?;
            let text = String::from_utf8(bytes).map_err(|_| {
                format!(
                    "`--attach {value}` is neither a UTF-8 text file nor a supported image                      (png, jpg, gif, webp)"
                )
            })?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(value)
                .to_owned();
            prepared
                .report
                .push(serde_json::json!({"kind": "text", "source": value, "bytes": text.len()}));
            prepared.texts.push(AttachmentText { name, text });
        }
    }
    Ok(prepared)
}

/// The user prompt with text attachments appended as named sections.
fn prompt_with_attachments(task: &str, attachments: &PreparedAttachments) -> String {
    let mut prompt = task.to_owned();
    for attachment in &attachments.texts {
        let _ = write!(
            prompt,
            "\n\n[attachment: {}]\n{}",
            attachment.name, attachment.text
        );
    }
    prompt
}

/// The user message carrying the prompt and any image attachments.
fn user_message(prompt: String, images: &[String]) -> Message {
    if images.is_empty() {
        return Message::user(prompt);
    }
    let mut parts = vec![Part::Text(prompt)];
    parts.extend(images.iter().cloned().map(|url| Part::Image { url }));
    Message {
        role: Role::User,
        content: Content::Parts(parts),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        reasoning: Vec::new(),
    }
}

/// Standard base64 with padding, so an image file can become a data URL
/// without adding a dependency to this crate.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).copied().map_or(0, u32::from);
        let third = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (first << 16) | (second << 8) | third;
        out.push(char::from(ALPHABET[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(ALPHABET[((triple >> 12) & 0x3f) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((triple >> 6) & 0x3f) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(triple & 0x3f) as usize])
        } else {
            '='
        });
    }
    out
}

/// One operator grant, in the settings grammar: `<action>:<pattern>`.
///
/// The same parse a `[permissions]` entry gets, so an unknown action or a
/// pattern the resource can never carry is refused here rather than becoming
/// a rule that matches nothing - a grant that silently grants nothing is worse
/// than no grant, because the run proceeds believing it was given.
///
/// # Errors
///
/// A sentence naming the flag and the rule's own refusal.
fn check_allow(text: &str) -> Result<(), String> {
    Rule::from_setting(text, Decision::Allow, Scope::Session)
        .map_err(|error| format!("`--allow {text}` is not `<action>:<pattern>`: {error}"))?;
    Ok(())
}

/// One value of the `--network` flag.
///
/// The two words are the two modes a run can act on; a proxy is an endpoint,
/// not a word, and naming one is not a surface this verb has.
fn parse_network(text: &str) -> Result<Network, String> {
    match text {
        "on" => Ok(Network::On),
        "off" => Ok(Network::Off),
        other => Err(format!(
            "`--network {other}` is not `on` or `off`; the mode says whether a \
             live provider may open a socket"
        )),
    }
}

/// One `--set key=value` session setting.
fn parse_setting(flag: &str) -> Result<(String, String), String> {
    match flag.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_owned(), value.to_owned())),
        _ => Err(format!(
            "`--set {flag}` is not key=value, for example `--set providers.network=off`"
        )),
    }
}

/// The value after a flag, or the usage error that names the flag.
fn value<I, S>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    args.next()
        .map(|value| value.as_ref().to_owned())
        .ok_or_else(|| format!("`{flag}` needs a value"))
}

/// The most bytes of a session name an identifier can carry.
///
/// A [`SessionId`] is 128 bits, and the packing below is one length byte
/// followed by the name's bytes, so fifteen is the whole of the room there is.
/// A longer name is refused rather than truncated: truncation is exactly how
/// `--session a` and `--session A` came to share one identity.
const SESSION_NAME_MAX: usize = 15;

/// Refuse a session name that is not a directory name.
///
/// The id becomes a path component under the marker's `sessions/`, so `../x`
/// would write a log outside the workspace. The rule is `replen replay`'s, for the
/// same reason.
///
/// A **full identifier** is accepted verbatim, before the name rules: the
/// daemon mints a session id, spells its directory with it, and a headless run
/// that wants to continue that session has to name the same directory. An
/// identifier is `sess_` plus base32, so it is already a safe path component;
/// the name rules below apply to the short name this verb derives one from.
fn check_session_name(session: &str) -> Result<(), String> {
    if SessionId::parse(session).is_ok() {
        return Ok(());
    }
    if session.is_empty() || session == "." || session == ".." {
        return Err(format!("`{session}` is not a session id"));
    }
    let allowed = session
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character));
    if !allowed {
        return Err(format!(
            "`{session}` is not a session id: use letters, digits, `.`, `_` and `-`"
        ));
    }
    if session.len() > SESSION_NAME_MAX {
        return Err(format!(
            "`{session}` is {} bytes and a session id carries at most {SESSION_NAME_MAX}: \
             the identifier is derived from the name, and a name with no room left over \
             would be truncated into somebody else's session",
            session.len()
        ));
    }
    Ok(())
}

/// Refuse a board item id that is not a file stem under `todo/`.
///
/// The same rule `session.workflow` applies: the id becomes
/// `<board>/<marker>/todo/<id>.md`, so a slash, `..` or a control byte would name a
/// file outside the board. The daemon validates this before it builds the host;
/// the headless entry point names a board item too and refuses the same shapes.
fn check_item_id(item: &str) -> Result<(), String> {
    let valid = !item.is_empty()
        && item != "."
        && item != ".."
        && item.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`--item {item}` is not a board item id: use letters, digits, `.`, `_` and `-`, \
             and no path separator"
        ))
    }
}

/// What a run resolved before it started: the admitted provider and the
/// catalogue entry it came from.
///
/// The entry is cloned once, here, and passed down. `execute` reads its
/// `default_model` and `base_url`; nothing re-reads the configuration layers
/// after this point, so the provider a run calls is the provider the resolver
/// produced.
struct Route {
    /// The admission decision: name, kind, verdict and the capability record.
    admitted: Admitted,
    /// The `[providers.catalog]` entry the decision came from.
    entry: replen_base::replen_config::ProviderEntry,
    /// Price records resolved from `[routing.models.*.price]`, keyed by the
    /// model id the provider is asked for.
    prices: replen_base::replen_budget::PriceTable,
}

/// The transport this build wires for a kind, and the defaults an entry may
/// override.
struct Live {
    /// Where the requests go: the scripted double for `mock`, `replen-net` for
    /// every kind with an endpoint.
    transport: Wire,
    /// The endpoint a request is built under. The mock has one because its
    /// transport is scripted and the URL is never dialled; a live kind took
    /// its own from the entry.
    base_url: String,
    /// The model id when neither `--model` nor `default_model` names one.
    /// `None` for a live kind: a real provider has no honest default, and a
    /// refusal naming `default_model` is better than a request for
    /// `mock-model` that only a fixture would answer.
    model: Option<&'static str>,
    /// The run's response-artifact directory, pinned.
    ///
    /// The client names each body under it and opens the name when the request
    /// returns, so the descriptor has to outlive the transport's first request.
    /// It is the run's own directory (`http/<run>`, named by the run id),
    /// which is what makes two runs in one session distinct; the mock writes no
    /// body, so it holds nothing here. Nothing reads the field: holding it is
    /// the point.
    _artifacts: Option<SessionDir>,
    /// The credential the live transport was built with, kept so the Context's
    /// filter registers the same value. `None` for the scripted mock.
    credential: Option<Arc<Resolved>>,
    /// This run's id: the name of its body directory and the id its event-log
    /// facts carry.
    ///
    /// Minted where the body directory is created, because the two are one
    /// fact - a directory a log cannot name is a directory nobody can find, and
    /// an id no directory uses is a run whose bodies went somewhere else. The
    /// mock arm mints one too: the log records a run whether or not a provider
    /// body was written.
    run: RunId,
}

/// The one place a run chooses a transport.
///
/// There are exactly two arms and neither is per-kind: `mock` plays a recorded
/// script because the offline gate has no model, and every other kind sends
/// through the one live transport. A new kind adds an adapter, not a third arm.
enum Wire {
    /// The scripted transport `replen run --provider mock` plays.
    Scripted(ScriptedTransport),
    /// `replen-net`'s client with the entry's endpoint policy.
    ///
    /// Boxed because the client's policy, redactor and artifact path are much
    /// larger than the scripted double, and a `Live` exists once per run: the
    /// indirection is cheaper than every `Wire` being the client's size.
    Net(Box<NetTransport>),
    /// A transport wrapper that rewrites the model on a pre-response transient
    /// failure and then keeps the fallback model.
    Fallback(Box<FallbackWire>),
}

impl Transport for Wire {
    fn send(&self, request: HttpRequest) -> Result<Response, Error> {
        match self {
            Self::Scripted(transport) => transport.send(request),
            Self::Net(transport) => transport.send(request),
            Self::Fallback(transport) => transport.send(request),
        }
    }
}

/// The fallback state of one transport wrapper.
struct FallbackState {
    active: String,
}

/// A transport wrapper that sends the fallback model after a pre-response
/// transient failure and keeps sending it for later turns.
///
/// The adapter's capability check stays with the configured primary model;
/// the fallback is another model on the same provider and endpoint, and the
/// `model.fallback` event names the closed-set code that caused the switch.
struct FallbackWire {
    inner: Wire,
    primary: String,
    fallback: String,
    events: Arc<Events>,
    state: Mutex<FallbackState>,
}

impl FallbackWire {
    fn new(inner: Wire, primary: String, fallback: String, events: Arc<Events>) -> Self {
        Self {
            inner,
            state: Mutex::new(FallbackState {
                active: primary.clone(),
            }),
            primary,
            fallback,
            events,
        }
    }

    fn switch(&self, error_code: &str) {
        self.events.emit(
            "model.fallback",
            serde_json::json!({
                "from_model": self.primary,
                "to_model": self.fallback,
                "error_code": error_code,
            }),
        );
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone_from(&self.fallback);
    }
}

/// Rewrite the `model` member of a JSON request body, preserving every other
/// field and dropping a stale content-length header.
fn rewrite_request_model(request: &HttpRequest, model: &str) -> HttpRequest {
    let Some(mut body) = request.json() else {
        return request.clone();
    };
    if body.get("model").is_none() {
        return request.clone();
    }
    body["model"] = serde_json::Value::String(model.to_owned());
    let Ok(bytes) = serde_json::to_vec(&body) else {
        return request.clone();
    };
    let headers = request
        .headers()
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("content-length"))
        .cloned()
        .collect();
    HttpRequest::post(request.url().to_owned(), headers, bytes)
}

/// Whether a transport error is a pre-response transient class a fallback can
/// retry.
const fn fallback_eligible(error: &Error) -> bool {
    matches!(
        error,
        Error::RateLimited { .. } | Error::Server { .. } | Error::Transport { .. } | Error::Net(_)
    )
}

impl Transport for FallbackWire {
    fn send(&self, request: HttpRequest) -> Result<Response, Error> {
        let active = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone();
        let prepared = if active == self.primary {
            request.clone()
        } else {
            rewrite_request_model(&request, &active)
        };
        match self.inner.send(prepared) {
            Ok(response)
                if active == self.primary
                    && (response.status() == 429 || response.status() >= 500) =>
            {
                let code = if response.status() == 429 {
                    "provider.rate_limited"
                } else {
                    "provider.server"
                };
                self.switch(code);
                self.inner
                    .send(rewrite_request_model(&request, &self.fallback))
            }
            Ok(response) => Ok(response),
            Err(error) if active == self.primary && fallback_eligible(&error) => {
                self.switch(error.code().as_str());
                self.inner
                    .send(rewrite_request_model(&request, &self.fallback))
            }
            Err(error) => Err(error),
        }
    }
}

/// Why a run has no transport to start with.
///
/// Two facts, two sentences, and neither is a default: the build either has a
/// transport for the kind or it does not, and a live entry either names its
/// endpoint or it does not. Collapsing them would let an entry mistake read as
/// a build limitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// This build wires no transport for the kind. No kind reaches this today;
    /// it is the seam a new `AdapterKind` has to answer, and the refusal names
    /// the kind rather than the provider, because the kind is what is missing.
    NoTransport {
        /// The kind the configuration named.
        kind: &'static str,
    },
    /// The entry names no `base_url`, and a live kind is called at the endpoint
    /// its entry names.
    NoEndpoint {
        /// The provider's name, as the catalogue keys it.
        provider: String,
        /// The kind whose transport needs an endpoint.
        kind: &'static str,
    },
    /// The entry names a `base_url` this build cannot turn into an endpoint.
    Endpoint {
        /// The provider's name, as the catalogue keys it.
        provider: String,
        /// The client's refusal, already redacted.
        message: String,
    },
    /// The endpoint and its allowlist rule were accepted, but the live
    /// transport could not be built: the response artifact directory could not
    /// be created, or an older run's directory could not be collected. Kept
    /// apart from [`StartError::Endpoint`], because a disk error is not a bad
    /// `base_url` and telling the operator to rewrite a URL that is fine wastes
    /// their time.
    Artifacts {
        /// The provider's name, as the catalogue keys it.
        provider: String,
        /// The client's refusal, already redacted.
        message: String,
    },
    /// A live provider with no model id: neither `--model` nor the entry's
    /// `default_model` names one.
    NoModel {
        /// The provider's name, as the catalogue keys it.
        provider: String,
    },
    /// A live provider was named while the network setting is `off`.
    ///
    /// This is a refusal rather than a downgrade: an offline run against a live
    /// provider did no work, and saying so is the difference between that and a
    /// run that looks like it tried.
    NetworkOff {
        /// The provider's name, as the catalogue keys it.
        provider: String,
    },
    /// A live provider has no credential in any source, and its kind requires
    /// one.
    NoCredential {
        /// The provider's name, which is also the credentials file's key.
        provider: String,
    },
    /// The credential store holds an empty value for the provider.
    ///
    /// `replen auth set` refuses an empty input; a hand-written or truncated file
    /// can still carry one, and an empty bearer token is not an unauthenticated
    /// request - it is a malformed one the provider will reject, after a round
    /// trip and a retry. The refusal names the provider and the command.
    EmptyCredential {
        /// The provider's name, which is also the credentials file's key.
        provider: String,
    },
    /// The credential contains bytes a header value cannot carry.
    ///
    /// A carriage return, a line feed or a control byte splits nothing and
    /// leaks nothing - the HTTP builder refuses it - but the refusal arrives
    /// after the retry budget, as "three attempts and never succeeded". The
    /// value can never work, so it is refused once, at resolution, and the
    /// reason is a static phrase: the value never enters a message.
    InvalidCredential {
        /// The provider's name, which is also the credentials file's key.
        provider: String,
        /// What the value contains, never the value.
        reason: &'static str,
    },
    /// A live kind's adapter declares no credential header.
    ///
    /// Unreachable today: every non-`mock` kind declares one, and `mock`
    /// returns the scripted transport first. It exists so the mapping cannot
    /// silently tell an operator to run `replen auth set` when the real problem is
    /// a missing spelling in the build.
    NoAuth {
        /// The kind's label, as a refusal prints it.
        kind: &'static str,
    },
    /// A credential source answered with something other than "not here": a
    /// loose file mode, a foreign owner, a malformed line. The message is the
    /// typed refusal, which never carries the value.
    Credential {
        /// The provider's name, as the catalogue keys it.
        provider: String,
        /// The source's refusal, already free of the secret.
        message: String,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTransport { kind } => write!(
                formatter,
                "this build has no `{kind}` transport, so the provider cannot be reached \
                 (docs/providers.md)"
            ),
            Self::NoEndpoint { provider, kind } => write!(
                formatter,
                "provider `{provider}` cannot be called: its entry has no `base_url`, and a \
                 `{kind}` provider is called at the endpoint its entry names; set \
                 `providers.catalog.{provider}.base_url` (docs/providers.md)"
            ),
            Self::Endpoint { provider, message } => write!(
                formatter,
                "provider `{provider}` has a `base_url` this build cannot use: {message}"
            ),
            Self::Artifacts { provider, message } => write!(
                formatter,
                "provider `{provider}` cannot be wired: its response artifact directory \
                 could not be prepared: {message}"
            ),
            Self::NoModel { provider } => write!(
                formatter,
                "provider `{provider}` names no model: pass `--model` or set \
                 `providers.catalog.{provider}.default_model`, because a live provider has \
                 no honest default model id"
            ),
            Self::NetworkOff { provider } => write!(
                formatter,
                "provider `{provider}` is live and the network is off, so no request was \
                 sent; set `providers.network = \"on\"` or pass `--network on` \
                 (docs/providers.md)"
            ),
            Self::NoCredential { provider } => write!(
                formatter,
                "no credential for provider `{provider}`; run `replen auth set {provider}` \
                 (docs/providers.md)"
            ),
            Self::EmptyCredential { provider } => write!(
                formatter,
                "the credential for provider `{provider}` is empty, and an empty value is \
                 not an authenticated call; run `replen auth set {provider}` \
                 (docs/providers.md)"
            ),
            Self::InvalidCredential { provider, reason } => write!(
                formatter,
                "the credential for provider `{provider}` cannot be sent as a header: it \
                 contains {reason}; run `replen auth set {provider}` (docs/providers.md)"
            ),
            Self::NoAuth { kind } => write!(
                formatter,
                "the `{kind}` adapter declares no credential header, so a live call of that \
                 kind cannot be authenticated; this build has no way to reach it \
                 (docs/providers.md)"
            ),
            Self::Credential { provider, message } => write!(
                formatter,
                "the credential for provider `{provider}` could not be read: {message}"
            ),
        }
    }
}

impl std::error::Error for StartError {}

/// The adapter kind a config kind maps to, or why this build cannot reach it.
///
/// The `Result` is the seam ADR-0011 describes: a `ProviderKind` variant added
/// to `replen-config` makes this match non-exhaustive, so the next implementer has
/// to decide whether this build has an adapter for the new kind, and the `Err`
/// arm is [`Refusal::NoAdapter`]. Every config kind has an adapter today, and
/// every adapter now has a transport, so that refusal is the mapping's seam
/// rather than a path a released binary takes.
pub const fn adapter_kind(kind: ProviderKind) -> Result<AdapterKind, Refusal> {
    match kind {
        ProviderKind::Openai => Ok(AdapterKind::Openai),
        ProviderKind::Anthropic => Ok(AdapterKind::Anthropic),
        ProviderKind::Gemini => Ok(AdapterKind::Gemini),
        ProviderKind::Local => Ok(AdapterKind::Local),
        ProviderKind::Mock => Ok(AdapterKind::Mock),
    }
}

/// The config vocabulary's name for a kind, for a report.
pub const fn config_kind_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Openai => "openai",
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::Gemini => "gemini",
        ProviderKind::Local => "local",
        ProviderKind::Mock => "mock",
    }
}

/// Admit the named provider through its catalogue entry.
///
/// One function answers the three questions ADR-0011 asks, so `replen run` and
/// `replen models explain --provider` cannot disagree about them: the entry must
/// exist, it must declare a `kind` this build has an adapter for, and
/// `[routing.approved]` must list the name. A missing entry is a refusal naming
/// the key, not a default.
///
/// # Errors
///
/// [`Refusal`] naming the first question that failed.
pub fn admit_entry(
    name: &str,
    entry: Option<&replen_base::replen_config::ProviderEntry>,
    approved: &[String],
) -> Result<Admitted, Refusal> {
    let entry = entry.ok_or_else(|| Refusal::NoEntry {
        name: name.to_owned(),
    })?;
    let kind = match entry.kind {
        Some(kind) => Some(adapter_kind(kind)?),
        None => None,
    };
    admit(name, kind, approved)
}

/// Whether this build wires a transport for `kind`, and nothing else.
///
/// The match is exhaustive on purpose: a new [`AdapterKind`] is a compile error
/// here until somebody decides whether it is reachable, and the answer is
/// stated for every kind rather than defaulted. This is the build fact; whether
/// an *entry* can be called also needs its `base_url`, which is a different
/// sentence ([`StartError::NoEndpoint`]).
pub const fn has_live_transport(kind: AdapterKind) -> bool {
    match kind {
        AdapterKind::Mock
        | AdapterKind::Openai
        | AdapterKind::Anthropic
        | AdapterKind::Gemini
        | AdapterKind::Local => true,
    }
}

/// The auth header a provider entry declares, with gateway profiles and
/// explicit header/scheme overrides. Credentials are never embedded here.
pub fn provider_auth(
    kind: AdapterKind,
    entry: &replen_base::replen_config::ProviderEntry,
) -> Option<replen_base::replen_provider::Auth> {
    if let Some(header) = entry
        .auth_header
        .as_deref()
        .map(str::trim)
        .filter(|header| !header.is_empty())
    {
        return Some(replen_base::replen_provider::Auth::with_scheme(
            header,
            entry.auth_scheme.as_deref(),
        ));
    }
    if let Some(profile) = entry.gateway {
        return match profile {
            replen_base::replen_config::GatewayProfile::Azure => {
                Some(replen_base::replen_provider::Auth::header("api-key"))
            }
            replen_base::replen_config::GatewayProfile::Vertex
            | replen_base::replen_config::GatewayProfile::Bedrock => {
                Some(replen_base::replen_provider::Auth::bearer())
            }
            replen_base::replen_config::GatewayProfile::Custom => kind.auth(),
        };
    }
    kind.auth()
}

/// The transport line `replen models explain` prints for a kind.
///
/// The same two facts the run acts on, in the report's vocabulary: a kind with
/// no transport says so about the build, a live kind with no `base_url` says so
/// about the entry, and a live kind with one says what a run would use. The
/// sentences come from [`StartError`], so the report cannot drift from the
/// refusal a run prints for the same entry.
pub fn transport_line(
    provider: &str,
    kind: AdapterKind,
    entry: Option<&replen_base::replen_config::ProviderEntry>,
) -> String {
    if !has_live_transport(kind) {
        return StartError::NoTransport { kind: kind.label() }.to_string();
    }
    if kind == AdapterKind::Mock {
        return String::from("wired: the scripted transport");
    }
    entry
        .and_then(|entry| entry.base_url.as_deref())
        .map_or_else(
            || {
                StartError::NoEndpoint {
                    provider: provider.to_owned(),
                    kind: kind.label(),
                }
                .to_string()
            },
            |url| match NetTransport::check_base_url(url) {
                Ok(()) => String::from("wired: `replen-net` over the entry's `base_url`"),
                Err(error) => StartError::Endpoint {
                    provider: provider.to_owned(),
                    message: error.to_string(),
                }
                .to_string(),
            },
        )
}

/// The transport this build wires for `kind`.
///
/// Two arms: the scripted transport for `mock`, and the one live transport for
/// every kind whose entry names an endpoint. The live one is `replen-net`'s client
/// with a policy derived from the entry's `base_url`; a `local` endpoint also
/// admits loopback, because a server on this machine is what that kind means,
/// and no other kind does.
///
/// The live arm resolves one credential through `broker` and uses it twice: the
/// adapter's header is sent on every request, and the value is registered with
/// the client's filter so a refusal that quotes it is redacted. The same value
/// goes back in [`Live`], where [`execute`] registers the Context's filter from
/// it - one resolution, one value, two destinations. A `local` provider may
/// have no credential; then it sends no header and the client's own filter is
/// the only one in force.
///
/// The network mode is the run's resolved setting, not a constant. `off`
/// refuses a live provider before an endpoint or a socket exists; `on` still
/// holds the client to its target and address policy. The mock arm is
/// unaffected: it answers from a script and reaches nothing.
///
/// The body directory is `http/<run>`, created through the session descriptor
/// after [`collect_body_runs`] has removed the older runs this session no
/// longer keeps. The run's id is minted here, where the directory named after
/// it is created, and [`Live::run`] carries it to the event log.
#[cfg(test)]
fn live_transport(
    kind: AdapterKind,
    provider: &str,
    entry: &replen_base::replen_config::ProviderEntry,
    task: &str,
    session: &SessionDir,
    mode: NetworkMode,
    broker: &Broker,
) -> Result<Live, StartError> {
    live_transport_with_timeout(LiveTransportRequest {
        kind,
        provider,
        entry,
        task,
        session,
        mode,
        broker,
        timeout_ms: DEFAULT_PROVIDER_TIMEOUT_MS,
    })
}

/// The configured provider timeout used by the daemon and by `replen run`.
#[cfg(test)]
const DEFAULT_PROVIDER_TIMEOUT_MS: u64 = 120_000;

struct LiveTransportRequest<'a, 'b> {
    kind: AdapterKind,
    provider: &'a str,
    entry: &'a replen_base::replen_config::ProviderEntry,
    task: &'a str,
    session: &'a SessionDir,
    mode: NetworkMode,
    broker: &'b Broker,
    timeout_ms: u64,
}

fn live_transport_with_timeout(request: LiveTransportRequest<'_, '_>) -> Result<Live, StartError> {
    let LiveTransportRequest {
        kind,
        provider,
        entry,
        task,
        session,
        mode,
        broker,
        timeout_ms,
    } = request;
    if !has_live_transport(kind) {
        return Err(StartError::NoTransport { kind: kind.label() });
    }
    if kind == AdapterKind::Mock {
        return Ok(Live {
            transport: Wire::Scripted(ScriptedTransport::new(mock_script(&cell_source(task)))),
            base_url: String::from(MOCK_BASE_URL),
            model: Some(MOCK_MODEL),
            _artifacts: None,
            credential: None,
            run: RunId::generate(),
        });
    }
    // The mode is the first question: a run that may not open a socket must say
    // so about the provider it was told to call, not fail later at the endpoint
    // or the credential as though one of those were the problem.
    if mode == NetworkMode::Off {
        return Err(StartError::NetworkOff {
            provider: provider.to_owned(),
        });
    }
    let base_url = entry
        .base_url
        .clone()
        .ok_or_else(|| StartError::NoEndpoint {
            provider: provider.to_owned(),
            kind: kind.label(),
        })?;
    // Two failures, two sentences. `check_base_url` runs the whole policy
    // derivation the constructor runs - the target parse *and* the allowlist
    // rule `AllowRule::host` builds from it - so an endpoint it passes cannot
    // be refused by `NetTransport::new`: the only failure left is the response
    // artifact directory, and that is not a `base_url` problem.
    NetTransport::check_base_url(&base_url).map_err(|error| StartError::Endpoint {
        provider: provider.to_owned(),
        message: error.to_string(),
    })?;
    // The adapter names the header; a live kind that declares none has nothing
    // to authenticate with, and that is a build fact rather than a user's
    // missing command. Today only `mock` answers `None`, and it returned above.
    let auth =
        provider_auth(kind, entry).ok_or_else(|| StartError::NoAuth { kind: kind.label() })?;
    let resolved = resolve_credential(kind, provider, Some(entry), broker)?.map(Arc::new);
    // This run's id is minted here because this is where the body directory is
    // created, and the directory is named after it. The event log records the
    // same value, so a reader holding either can name the other.
    let run = RunId::generate();
    // The `http` directory belongs to the session; the directory inside it is
    // this run's alone. It is created and pinned through the session
    // descriptor, and the client is given a path that re-enters that
    // descriptor. A symlink a previous run left at the name is a refusal, not
    // an adopted tree: the bodies a provider sends are written under a name a
    // cell can write, and the directory is one component of the session path
    // the artifact walk already refused to reach through a link.
    let http = session
        .create_dir("http")
        .map_err(|error| StartError::Artifacts {
            provider: provider.to_owned(),
            message: error.to_string(),
        })?;
    // Collected before this run's directory exists, so the set being started
    // can never be among the candidates. The rule - the count, the ordering,
    // the exclusion - is `replen_base::replen_kernel::artifact`'s, shared with the daemon's
    // per-run logs; this verb names only the shape of its own entries.
    // `docs/providers.md` states the policy.
    collect_body_runs(&http, run).map_err(|error| StartError::Artifacts {
        provider: provider.to_owned(),
        message: error.to_string(),
    })?;
    let artifacts = http
        .create_dir(&run.to_string())
        .map_err(|error| StartError::Artifacts {
            provider: provider.to_owned(),
            message: error.to_string(),
        })?;
    let mut transport =
        NetTransport::new(&base_url, mode, artifacts.anchored_path()).map_err(|error| {
            StartError::Artifacts {
                provider: provider.to_owned(),
                message: error.to_string(),
            }
        })?;
    transport = transport.with_deadline(std::time::Duration::from_millis(timeout_ms.max(1)));
    if kind == AdapterKind::Local {
        transport = transport.with_loopback();
    }
    // A local server may be unauthenticated; `resolve_credential` answered
    // `None` for it. Every other live kind has a value here, and the header and
    // the client's filter are built from that one value.
    let transport = match &resolved {
        Some(resolved) => {
            let credential = Arc::clone(resolved);
            transport.with_credential(auth, move |client| {
                let registered = client.with_credential(credential.secret());
                (
                    registered,
                    Box::new(move || credential.secret().expose().to_owned()),
                )
            })
        }
        None => transport,
    };
    Ok(Live {
        transport: Wire::Net(Box::new(transport)),
        base_url,
        model: None,
        _artifacts: Some(artifacts),
        credential: resolved,
        run,
    })
}

/// The one credential resolution a live run makes.
///
/// The value feeds the Context's redaction filter and the transport's header,
/// from a single [`Resolved`], so the two cannot disagree about which credential
/// was used or where it came from.
///
/// `local` is the one live kind whose credential is optional: it names a server
/// on this machine, which may be configured without one. A hosted kind
/// (`OpenAI`, `Anthropic`) refuses by name when no source has a value, because an
/// unauthenticated request there is a 401 after a round trip rather than a
/// configuration answer.
///
/// # Errors
///
/// `StartError::NoCredential` when a hosted kind's sources all answered "not
/// here". `StartError::EmptyCredential` when a source holds an empty value:
/// `replen auth set` refuses an empty input, so an empty stored value is a
/// malformed file, not a missing credential, and it is refused for every kind.
/// The broker answers [`SecretError::Empty`] rather than an empty [`Resolved`],
/// so this is the error arm and not a check on the value.
/// `StartError::InvalidCredential` when the value contains bytes a header
/// cannot carry - CR, LF or a control byte - because such a value can never
/// work and would otherwise be retried before the builder refused it.
/// `StartError::Credential` for a source that is present and wrong - a loose
/// file mode, a foreign owner, a malformed line - carrying the typed message,
/// which never contains the value.
#[must_use]
pub fn credential_entry(
    provider: &str,
    entry: Option<&replen_base::replen_config::ProviderEntry>,
) -> ProviderEntry {
    let base = ProviderEntry::new(provider);
    if let Some(variable) = entry
        .and_then(|entry| entry.env.as_deref())
        .filter(|variable| !variable.is_empty())
    {
        return base.with_env(variable);
    }
    let Some(reference) = entry
        .and_then(|entry| entry.credential.as_deref())
        .filter(|reference| !reference.is_empty())
    else {
        return base;
    };
    let mut characters = reference.chars();
    let is_env = characters
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_uppercase())
        && characters.all(|character| {
            character == '_' || character.is_ascii_uppercase() || character.is_ascii_digit()
        });
    if is_env {
        base.with_env(reference)
    } else {
        ProviderEntry::new(reference)
    }
}

pub fn resolve_credential(
    kind: AdapterKind,
    provider: &str,
    entry: Option<&replen_base::replen_config::ProviderEntry>,
    broker: &Broker,
) -> Result<Option<Resolved>, StartError> {
    match broker.resolve(&credential_entry(provider, entry)) {
        // Every `Ok` arm of [`Broker::resolve`] refuses an empty value at the
        // source (keyring, file, environment), so an empty `Resolved` cannot
        // reach here. The check that used to live here was dead once that
        // refusal landed; the refusal is mapped in the error arm below.
        Ok(resolved) => {
            header_eligibility(resolved.secret()).map_err(|reason| {
                StartError::InvalidCredential {
                    provider: provider.to_owned(),
                    reason,
                }
            })?;
            Ok(Some(resolved))
        }
        Err(SecretError::Missing { .. }) if kind == AdapterKind::Local => Ok(None),
        Err(SecretError::Missing { .. }) => Err(StartError::NoCredential {
            provider: provider.to_owned(),
        }),
        // An empty stored value is not a missing credential: `replen auth set`
        // refuses an empty input, so the value is a malformed file the
        // operator can fix, and the refusal says so by name. `replen-mcp` folds
        // this into its "missing" refusal; the CLI has a typed answer of its
        // own, so it maps the arm instead of letting it fall to `Credential`.
        Err(SecretError::Empty { .. }) => Err(StartError::EmptyCredential {
            provider: provider.to_owned(),
        }),
        Err(error) => Err(StartError::Credential {
            provider: provider.to_owned(),
            message: error.to_string(),
        }),
    }
}

/// Why `secret` cannot be a header value, if it cannot.
///
/// A credential containing CR, LF or a control byte splits nothing and leaks
/// nothing: the HTTP builder refuses it. But the run would spend its retry
/// budget before that refusal arrived, and no retry can fix a value that can
/// never be a header. Checking once here turns three round trips into the
/// typed answer. The reasons are static phrases; the value is never formatted.
fn header_eligibility(secret: &Secret) -> Result<(), &'static str> {
    for byte in secret.expose().bytes() {
        match byte {
            b'\r' => return Err("a carriage return"),
            b'\n' => return Err("a line feed"),
            0x00..=0x1f | 0x7f => return Err("a control byte"),
            _ => {}
        }
    }
    Ok(())
}

/// The filter a run's Context carries: the crate's patterns, plus the one
/// credential this run resolved.
///
/// Split from [`execute`] so the registration has a test that reddens when it
/// is deleted. A value with an ordinary shape survives the pattern filter, so a
/// test that only checked "some redaction happened" would pass without this
/// block; the test registers a canary and asserts it is gone.
fn context_filter(credential: Option<&Resolved>) -> Redactor {
    let mut redactor = Redactor::new();
    if let Some(resolved) = credential {
        redactor.register(resolved.secret());
    }
    redactor
}

/// The network mode a run acts on: the direct flag, then the resolved setting.
///
/// The setting already carries the layer precedence `replen-config` defines - a
/// `--set` session flag over the workspace file over the built-in default - so
/// this function only has to let the direct flag win over all of them.
fn mode_of(invocation: &Invocation, providers: &EffectiveProviders) -> NetworkMode {
    match invocation.network.unwrap_or(providers.network) {
        Network::On => NetworkMode::On,
        Network::Off => NetworkMode::Off,
    }
}

/// The configuration layers an invocation describes.
///
/// The same discovery every other verb does, plus the invocation's `--set`
/// flags as the session layer: that is the highest layer `replen-config` defines,
/// so a session setting wins over the workspace and loses only to the direct
/// `--network` flag.
fn layers_for(invocation: &Invocation) -> Layers {
    let mut layers = Layers::discover(&invocation.root, None);
    if let Some(config) = &invocation.options.config {
        layers = layers.with_global(config.clone());
    }
    for (key, value) in &invocation.flags {
        layers.set(key.clone(), value.clone());
    }
    layers
}

/// The model id a run registers: `--model`, then the entry's `default_model`,
/// then the mock transport's own.
///
/// A live provider has no third step: `mock-model` is a fixture's name, and
/// sending it to a real endpoint would turn a missing setting into a 404.
fn model_of(
    invocation: &Invocation,
    entry: &replen_base::replen_config::ProviderEntry,
    live: &Live,
) -> Result<String, StartError> {
    invocation
        .model
        .clone()
        .or_else(|| entry.default_model.clone())
        .or_else(|| live.model.map(str::to_owned))
        .ok_or_else(|| StartError::NoModel {
            provider: invocation.provider.clone(),
        })
}

/// The URL a request goes to: the entry's `base_url`, then the transport's own.
fn base_url_of(entry: &replen_base::replen_config::ProviderEntry, live: &Live) -> String {
    entry
        .base_url
        .clone()
        .unwrap_or_else(|| live.base_url.clone())
}

/// Run the command and return the process exit code.
fn run(invocation: &Invocation) -> ExitCode {
    // Refuse a symlinked workspace marker before initialization writes any
    // config or session file through it.
    let marker = invocation.root.join(WORKSPACE_MARKER);
    if std::fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        output::err(&format!(
            "replen run: the artifact tree: {} is a symbolic link\n",
            marker.display()
        ));
        return ExitCode::from(2);
    }
    if let Err(error) = crate::cli::init::ensure_workspace_ready(&invocation.root) {
        output::err(&format!(
            "replen run: cannot initialize the workspace: {error}\n"
        ));
        return ExitCode::from(2);
    }
    run_with_trust(
        invocation,
        replen_base::replen_config::default_trust_path().as_deref(),
    )
}

/// The same run, with the trust record named by the caller.
///
/// The production path is [`run`]'s, from `$XDG_CONFIG_HOME`/`$HOME`; a unit
/// test names a temporary file so it never reads or writes the operator's
/// record.
fn run_with_trust(invocation: &Invocation, trust_path: Option<&std::path::Path>) -> ExitCode {
    run_with_layers(invocation, trust_path, None)
}

/// The same run with an explicit layer set (embedding and managed-policy tests).
fn run_with_layers(
    invocation: &Invocation,
    trust_path: Option<&std::path::Path>,
    layers: Option<Layers>,
) -> ExitCode {
    let admission = match admit_run(invocation, trust_path, layers) {
        Ok(admission) => admission,
        Err(code) => return code,
    };
    let prepared = match start_run(invocation, admission) {
        Ok(prepared) => prepared,
        Err(code) => return code,
    };
    let RunSession {
        invocation,
        session,
        session_mode,
        session_source,
        history,
        events,
        tree,
        live,
        model,
        attachments,
        route,
        lock,
    } = prepared;
    let _lock = lock;
    let run = live.run;
    events.emit(
        "session",
        serde_json::json!({
        "session_id": session.to_string(),
        "session_name": invocation.session,
        "run": run.to_string(),
        "provider": invocation.provider,
        "model": model,
        "mode": session_mode.label(),
        "source": session_source,
        "permission_profile": invocation.options.permission_profile.label(),
                }),
    );
    match execute(
        &invocation,
        &route,
        live,
        tree,
        RunStart::new(session, run, &model, trust_path, Arc::clone(&events))
            .with_surface(session_mode, session_source.clone(), history)
            .with_attachments(attachments),
    ) {
        Ok(report) => {
            finish_run(
                &invocation,
                &events,
                &report,
                session_mode.label(),
                session_source.as_deref(),
            );
            if run_failed(
                &report,
                if invocation.allow_failed_calls {
                    FailedCallsPolicy::Allow
                } else {
                    FailedCallsPolicy::Disallow
                },
            ) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => finish_error(
            &invocation,
            &events,
            &error,
            run,
            session,
            session_mode.label(),
            session_source.as_deref(),
        ),
    }
}

/// The configuration and admitted provider one run starts from.
struct Admission {
    resolved: replen_base::replen_config::Resolved,
    entry: replen_base::replen_config::ProviderEntry,
    admitted: Admitted,
}

fn admit_run(
    invocation: &Invocation,
    trust_path: Option<&std::path::Path>,
    layers: Option<Layers>,
) -> Result<Admission, ExitCode> {
    // One resolve, then the entry is passed down. Reading the layers again
    // inside `execute` would let the provider a run admits disagree with the
    // provider it calls.
    let layers = layers.unwrap_or_else(|| layers_for(invocation));
    let resolved = match resolve(&layers) {
        Ok(resolved) => resolved,
        Err(error) => {
            output::err(&format!(
                "replen run: the configuration is wrong: {error}\n"
            ));
            return Err(ExitCode::from(2));
        }
    };
    // The checkout is checked before a provider, a session directory or a
    // kernel exists: a run that would refuse on an untrusted workspace must
    // say so before it creates anything to leave behind.
    if let Err(error) = check_trust(invocation, trust_path) {
        output::err(&format!("replen run: {error}\n"));
        return Err(ExitCode::from(2));
    }
    let config = resolved.config();
    let managed = &config.managed;
    let managed_label = resolved.managed_source().map_or_else(
        || String::from("managed policy"),
        |path| format!("managed policy {}", path.display()),
    );
    if !managed.allows_provider(&invocation.provider) {
        let allowed = managed
            .allowed_providers
            .as_ref()
            .map_or_else(String::new, |list| list.join(", "));
        output::err(&format!(
            "replen run: provider `{}` is refused by {managed_label}; allowed providers are [{allowed}]\n",
            invocation.provider
        ));
        return Err(ExitCode::from(2));
    }
    if managed.require_sandbox && std::env::var_os("REPLEN_SANDBOX_EXEC").is_some() {
        output::err(&format!(
            "replen run: {managed_label} requires the sandbox launcher; REPLEN_SANDBOX_EXEC override is refused\n"
        ));
        return Err(ExitCode::from(2));
    }
    if managed.require_audit
        && std::env::var_os("REPLEN_GUARDRAILS").is_some_and(|value| value == "off")
    {
        output::err(&format!(
            "replen run: {managed_label} requires kernel audit logging; REPLEN_GUARDRAILS=off is refused\n"
        ));
        return Err(ExitCode::from(2));
    }
    let Some(entry) = config.providers.catalog.get(&invocation.provider) else {
        output::err(&format!(
            "replen run: {}\n",
            Refusal::NoEntry {
                name: invocation.provider.clone()
            }
        ));
        return Err(ExitCode::from(2));
    };
    let admitted = match admit_entry(&invocation.provider, Some(entry), &config.routing.approved) {
        Ok(admitted) => admitted,
        Err(refusal) => {
            output::err(&format!("replen run: {refusal}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let entry = entry.clone();
    Ok(Admission {
        resolved,
        entry,
        admitted,
    })
}

/// One run's session, resolved and locked, before the kernel starts.
struct RunSession {
    invocation: Invocation,
    session: SessionId,
    session_mode: SessionMode,
    session_source: Option<String>,
    history: Option<Conversation>,
    events: Arc<Events>,
    tree: ArtifactStore,
    live: Live,
    model: String,
    attachments: PreparedAttachments,
    route: Route,
    lock: SessionFile,
}

fn start_run(invocation: &Invocation, admission: Admission) -> Result<RunSession, ExitCode> {
    let config = admission.resolved.config();
    let attachments = match prepare_attachments(&invocation.options.attachments) {
        Ok(attachments) => attachments,
        Err(error) => {
            output::err(&format!("replen run: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let plan = match resolve_session_plan(invocation) {
        Ok(plan) => plan,
        Err(error) => {
            output::err(&format!("replen run: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let session_mode = plan.mode;
    let session_source = plan.source.clone();
    let mut effective = invocation.clone();
    effective.session = plan.name;
    let invocation = &effective;
    let session = match session_id(&invocation.session) {
        Ok(session) => session,
        Err(error) => {
            output::err(&format!(
                "replen run: `{}` is not a session id: {error}\n",
                invocation.session
            ));
            return Err(ExitCode::from(2));
        }
    };
    let events = Arc::new(Events::new(invocation.options.output));
    // The session directory is pinned once, before the provider's response
    // artifacts and the kernel exist. `out/`, the HTTP body directory, the
    // kernel's stderr log and the event log all live in it, and a cell's
    // `bash()` can write every one of those names: the walk refuses a link at
    // `<marker>`, `sessions`, the session id or `out`, and the descriptor it leaves
    // is what the later creates go through.
    let tree = match artifact_tree(invocation) {
        Ok(tree) => tree,
        Err(error) => {
            output::err(&format!("replen run: the artifact tree: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let session_dir = tree.session();
    let session_tmp = session_dir.path().join("tmp");
    if let Err(error) = std::fs::create_dir_all(&session_tmp) {
        output::err(&format!(
            "replen run: the session temp {}: {error}\n",
            session_tmp.display()
        ));
        return Err(ExitCode::from(2));
    }
    // One run at a time per session, taken before the body directory is
    // touched. The lock is held until this function returns, which is after
    // the run's facts are appended, so no second run can collect this run's
    // set while this one is writing it.
    let lock = match run_lock(&session_dir) {
        Ok(lock) => lock,
        Err(error) => {
            output::err(&format!("replen run: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let live = match live_transport_with_timeout(LiveTransportRequest {
        kind: admission.admitted.kind,
        provider: &invocation.provider,
        entry: &admission.entry,
        task: &invocation.task,
        session: &session_dir,
        mode: mode_of(invocation, &config.providers),
        broker: &Broker::new(),
        timeout_ms: config.providers.timeout_ms,
    }) {
        Ok(live) => live,
        Err(error) => {
            output::err(&format!("replen run: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let model = match model_of(invocation, &admission.entry, &live) {
        Ok(model) => model,
        Err(error) => {
            output::err(&format!("replen run: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    check_model(&model, &admission.resolved)?;
    let route = Route {
        admitted: admission.admitted,
        entry: admission.entry.clone(),
        prices: price_table(&config.routing.models),
    };
    // The id is the name of the run's body directory and the id its log
    // records; `live` minted it where the directory was created.
    Ok(RunSession {
        invocation: effective,
        session,
        session_mode,
        session_source,
        history: plan.history,
        events,
        tree,
        live,
        model,
        attachments,
        route,
        lock,
    })
}
/// Resolve the price records the budget reads for this run.
fn price_table(
    models: &std::collections::BTreeMap<String, replen_base::replen_config::ModelRoute>,
) -> replen_base::replen_budget::PriceTable {
    let mut prices = replen_base::replen_budget::PriceTable::new();
    for (name, route) in models {
        let Some(price) = route.price else {
            continue;
        };
        let price = replen_base::replen_budget::Price::new(
            price.input,
            price.cache_read,
            price.cache_write,
            price.output,
        );
        prices.insert(name.clone(), price);
        if let Some(model) = &route.model {
            prices.insert(model.clone(), price);
        }
    }
    prices
}

/// Refuse a model the managed policy does not allow.
fn check_model(
    model: &str,
    resolved: &replen_base::replen_config::Resolved,
) -> Result<(), ExitCode> {
    let managed = &resolved.config().managed;
    if managed.allows_model(model) {
        return Ok(());
    }
    let label = resolved.managed_source().map_or_else(
        || String::from("managed policy"),
        |path| format!("managed policy {}", path.display()),
    );
    let allowed = managed
        .allowed_models
        .as_ref()
        .map_or_else(String::new, |list| list.join(", "));
    output::err(&format!(
        "replen run: model `{model}` is refused by {label}; allowed models are [{allowed}]
"
    ));
    Err(ExitCode::from(2))
}

/// Refuse a checkout whose executable contributions nobody accepted.
///
/// The record is the global layer's, resolved from `$XDG_CONFIG_HOME`/`$HOME`
/// by `replen-config`; this verb names no path of its own, so a repository cannot
/// redirect the check that protects it.
fn check_trust(
    invocation: &Invocation,
    trust_path: Option<&std::path::Path>,
) -> Result<(), RunError> {
    match replen_base::replen_config::headless_refusal(&invocation.root, trust_path) {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(RunError::Trust(refusal.to_string())),
        Err(error) => Err(RunError::Trust(error.to_string())),
    }
}

/// The session, run, model and trust record a headless run starts with.
///
/// Bundled because `execute` already carries the invocation, the route, the
/// live transport and the artifact tree; these four travel together into the
/// workflow and the turn loop, and eight positional arguments is one more than
/// the house linter allows.
#[derive(Clone)]
struct RunStart<'a> {
    /// The session the run appends to.
    session: SessionId,
    /// The run id the workflow's host publishes with its effects.
    run: RunId,
    /// The model id the agent effects register.
    model: &'a str,
    /// The trust record the caller named; the workflow loader reads the same
    /// one `check_trust` did, never a second path.
    trust_path: Option<&'a Path>,
    /// The output writer that receives stream events.
    events: Arc<Events>,
    /// Prompt attachments that already parsed before the kernel started.
    attachments: PreparedAttachments,
    /// The conversation inherited by resume, continue and fork.
    history: Option<Conversation>,
    /// Which session operation this run is.
    session_mode: SessionMode,
    /// The source session for resume and fork.
    source: Option<String>,
}

impl<'a> RunStart<'a> {
    fn new(
        session: SessionId,
        run: RunId,
        model: &'a str,
        trust_path: Option<&'a Path>,
        events: Arc<Events>,
    ) -> Self {
        Self {
            session,
            run,
            model,
            trust_path,
            events,
            attachments: PreparedAttachments::default(),
            history: None,
            session_mode: SessionMode::Append,
            source: None,
        }
    }

    fn with_surface(
        mut self,
        session_mode: SessionMode,
        source: Option<String>,
        history: Option<Conversation>,
    ) -> Self {
        self.session_mode = session_mode;
        self.source = source;
        self.history = history;
        self
    }

    fn with_attachments(mut self, attachments: PreparedAttachments) -> Self {
        self.attachments = attachments;
        self
    }
}

/// Load, gate and start the workflow the run named, before its turn loop.
///
/// `Ok(None)` is a run that named no workflow. A named document is resolved
/// through the same layer, the same trust gate and the same vocabulary the
/// daemon uses, then executed by [`replen_base::replen_workflow_host::execute`] through the
/// same [`replen_base::replen_workflow_host::WorkflowHost`] type. The host writes the item's
/// `workflow: <name>@<hash>` line before its first action; this struct does
/// not touch the item, and no second writer exists.
///
/// The caller runs this **after** [`check_trust`], which is the headless
/// refusal for the whole checkout: an untrusted workspace never reaches a
/// provider, a session directory or this struct.
struct WorkflowRun<'a> {
    /// The parsed command line, which names the document and its item.
    invocation: &'a Invocation,
    /// The admitted provider the agent effects call.
    provider: Arc<dyn Provider + Send + Sync>,
    /// The ledger the agent effects charge.
    ledger: Arc<Ledger>,
    /// The clock the agent effects read.
    clock: Arc<dyn Clock + Send + Sync>,
    /// The session the run bills.
    session: SessionId,
    /// The run the effects are recorded under.
    run: RunId,
    /// The model id the agent effects register.
    model: &'a str,
    /// The trust record `check_trust` used.
    trust_path: Option<&'a Path>,
}

impl WorkflowRun<'_> {
    /// Start the named graph, or answer `None` when the run named none.
    ///
    /// # Errors
    ///
    /// [`RunError::Workflow`] when the document cannot be resolved, gated,
    /// parsed, sealed or started, or when the item's line cannot be written.
    fn start(&self) -> Result<Option<replen_base::replen_workflow_host::Completed>, RunError> {
        let (Some(name), Some(item)) = (&self.invocation.workflow, &self.invocation.item) else {
            return Ok(None);
        };
        let layers = WorkflowLayers::for_workspace(&self.invocation.root);
        let gate = match self.trust_path {
            Some(path) => TrustGate::new(&self.invocation.root, path)
                .map_err(|error| RunError::Workflow(error.to_string()))?,
            None => TrustGate::empty(&self.invocation.root)
                .map_err(|error| RunError::Workflow(error.to_string()))?,
        };
        let catalog = Catalog::load(&SkillLayers::for_workspace(&self.invocation.root))
            .map_err(|error| RunError::Workflow(format!("the skills catalog: {error}")))?;
        let skills: Vec<replen_base::replen_plan::SkillRef> = catalog
            .list()
            .iter()
            .filter_map(|skill| {
                replen_base::replen_plan::SkillRef::parse(skill.name().as_str()).ok()
            })
            .collect();
        let vocabulary =
            replen_base::replen_workflow_host::vocabulary(&self.invocation.root, skills)
                .map_err(RunError::Workflow)?;
        let loaded = replen_base::replen_workflow_host::load(&layers, &gate, name, &vocabulary)
            .map_err(|refusal| {
                RunError::Workflow(format!("{}: {}", refusal.code, refusal.message))
            })?;
        let board = replen_base::replen_workflow_host::board_root(&self.invocation.root);
        let mut host = replen_base::replen_workflow_host::WorkflowHost::new(
            &self.invocation.root,
            &board,
            item,
            loaded.identity.clone(),
        )
        .map_err(|refusal| RunError::Workflow(format!("{}: {}", refusal.code, refusal.message)))?
        .with_run(self.session, self.run)
        .with_model(
            Some(Arc::clone(&self.provider)),
            Arc::clone(&self.ledger),
            Arc::clone(&self.clock),
            self.model.to_owned(),
            replen_base::replen_agent::ONE_TURN,
            replen_base::replen_agent::Limits::default(),
        );
        replen_base::replen_workflow_host::execute(
            &mut host,
            &loaded.workflow,
            loaded.identity,
            item,
        )
        .map(Some)
        .map_err(|refusal| RunError::Workflow(format!("{}: {}", refusal.code, refusal.message)))
    }
}

/// Start the graph a run named, if it named one.
///
/// The named fields travel from [`execute`] into [`WorkflowRun`] here, so the
/// entry point stays one call and the struct keeps one owner.
fn start_named(
    invocation: &Invocation,
    provider: &Arc<dyn Provider + Send + Sync>,
    ledger: &Arc<Ledger>,
    clock: &Arc<dyn Clock + Send + Sync>,
    start: &RunStart<'_>,
) -> Result<Option<replen_base::replen_workflow_host::Completed>, RunError> {
    WorkflowRun {
        invocation,
        provider: Arc::clone(provider),
        ledger: Arc::clone(ledger),
        clock: Arc::clone(clock),
        session: start.session,
        run: start.run,
        model: start.model,
        trust_path: start.trust_path,
    }
    .start()
}

/// The identifier a session name maps to, or a full identifier as it arrived.
///
/// [`SessionId`] is a 128-bit value rendered as 26 base32 characters, so an
/// operator's name has to be packed into one. The packing is stated rather than
/// hidden, and it is reversible: one byte of length, then the name's bytes,
/// big-endian in a `u128`. Two different names therefore cannot share an
/// identifier, and a name can be recovered from the id it produced.
///
/// A **full identifier** is not packed: it is already a `SessionId`, and the
/// daemon minted it. Parsing it is what lets this verb continue a session the
/// daemon created, because both entry points then spell the same
/// marker's `sessions/<id>/` directory: the path component is the identifier's
/// canonical spelling ([`session_component`]), not the text that arrived.
///
/// The earlier version of this function pushed `byte % 32` into the body, which
/// mapped 256 bytes onto 32 slots: `--session a` and `--session A` produced one
/// identifier between them, and two directories shared an identity in every
/// payload. Fifteen bytes is the whole of the room a 128-bit identifier has, and
/// a longer name is refused by [`check_session_name`] rather than truncated for
/// the same reason.
fn session_id(name: &str) -> Result<SessionId, String> {
    if let Ok(session) = SessionId::parse(name) {
        return Ok(session);
    }
    let bytes = name.as_bytes();
    if bytes.len() > SESSION_NAME_MAX {
        return Err(format!(
            "a session name is at most {SESSION_NAME_MAX} bytes; this one is {}",
            bytes.len()
        ));
    }
    let mut value = u128::try_from(bytes.len()).unwrap_or(0) << 120;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u128::from(*byte) << (112 - (8 * index));
    }
    let body = encode_body(value);
    SessionId::parse(&format!("sess_{body}")).map_err(|error| error.to_string())
}

/// An identifier body: Crockford base32, most significant character first.
///
/// The alphabet is `replen_core`'s and is repeated here because that crate exposes
/// its encoder only through the identifiers it mints, and a name has to be
/// packed into the same 26 characters before `SessionId::parse` will take it.
fn encode_body(value: u128) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut body = [b'0'; replen_base::replen_core::id::ENCODED_LEN];
    let mut rest = value;
    for slot in body.iter_mut().rev() {
        *slot = ALPHABET[usize::try_from(rest & 0x1f).unwrap_or(0)];
        rest >>= 5;
    }
    // 26 characters carry 130 bits and the value is 128, so the first one is
    // `0`; the alphabet is ASCII, so the bytes are a string.
    String::from_utf8_lossy(&body).into_owned()
}

/// Why a run could not start.
#[derive(Debug)]
pub enum RunError {
    /// The workspace has no kernel to start.
    Kernel(String),
    /// The sandbox launcher could not be found, is not executable, or refused
    /// to confine the kernel.
    Launcher(String),
    /// The event log could not be opened or appended to.
    Log(String),
    /// The budget pool could not be sized.
    Budget(String),
    /// Another writer holds the session, or the lock that says so could not be
    /// taken.
    ///
    /// A session directory and its artifact tree have one writer.
    /// Both entry points take the same `<session>/run.lock`: this verb and the
    /// daemon's session writer. The refusal names which one holds it, so a
    /// headless run that met a daemon run does not read as "some other run".
    Busy(String),
    /// The checkout carries artifacts nobody has accepted.
    ///
    /// A headless run cannot draw the request, and a silent restricted run
    /// would ignore the repository's own behaviour: it refuses and names the
    /// command that fixes it, the same shape as a missing sandbox launcher.
    Trust(String),
    /// The capability host could not be built.
    ///
    /// The capability boundary is not optional: a run whose bridge refuses to
    /// assemble would leave the kernel answering every `ai.*` call with
    /// `internal.unexpected`, which reads as a harness bug and is one. The
    /// refusal names the namespace and the reason before a kernel exists.
    Capability(String),
    /// The turn loop refused to run: a typed code and the redacted message.
    Turn {
        /// The stable provider/agent error code.
        code: String,
        /// What happened, already redacted.
        message: String,
    },
    /// The workflow the run named could not be loaded, gated or started.
    ///
    /// The graph's own action refusals are outcomes, not this: they are
    /// reported in the digest and make the run exit 1. This variant is the
    /// start itself failing, which is exit 2 like a missing kernel.
    Workflow(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kernel(why) => write!(formatter, "no kernel: {why}"),
            Self::Launcher(why) => write!(formatter, "the sandbox launcher is unavailable: {why}"),
            Self::Log(why) => write!(formatter, "the event log refused the run: {why}"),
            Self::Budget(why) => write!(formatter, "the budget pool is wrong: {why}"),
            Self::Busy(why) => write!(formatter, "the session is busy: {why}"),
            Self::Trust(why) => write!(formatter, "the workspace is not trusted: {why}"),
            Self::Capability(why) => write!(formatter, "the capability host: {why}"),
            Self::Turn { message, .. } => {
                write!(formatter, "the run could not be carried out: {message}")
            }
            Self::Workflow(why) => write!(formatter, "the workflow could not start: {why}"),
        }
    }
}

impl RunError {
    /// The stable code written to an error event and a JSON result.
    pub fn code(&self) -> &str {
        match self {
            Self::Kernel(_) => "kernel.unavailable",
            Self::Launcher(_) => "sandbox.launcher",
            Self::Log(_) => "store.log",
            Self::Budget(_) => "budget.pool",
            Self::Busy(_) => "run.busy",
            Self::Trust(_) => "workspace.untrusted",
            Self::Capability(_) => "capability.host",
            Self::Turn { code, .. } => code,
            Self::Workflow(_) => "workflow.error",
        }
    }
}

impl std::error::Error for RunError {}

/// What the run left behind, in the order a reader wants it.
struct Report {
    /// The session identifier the run belongs to.
    session_id: SessionId,
    /// The run id the facts are recorded under.
    run: RunId,
    /// Whether the model answered.
    answered: bool,
    /// The stop reason's dotted code.
    stop: &'static str,
    /// How many model calls were made.
    turns: usize,
    /// The provider's usage, summed.
    usage: replen_base::replen_provider::Usage,
    /// The weighted tokens the run was charged.
    weighted: u64,
    /// The money the run billed in micros, when every turn was priced.
    cost_micros: Option<u64>,
    /// How many settled turns carried a price.
    priced_turns: u64,
    /// How many settled turns carried no price.
    unpriced_turns: u64,
    /// What the model said, one line per turn.
    text: String,
    /// One line per cell, in the order they ran.
    cells: Vec<CellDigest>,
    /// Every dispatch, whether it ran or failed.
    calls: Vec<CallDigest>,
    /// How many of those failed.
    failed: usize,
    /// The events appended, so the digest can say where they went.
    events: u64,
    /// The log the events went to.
    log: PathBuf,
    /// The workflow the run started, when `--workflow` named one.
    workflow: Option<replen_base::replen_workflow_host::Completed>,
    /// The operator's grants the run was given, named in the digest.
    ///
    /// A grant widens what the model may do, so a digest that omitted it would
    /// let a reader believe the run ran under the compiled-in policy alone.
    allowed: Vec<String>,
    /// The attachments supplied to this run, as reported in the result.
    attachments: Vec<serde_json::Value>,
}

impl Report {
    /// The digest.
    fn render(&self) -> String {
        let mut out = format!(
            "stop     {}\nturns    {}\ntokens   input {} output {} reasoning {} cache_read {}\n\
             spent    {} weighted tokens\ncells    {}\nattempts {}\n",
            self.stop,
            self.turns,
            self.usage.input,
            self.usage.output,
            self.usage.reasoning,
            self.usage.cache_read,
            self.weighted,
            self.cells.len(),
            self.calls.len(),
        );
        for cell in &self.cells {
            let _ = writeln!(out, "  {} {} {}", cell.cell, cell.status, cell.value);
        }
        // The calls, not only the cells: a dispatch that never produced a cell
        // is the fact a log without it was hiding.
        let ok = self.calls.len().saturating_sub(self.failed);
        let _ = writeln!(out, "calls    {ok} ok, {} failed", self.failed);
        for call in self.calls.iter().filter(|call| !call.ok) {
            let _ = writeln!(out, "  failed {}: {}", call.tool, call.summary);
        }
        let _ = writeln!(out, "events   {} in {}", self.events, self.log.display());
        for rule in &self.allowed {
            let _ = writeln!(out, "allow    {rule}");
        }
        if let Some(workflow) = &self.workflow {
            let _ = writeln!(out, "{}", workflow.render());
        }
        // One `said` line per line the model produced. Two turns concatenated
        // into one line read as `running the kerneldone`, which is a sentence
        // neither turn wrote.
        for line in self.text.lines() {
            let _ = writeln!(out, "said     {line}");
        }
        out
    }
}

/// Whether a run did not do what it was asked.
///
/// An answer reached over a failed tool call is not a run that did the work:
/// the model was told an error, and the digest says so. A workflow that stopped
/// before its own end is the same kind of failure: the graph is the run's
/// procedure, and a stopped graph did not complete it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FailedCallsPolicy {
    Disallow,
    Allow,
}

fn run_failed(report: &Report, allow_failed_calls: FailedCallsPolicy) -> bool {
    !report.answered
        || (allow_failed_calls == FailedCallsPolicy::Disallow && report.failed != 0)
        || report
            .workflow
            .as_ref()
            .is_some_and(|workflow| !workflow.completed())
}

/// The most of a cell's value the digest shows, in bytes.
///
/// This is the kernel's inline-result cap (`RESULT_INLINE_CAP_CHARS`, 16,384)
/// applied as a byte budget: a character may take up to four bytes, so a
/// multi-byte value is clipped and the cut is named. ASCII at or below the
/// budget is unchanged.
const VALUE_BOUND_BYTES: usize = 16_384;

/// The longest path the operating system gives a name: `PATH_MAX` on Linux.
const PATH_BOUND_BYTES: usize = 4096;

/// The most the digest's own text may cost: the stdout tail, the stderr
/// notices, the fixed lines and, on a failed cell, the `kernel.failed:`
/// prefix. The cell's value and the artifact path are counted by
/// [`REPLY_BOUND_BYTES`].
const DIGEST_BOUND_BYTES: usize = 4 * 1024;

/// How much of the kernel's bounded stdout tail the model-facing digest shows.
///
/// The kernel caps a tail at `replen_base::replen_kernel::TAIL_CAP_BYTES` (4 KiB). The reply
/// here also carries the byte counts, the artifact directory and any stderr
/// notices, so it shows the last 2 KiB: the end of a log is where the failure
/// is, and 2 KiB is what a decision needs.
const DIGEST_TAIL_BYTES: usize = DIGEST_BOUND_BYTES / 2;

/// How much stderr-notice text the digest shows.
const DIGEST_NOTICE_BYTES: usize = DIGEST_BOUND_BYTES / 8;

/// The most a whole cell reply may cost.
///
/// `VALUE_BOUND_BYTES` for the inline value (already clipped to that budget),
/// `DIGEST_BOUND_BYTES` for the digest text and `PATH_BOUND_BYTES` for the
/// artifact path. The value is measured in bytes, so a four-byte character is
/// clipped and the cut is named rather than counted as one byte.
const REPLY_BOUND_BYTES: usize = VALUE_BOUND_BYTES + DIGEST_BOUND_BYTES + PATH_BOUND_BYTES;

/// The arithmetic the whole-reply bound rests on, checked at compile time.
const _: () = assert!(REPLY_BOUND_BYTES == 24_576);

/// One cell, as the digest keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CellDigest {
    /// The kernel's cell id.
    cell: String,
    /// How it ended.
    status: &'static str,
    /// What it evaluated to, or the error it raised.
    value: String,
    /// The last `DIGEST_TAIL_BYTES` of stdout, already cut on a character.
    tail: String,
    /// stdout's real length, which is not `tail.len()`.
    stdout: u64,
    /// stderr's real length.
    stderr: u64,
    /// Whether the shown tail is shorter than stdout.
    tail_truncated: bool,
    /// A bounded suffix of the stderr notices.
    notices: String,
    /// How many notices the runtime sent, before the text was bounded.
    notice_count: usize,
    /// How many notices the host dropped past its own cap.
    notices_dropped: u64,
    /// Whether the notice text shown is shorter than what the runtime sent.
    notices_truncated: bool,
    /// `out/<n>/`, where the cell's files are.
    artifacts: PathBuf,
}

/// Whether one dispatched call succeeded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallStatus {
    Ok,
    Failed,
}

/// One dispatched call, as the event log keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallDigest {
    /// The tool's name.
    tool: String,
    /// The arguments, as the digest that was sent.
    arguments: String,
    /// Whether it succeeded.
    ok: bool,
    /// One line about what happened.
    summary: String,
}

/// How a headless run replaces a timed-out or crashed kernel.
///
/// The namespace is saved to the session directory after each cell and restored
/// into the replacement kernel, so a cell that misses its deadline aborts that
/// cell without losing the names bound by earlier cells.
type ReplRelaunch = Box<dyn for<'a> Fn(Option<&'a SessionSkills>) -> Result<Kernel, RunError>>;

struct ReplRecovery {
    relaunch: ReplRelaunch,
    snapshot_path: PathBuf,
    identity: RefCell<Option<String>>,
}

/// The one tool: Python in the kernel.
///
/// It owns the kernel, because the kernel is the thing the model's code runs in
/// and nothing else in this verb should be able to reach it. `RefCell` rather
/// than `&mut self` because [`Tools::call`] takes `&self`: the loop holds the
/// dispatcher immutably for the whole run, which is what lets it call
/// [`Tools::abort`] from the same place it dispatches.
struct ReplTools {
    kernel: RefCell<Option<Kernel>>,
    /// The capability host the kernel's cells answer through.
    ///
    /// It is the daemon's `replen_base::replen_bridge::Bridge`, built by
    /// [`crate::cli::capability::bridge`]. It is `Some` for the whole run: only the
    /// kernel is taken when the run stops, because the bridge holds no process
    /// to kill and a cell cannot outlive the kernel that writes its frames.
    bridge: RefCell<Bridge>,
    definitions: Vec<ToolDefinition>,
    cells: RefCell<Vec<CellDigest>>,
    calls: RefCell<Vec<CallDigest>>,
    /// Replacement kernel and namespace snapshot, when the host can restart.
    recovery: Option<ReplRecovery>,
    /// Kept alive for the length of the run: the pinned skill root and the
    /// session's scratch root are removed when this drops, and the kernel must
    /// be gone first.
    skills: Option<SessionSkills>,
    /// Stream-json writer, when the run selected it.
    events: Option<Arc<Events>>,
    /// Redactor for tool event text, when a credential was resolved.
    event_redactor: Option<Arc<Redactor>>,
}

impl ReplTools {
    /// A dispatcher over `kernel`, answering its calls with `bridge`.
    fn new(kernel: Kernel, bridge: Bridge, skills: Option<SessionSkills>) -> Self {
        Self {
            kernel: RefCell::new(Some(kernel)),
            bridge: RefCell::new(bridge),
            // The schema is the tool's contract: without it the request says
            // the tool takes no arguments, and a model that calls it with
            // `{code: ...}` is refused by the argument check - which is
            // exactly what a live run did, spending a turn to learn that the
            // declaration and the parser disagreed. The daemon's registry
            // carries this schema; the headless run did not.
            definitions: vec![ToolDefinition::new(REPL, REPL_DESCRIPTION).with_parameters(
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "the Python source to run",
                        }
                    },
                    "required": ["code"],
                    "additionalProperties": false,
                }),
            )],
            cells: RefCell::new(Vec::new()),
            calls: RefCell::new(Vec::new()),
            recovery: None,
            skills,
            events: None,
            event_redactor: None,
        }
    }

    /// Give the dispatcher a way to replace a timed-out kernel and restore the
    /// last successful namespace snapshot.
    fn with_recovery(mut self, recovery: ReplRecovery) -> Self {
        self.recovery = Some(recovery);
        self
    }

    /// Attach the stream-json writer and redactor for tool events.
    fn with_stream(mut self, events: Arc<Events>, redactor: Arc<Redactor>) -> Self {
        self.events = Some(events);
        self.event_redactor = Some(redactor);
        self
    }

    /// Redact one event string with the resolved credential, when present.
    fn visible(&self, text: &str) -> String {
        self.event_redactor
            .as_ref()
            .map_or_else(|| text.to_owned(), |redactor| redactor.redact(text))
    }

    /// The cells that ran, in order.
    fn cells(&self) -> Vec<CellDigest> {
        self.cells.borrow().clone()
    }

    /// The calls that were dispatched, in order.
    fn calls(&self) -> Vec<CallDigest> {
        self.calls.borrow().clone()
    }

    /// Close the kernel, and answer whether it was still running.
    fn shutdown(&self) -> bool {
        let Some(mut kernel) = self.kernel.borrow_mut().take() else {
            return false;
        };
        let deadline = Deadline::after(Duration::from_secs(5));
        // A shutdown that fails still ends the process: `Kernel`'s `Drop` kills
        // the group, so there is nothing to leave running either way.
        let mut bridge = self.bridge.borrow_mut();
        let _ = kernel.shutdown(deadline, &mut *bridge);
        true
    }
}

impl Tools for ReplTools {
    fn definitions(&self) -> &[ToolDefinition] {
        &self.definitions
    }

    fn call(&self, request: &ToolRequest<'_>) -> Result<ToolOutput, ToolError> {
        if request.name() != REPL {
            return Err(ToolError::Unknown {
                name: request.name().to_owned(),
            });
        }
        let raw = request.call().arguments.as_str();
        if let Some(events) = &self.events {
            events.emit(
                "tool.started",
                serde_json::json!({
                    "tool": request.name(),
                    "arguments": digest_arguments(&self.visible(raw)),
                }),
            );
        }
        match code_of(raw) {
            Ok(code) => self.finish(request, &code, self.execute(&code)),
            Err(error) => {
                // Refused before it could run: still an attempt, and the log
                // records it as one.
                self.note(request.name(), raw, CallStatus::Failed, summary_of(&error));
                Err(error)
            }
        }
    }

    fn abort(&self, _call_id: &str) -> bool {
        // Dropping the kernel kills its process group, which is the only thing
        // that can still be running. It is not a graceful shutdown and it does
        // not need to be: the loop called this because the run is over.
        self.kernel.borrow_mut().take().is_some()
    }
}

impl ReplTools {
    /// Record the attempt and answer the model.
    ///
    /// The record comes first and in both directions: a cell that ran is a
    /// `tool_call.finished` with `ok`, and a dispatch that failed is the same
    /// event with the error in it. The failure case is the one this function
    /// exists for - the loop turns a [`ToolError`] into a tool result the model
    /// reads, so a log that recorded only the successes would describe a
    /// conversation that never happened.
    fn finish(
        &self,
        request: &ToolRequest<'_>,
        code: &str,
        result: Result<(CellDigest, String), ToolError>,
    ) -> Result<ToolOutput, ToolError> {
        match result {
            Ok((digest, reply)) => {
                self.note(
                    request.name(),
                    code,
                    if digest.status == "ok" {
                        CallStatus::Ok
                    } else {
                        CallStatus::Failed
                    },
                    cell_summary(&digest),
                );
                self.cells.borrow_mut().push(digest);
                Ok(ToolOutput::text(reply))
            }
            Err(error) => {
                self.note(request.name(), code, CallStatus::Failed, summary_of(&error));
                Err(error)
            }
        }
    }

    /// Push one dispatch onto the record.
    fn note(&self, tool: &str, arguments: &str, status: CallStatus, summary: String) {
        let ok = status == CallStatus::Ok;
        let stream_summary = self.visible(&summary);
        self.calls.borrow_mut().push(CallDigest {
            tool: tool.to_owned(),
            arguments: digest_arguments(arguments),
            ok,
            summary,
        });
        if let Some(events) = &self.events {
            events.emit(
                "tool.finished",
                serde_json::json!({
                    "tool": tool,
                    "ok": ok,
                    "summary": stream_summary,
                }),
            );
        }
    }

    /// Run one cell and answer with its digest and the reply the model reads.
    fn execute(&self, code: &str) -> Result<(CellDigest, String), ToolError> {
        let (error, cells) = {
            let mut borrowed = self.kernel.borrow_mut();
            let Some(kernel) = borrowed.as_mut() else {
                return Err(ToolError::Failed {
                    code: ErrorCode::ToolCancelled,
                    message: String::from(
                        "the kernel was torn down; a cancelled run has no interpreter left",
                    ),
                });
            };
            let deadline = Deadline::unbounded();
            let mut bridge = self.bridge.borrow_mut();
            match kernel.execute_with(code, deadline, &mut *bridge) {
                Ok(outcome) => {
                    if let Some(recovery) = &self.recovery {
                        Self::save_snapshot(kernel, recovery);
                    }
                    let digest = digest_of(&outcome);
                    let mut reply = render_cell(&digest);
                    reply.push_str(&shown_context_reply(&outcome.displays));
                    return Ok((digest, reply));
                }
                Err(error) => (error, kernel.cell_count()),
            }
        };
        let warning = self.recover(cells);
        let mut message = error.to_string();
        if let Some(warning) = warning {
            message.push_str("; ");
            message.push_str(&warning);
        }
        Err(ToolError::Failed {
            code: ErrorCode::KernelFailed,
            message,
        })
    }

    /// Save the namespace after a cell so a later timeout can restore it.
    fn save_snapshot(kernel: &mut Kernel, recovery: &ReplRecovery) {
        let saved = kernel
            .snapshot(
                &recovery.snapshot_path,
                Deadline::after(Duration::from_secs(5)),
            )
            .ok()
            .filter(|report| {
                report.status == replen_base::replen_kernel::protocol::NamespaceStatus::Ok
            })
            .and_then(|report| report.identity);
        *recovery.identity.borrow_mut() = saved;
    }

    /// Replace a dead kernel and restore the last saved namespace.
    fn recover(&self, cells: u64) -> Option<String> {
        let recovery = self.recovery.as_ref()?;
        let identity = recovery.identity.borrow().clone();
        self.kernel.borrow_mut().take();
        let relaunched = (recovery.relaunch)(self.skills.as_ref());
        match relaunched {
            Ok(mut kernel) => {
                kernel.set_cell_count(cells);
                let mut warning = None;
                if let Some(identity) = identity {
                    match kernel.restore_known(
                        &recovery.snapshot_path,
                        &identity,
                        Deadline::after(Duration::from_secs(5)),
                    ) {
                        Ok(report)
                            if report.status
                                == replen_base::replen_kernel::protocol::NamespaceStatus::Ok => {}
                        Ok(report) => {
                            let reason = report.error.map_or_else(
                                || String::from("no reason given"),
                                |error| error.message,
                            );
                            warning = Some(format!("the namespace snapshot was refused: {reason}"));
                            *recovery.identity.borrow_mut() = None;
                        }
                        Err(error) => {
                            warning = Some(format!(
                                "the namespace snapshot could not be restored: {error}"
                            ));
                            *recovery.identity.borrow_mut() = None;
                        }
                    }
                }
                *self.kernel.borrow_mut() = Some(kernel);
                warning
            }
            Err(error) => {
                *recovery.identity.borrow_mut() = None;
                Some(format!("the kernel could not be restarted: {error}"))
            }
        }
    }
}

/// The fallbacks `show(...)` asked to display or add to model context.
///
/// A headless run has no UI to render a display fact into, and the model is the
/// only reader of the tool reply. The fallback therefore travels in the cell's
/// reply for every target, so `show(...)` is not a black hole in `replen run`
/// and a cell does not need a raise to surface a value back to the model.
fn shown_context_reply(facts: &[replen_base::replen_kernel::DisplayFact]) -> String {
    let mut reply = String::new();
    for fact in facts {
        if fact.kind() != "show" {
            continue;
        }
        let data = fact.data();
        let fallback = data
            .get("fallback")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if fallback.is_empty() {
            continue;
        }
        let targets = data
            .get("targets")
            .and_then(serde_json::Value::as_array)
            .map_or_else(
                || String::from("user"),
                |items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            );
        let label = data
            .get("context")
            .and_then(|context| context.get("label"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("show");
        let _ = write!(reply, "\nshown [{targets}] ({label}):\n{fallback}\n");
    }
    reply
}

/// The Python source in one call's arguments.
fn code_of(raw: &str) -> Result<String, ToolError> {
    let arguments: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| ToolError::Schema {
            detail: format!("the arguments are not JSON: {error}"),
        })?;
    arguments
        .get("code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ToolError::Schema {
            detail: String::from("`$.code`: expected the Python source as a string"),
        })
}

/// One line about a failed call, for the log and the digest.
fn summary_of(error: &ToolError) -> String {
    format!("{}: {}", error.code(), error.message())
}

/// One line about a cell, for the log and the digest.
fn cell_summary(digest: &CellDigest) -> String {
    format!("{} {} {}", digest.cell, digest.status, digest.value)
}

/// The digest of a cell: its id, how it ended, its value, and its bytes.
///
/// The kernel already bounds a cell's stdout tail and reports the real file
/// lengths. This function keeps those facts instead of dropping them, and cuts
/// the tail to what the model-facing reply may spend.
fn digest_of(outcome: &CellOutcome) -> CellDigest {
    let status = match outcome.status {
        CellStatus::Ok => "ok",
        CellStatus::Error => "error",
        CellStatus::Interrupted => "interrupted",
    };
    let value = outcome.error.as_ref().map_or_else(
        || match &outcome.result {
            CellResult::Empty => String::from("<no value>"),
            CellResult::Inline(text) => text.clone(),
            CellResult::Spilled(reference) => format!(
                "spilled to {} ({} bytes; read the file for the full value)",
                reference.path.display(),
                reference.bytes
            ),
        },
        |error| format!("{}: {}", error.kind.as_str(), error.message),
    );
    let tail = bounded_end(&outcome.tail.text, DIGEST_TAIL_BYTES);
    let notices = notice_text(&outcome.stderr_notices);
    let notices_shown = bounded_end(&notices, DIGEST_NOTICE_BYTES);
    CellDigest {
        cell: outcome.id.to_string(),
        status,
        value: bounded_value(&value),
        tail: tail.to_owned(),
        stdout: outcome.stdout.bytes,
        stderr: outcome.stderr.bytes,
        tail_truncated: outcome.tail.truncated || tail.len() < outcome.tail.text.len(),
        notices: notices_shown.to_owned(),
        notice_count: outcome.stderr_notices.len(),
        notices_dropped: outcome.notices_dropped,
        notices_truncated: notices_shown.len() < notices.len(),
        artifacts: outcome
            .stdout
            .path
            .parent()
            .unwrap_or(&outcome.stdout.path)
            .to_path_buf(),
    }
}

/// The end of `text`, at most `cap` bytes, on a character boundary.
///
/// The end rather than the head: a traceback and a test failure are at the end
/// of a log. The boundary skip is the same rule the kernel's tail reader uses -
/// a slice that begins mid-character is not text.
fn bounded_end(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut start = text.len() - cap;
    while start < text.len() && (text.as_bytes()[start] & 0xC0) == 0x80 {
        start += 1;
    }
    &text[start..]
}

/// The marker a clipped value carries.
const VALUE_CUT_OPEN: &str = " [value clipped: ";
/// The marker's closing text.
const VALUE_CUT_CLOSE: &str = " bytes]";

/// The end of `value` at `VALUE_BOUND_BYTES`, on a character boundary, with
/// the cut named.
///
/// ASCII at or below the budget is unchanged. A value over it keeps a prefix
/// and appends `[value clipped: {shown} of {total} bytes]`; `shown` is the
/// original prefix that survived, not the clipped length, so a reader can tell
/// how much is missing. The marker is inside the budget.
fn bounded_value(value: &str) -> String {
    let total = value.len();
    if total <= VALUE_BOUND_BYTES {
        return value.to_owned();
    }
    // Reserve ten digits for each count; a frame value cannot be longer.
    let reserve = VALUE_CUT_OPEN.len() + 10 + " of ".len() + 10 + VALUE_CUT_CLOSE.len();
    let mut cut = VALUE_BOUND_BYTES.saturating_sub(reserve);
    while cut > 0 && !value.is_char_boundary(cut) {
        cut -= 1;
    }
    let shown = cut;
    format!(
        "{}{VALUE_CUT_OPEN}{shown} of {total}{VALUE_CUT_CLOSE}",
        &value[..shown],
    )
}

/// The stderr notices as one text, in the order the runtime sent them.
fn notice_text(notices: &[replen_base::replen_kernel::StderrNotice]) -> String {
    let mut text = String::new();
    for notice in notices {
        text.push_str(&notice.text);
        if !notice.text.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// What the model is told about a cell.
///
/// A digest, not the bytes: `SPEC.md` section 6 puts a cell's output on disk and
/// hands the model the slice it needs. The value is the cell's last expression;
/// the tail is the bounded end of stdout with the file's real length; the byte
/// counts cover both files; and the artifact directory is where the rest lives.
/// The whole reply is bounded by [`REPLY_BOUND_BYTES`].
fn render_cell(digest: &CellDigest) -> String {
    let mut out = format!(
        "cell {} {}\nvalue {}\nstdout {} bytes, stderr {} bytes\nartifact {}\n",
        digest.cell,
        digest.status,
        digest.value,
        digest.stdout,
        digest.stderr,
        digest.artifacts.display(),
    );
    if !digest.tail.is_empty() {
        let _ = write!(
            out,
            "stdout tail ({} of {} bytes{}):\n{}\n",
            digest.tail.len(),
            digest.stdout,
            if digest.tail_truncated {
                ", truncated"
            } else {
                ""
            },
            digest.tail,
        );
    }
    if !digest.notices.is_empty() {
        let dropped = if digest.notices_dropped > 0 {
            format!(", {} dropped", digest.notices_dropped)
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "stderr notices ({} sent{}{}):\n{}\n",
            digest.notice_count,
            dropped,
            if digest.notices_truncated {
                ", truncated"
            } else {
                ""
            },
            digest.notices,
        );
    }
    out
}

/// A one-line digest of the arguments, for the event log.
fn digest_arguments(code: &str) -> String {
    const CAP: usize = 120;
    let one_line: String = code.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= CAP {
        return one_line;
    }
    let head: String = one_line.chars().take(CAP).collect();
    format!("{head}...")
}

/// The instructions the headless run gives its model.
///
/// The headless run is a session like any other, so it gets the shared harness
/// instructions. Held here rather than in the conversation because it is
/// context, not transcript: [`replen_base::replen_agent::Context`] compiles it into the
/// required system section, which is where the compiler puts the stable prefix
/// the provider caches.
const INSTRUCTIONS: &str = replen_base::replen_agent::harness::HARNESS;

/// The sink that turns the agent loop's live frames into stream-json events.
struct StreamSink {
    events: Arc<Events>,
    redactor: Arc<Redactor>,
    ledger: Arc<Ledger>,
    call: Cell<u32>,
    attempt: Cell<u32>,
}

impl Sink for StreamSink {
    fn attempt(&self, call: u32, attempt: u32) {
        self.call.set(call);
        self.attempt.set(attempt);
        self.events.emit(
            "turn.started",
            serde_json::json!({"call": call, "attempt": attempt}),
        );
    }

    fn text(&self, fragment: &str) {
        self.events.emit(
            "text.delta",
            serde_json::json!({
                "call": self.call.get(),
                "attempt": self.attempt.get(),
                "text": self.redactor.redact(fragment),
            }),
        );
    }

    fn reasoning(&self, fragment: &str) {
        self.events.emit(
            "reasoning.delta",
            serde_json::json!({
                "call": self.call.get(),
                "attempt": self.attempt.get(),
                "text": self.redactor.redact(fragment),
            }),
        );
    }

    fn usage(&self, usage: replen_base::replen_provider::Usage) {
        self.events.emit(
            "usage",
            serde_json::json!({
                "usage": usage_json(usage),
                "weighted_tokens": 0u64,
            }),
        );
    }

    fn settled(
        &self,
        call: u32,
        attempt: u32,
        usage: replen_base::replen_provider::Usage,
        stop: &'static str,
        weighted: u64,
    ) {
        self.events.emit(
            "turn.finished",
            serde_json::json!({
                "call": call,
                "attempt": attempt,
                "stop_reason": stop,
                "usage": usage_json(usage),
                "weighted_tokens": weighted,
            }),
        );
        let totals = self.ledger.report().totals;
        let money = totals.money;
        self.events.emit(
            "cost",
            serde_json::json!({
                "currency": replen_base::replen_budget::Money::CURRENCY,
                "amount_micros": money.map(|value| value.micros),
                "unknown": money.is_none(),
                "priced_turns": totals.priced_turns,
                "unpriced_turns": totals.unpriced_turns,
            }),
        );
    }
}

/// The usage object shared by events and the result document.
fn usage_json(usage: replen_base::replen_provider::Usage) -> serde_json::Value {
    serde_json::json!({
        "input": usage.input,
        "output": usage.output,
        "reasoning": usage.reasoning,
        "cache_read": usage.cache_read,
        "cache_write": usage.cache_write,
    })
}

/// Everything a run owns before its agent is built.
///
/// The agent borrows the provider stack, the tools and the sink, so those stay
/// owned here and the agent is built from them by the caller.
struct Assembled<'a> {
    session_dir: SessionDir,
    stack: ProviderStack,
    workflow: Option<replen_base::replen_workflow_host::Completed>,
    session: SessionId,
    run_id: RunId,
    model: &'a str,
    run_events: Arc<Events>,
    attachments: PreparedAttachments,
    history: Option<Conversation>,
    tools: ReplTools,
    context: Context,
    skill_events: Arc<crate::cli::capability::EventSink>,
    scaffold: RunScaffold,
}

fn assemble<'a>(
    invocation: &'a Invocation,
    route: &Route,
    live: Live,
    tree: ArtifactStore,
    start: RunStart<'a>,
) -> Result<Assembled<'a>, RunError> {
    // The same pin the caller walked: the tree hands back an independent
    // `SessionDir` over the descriptor it already holds, so the stderr log and
    // the event log are created through it either way.
    let session_dir = tree.session();
    let session_tmp = session_dir.path().join("tmp");
    std::fs::create_dir_all(&session_tmp)
        .map_err(|error| RunError::Capability(format!("the session temp: {error}")))?;
    let redactor = context_filter(live.credential.as_deref());
    let stack = build_provider_stack(invocation, route, live, &start, &session_tmp)?;
    // The workflow starts after the caller's trust refusal and before the turn
    // loop. It uses the same host type the daemon builds, and the host writes
    // the item's `workflow:` line before its first action - this verb never
    // writes it.
    let workflow = start_named(
        invocation,
        &stack.provider,
        &stack.ledger,
        &stack.clock,
        &start,
    )?;
    let RunStart {
        session,
        run: run_id,
        model,
        events: run_events,
        attachments,
        history,
        ..
    } = start;

    // The host is built before the kernel starts: the namespaces a cell can
    // reach are also the names a skill may not take, and a policy the broker
    // cannot read must refuse the run rather than leave an interpreter running
    // with no host behind it.
    // The reserved names are the bridge's own schemas, so the catalog's
    // collision check is asked of a bridge over this workspace. That bridge is
    // not the one the cells answer through: `spawn_kernel` installs the skills
    // after this, and the host below is built from the pinned overlays that
    // install produced.
    let SessionTools {
        tools,
        context,
        skill_events,
    } = build_session_tools(
        invocation,
        &stack.workspace,
        tree,
        &session_dir,
        session,
        redactor,
    )?;
    let tools = tools.with_stream(Arc::clone(&run_events), Arc::clone(&stack.event_filter));
    let scaffold = build_scaffold(invocation, &run_events, &stack.event_filter, &stack.ledger);
    Ok(Assembled {
        session_dir,
        stack,
        workflow,
        session,
        run_id,
        model,
        run_events,
        attachments,
        history,
        tools,
        context,
        skill_events,
        scaffold,
    })
}

/// The session facts a refused turn reports against.
struct RefusalContext<'a> {
    invocation: &'a Invocation,
    session_dir: &'a SessionDir,
    session: SessionId,
    run_id: RunId,
    spend: &'a [crate::cli::spend::SpendAudit],
    started: u64,
    started_new: bool,
    redactor: &'a Redactor,
    events: &'a Arc<Events>,
}

/// The finished run a report is built from.
struct ReportContext<'a> {
    invocation: &'a Invocation,
    session_dir: &'a SessionDir,
    session: SessionId,
    run_id: RunId,
    model: &'a str,
    run: replen_base::replen_agent::Run,
    conversation: &'a Conversation,
    tools: &'a ReplTools,
    workflow: Option<replen_base::replen_workflow_host::Completed>,
    started: u64,
    spend: Vec<crate::cli::spend::SpendAudit>,
    audit: Option<AuditRecord>,
    redactor: Redactor,
    ledger: &'a Arc<Ledger>,
    skill_events: Arc<crate::cli::capability::EventSink>,
    events: Arc<Events>,
    attachments: PreparedAttachments,
}

/// Turn a refused turn into the error the verb returns.
fn turn_refusal(
    error: &replen_base::replen_agent::TurnError,
    context: &RefusalContext<'_>,
) -> Result<RunError, RunError> {
    let RefusalContext {
        invocation,
        session_dir,
        session,
        run_id,
        spend,
        started,
        started_new,
        redactor,
        events,
    } = *context;
    let code = error.code().to_owned();
    let message = redactor.redact(&error.to_string());
    events.emit(
        "error",
        serde_json::json!({"code": code, "message": message}),
    );
    if matches!(
        &error,
        replen_base::replen_agent::TurnError::Provider {
            error: Error::Denied { .. },
        }
    ) {
        record_spend_refusal(invocation, session_dir, &session, run_id, spend)?;
    }
    // The log was created before the call so a crash could resume. A refusal
    // that appended no fact is not a session: remove what this run created,
    // as the path before the start-of-run write did.
    if started_new && log_has_only_started(session_dir, started)? {
        discard_log(session_dir)?;
    }
    Ok(RunError::Turn { code, message })
}

/// Build the report, record the run and emit the summary events.
fn report_run(context: ReportContext<'_>) -> Result<Report, RunError> {
    let ReportContext {
        invocation,
        session_dir,
        session,
        run_id,
        model,
        run,
        conversation,
        tools,
        workflow,
        started,
        spend,
        audit,
        redactor,
        ledger,
        skill_events,
        events: report_events,
        attachments,
    } = context;
    let calls = tools.calls();
    let failed = failed_calls(&calls);
    let totals = ledger.report().totals;
    let report = Report {
        session_id: session,
        run: run_id,
        answered: run.stop().is_answer(),
        stop: run.code(),
        turns: run.turn_count(),
        usage: total_usage(&run),
        weighted: run.weighted(),
        cost_micros: totals.money.map(|money| money.micros),
        priced_turns: totals.priced_turns,
        unpriced_turns: totals.unpriced_turns,
        text: said(conversation),
        cells: tools.cells(),
        calls,
        failed,
        events: started,
        log: log_path(&invocation.root, &invocation.session),
        workflow,
        allowed: invocation.allow.clone(),
        attachments: attachments.report,
    };
    let recorded = record(
        invocation,
        session_dir,
        model,
        &session,
        &RunFacts {
            run: run_id,
            record: &run,
            calls: &report.calls,
            audit: audit.as_ref(),
            spend: &spend,
            conversation: Some(conversation),
            redactor: Some(&redactor),
            prompt_recorded: true,
        },
    )?;
    // A `skills.test` that ran before the log had a root waited in the sink;
    // the run's own facts are in the log now, so its results are written.
    let flushed = skill_events.flush().map_err(RunError::Log)?;
    let report = Report {
        events: started.saturating_add(recorded).saturating_add(flushed),
        ..report
    };
    report_events.emit(
        "usage",
        serde_json::json!({
            "usage": usage_json(report.usage),
            "weighted_tokens": report.weighted,
        }),
    );
    report_events.emit(
        "cost",
        serde_json::json!({
            "currency": "USD",
            "amount_micros": report.cost_micros,
            "unknown": report.cost_micros.is_none(),
            "priced_turns": report.priced_turns,
            "unpriced_turns": report.unpriced_turns,
        }),
    );
    Ok(report)
}

/// Build, run, record and report.
fn execute(
    invocation: &Invocation,
    route: &Route,
    live: Live,
    tree: ArtifactStore,
    start: RunStart<'_>,
) -> Result<Report, RunError> {
    let assembled = assemble(invocation, route, live, tree, start)?;
    let Assembled {
        session_dir,
        stack,
        workflow,
        session,
        run_id,
        model,
        run_events,
        attachments,
        history,
        tools,
        context,
        skill_events,
        scaffold,
    } = assembled;
    let RunScaffold {
        limits,
        cancel,
        cancel_thread,
        sink,
    } = scaffold;
    let agent = Agent::new(
        stack.provider.as_ref(),
        stack.ledger.as_ref(),
        stack.clock.as_ref(),
        stack.who.clone(),
        model,
    )
    .with_context(context)
    .with_tools(&tools)
    .with_sink(&sink)
    .with_cancel(cancel)
    .with_reasoning(invocation.effort)
    .with_limits(limits);

    // The inherited conversation (resume/continue/fork) comes first; the new
    // prompt, with any text attachments embedded and image attachments beside
    // it, is one user message after it.
    let mut messages = history.unwrap_or_default().messages().to_vec();
    let prompt = prompt_with_attachments(&invocation.task, &attachments);
    messages.push(user_message(prompt, &attachments.images));
    let mut conversation = Conversation::from_messages(messages);

    // The log exists before the first model call. [`record`] writes the run's
    // facts after the loop, which is too late for `--resume`: a `SIGKILL` in
    // between left no event log at all. This commits the two facts a reader
    // needs to know the session exists and what it was asked. It runs after
    // the launcher and transport checks, so a run that refuses to start still
    // leaves no log.
    let (started, started_new) = begin_log(invocation, &session_dir, session, run_id)?;

    let outcome = agent.run(&mut conversation);
    if let Some(stop_tx) = cancel_thread {
        let _ = stop_tx.send(());
    }
    tools.shutdown();
    let spend = stack
        .spend_gate
        .as_ref()
        .map_or_else(Vec::new, crate::cli::spend::SpendGate::audit);
    let run = match outcome {
        Ok(run) => run,
        Err(error) => {
            return Err(turn_refusal(
                &error,
                &RefusalContext {
                    invocation,
                    session_dir: &session_dir,
                    session,
                    run_id,
                    spend: &spend,
                    started,
                    started_new,
                    redactor: &stack.save_filter,
                    events: &run_events,
                },
            )?);
        }
    };
    report_run(ReportContext {
        invocation,
        session_dir: &session_dir,
        session,
        run_id,
        model,
        run,
        conversation: &conversation,
        tools: &tools,
        workflow,
        started,
        spend,
        audit: stack.audit,
        redactor: stack.save_filter,
        ledger: &stack.ledger,
        skill_events,
        events: run_events,
        attachments,
    })
}

/// The provider stack and ledger one run reports through.
struct ProviderStack {
    provider: Arc<dyn Provider + Send + Sync>,
    ledger: Arc<Ledger>,
    clock: Arc<dyn Clock + Send + Sync>,
    who: Attribution,
    spend_gate: Option<crate::cli::spend::SpendGate>,
    workspace: replen_base::replen_tools::fs::Workspace,
    save_filter: Redactor,
    event_filter: Arc<Redactor>,
    audit: Option<AuditRecord>,
}

/// The REPL tools and context one run's agent is built with.
struct SessionTools {
    tools: ReplTools,
    context: Context,
    skill_events: Arc<crate::cli::capability::EventSink>,
}

/// The limits, cancel flag and stream sink an agent run needs.
struct RunScaffold {
    limits: Limits,
    cancel: Cancel,
    cancel_thread: Option<mpsc::Sender<()>>,
    sink: StreamSink,
}

fn build_provider_stack(
    invocation: &Invocation,
    route: &Route,
    live: Live,
    start: &RunStart<'_>,
    session_tmp: &Path,
) -> Result<ProviderStack, RunError> {
    let base_url = base_url_of(&route.entry, &live);
    // The credential's audit fact is derived from the same `Resolved` the
    // transport and the Context share, before either consumes it: one
    // resolution, one record, and the log cannot disagree with what was sent.
    let audit = live.credential.as_deref().map(Resolved::audit);
    // The redaction filter is built from the same resolved credential the
    // transport registered, before the transport is moved: one resolution, one
    // value, and the Context and the client cannot disagree about it.
    let save_filter = context_filter(live.credential.as_deref());
    let event_filter = Arc::new(context_filter(live.credential.as_deref()));
    let capability = replen_base::replen_provider::discovery::ModelStore::default_store()
        .and_then(|store| {
            store
                .get(&route.admitted.name, &base_url, start.model)
                .ok()
                .flatten()
        })
        .filter(replen_base::replen_provider::discovery::ModelProfile::is_current)
        .map_or_else(
            || route.admitted.capability(),
            |profile| profile.capability_over(route.admitted.capability()),
        );
    // The operator's grants, from the command line only. No workspace file is
    // read for them (see `headless_policy`): the run's own report names each
    // one, so a grant is never silent.
    let workspace = crate::cli::capability::workspace_with_options(
        &invocation.root,
        &invocation.allow,
        invocation.options.permission_profile,
    )?
    .with_session_temp(session_tmp)
    .map_err(|refusal| crate::cli::run::RunError::Capability(refusal.to_string()))?;
    let transport = match &invocation.options.fallback_model {
        Some(fallback) if fallback != start.model => Wire::Fallback(Box::new(FallbackWire::new(
            live.transport,
            start.model.to_owned(),
            fallback.clone(),
            Arc::clone(&start.events),
        ))),
        _ => live.transport,
    };
    let inner: Arc<dyn Provider + Send + Sync> = Arc::new(Routed::with_capability(
        &route.admitted,
        transport,
        base_url.clone(),
        start.model,
        capability,
    ));
    let spend_gate = (route.admitted.kind != AdapterKind::Mock).then(|| {
        let events = Arc::clone(&start.events);
        crate::cli::spend::SpendGate::new(workspace.clone(), route.admitted.name.clone(), base_url)
            .with_sink(Arc::new(move |audit: &crate::cli::spend::SpendAudit| {
                events.emit(
                    "spend.checked",
                    serde_json::json!({
                        "action": audit.action,
                        "allowed": audit.decision == "allow",
                        "code": audit.code,
                    }),
                );
            }))
    });
    let provider: Arc<dyn Provider + Send + Sync> = match spend_gate.clone() {
        Some(gate) => Arc::new(crate::cli::spend::GatedProvider::new(inner, gate)),
        None => inner,
    };
    let ledger: Arc<Ledger> = Arc::new(Ledger::new(
        PoolConfig::new(
            u64::from(invocation.turns),
            replen_base::replen_agent::ONE_TURN,
        )
        .map_err(|error| RunError::Budget(error.to_string()))?,
    ));
    ledger.set_prices(route.prices.clone());
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(SystemClock);
    let who = Attribution::new(start.session, "headless")
        .map_err(|error| RunError::Budget(error.to_string()))?;
    ledger.route(
        who.clone(),
        start.model.to_owned(),
        Some(route.admitted.name.clone()),
        None,
        None,
    );
    Ok(ProviderStack {
        provider,
        ledger,
        clock,
        who,
        spend_gate,
        workspace,
        save_filter,
        event_filter,
        audit,
    })
}

fn build_session_tools(
    invocation: &Invocation,
    workspace: &replen_base::replen_tools::fs::Workspace,
    tree: ArtifactStore,
    session_dir: &SessionDir,
    session: SessionId,
    redactor: Redactor,
) -> Result<SessionTools, RunError> {
    let (namespaces, module_prompts_env) = {
        let bridge = crate::cli::capability::bridge(workspace)?;
        (
            crate::cli::capability::reserved(&bridge),
            module_prompts_env(&bridge)?,
        )
    };
    let spawned = spawn_kernel(
        invocation,
        tree,
        session_dir,
        &namespaces,
        &module_prompts_env,
    )?;
    let skills = session_host(&invocation.root, spawned.skills.as_ref())?;
    // A `skills.test` in a cell records one fact per result in the session's
    // log: the same file `record` appends the run's own facts through at the
    // end, one log and one store. The sink opens it on the first result rather
    // than here, so a run that never reaches a cell leaves no log behind, and
    // a result that arrives before the log has a root waits for `flush` below.
    let log = session_dir.clone();
    let skill_events = Arc::new(crate::cli::capability::EventSink::lazy(
        session,
        move || open_log(&log).map_err(|error| error.to_string()),
    ));
    let bridge = crate::cli::capability::bridge_with_skills(
        workspace,
        skills.with_events(Arc::clone(&skill_events)),
    )?;
    let module_prompts = active_module_prompts(&bridge, &invocation.root);
    let launcher = crate::cli::launcher::path().map_err(RunError::Launcher)?;
    let recovery = ReplRecovery {
        relaunch: Box::new({
            let invocation = invocation.clone();
            let session_dir = session_dir.clone();
            move |skills| {
                relaunch_kernel(
                    &invocation,
                    &session_dir,
                    &launcher,
                    skills,
                    &module_prompts_env,
                )
            }
        }),
        snapshot_path: session_dir.path().join(NAMESPACE_SNAPSHOT),
        identity: RefCell::new(None),
    };
    let tools = ReplTools::new(spawned.kernel, bridge, spawned.skills).with_recovery(recovery);
    let context = Context::new()
        .with_system(INSTRUCTIONS)
        .with_module_prompts(module_prompts)
        .with_redactor(redactor)
        // The task this run answers is the last user message. Compaction may
        // summarise every turn before it, but a request that dropped it would
        // be answering nothing, so an unfittable task is a typed refusal.
        .with_protect_last_user();
    Ok(SessionTools {
        tools,
        context,
        skill_events,
    })
}

fn build_scaffold(
    invocation: &Invocation,
    events: &Arc<Events>,
    event_filter: &Arc<Redactor>,
    ledger: &Arc<Ledger>,
) -> RunScaffold {
    let mut limits = Limits::default().with_turns(invocation.turns);
    if let Some(ms) = invocation.options.max_time_ms {
        limits = limits.with_wall_clock(Millis::from_millis(ms));
    }
    if let Some(tokens) = invocation.options.max_tokens {
        limits = limits.with_tokens(tokens);
    }
    if let Some(calls) = invocation.options.max_tool_calls {
        limits = limits.with_tool_calls(calls);
    }
    let cancel = Cancel::new();
    let cancel_thread = invocation.options.cancel_after_ms.and_then(|ms| {
        if ms == 0 {
            cancel.cancel();
            return None;
        }
        let canceller = cancel.clone();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if matches!(
                stop_rx.recv_timeout(Duration::from_millis(ms)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                canceller.cancel();
            }
        });
        Some(stop_tx)
    });
    let sink = StreamSink {
        events: Arc::clone(events),
        redactor: Arc::clone(event_filter),
        ledger: Arc::clone(ledger),
        call: Cell::new(0),
        attempt: Cell::new(0),
    };
    RunScaffold {
        limits,
        cancel,
        cancel_thread,
        sink,
    }
}

/// The artifact and log paths a result reports for one session.
fn artifact_report(root: &Path, session: &str) -> serde_json::Value {
    let directory = session_dir_path(root, session);
    serde_json::json!({
        "session_dir": directory.display().to_string(),
        "event_log": log_path(root, session).display().to_string(),
        "out": directory.join("out").display().to_string(),
        "http": directory.join("http").display().to_string(),
        "stderr_log": directory.join(STDERR_LOG).display().to_string(),
    })
}

/// The result object printed by `--output json` and nested in the stream's
/// final `result` event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunVerdict {
    Failed,
    Ok,
}

fn result_document(
    invocation: &Invocation,
    report: &Report,
    session_mode: &'static str,
    session_source: Option<&str>,
    verdict: RunVerdict,
    exit_code: u8,
    error: &serde_json::Value,
) -> serde_json::Value {
    let cell_rows: Vec<serde_json::Value> = report
        .cells
        .iter()
        .map(|cell| {
            serde_json::json!({
                "cell": cell.cell,
                "status": cell.status,
                "value": cell.value,
                "stdout": cell.stdout,
                "stderr": cell.stderr,
                "tail_truncated": cell.tail_truncated,
                "artifacts": cell.artifacts.display().to_string(),
            })
        })
        .collect();
    let dispatch_rows: Vec<serde_json::Value> = report
        .calls
        .iter()
        .map(|call| {
            serde_json::json!({
                "tool": call.tool,
                "arguments": call.arguments,
                "ok": call.ok,
                "summary": call.summary,
            })
        })
        .collect();
    serde_json::json!({
        "schema": crate::cli::run_schema::RESULT_SCHEMA,
        "version": crate::cli::run_schema::SCHEMA_VERSION,
        "run": report.run.to_string(),
        "ok": verdict == RunVerdict::Ok,
        "exit_code": exit_code,
        "session_name": invocation.session,
        "session_id": report.session_id.to_string(),
        "session_mode": session_mode,
        "session_source": session_source,
        "output": invocation.options.output.label(),
        "stop": report.stop,
        "answered": report.answered,
        "turns": report.turns,
        "limits": {
            "turns": invocation.turns,
            "max_time_ms": invocation.options.max_time_ms,
            "max_tokens": invocation.options.max_tokens,
            "max_tool_calls": invocation.options.max_tool_calls,
        },
        "usage": usage_json(report.usage),
        "weighted_tokens": report.weighted,
        "cost": {
            "currency": "USD",
            "amount_micros": report.cost_micros,
            "unknown": report.cost_micros.is_none(),
            "priced_turns": report.priced_turns,
            "unpriced_turns": report.unpriced_turns,
        },
        "text": report.text,
        "cells": cell_rows,
        "calls": dispatch_rows,
        "failed_calls": report.failed,
        "events": report.events,
        "allowed": report.allowed,
        "attachments": report.attachments,
        "permission_profile": invocation.options.permission_profile.label(),
                "workflow": report.workflow.as_ref().map(replen_base::replen_workflow_host::Completed::render),
        "artifacts": artifact_report(&invocation.root, &invocation.session),
        "error": error,
    })
}

/// Write the successful (or stopped) run's result in the selected mode.
fn finish_run(
    invocation: &Invocation,
    events: &Events,
    report: &Report,
    session_mode: &'static str,
    session_source: Option<&str>,
) {
    let failed = run_failed(
        report,
        if invocation.allow_failed_calls {
            FailedCallsPolicy::Allow
        } else {
            FailedCallsPolicy::Disallow
        },
    );
    let exit_code = u8::from(failed);
    let result = result_document(
        invocation,
        report,
        session_mode,
        session_source,
        if failed {
            RunVerdict::Failed
        } else {
            RunVerdict::Ok
        },
        exit_code,
        &serde_json::Value::Null,
    );
    if events.mode() == OutputMode::Text {
        output::out(&report.render());
    } else {
        events.finish(&result);
    }
}

/// Write an error that happened while a run was executing (exit 2).
///
/// The stderr sentence stays for humans in every mode; `--output json` and
/// `--output stream-json` also get a schema-valid result document (and, for
/// the stream, an `error` event first) so a CI parser reads the refusal rather
/// than an empty stdout.
fn finish_error(
    invocation: &Invocation,
    events: &Events,
    error: &RunError,
    report_run: RunId,
    session: SessionId,
    session_mode: &'static str,
    session_source: Option<&str>,
) -> ExitCode {
    let message = replen_base::replen_secrets::redact(&error.to_string());
    let code = error.code().to_owned();
    events.emit(
        "error",
        serde_json::json!({"code": code, "message": message}),
    );
    output::err(&format!("replen run: {error}\n"));
    if events.mode() != OutputMode::Text {
        let report = Report {
            session_id: session,
            run: report_run,
            answered: false,
            stop: "stop.error",
            turns: 0,
            usage: replen_base::replen_provider::Usage::ZERO,
            weighted: 0,
            cost_micros: None,
            priced_turns: 0,
            unpriced_turns: 0,
            text: String::new(),
            cells: Vec::new(),
            calls: Vec::new(),
            failed: 0,
            events: 0,
            log: log_path(&invocation.root, &invocation.session),
            workflow: None,
            allowed: invocation.allow.clone(),
            attachments: Vec::new(),
        };
        let result = result_document(
            invocation,
            &report,
            session_mode,
            session_source,
            RunVerdict::Failed,
            2,
            &serde_json::json!({"code": code, "message": message}),
        );
        events.finish(&result);
    }
    ExitCode::from(2)
}

/// How many of a run's dispatches failed: the count `Report.failed` carries.
///
/// One function rather than an expression at the call site, because the failure
/// record is a claim a test has to read: a failed cell is a [`CallDigest`] with
/// `ok` false, and the report's `failed` is exactly the calls that carry it.
fn failed_calls(calls: &[CallDigest]) -> usize {
    calls.iter().filter(|call| !call.ok).count()
}

/// What the model said, one line per turn.
///
/// Read from the transcript rather than from [`replen_base::replen_agent::Run::text`], which
/// concatenates the fragments of every turn into one string: two turns then
/// read as `running the kerneldone`, which is not a sentence either turn wrote.
fn said(conversation: &Conversation) -> String {
    conversation
        .messages()
        .iter()
        .filter(|message| matches!(message.role, Role::Assistant))
        .map(|message| message.content.text())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The provider's usage over every turn, summed.
///
/// Summed here rather than read from [`replen_base::replen_agent::Run::usage`], which folds a
/// run's turns with the same `merge` a *single* turn uses for a repeated
/// provider report: that takes the larger of two counters, which is right
/// inside one turn and wrong across two. The run's own figure is therefore a
/// maximum where a total is meant, and this digest reports the total. The
/// discrepancy is reported rather than worked around silently.
fn total_usage(run: &replen_base::replen_agent::Run) -> replen_base::replen_provider::Usage {
    let mut total = replen_base::replen_provider::Usage::ZERO;
    for turn in run.turns() {
        let usage = turn.usage();
        total.input = total.input.saturating_add(usage.input);
        total.cache_read = total.cache_read.saturating_add(usage.cache_read);
        total.cache_write = total.cache_write.saturating_add(usage.cache_write);
        total.output = total.output.saturating_add(usage.output);
        total.reasoning = total.reasoning.saturating_add(usage.reasoning);
    }
    total
}

/// The event log's name inside a session directory.
///
/// `replen_base::replen_session::LOG_FILE` spells the same name; this crate does not depend on
/// that one at runtime, and a literal repeated in two places is a drift waiting
/// to happen, so the one place here is named.
const LOG_FILE: &str = "events.sqlite";

/// The kernel's own stderr, beside the event log and inside the same directory.
const STDERR_LOG: &str = "kernel.stderr.log";

/// The namespace snapshot a headless run keeps for timeout recovery.
const NAMESPACE_SNAPSHOT: &str = "namespace.snap";

/// The name of the session's run lock, beside the event log.
///
/// One writer at a time per session: the event log is one sequence and the
/// artifact tree is one writer's names, so a second writer would interleave
/// both - and [`collect_body_runs`] would treat a live run's set as an older
/// one. The lock is a file held open with `flock`, which the kernel releases
/// when the process holding it exits: a crashed writer cannot block the next
/// one, and there is no pid to trust or stale lock to reap.
///
/// **The daemon takes the same file.** `crates/replen-daemon/src/turn.rs` opens
/// `<session>/run.lock` through the same kind of pinned session descriptor and
/// takes the same exclusive `flock` for the length of a daemon run, so the two
/// entry points cannot write one session at once. The file is one rule, not one
/// code path: each side writes the holder record below and each side reads the
/// other's. `docs/protocol.md` states the format and the refusal.
const RUN_LOCK: &str = "run.lock";

/// The most bytes of the lock's holder record a refused writer reads.
///
/// The record is one ASCII line, `<writer> <pid>`, a dozen bytes. The cap is a
/// bound on what a refusal reads from a file a cell can write, not a property
/// the record needs.
const HOLDER_MAX: u64 = 64;

/// The role this verb writes into the lock, and the daemon writes `daemon`.
///
/// The two words are the format `docs/protocol.md` states under "One writer per
/// session"; a reader that meets a word it does not know reports an unnamed
/// holder rather than guessing which entry it was.
const HEADLESS_WRITER: &str = "replen-run";

/// Which entry holds a session's run lock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Writer {
    /// A daemon run: `crates/replen-daemon/src/turn.rs`.
    Daemon,
    /// A headless `replen run`, this verb.
    Headless,
    /// A word this build does not know.
    Unknown,
}

impl Writer {
    /// The role a holder record named.
    fn of(role: &str) -> Self {
        match role {
            "daemon" => Self::Daemon,
            HEADLESS_WRITER => Self::Headless,
            _ => Self::Unknown,
        }
    }
}

/// The lock's holder record: one line, `<writer> <pid>`.
///
/// It is advisory. The `flock` is the rule; the record is how the refused entry
/// names the first one instead of saying "another run". A record that cannot be
/// read or parsed is [`Writer::Unknown`] with no pid, because a writer that
/// crashed between taking the lock and writing its name is still a live writer
/// for as long as it holds the flock.
fn holder(path: &Path) -> Option<(Writer, u32)> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(HOLDER_MAX).read_to_end(&mut bytes).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let (role, pid) = text.lines().next()?.split_once(' ')?;
    Some((Writer::of(role), pid.parse().ok()?))
}

/// Write this verb's holder record into a lock it holds.
///
/// Only the headless role is written here; the daemon has its own writer for
/// `daemon`. The record is set to empty before the write, so a stale name from
/// a previous writer cannot survive a second line.
fn record_holder(lock: &SessionFile) -> std::io::Result<()> {
    use std::io::Write as _;
    let file = lock.file();
    file.set_len(0)?;
    let mut record = file;
    record.write_all(format!("{HEADLESS_WRITER} {}\n", std::process::id()).as_bytes())?;
    record.flush()
}

/// Where a session's log lives, which is `SPEC.md` section 3's layout.
///
/// The component is [`session_component`]'s for the reason the directory is:
/// an identifier's alias and the identifier itself are one log, not two.
fn log_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session_component(session))
        .join(LOG_FILE)
}

/// The most characters of the task a session's title carries.
///
/// `PromptSubmitted` carries the task verbatim, because the prompt is what the
/// model was asked. The title is a label, and a 20 000-word task put a few
/// hundred kilobytes into a `session.created` payload nobody reads past the
/// first line.
const TITLE_MAX: usize = 120;

/// The title a session's creation event carries.
fn title_of(task: &str) -> String {
    if task.chars().count() <= TITLE_MAX {
        return task.to_owned();
    }
    let head: String = task.chars().take(TITLE_MAX).collect();
    format!("{head}...")
}

/// The Python the mock model asks the kernel to run.
///
/// It is derived from the task, and it reads the workspace: the task's words,
/// and the names in the directory the kernel was started in. That is what makes
/// the run provable end to end. The value the digest prints is a fact about the
/// task text *and* about the filesystem at the moment the cell ran, so no
/// constant in this file and nothing derived from the task alone can stand in
/// for the interpreter having executed it.
///
/// The workspace is read through `bash("ls")` rather than `os.listdir`, because
/// `R2.9` took `os` out of the cell language: a path a cell opens is a path the
/// host never sees and the broker never decides, so a listing goes through the
/// one surface a cell still has for asking a process a question. The value is
/// the same shape - the sorted names, and the task's word count - which is what
/// keeps the assertions below about the interpreter rather than about a spelling.
fn cell_source(task: &str) -> String {
    let literal = serde_json::Value::String(task.to_owned()).to_string();
    [
        "task = ",
        &literal,
        "\nwords = task.split()\n",
        "listing = replen.fs.list(\".\")\n",
        "names = sorted(str(item[\"name\"]) if isinstance(item, dict) else str(item) for item in listing)\n",
        "(names, len(words))",
    ]
    .concat()
}

/// The recorded two-turn script: one `repl` call, then one answer.
fn mock_script(code: &str) -> Vec<Scripted> {
    vec![
        Scripted::body([
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"running the kernel\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
             \"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"repl\",\
             \"arguments\":",
            &serde_json::Value::String(
                serde_json::json!({ "code": code }).to_string(),
            )
            .to_string(),
            "}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":30}}\n\n",
            "data: [DONE]\n\n",
        ]
        .concat()),
        Scripted::body(
            [
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":180,\"completion_tokens\":10}}\n\n",
                "data: [DONE]\n\n",
            ]
            .concat(),
        ),
    ]
}

/// Start the kernel the model's Python runs in.
///
/// The launcher is looked up first: a run with no sandbox is not a degraded
/// run, it is a refusal. The binary is the one `replen doctor --sandbox` explains,
/// so the doctor and the run cannot disagree about what confines a cell.
///
/// The runtime must come from somewhere the cell cannot write. It is either
/// installed for the interpreter `python3` resolves to, or named by
/// `REPLEN_PYTHON_PATH`; there is deliberately **no fallback to `<workspace>/python`**
/// any more. That fallback put a directory the cell's own `bash()` writes on the
/// runtime's `sys.path`, where a cell-written `traceback.py`, `dill.py` or
/// `types.py` ran inside the runtime - in this process for the first two, and in
/// the next interpreter for the third, before any policy code runs. The kernel
/// also refuses a `PYTHONPATH` entry inside the workspace, so an explicit
/// `REPLEN_PYTHON_PATH` that names one is a typed startup error rather than a
/// window. A runtime outside the workspace is granted read-only; one inside it
/// is covered by the workspace grant and the profile records that residual.
///
/// The skill overlay is prepared here, before the kernel exists: the install is
/// at `<session>/skills/<name>`, the private copy and the workers' scratch root
/// are outside the workspace, and a failed install is a notice rather than a
/// failed boot. The pinned overlays and the scratch root are returned with the
/// kernel, because the bridge a cell answers through is built from them after
/// this call: a `skill.call` that ran before the install would name an overlay
/// the worker cannot import and a root it cannot write.
struct SpawnedKernel {
    kernel: Kernel,
    skills: Option<SessionSkills>,
}

/// The session's prepared skills: S5.2's one pin and the workers' private root.
///
/// `PreparedOverlays` is the only install and the only pin. The scratch root is
/// its sibling, under the same state home and outside the workspace, and it is
/// removed when this value drops - which is when the run ends, after the kernel
/// and every worker are gone.
struct SessionSkills {
    overlays: PreparedOverlays,
    scratch: SessionScratch,
}

impl SessionSkills {
    /// The pinned overlay directory per skill, from the one pin.
    ///
    /// `PreparedOverlays::sys_path` is the list the kernel imports from: two
    /// entries per bound skill, its pinned directory and its installed overlay,
    /// in the same order as `PreparedOverlays::state`. A `skill.call` worker
    /// needs the second path only; its own copy of the skill directory is taken
    /// from the skill's declaration and pinned into the worker's scratch root,
    /// not imported from this pin.
    fn pinned_overlays(&self) -> Result<BTreeMap<String, PathBuf>, String> {
        let names = self.overlays.state();
        let paths = self.overlays.sys_path();
        let expected = names.len().saturating_mul(2);
        if paths.len() != expected {
            return Err(format!(
                "the pinned overlay names {} skills but lists {} paths",
                names.len(),
                paths.len()
            ));
        }
        let mut overlays = BTreeMap::new();
        for (name, pair) in names.names().iter().zip(paths.as_chunks::<2>().0) {
            overlays.insert(name.as_str().to_owned(), pair[1].clone());
        }
        Ok(overlays)
    }

    /// The production host: the workspace's layers, the pin and the scratch
    /// root.
    fn host(&self, root: &Path) -> Result<crate::cli::capability::SkillHost, RunError> {
        let overlays = self.pinned_overlays().map_err(RunError::Capability)?;
        crate::cli::capability::SkillHost::for_session(root, overlays, self.scratch.path())
    }
}

/// The host a run's cells answer through, with or without prepared skills.
///
/// This is the one place the pin and the scratch root are handed to the bridge.
/// A run that prepared no skills keeps `for_workspace`, whose non-pure refusal
/// is the honest answer: there is no overlay to import and no private root to
/// write.
fn session_host(
    root: &Path,
    skills: Option<&SessionSkills>,
) -> Result<crate::cli::capability::SkillHost, RunError> {
    skills.map_or_else(
        || Ok(crate::cli::capability::SkillHost::for_workspace(root)),
        |skills| skills.host(root),
    )
}

/// The JSON namespace-to-prompt map the kernel reads for `ai.<namespace>.__prompt__`.
fn runtime_prompts_for(bridge: &Bridge) -> Vec<(&'static str, &'static str)> {
    let declared: BTreeSet<String> = bridge
        .schemas()
        .map(|schema| schema.namespace().to_owned())
        .collect();
    replen_base::replen_bridge::runtime_prompts::prompts()
        .into_iter()
        .filter(|(namespace, _)| *namespace == "aio" || declared.contains(*namespace))
        .collect()
}

fn module_prompts_env(bridge: &Bridge) -> Result<String, RunError> {
    let mut prompts: BTreeMap<&str, &str> = bridge.module_prompts().collect();
    for (namespace, prompt) in runtime_prompts_for(bridge) {
        prompts.insert(namespace, prompt);
    }
    serde_json::to_string(&prompts)
        .map_err(|error| RunError::Capability(format!("the module prompts: {error}")))
}

/// The prompts of the REPL modules bound to one headless run, sorted by full namespace.
fn active_module_prompts(bridge: &Bridge, workspace_root: &Path) -> Vec<ModulePrompt> {
    let mut prompts: Vec<ModulePrompt> = bridge
        .module_prompts()
        .map(|(namespace, text)| ModulePrompt::new(format!("ai.{namespace}"), text.to_owned()))
        .collect();
    let catalog = replen_base::replen_repl_tools::Catalog::load(
        &replen_base::replen_repl_tools::Discovery::for_workspace(workspace_root),
    );
    for package in catalog.list() {
        prompts.push(ModulePrompt::new(
            format!("replen.{}", package.namespace()),
            package.prompt().to_owned(),
        ));
    }
    for (namespace, prompt) in replen_base::replen_bridge::runtime_prompts::canonical_prompts() {
        prompts.push(ModulePrompt::new(namespace.to_owned(), prompt.to_owned()));
    }
    for (namespace, prompt) in runtime_prompts_for(bridge) {
        prompts.push(ModulePrompt::new(
            format!("ai.{namespace}"),
            prompt.to_owned(),
        ));
    }
    prompts.sort_by(|left, right| left.namespace().cmp(right.namespace()));
    prompts
}

fn spawn_kernel(
    invocation: &Invocation,
    tree: ArtifactStore,
    session_dir: &SessionDir,
    namespaces: &ReservedNamespaces,
    module_prompts: &str,
) -> Result<SpawnedKernel, RunError> {
    let launcher = crate::cli::launcher::path().map_err(RunError::Launcher)?;
    let layers = SkillLayers::for_workspace(&invocation.root);
    let prepared = SkillPrep::from_environment().and_then(|prep| {
        prepare_skills(invocation, session_dir.path(), namespaces, &layers, &prep)
    });
    let skills = match prepared {
        Ok(skills) => {
            for notice in skills.overlays.notices() {
                output::err(&format!("replen run: {notice}\n"));
            }
            Some(skills)
        }
        Err(error) => {
            output::err(&format!("replen run: skills: {error}\n"));
            None
        }
    };
    let mut spec = kernel_spec(
        invocation,
        session_dir.path(),
        &launcher,
        skills.as_ref().map(|skills| &skills.overlays),
        module_prompts,
    )?;
    // The log is created through the session descriptor, not opened by name.
    // `create_file` drops a link a previous run left at the name and then
    // creates `O_EXCL | O_NOFOLLOW`; the child's stderr is that inode, so a
    // name swapped after this call cannot aim it.
    let stderr = session_dir.create_file(STDERR_LOG).map_err(|error| {
        RunError::Kernel(format!(
            "the kernel's stderr log at {}: {error}",
            session_dir.path().join(STDERR_LOG).display()
        ))
    })?;
    spec.stderr_log = stderr.path().to_path_buf();
    spec.stderr_file = Some(Arc::new(stderr.into_file()));

    let kernel = Kernel::spawn(&spec, tree, None, Deadline::after(Duration::from_secs(30)))
        .map_err(|error| match &error {
            replen_base::replen_kernel::KernelError::LauncherRefused { .. } => {
                RunError::Launcher(error.to_string())
            }
            _ => RunError::Kernel(error.to_string()),
        })?;
    Ok(SpawnedKernel { kernel, skills })
}

/// Start a replacement kernel for a headless run after a timeout or crash.
///
/// The pinned skill overlays are reused rather than installed twice, and the
/// artifact tree is reopened through the same pinned walk the initial spawn
/// used so a cell cannot redirect the tree between launches.
fn relaunch_kernel(
    invocation: &Invocation,
    session_dir: &SessionDir,
    launcher: &Path,
    skills: Option<&SessionSkills>,
    module_prompts: &str,
) -> Result<Kernel, RunError> {
    let mut spec = kernel_spec(
        invocation,
        session_dir.path(),
        launcher,
        skills.map(|skills| &skills.overlays),
        module_prompts,
    )?;
    let stderr = session_dir.create_file(STDERR_LOG).map_err(|error| {
        RunError::Kernel(format!(
            "the kernel's stderr log at {}: {error}",
            session_dir.path().join(STDERR_LOG).display()
        ))
    })?;
    spec.stderr_log = stderr.path().to_path_buf();
    spec.stderr_file = Some(Arc::new(stderr.into_file()));
    let tree = artifact_tree(invocation).map_err(|error| {
        RunError::Kernel(format!(
            "the artifact tree at {} could not be opened: {error}",
            session_dir.path().display()
        ))
    })?;
    Kernel::spawn(&spec, tree, None, Deadline::after(Duration::from_secs(30))).map_err(|error| {
        match &error {
            replen_base::replen_kernel::KernelError::LauncherRefused { .. } => {
                RunError::Launcher(error.to_string())
            }
            _ => RunError::Kernel(error.to_string()),
        }
    })
}

/// The environment `prepare_skills` reads, named so a test can replace it.
///
/// Production takes both from the environment (`REPLEN_UV`, then `REPLEN_OVERLAY_ROOT`
/// or the operator's state home). Naming them here keeps the reads at the entry
/// point rather than inside the function, so a test supplies a fake `uv` and a
/// fixture root without mutating the process environment.
struct SkillPrep {
    /// The `uv` program that installs a skill's requirements.
    uv: PathBuf,
    /// The pin root, which must be outside the workspace.
    root: PathBuf,
}

impl SkillPrep {
    /// The production values.
    fn from_environment() -> Result<Self, String> {
        Ok(Self {
            uv: std::env::var_os("REPLEN_UV").map_or_else(|| PathBuf::from("uv"), PathBuf::from),
            root: private_overlay_root()?,
        })
    }
}

/// Load the catalog, install every trusted skill and pin the copies.
///
/// The catalog's own refusals are printed, not fatal: one malformed skill must
/// not take the run with it, which is the same rule a failed `uv` install
/// follows. A catalog conflict (two layers claiming one name) is the one refusal
/// that empties the catalog; it is printed and the run continues with no skills.
///
/// The install and the pin are S5.2's `PreparedOverlays::start`, called once,
/// here. There is no later install: a skill added after this start is picked up
/// by the next run, never by the running one.
fn prepare_skills(
    invocation: &Invocation,
    session: &Path,
    namespaces: &ReservedNamespaces,
    layers: &SkillLayers,
    prep: &SkillPrep,
) -> Result<SessionSkills, String> {
    let catalog = match Catalog::load(layers) {
        Ok(catalog) => catalog,
        Err(error) => {
            output::err(&format!("replen run: skills catalog: {error}\n"));
            Catalog::load(&SkillLayers::new()).map_err(|error| error.to_string())?
        }
    };
    for error in catalog.rejected() {
        output::err(&format!("replen run: skill not installed: {error}\n"));
    }
    // The trusted record lives beside the pin root, in the state home a cell
    // does not hold. The pin root is removed after the run; the record stays,
    // so the next start can tell a re-used overlay from a cell-written one.
    let ledger = prep.root.parent().map_or_else(
        || prep.root.join("records"),
        |parent| parent.join("records"),
    );
    let spec = OverlaySpec::new(session, "python3")
        .with_uv(&prep.uv)
        .with_ledger(ledger);
    let workspace = invocation
        .root
        .canonicalize()
        .unwrap_or_else(|_| invocation.root.clone());
    let pin = std::path::absolute(&prep.root)
        .map_err(|error| format!("cannot resolve {}: {error}", prep.root.display()))?;
    if pin.starts_with(&workspace) {
        return Err(format!(
            "the private skill root {} is inside the workspace {}; a cell holds that \
             directory read-write",
            pin.display(),
            workspace.display()
        ));
    }
    let scratch = SessionScratch::new(&scratch_root(&pin)?)?;
    let overlays = PreparedOverlays::start(&spec, &catalog, namespaces, &pin)
        .map_err(|error| error.to_string())?;
    Ok(SessionSkills { overlays, scratch })
}

/// The private root a session's skill workers write in.
///
/// It is a sibling of the pin root, so it is under the same state home, outside
/// the workspace by construction, and unique for the same reason the pin is.
/// It is deliberately not the process temporary directory: a `TMPDIR` inside a
/// fixture would make the root cell-writable, which `default_pin_root` already
/// documents for the pin itself.
///
/// The root is removed when the run ends. A removal that fails is printed,
/// because a state home that fills with dead scratch roots is a cleanup nobody
/// heard about.
struct SessionScratch {
    path: PathBuf,
}

impl SessionScratch {
    fn new(path: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(path).map_err(|error| {
            format!(
                "the skill scratch root {} could not be created: {error}",
                path.display()
            )
        })?;
        let path = path.canonicalize().map_err(|error| {
            format!(
                "the skill scratch root {} could not be resolved: {error}",
                path.display()
            )
        })?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionScratch {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => output::err(&format!(
                "replen run: the skill scratch root {} could not be removed: {error}\n",
                self.path.display()
            )),
        }
    }
}

/// The scratch root beside the pinned overlay root, named after it.
fn scratch_root(pin: &Path) -> Result<PathBuf, String> {
    let Some(name) = pin.file_name() else {
        return Err(format!(
            "the private skill root {} has no file name",
            pin.display()
        ));
    };
    let mut scratch = name.to_os_string();
    scratch.push("-scratch");
    Ok(pin.with_file_name(scratch))
}

/// The private root the pinned skills are copied into.
///
/// It must be outside the workspace, because the kernel grants it read-only and
/// a `--ro` grant under the workspace's `--rw` would be absorbed. The default is
/// a unique directory under the operator's state home; `REPLEN_OVERLAY_ROOT`
/// names one exactly, which is how a test can point a cell at the path without
/// guessing it.
fn private_overlay_root() -> Result<PathBuf, String> {
    if let Some(root) = std::env::var_os("REPLEN_OVERLAY_ROOT") {
        return Ok(PathBuf::from(root));
    }
    replen_base::replen_skills::default_pin_root().map_err(|error| error.to_string())
}

/// The spawn spec for one run, with the launcher in front of the interpreter.
///
/// Split from [`spawn_kernel`] so a test can assert what the production path
/// puts in front of the runtime without starting one. `session` is the state
/// directory the artifact walk pinned; the caller has already made it exist.
/// The launcher is an argument rather than a second lookup here: one `replen run`
/// must use the one binary it named, not search again halfway through.
fn kernel_spec(
    invocation: &Invocation,
    session: &Path,
    launcher: &Path,
    skills: Option<&PreparedOverlays>,
    module_prompts: &str,
) -> Result<SpawnSpec, RunError> {
    let runtime = runtime_path();
    let tool_catalog = replen_base::replen_repl_tools::Catalog::load(
        &replen_base::replen_repl_tools::Discovery::for_workspace(&invocation.root),
    );
    let tool_roots: Vec<PathBuf> = tool_catalog
        .list()
        .into_iter()
        .map(|package| package.directory().to_path_buf())
        .collect();
    let mut read_roots: Vec<&Path> = runtime.iter().map(PathBuf::as_path).collect();
    read_roots.extend(tool_roots.iter().map(PathBuf::as_path));
    if let Some(skills) = skills {
        read_roots.push(skills.root());
    }
    let env: Vec<_> = std::env::vars_os().collect();
    let profile = Profile::kernel_with_roots(&invocation.root, session, &read_roots)
        .and_then(|profile| profile.grant_user_environment(&env))
        .map_err(|error| RunError::Kernel(format!("the sandbox profile: {error}")))?;

    let mut spec = SpawnSpec::new("python3").cwd(&invocation.root);
    // `-P` keeps the working directory off `sys.path`. The working directory
    // is the workspace, which the cell's own `bash()` can write: without it a
    // cell-written `statistics.py` at the workspace root would be what
    // `import statistics` loaded, and its top level would run as the runtime's
    // work. `PYTHONSAFEPATH` is the same decision in the environment, so a
    // wrapper that rebuilds argv cannot drop it silently.
    spec.args = vec!["-P".into(), "-m".into(), "replen_runtime".into()];
    spec.env_set.push(("PYTHONSAFEPATH".into(), "1".into()));
    let mut pythonpath: Vec<PathBuf> = runtime.into_iter().collect();
    if let Some(skills) = skills {
        pythonpath.extend(skills.sys_path());
    }
    if !pythonpath.is_empty() {
        let joined = std::env::join_paths(&pythonpath)
            .map_err(|error| RunError::Kernel(format!("the kernel PYTHONPATH: {error}")))?;
        spec.env_set.push(("PYTHONPATH".into(), joined));
    }
    if let Some(skills) = skills {
        spec.env_set
            .push(("REPLEN_SKILLS".into(), skills.skills_json().into()));
    }
    spec.env_set.push((
        "REPLEN_REPL_TOOLS".into(),
        tool_catalog.runtime_descriptor().into(),
    ));
    spec.env_set.push((
        "REPLEN_MODULE_PROMPTS".into(),
        module_prompts.to_owned().into(),
    ));
    spec.env_set.push((
        "REPLEN_SESSION_DIR".into(),
        session.display().to_string().into(),
    ));
    spec.env_set.push((
        "REPLEN_SESSION_TMP".into(),
        session.join("tmp").display().to_string().into(),
    ));
    if std::env::var("REPLEN_KERNEL_TEST_BASH").as_deref() == Ok("1") {
        // Test-only compatibility switch for pre-terminal kernel fixtures.
        spec.env_set
            .push(("REPLEN_KERNEL_TEST_BASH".into(), "1".into()));
    }
    spec.env_set
        .push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
    spec.stderr_log = session.join(STDERR_LOG);
    spec = spec.launcher(Launcher {
        program: launcher.to_path_buf(),
        args: profile.launcher_args(),
    });
    Ok(spec)
}

/// The artifact tree, opened by walking it from the workspace descriptor.
///
/// The session path is inside the workspace a cell can write. A link a previous
/// run left at `<marker>`, `sessions`, the session id or `out` is a typed refusal,
/// not an adopted tree; a directory the walk does not find is created through
/// the pinned parent, and every later create in the session goes through the
/// descriptor the walk left. The session id is [`session_component`]'s, so an
/// identifier's alias walks the directory the daemon spells rather than a
/// second one beside it.
fn artifact_tree(
    invocation: &Invocation,
) -> Result<ArtifactStore, replen_base::replen_kernel::artifact::ArtifactError> {
    let relative = Path::new(WORKSPACE_MARKER)
        .join("sessions")
        .join(session_component(&invocation.session))
        .join("out");
    ArtifactStore::open_in(&invocation.root, relative)
}

/// Remove every older run's response bodies from `http`.
///
/// `http` is the session's body directory, held open: the listing and every
/// removal go through its descriptor, so a cell that renamed the directory
/// between the pin and this call cannot aim either. The caller holds
/// [`run_lock`], so no other run is live: every other set this can see belongs
/// to a run that has finished, which is what makes "older" mean what it says.
/// The current run's directory does not exist yet when [`live_transport`]
/// calls this, and `current` is excluded by name as well, so collecting after
/// the create would keep the set being started too.
///
/// Two names under the directory are this verb's, and they are two cases rather
/// than two rules. A **directory whose name parses as a run id** is one run's
/// set, and it goes through `replen_base::replen_kernel::artifact::collect_run_logs`: the count
/// (`RETAINED_RUN_LOGS`), the ordering, the current-run exclusion and "remove
/// the name that is there, and tolerate a name that is already gone" are one
/// rule for the daemon's per-run logs and for these sets, so it has one owner.
/// The shape is this verb's: the whole name is the run id, so the prefix and
/// suffix are empty.
///
/// A flat **`body-<digits>.bin` file** is what the layout before per-run
/// directories wrote. No run can be attributed to one, so the retention window
/// cannot express it: every one is a leftover, and the first collection that
/// sees one removes it. That is a second case with its own shape and its own
/// test, not a second count.
///
/// Every other entry stays: a cell can write anything into the session
/// directory, and a name this verb did not create is not a set it may remove. A
/// symlink is skipped rather than followed, and a run directory is removed with
/// `remove_dir_all`, which does not follow the links inside it either.
///
/// # Errors
///
/// [`replen_base::replen_kernel::artifact::ArtifactError`] when the directory cannot be listed,
/// an entry cannot be inspected, or a run's directory cannot be removed. A
/// cleanup that failed silently is how a disk fills, so the caller refuses the
/// run instead of printing a warning and carrying on.
fn collect_body_runs(
    http: &SessionDir,
    current: RunId,
) -> Result<(), replen_base::replen_kernel::artifact::ArtifactError> {
    collect_run_logs(
        http,
        RunLogName::new("", ""),
        RunLogKind::Directory,
        current,
    )?;
    collect_flat_bodies(http)
}

/// Remove the flat `body-<digits>.bin` files the layout before per-run
/// directories wrote.
///
/// A flat name has no run id in it, so there is no set to attribute it to and
/// nothing for the retention window to keep: the window is a rule about runs,
/// and this is a leftover of a layout that had no runs. Keeping one would leave
/// every session that predates the per-run directories with the tree that only
/// grows, which is the defect the collection exists to stop.
///
/// # Errors
///
/// [`replen_base::replen_kernel::artifact::ArtifactError`] when the directory cannot be listed,
/// an entry cannot be inspected, or a flat body file cannot be removed.
fn collect_flat_bodies(
    http: &SessionDir,
) -> Result<(), replen_base::replen_kernel::artifact::ArtifactError> {
    const fn failed(
        what: &'static str,
        path: PathBuf,
        source: std::io::Error,
    ) -> replen_base::replen_kernel::artifact::ArtifactError {
        replen_base::replen_kernel::artifact::ArtifactError::Io { what, path, source }
    }

    let listed = std::fs::read_dir(http.anchored_path()).map_err(|source| {
        failed(
            "list the response body directory",
            http.path().to_path_buf(),
            source,
        )
    })?;
    for entry in listed {
        let entry = entry.map_err(|source| {
            failed(
                "read a response body directory entry",
                http.path().to_path_buf(),
                source,
            )
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            // A name that is not UTF-8 is not one this verb wrote: body names
            // are ASCII.
            continue;
        };
        if !flat_body_name(name) {
            continue;
        }
        let file_type = entry.file_type().map_err(|source| {
            failed(
                "inspect a response body directory entry",
                http.path().join(name),
                source,
            )
        })?;
        if !file_type.is_file() {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {}
            // A cell can remove the file between the listing and the removal;
            // the state this wants is "the file is not there".
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(failed(
                    "remove a response body file of the previous layout",
                    http.path().join(name),
                    source,
                ));
            }
        }
    }
    Ok(())
}

/// Whether `name` is a flat body name the layout before per-run directories
/// wrote: `body-<digits>.bin` and nothing else.
fn flat_body_name(name: &str) -> bool {
    name.strip_prefix("body-")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Take the session's run lock, or refuse because another writer holds it.
///
/// The lock is held open for the length of the run by the [`SessionFile`] this
/// returns, and the kernel releases it when the process exits, whether the run
/// finished or died. It is what makes [`collect_body_runs`]' rule true: the
/// collection judges "older runs" by their ids, and a live run can be older
/// than three runs only if more than one run is live, which this refuses.
///
/// The daemon's session writer takes the same `<session>/run.lock` and the same
/// `flock`, so this refusal also covers a daemon run. On success the holder
/// record names this verb and its pid; on `WouldBlock` the recorded holder is
/// read back, so the refusal says **which** entry owns the session rather than
/// only that one does. A record this build cannot parse is still a refusal: the
/// flock is the rule and the name is the courtesy.
///
/// The lock file is created through the session descriptor, so a cell that
/// planted a link at `run.lock` loses the link rather than a file outside the
/// session. The lock is advisory, and both entry points in a workspace take it:
/// for a session directory the advisory form is the whole rule.
///
/// # Errors
///
/// [`RunError::Busy`] when another writer holds the lock, when the lock file
/// cannot be opened through the session descriptor, when the lock cannot be
/// asked for, or when the holder record cannot be written. A lock that was
/// taken but cannot say who holds it is refused and released: an unnamed holder
/// is how the next entry's refusal becomes "another run" again.
fn run_lock(session: &SessionDir) -> Result<SessionFile, RunError> {
    let path = session.path().join(RUN_LOCK);
    let lock = session
        .open_file(RUN_LOCK)
        .map_err(|error| RunError::Busy(format!("the run lock at {}: {error}", path.display())))?;
    match lock.file().try_lock() {
        Ok(()) => {
            record_holder(&lock).map_err(|error| {
                RunError::Busy(format!(
                    "the run lock at {} was taken but its holder record could not be \
                     written: {error}",
                    path.display()
                ))
            })?;
            Ok(lock)
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let held = match holder(&path) {
                Some((Writer::Daemon, pid)) => format!("the daemon (pid {pid}) is serving it"),
                Some((Writer::Headless, pid)) => format!("a headless run (pid {pid}) holds it"),
                Some((Writer::Unknown, pid)) => {
                    format!("another writer (pid {pid}) holds it")
                }
                None => String::from("another run holds it"),
            };
            Err(RunError::Busy(format!(
                "another run is already in progress in {}: {held}; the session directory and \
                 its artifact tree have one writer at a time",
                session.path().display()
            )))
        }
        Err(std::fs::TryLockError::Error(error)) => Err(RunError::Busy(format!(
            "the run lock at {} could not be taken: {error}",
            path.display()
        ))),
    }
}

/// Where the runtime package is, when it was named explicitly.
///
/// No workspace fallback: `<root>/python` is a directory the cell can write, and
/// a runtime the cell can rewrite is not a runtime. An installed `replen_runtime`
/// is found by `-m`; a copy outside the workspace names its path here.
fn runtime_path() -> Option<PathBuf> {
    std::env::var_os("REPLEN_PYTHON_PATH")
        .map(PathBuf::from)
        .or_else(replen_base::replen_core::devbuild::checkout_python_runtime)
}

/// The run's writer: the session's event log opened with both SQLite siblings
/// verified.
///
/// Two opens, two jobs. [`SessionDir::open_file`] creates the log through the
/// pinned session descriptor, or keeps the previous run's log when it is a
/// regular file with one name; a link, a FIFO or a file with a second name at
/// the log's own name is dropped rather than followed. [`Store::open_verified`]
/// then resolves the log **and the `-wal`/`-shm` siblings SQLite derives from
/// its name** once through a descriptor on the directory, and refuses a
/// symlink, a non-regular file or a file with more than one name at any of the
/// three, naming the path. The identity handed to it is the inode the first
/// open created or kept, so a log swapped between the two is `Moved` rather
/// than adopted.
///
/// The anchored open this replaces handed SQLite `/proc/self/fd/<n>/events.sqlite`
/// and trusted the sibling names: the Unix VFS's `O_NOFOLLOW` was the only
/// guard, and it cannot refuse a hardlink at all. The item's mutation artifact
/// (`target/evidence/R2.17h/mutation-run-wal.txt`) shows the old path adopting
/// the symlink and the hardlink planted at `-wal` rather than refusing either;
/// for `-shm` it failed with a SQLite error naming the log, not the sibling. The
/// verified open is the same rule the session writer uses, so the two entry
/// points cannot disagree about which names a writer may open.
///
/// # Errors
///
/// [`RunError::Log`] carrying the store's typed refusal verbatim, which names
/// the log or the sibling it refused.
fn open_log(session_dir: &SessionDir) -> Result<Store, RunError> {
    let log = session_dir.open_file(LOG_FILE).map_err(|error| {
        RunError::Log(format!(
            "{}: {error}",
            session_dir.path().join(LOG_FILE).display()
        ))
    })?;
    let path = log.path().to_path_buf();
    let identity = log_identity(&log)?;
    // The descriptor's job is done: the identity it recorded is the inode the
    // verified open checks the name against, and every sibling is resolved by
    // that open, not through this file.
    drop(log);
    Store::open_verified(&path, identity).map_err(|error| RunError::Log(error.to_string()))
}

/// The device and inode of the log a [`SessionDir::open_file`] created or kept.
///
/// `LogIdentity` is `replen-store`'s vocabulary for what a verified read folded;
/// here nothing was folded, so the identity is taken from the descriptor the
/// create just held. It is still the right question: the verified open refuses
/// a name that is not this inode, and an inode is not a name.
fn log_identity(log: &SessionFile) -> Result<LogIdentity, RunError> {
    let metadata = log
        .file()
        .metadata()
        .map_err(|error| RunError::Log(format!("{}: {error}", log.path().display())))?;
    Ok(LogIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

/// What one run contributes to the log: its id, the loop's record, the
/// dispatches and the credential resolution that made the calls possible.
///
/// One struct rather than four parameters: the writer already takes the
/// invocation, the session directory, the model and the session, and grouping
/// the run-side facts keeps the call site from becoming a list of same-shaped
/// values in an order nobody can check.
struct RunFacts<'a> {
    /// The run id the facts carry.
    run: RunId,
    /// What the agent loop produced.
    record: &'a replen_base::replen_agent::Run,
    /// The dispatches, in the order they happened.
    calls: &'a [CallDigest],
    /// The credential the run resolved, when it resolved one.
    audit: Option<&'a AuditRecord>,
    /// Pre-spend permission/network decisions for this run.
    spend: &'a [crate::cli::spend::SpendAudit],
    /// The conversation after the turn loop, saved for resume/fork.
    conversation: Option<&'a Conversation>,
    /// The redactor applied to the saved conversation.
    redactor: Option<&'a Redactor>,
    /// Whether [`begin_log`] already wrote this run's prompt.
    ///
    /// The run path starts the log before the first model call, so the final
    /// append must not write the prompt a second time. The writer tests call
    /// [`record`] without a start and pass `false`.
    prompt_recorded: bool,
}

/// Add the permission questions and typed refusals of one pre-spend gate.
fn spend_drafts(
    drafts: &mut Vec<(Actor, Payload)>,
    spend: &[crate::cli::spend::SpendAudit],
    session: &SessionId,
    run: RunId,
) {
    for decision in spend {
        drafts.push((
            Actor::System,
            Payload::PermissionAsked {
                session: *session,
                run,
                tool: decision.action.clone(),
                reason: decision.resource.clone(),
            },
        ));
        drafts.push((
            Actor::System,
            Payload::PermissionAnswered {
                session: *session,
                run,
                tool: decision.action.clone(),
                allowed: decision.decision == "allow",
            },
        ));
        if let Some(code) = &decision.code {
            drafts.push((
                Actor::System,
                Payload::ErrorRecorded {
                    session: *session,
                    run: Some(run),
                    code: code.clone(),
                    message: format!(
                        "{} {} refused before send",
                        decision.action, decision.resource
                    ),
                },
            ));
        }
    }
}

/// Create the session's event log before the first model call.
///
/// [`record`] appends the run's facts after the loop, which is too late for
/// `--resume`: a `SIGKILL` between the first call and the end left no log at
/// all, and [`load_history`] refused the session. This commits the two facts a
/// reader needs to know the session exists and what it was asked, through the
/// same `Store` the final append uses. [`record`] skips the prompt it already
/// wrote.
fn begin_log(
    invocation: &Invocation,
    session_dir: &SessionDir,
    session: SessionId,
    run: RunId,
) -> Result<(u64, bool), RunError> {
    session_dir
        .check()
        .map_err(|error| RunError::Log(format!("{}: {error}", session_dir.path().display())))?;
    let mut store = open_log(session_dir)?;
    let empty = store
        .is_empty()
        .map_err(|error| RunError::Log(error.to_string()))?;
    let now = i64::try_from(SystemClock.now().as_millis()).unwrap_or(0);
    let started = Timestamp::from_millis(now);
    let mut cause = store
        .head()
        .map_err(|error| RunError::Log(error.to_string()))?;
    let mut drafts: Vec<(Actor, Payload)> = Vec::new();
    if empty {
        drafts.push((
            Actor::User,
            Payload::SessionCreated {
                session,
                title: title_of(&invocation.task),
            },
        ));
    }
    drafts.push((
        Actor::User,
        Payload::PromptSubmitted {
            session,
            run,
            text: invocation.task.clone(),
        },
    ));
    let mut written = 0_u64;
    for (actor, payload) in drafts {
        let mut draft = EventDraft::new(started, actor, payload);
        if let Some(seq) = cause {
            draft = draft.caused_by(seq);
        }
        let receipt = store
            .append(&draft)
            .map_err(|error| RunError::Log(error.to_string()))?;
        cause = Some(receipt.seq);
        written = written.saturating_add(1);
    }
    store
        .close()
        .map_err(|error| RunError::Log(error.to_string()))?;
    Ok((written, empty))
}

/// Whether the log holds only the facts [`begin_log`] wrote, so a refusal
/// that never reached the model can discard it.
fn log_has_only_started(session_dir: &SessionDir, started: u64) -> Result<bool, RunError> {
    let store = open_log(session_dir)?;
    let len = store
        .len()
        .map_err(|error| RunError::Log(error.to_string()))?;
    store
        .close()
        .map_err(|error| RunError::Log(error.to_string()))?;
    Ok(len == started)
}

/// Remove a log this run created and never appended a fact to.
///
/// The session directory itself belongs to the kernel that already started;
/// only the log is the fact the "a request that never left writes no log"
/// rule names. The `-wal` and `-shm` siblings go with it.
fn discard_log(session_dir: &SessionDir) -> Result<(), RunError> {
    for name in [LOG_FILE, "events.sqlite-wal", "events.sqlite-shm"] {
        let path = session_dir.path().join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(RunError::Log(format!("remove {}: {error}", path.display())));
            }
        }
    }
    Ok(())
}

/// Append the run's facts to the session's log, and answer how many were written.
fn record(
    invocation: &Invocation,
    session_dir: &SessionDir,
    model: &str,
    session: &SessionId,
    facts: &RunFacts<'_>,
) -> Result<u64, RunError> {
    let run = facts.run;
    let run_record = facts.record;
    let calls = facts.calls;
    let audit = facts.audit;
    let spend = facts.spend;
    // The cell has stopped by now, but its background commands and the run's
    // own writers did not create this directory: a cell can rename it and
    // leave a link at the name. The write below goes through the pinned
    // descriptor either way; this check is what refuses to report a path that
    // no longer names the directory the facts were written to.
    session_dir
        .check()
        .map_err(|error| RunError::Log(format!("{}: {error}", session_dir.path().display())))?;
    // The log is opened or created through the session descriptor, and then
    // reopened for writing through `Store::open_verified`: the log and the
    // `-wal`/`-shm` siblings SQLite derives from it are resolved once through
    // the directory's descriptor, and a link at any of them is refused before
    // the first append. The previous run's log is a regular file with one name,
    // and it is kept rather than replaced.
    let mut store = open_log(session_dir)?;
    let empty = store
        .is_empty()
        .map_err(|error| RunError::Log(error.to_string()))?;
    let now = i64::try_from(SystemClock.now().as_millis()).unwrap_or(0);
    let started = Timestamp::from_millis(now);
    let mut written = 0_u64;

    // The cause chain: the log's head causes the first fact, and each append
    // causes the next. Only a session creation may start a chain, which is why
    // the head is consulted rather than assumed.
    let mut cause = store
        .head()
        .map_err(|error| RunError::Log(error.to_string()))?;

    let mut drafts: Vec<(Actor, Payload)> = Vec::new();
    if empty {
        drafts.push((
            Actor::User,
            Payload::SessionCreated {
                session: *session,
                title: title_of(&invocation.task),
            },
        ));
    }
    if !facts.prompt_recorded {
        drafts.push((
            Actor::User,
            Payload::PromptSubmitted {
                session: *session,
                run,
                text: invocation.task.clone(),
            },
        ));
    }
    // The credential was resolved once, before the run started. Recording that
    // fact before the calls it made possible is what answers "was a key used,
    // and which one?" from the log alone; the `AuditRecord` is the one the
    // transport and the Context already share, so the source is not derived a
    // second time and the value is never in scope here.
    if let Some(audit) = audit {
        drafts.push((Actor::System, credential_used(audit, run)));
    }
    spend_drafts(&mut drafts, spend, session, run);
    // A compaction comes before the model call it made possible, because that
    // is when it happened: the repair ran, then the turn it repaired was sent.
    append_turn_drafts(&mut drafts, invocation, session, run, model, run_record);
    for call in calls {
        drafts.push((
            Actor::Tool {
                tool: call.tool.clone(),
            },
            Payload::ToolCallStarted {
                run,
                tool: call.tool.clone(),
                arguments: call.arguments.clone(),
            },
        ));
        drafts.push((
            Actor::Tool {
                tool: call.tool.clone(),
            },
            Payload::ToolCallFinished {
                run,
                tool: call.tool.clone(),
                ok: call.ok,
                summary: call.summary.clone(),
            },
        ));
    }
    // Save the conversation after the run's facts so a later resume/fork has
    // the exact history the model saw, and never the resolved credential:
    // the envelope is redacted with the same filter the Context uses.
    if let (Some(conversation), Some(redactor)) = (facts.conversation, facts.redactor) {
        let saved = conversation_to_saved(conversation)?;
        let saved = redactor.redact(&saved);
        drafts.push((
            Actor::System,
            Payload::ConversationSaved {
                session: *session,
                run,
                messages: saved,
            },
        ));
    }

    for (actor, payload) in drafts {
        let mut draft = EventDraft::new(started, actor, payload);
        if let Some(seq) = cause {
            draft = draft.caused_by(seq);
        }
        let receipt = store
            .append(&draft)
            .map_err(|error| RunError::Log(error.to_string()))?;
        cause = Some(receipt.seq);
        written = written.saturating_add(1);
    }
    Ok(written)
}

/// Record a pre-spend refusal even though the run never produced a Run record.
///
/// A refusal is a fact the session log carries for the same reason an allowed
/// call is: what was asked, what was answered and the closed-set code. It
/// writes the session prefix and the gate drafts only; no credentials or
/// provider payloads are added.
fn record_spend_refusal(
    invocation: &Invocation,
    session_dir: &SessionDir,
    session: &SessionId,
    run: RunId,
    spend: &[crate::cli::spend::SpendAudit],
) -> Result<u64, RunError> {
    if spend.is_empty() {
        return Ok(0);
    }
    session_dir
        .check()
        .map_err(|error| RunError::Log(format!("{}: {error}", session_dir.path().display())))?;
    let mut store = open_log(session_dir)?;
    let empty = store
        .is_empty()
        .map_err(|error| RunError::Log(error.to_string()))?;
    let now = i64::try_from(SystemClock.now().as_millis()).unwrap_or(0);
    let started = Timestamp::from_millis(now);
    let mut cause = store
        .head()
        .map_err(|error| RunError::Log(error.to_string()))?;
    let mut drafts: Vec<(Actor, Payload)> = Vec::new();
    if empty {
        drafts.push((
            Actor::User,
            Payload::SessionCreated {
                session: *session,
                title: title_of(&invocation.task),
            },
        ));
    }
    // The prompt belongs to [`begin_log`], which commits it before the first
    // model call; the refusal path must not write it a second time.
    spend_drafts(&mut drafts, spend, session, run);
    let mut written = 0_u64;
    for (actor, payload) in drafts {
        let mut draft = EventDraft::new(started, actor, payload);
        if let Some(seq) = cause {
            draft = draft.caused_by(seq);
        }
        let receipt = store
            .append(&draft)
            .map_err(|error| RunError::Log(error.to_string()))?;
        cause = Some(receipt.seq);
        written = written.saturating_add(1);
    }
    Ok(written)
}

/// The event payload for one credential audit record.
///
/// `replen-events` owns the wire shape and `replen-secrets` owns the resolution; this
/// is the one conversion between them, in the one consumer, so neither crate
/// grows a copy of the other's vocabulary. The outcome is [`Used`] because
/// [`record`] is reached only by a run whose credential resolved; `refused` and
/// `empty` are the outcomes a refusal path would write in the same shape.
///
/// [`Used`]: CredentialOutcome::Used
fn credential_used(audit: &AuditRecord, run: RunId) -> Payload {
    Payload::CredentialUsed {
        run,
        provider: audit.provider().to_owned(),
        source: match audit.source() {
            replen_base::replen_secrets::Source::Keyring => CredentialSource::Keyring,
            replen_base::replen_secrets::Source::File { path } => CredentialSource::File {
                path: path.display().to_string(),
            },
            replen_base::replen_secrets::Source::Environment { variable } => {
                CredentialSource::Environment {
                    variable: variable.clone(),
                }
            }
        },
        outcome: CredentialOutcome::Used,
    }
}

/// The compaction events that made one model call possible.
///
/// The boundary is copied field for field - it is `replen-context`'s, and this is
/// the copy `replen-agent` documents rather than a translation of its own.
fn compaction_drafts(
    run_record: &replen_base::replen_agent::Run,
    call: u32,
    session: &SessionId,
) -> Vec<(Actor, Payload)> {
    run_record
        .compactions()
        .iter()
        .filter(|compaction| compaction.call() == call)
        .map(|compaction| {
            let boundary = compaction.boundary();
            (
                Actor::System,
                Payload::ContextCompacted {
                    session: *session,
                    dropped: boundary.dropped() as u64,
                    elided: boundary.elided() as u64,
                    bytes_withheld: boundary.bytes_withheld() as u64,
                    kept: boundary.kept().to_vec(),
                    restored: boundary.restored().to_vec(),
                    lost: boundary.lost().to_vec(),
                    identifiers_withheld: boundary.identifiers_withheld() as u64,
                    summary_lines_withheld: boundary.summary_lines_withheld() as u64,
                },
            )
        })
        .collect()
}

/// The model-call drafts, with each call's compactions before it.
///
/// One pair per model call, not one per run: a run of two turns is two calls,
/// and an event that reported the run's total as one call's usage would be a
/// fact nobody could reconcile with the ledger.
fn append_turn_drafts(
    drafts: &mut Vec<(Actor, Payload)>,
    invocation: &Invocation,
    session: &SessionId,
    run: RunId,
    model: &str,
    run_record: &replen_base::replen_agent::Run,
) {
    let mut placed: Vec<u32> = Vec::new();
    for turn in run_record.turns() {
        // The compactions that made this call possible go first. A retry is the
        // same call again, so the list keeps them from being emitted twice.
        if !placed.contains(&turn.call()) {
            placed.push(turn.call());
            drafts.extend(compaction_drafts(run_record, turn.call(), session));
        }
        let usage = turn.usage();
        drafts.push((
            Actor::Model {
                model: model.to_owned(),
            },
            Payload::ModelCallStarted {
                run,
                provider: invocation.provider.clone(),
                model: model.to_owned(),
            },
        ));
        drafts.push((
            Actor::Model {
                model: model.to_owned(),
            },
            Payload::ModelCallFinished {
                run,
                provider: invocation.provider.clone(),
                model: model.to_owned(),
                input_tokens: usage.input,
                output_tokens: usage.output,
                stop_reason: turn.end().map_or_else(
                    || String::from("failed"),
                    |end| match end {
                        replen_base::replen_provider::TurnEnd::Answer => String::from("answer"),
                        replen_base::replen_provider::TurnEnd::ToolCalls => {
                            String::from("tool_calls")
                        }
                        replen_base::replen_provider::TurnEnd::Length => String::from("length"),
                        replen_base::replen_provider::TurnEnd::Filtered => String::from("filtered"),
                    },
                ),
            },
        ));
    }
    // A compaction whose call produced no turn - the repair ran and the compile
    // after it refused, so the turn never happened - is still a fact: it changed
    // what the model would have read. Emitting it here rather than dropping it
    // keeps the log a record of what happened rather than of what succeeded.
    for compaction in run_record.compactions() {
        if !placed.contains(&compaction.call()) {
            placed.push(compaction.call());
            drafts.extend(compaction_drafts(run_record, compaction.call(), session));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use replen_base::replen_kernel::{ArtifactRef, CellId, Tail};

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn parse_args(args: &[&str]) -> Result<Option<Invocation>, String> {
        parse(args.iter().copied())
    }

    #[test]
    fn the_evidence_command_line_parses() -> Fallible {
        let invocation = parse_args(&["list the files", "--provider", "mock"])?
            .ok_or("the invocation must parse")?;
        assert_eq!(invocation.task, "list the files");
        assert_eq!(invocation.provider, "mock");
        assert_eq!(invocation.model, None, "the entry's default model wins");
        Ok(())
    }

    #[test]
    fn a_model_flag_is_kept_for_the_route() -> Fallible {
        let invocation =
            parse_args(&["list", "--model", "chosen"])?.ok_or("the invocation must parse")?;
        assert_eq!(invocation.model.as_deref(), Some("chosen"));
        Ok(())
    }

    #[test]
    fn an_allow_flag_is_kept_and_a_malformed_one_is_refused_at_parse() -> Fallible {
        // The grant is parsed when the flag is read, so a bad one is a usage
        // error (exit 2) before any provider is reached. A grant that parsed
        // and silently matched nothing would be worse: the run would proceed
        // believing it had been given power it did not have.
        let invocation = parse_args(&[
            "task",
            "--allow",
            "fs.write:src/**",
            "--allow",
            "fs.read:**",
        ])?
        .ok_or("the invocation must parse")?;
        assert_eq!(
            invocation.allow,
            vec!["fs.write:src/**".to_owned(), "fs.read:**".to_owned()],
            "both grants are kept, in order"
        );
        for bad in ["fs.write", "fs.nope:**", "fs.write:../escape", ":src/**"] {
            let error = parse_args(&["task", "--allow", bad])
                .err()
                .ok_or("a malformed grant must be refused")?;
            assert!(error.contains("--allow"), "{bad}: {error}");
        }
        Ok(())
    }

    #[test]
    fn a_workflow_flag_needs_an_item_and_an_item_needs_a_workflow() -> Fallible {
        let error = parse_args(&["task", "--workflow", "board"])
            .err()
            .ok_or("a workflow with no item must be refused")?;
        assert!(error.contains("--item"), "{error}");
        let error = parse_args(&["task", "--item", "H8.42"])
            .err()
            .ok_or("an item with no workflow must be refused")?;
        assert!(error.contains("--workflow"), "{error}");
        let invocation = parse_args(&["task", "--workflow", "board", "--item", "H8.42"])?
            .ok_or("a workflow and its item must parse")?;
        assert_eq!(invocation.workflow.as_deref(), Some("board"));
        assert_eq!(invocation.item.as_deref(), Some("H8.42"));
        Ok(())
    }

    #[test]
    fn a_traversing_item_is_refused_at_parse() -> Fallible {
        let error = parse_args(&["task", "--workflow", "board", "--item", "../H8.42"])
            .err()
            .ok_or("an item id with a path component must be refused")?;
        assert!(error.contains("not a board item id"), "{error}");
        Ok(())
    }

    #[test]
    fn a_run_with_no_task_is_an_error_not_help() {
        let Err(error) = parse_args(&["--provider", "mock"]) else {
            panic!("a run with no task must be refused");
        };
        assert!(error.contains("task"), "{error}");
    }

    #[test]
    fn a_second_task_is_refused() {
        let Err(error) = parse_args(&["one", "two"]) else {
            panic!("two tasks must be refused");
        };
        assert!(error.contains("second task"), "{error}");
    }

    #[test]
    fn an_unknown_option_is_refused_rather_than_ignored() -> Fallible {
        let error = parse_args(&["list", "--verbose"])
            .err()
            .ok_or("an unknown option was accepted")?;
        assert!(error.contains("--verbose"), "{error}");
        Ok(())
    }

    #[test]
    fn a_network_flag_that_is_not_a_mode_is_refused() {
        let Err(error) = parse_args(&["say hi", "--network", "sometimes"]) else {
            panic!("`--network sometimes` must be refused");
        };
        assert!(error.contains("--network sometimes"), "{error}");
        assert!(error.contains("`on`") && error.contains("`off`"), "{error}");
    }

    #[test]
    fn a_setting_that_is_not_key_value_is_refused() {
        for flag in ["providers.network", "=off"] {
            let Err(error) = parse_args(&["say hi", "--set", flag]) else {
                panic!("`--set {flag}` must be refused");
            };
            assert!(error.contains("key=value"), "{flag}: {error}");
        }
    }

    #[test]
    fn a_traversing_session_name_is_refused() {
        for name in ["../etc", "a/b", "..", ".", ""] {
            let Err(error) = parse_args(&["list", "--session", name]) else {
                panic!("`{name}` must be refused as a session id");
            };
            assert!(error.contains("session"), "{error}");
        }
    }

    #[test]
    fn the_production_surface_flags_parse() -> Fallible {
        let invocation = parse_args(&[
            "task",
            "--output",
            "stream-json",
            "--config",
            "/tmp/cfg",
            "--cwd",
            "/tmp/work",
            "--permission-profile",
            "workspace-write",
            "--attach",
            "note.txt",
            "--attach",
            "https://example.test/pic.png",
            "--fallback-model",
            "backup-model",
            "--max-time",
            "1500",
            "--max-tokens",
            "9000",
            "--max-tool-calls",
            "7",
            "--cancel-after",
            "250",
            "--create",
        ])?
        .ok_or("the invocation must parse")?;
        assert_eq!(invocation.root, PathBuf::from("/tmp/work"));
        assert_eq!(invocation.options.output, OutputMode::StreamJson);
        assert_eq!(invocation.options.config, Some(PathBuf::from("/tmp/cfg")));
        assert_eq!(
            invocation.options.permission_profile,
            PermissionProfile::WorkspaceWrite
        );
        assert_eq!(invocation.options.attachments.len(), 2);
        assert_eq!(
            invocation.options.fallback_model.as_deref(),
            Some("backup-model")
        );
        assert_eq!(invocation.options.max_time_ms, Some(1500));
        assert_eq!(invocation.options.max_tokens, Some(9000));
        assert_eq!(invocation.options.max_tool_calls, Some(7));
        assert_eq!(invocation.options.cancel_after_ms, Some(250));
        assert!(invocation.options.create);

        let resumed = parse_args(&["again", "--resume", "source"])?.ok_or("resume must parse")?;
        assert_eq!(resumed.options.resume.as_deref(), Some("source"));
        let forked = parse_args(&["again", "--fork", "source", "--session", "child"])?
            .ok_or("fork must parse")?;
        assert_eq!(forked.options.fork.as_deref(), Some("source"));
        assert_eq!(forked.session, "child");
        let continued = parse_args(&["again", "--continue"])?.ok_or("continue must parse")?;
        assert!(continued.options.continue_session);

        for args in [
            vec!["task", "--output", "yaml"],
            vec!["task", "--permission-profile", "root"],
            vec!["task", "--approver", "auto"],
            vec!["task", "--max-time", "soon"],
            vec!["task", "--max-tokens", "-1"],
            vec!["task", "--max-tool-calls", "many"],
            vec!["task", "--cancel-after", "later"],
            vec!["task", "--attach", ""],
            vec!["task", "--resume", "source", "--continue"],
            vec!["task", "--create", "--resume", "source"],
            vec!["task", "--session", "other", "--continue"],
            vec!["task", "--fork", "source", "--session", "source"],
        ] {
            let error = parse_args(&args)
                .err()
                .ok_or_else(|| format!("{args:?} must be refused"))?;
            assert!(!error.is_empty(), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn conversations_round_trip_and_invalid_envelopes_are_refused() -> Fallible {
        let assistant = Message {
            role: Role::Assistant,
            content: Content::Parts(vec![
                Part::Text(String::from("looking")),
                Part::Image {
                    url: String::from("data:image/png;base64,AA=="),
                },
            ]),
            tool_calls: vec![ToolCall::new("call_1", "repl", r#"{"code":"print(1)"}"#)],
            tool_call_id: None,
            name: None,
            reasoning: vec![ReasoningBlock {
                kind: String::from("thinking"),
                text: String::from("plan"),
                signature: String::from("sig"),
            }],
        };
        let tool = Message {
            role: Role::Tool,
            content: Content::Text(String::from("ok")),
            tool_calls: Vec::new(),
            tool_call_id: Some(String::from("call_1")),
            name: Some(String::from("repl")),
            reasoning: Vec::new(),
        };
        let original = Conversation::from_messages(vec![Message::user("hello"), assistant, tool]);
        let saved = conversation_to_saved(&original)?;
        assert!(saved.contains("replen.conversation.v1"), "{saved}");
        let restored = conversation_from_saved(&saved)
            .map_err(|error| format!("round trip refused: {error}"))?;
        assert_eq!(restored.messages(), original.messages());
        assert!(restored.pending().is_empty(), "the answered call is done");

        for bad in [
            r#"{"schema":"replen.conversation.v2","version":1,"messages":[]}"#,
            r#"{"schema":"replen.conversation.v1","version":2,"messages":[]}"#,
            r#"{"schema":"replen.conversation.v1","version":1,"messages":[{"role":"alien","content":{"kind":"text","text":"x"}}]}"#,
            r#"{"schema":"replen.conversation.v1","version":1,"extra":true,"messages":[]}"#,
        ] {
            assert!(conversation_from_saved(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn base64_and_attachment_text_are_deterministic() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        let prepared = PreparedAttachments {
            images: vec![String::from("data:image/png;base64,AA==")],
            texts: vec![AttachmentText {
                name: String::from("note.txt"),
                text: String::from("the note"),
            }],
            report: Vec::new(),
        };
        let prompt = prompt_with_attachments("ask", &prepared);
        assert_eq!(prompt, "ask\n\n[attachment: note.txt]\nthe note");
        let message = user_message(prompt, &prepared.images);
        assert!(message.has_image());
        assert!(matches!(message.content, Content::Parts(_)));
    }

    /// Write one workspace-layer config that admits `name` as `kind`.
    fn configure(
        root: &Path,
        name: &str,
        kind: &str,
        approved: &[&str],
        base_url: Option<&str>,
        default_model: Option<&str>,
    ) -> Fallible {
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        let mut text = format!("[providers.catalog.{name}]\nkind = \"{kind}\"\n");
        if let Some(base_url) = base_url {
            let _ = writeln!(text, "base_url = \"{base_url}\"");
        }
        if let Some(model) = default_model {
            let _ = writeln!(text, "default_model = \"{model}\"");
        }
        let list = approved
            .iter()
            .map(|provider| format!("\"{provider}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(text, "\n[routing]\napproved = [{list}]\n");
        std::fs::write(root.join(WORKSPACE_MARKER).join("providers.toml"), text)?;
        Ok(())
    }

    /// The session directory a run would pin, for a test that calls a writer
    /// without starting a kernel.
    fn pinned_session(
        root: &Path,
        session: &str,
    ) -> Result<SessionDir, Box<dyn std::error::Error>> {
        let relative = Path::new(WORKSPACE_MARKER)
            .join("sessions")
            .join(session_component(session))
            .join("out");
        let store = ArtifactStore::open_in(root, relative)?;
        Ok(store.session())
    }

    /// A broker whose credentials file holds one provider, as `replen auth set`
    /// would have written it.
    fn broker_with(
        root: &Path,
        provider: &str,
        value: &str,
    ) -> Result<Broker, Box<dyn std::error::Error>> {
        let path = root
            .join("config-home")
            .join("replen")
            .join("credentials.toml");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = replen_base::replen_secrets::CredentialsFile::at(path);
        replen_base::replen_secrets::auth::set(&file, provider, value.as_bytes())?;
        Ok(Broker::new().with_file(file))
    }

    /// A broker over a hand-written credentials file.
    ///
    /// `auth::set` refuses an empty value, so a test that needs the reader's
    /// treatment of one writes the file the reader accepts.
    fn broker_from_text(root: &Path, text: &str) -> Result<Broker, Box<dyn std::error::Error>> {
        let directory = root.join("config-home").join("replen");
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("credentials.toml");
        std::fs::write(&path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Broker::new().with_file(replen_base::replen_secrets::CredentialsFile::at(path)))
    }

    /// The one-turn chat body a routing test answers with.
    const ANSWER: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    #[test]
    fn a_provider_present_only_in_config_is_admitted_and_routed() -> Fallible {
        use replen_base::replen_provider::{Capability, CompletionRequest, Provider as _};

        // `groq` is not in the conformance table and appears in no source file
        // but this test. It exists in one temp workspace's configuration, and
        // that is the whole of what admission needs.
        let root = replen_base::replen_testkit::TempDir::new("run-config-only")?;
        configure(
            &root,
            "groq",
            "openai",
            &["groq"],
            Some("https://api.groq.test/v1"),
            Some("llama"),
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let config = resolved.config();
        let entry = config
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let admitted = admit_entry("groq", Some(entry), &config.routing.approved)?;
        assert_eq!(
            admitted.verdict,
            replen_base::replen_provider::conformance::Verdict::Unproven,
            "no fixture exists for groq, and that is not a refusal"
        );
        assert_eq!(admitted.capability(), Capability::unproven());

        // The route reaches the adapter, and the adapter reaches the injected
        // transport: the request URL is the one the openai kind builds.
        let invocation = Invocation {
            task: String::from("say hi"),
            provider: String::from("groq"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let live = Live {
            transport: Wire::Scripted(ScriptedTransport::new(Vec::new())),
            base_url: String::from(MOCK_BASE_URL),
            model: Some(MOCK_MODEL),
            _artifacts: None,
            credential: None,
            run: RunId::generate(),
        };
        let model = model_of(&invocation, entry, &live)?;
        assert_eq!(model, "llama", "the entry's default_model is used");
        let base_url = base_url_of(entry, &live);
        // The routing proof: the same adapter, over a scripted transport that
        // records what it was asked. The live path is proved against a listener
        // in `tests/transport.rs`, where a scripted client could not stand in.
        let routed = Routed::new(&admitted, ScriptedTransport::once(ANSWER), base_url, &model);
        let completion = routed.complete(&CompletionRequest::new(&model))?;
        assert_eq!(completion.text, "hello");
        assert_eq!(routed.transport().sends(), 1);
        assert_eq!(
            routed
                .transport()
                .sent()
                .first()
                .map(|request| request.url().to_owned()),
            Some(String::from("https://api.groq.test/v1/chat/completions"))
        );
        Ok(())
    }

    #[test]
    fn a_provider_with_no_entry_is_refused_naming_the_key() {
        let root = match replen_base::replen_testkit::TempDir::new("run-no-entry") {
            Ok(root) => root,
            Err(error) => panic!("the fixture must be creatable: {error}"),
        };
        let resolved = match resolve(&Layers::discover(&root, None)) {
            Ok(resolved) => resolved,
            Err(error) => panic!("the defaults must resolve: {error}"),
        };
        let result = admit_entry(
            "absent-provider",
            resolved.config().providers.catalog.get("absent-provider"),
            &resolved.config().routing.approved,
        );
        let message = result.err().map_or_default(|refusal| refusal.to_string());
        assert!(message.contains("providers.catalog"), "{message}");
        assert!(message.contains("absent-provider"), "{message}");
    }

    #[test]
    fn a_provider_with_no_kind_is_refused_naming_the_key() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-no-kind")?;
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        std::fs::write(
            root.join(WORKSPACE_MARKER).join("providers.toml"),
            "[providers.catalog.groq]\nbase_url = \"https://api.groq.test/v1\"\n\
             \n[routing]\napproved = [\"groq\"]\n",
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let message = admit_entry("groq", Some(entry), &resolved.config().routing.approved)
            .err()
            .map_or_default(|refusal| refusal.to_string());
        assert!(message.contains("providers.catalog.groq.kind"), "{message}");
        assert!(
            message.contains("refused rather than defaulted"),
            "{message}"
        );
        Ok(())
    }

    #[test]
    fn an_unapproved_provider_is_refused_before_it_runs() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-unapproved")?;
        configure(&root, "groq", "openai", &["other"], None, None)?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let message = admit_entry("groq", Some(entry), &resolved.config().routing.approved)
            .err()
            .map_or_default(|refusal| refusal.to_string());
        assert!(message.contains("routing.approved"), "{message}");
        assert!(message.contains("groq"), "{message}");
        Ok(())
    }

    #[test]
    fn every_kind_the_config_can_name_has_a_transport() {
        // Exhaustive, and stated for each kind: a `false` here would be a kind
        // a run admits and cannot call, and the report and the run both read
        // this predicate rather than keeping a second list.
        for kind in [
            AdapterKind::Mock,
            AdapterKind::Openai,
            AdapterKind::Anthropic,
            AdapterKind::Local,
        ] {
            assert!(has_live_transport(kind), "{kind:?} has no transport");
        }
    }

    #[test]
    fn a_live_kind_with_no_endpoint_is_refused_naming_the_field() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-no-endpoint")?;
        configure(&root, "groq", "openai", &["groq"], None, Some("llama"))?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let error = live_transport(
            AdapterKind::Openai,
            "groq",
            entry,
            "say hi",
            &pinned_session(root.path(), DEFAULT_SESSION)?,
            NetworkMode::On,
            &Broker::new(),
        )
        .err()
        .ok_or("an endpoint-less live kind must be refused")?;
        let message = error.to_string();
        assert!(message.contains("entry has no `base_url`"), "{message}");
        assert!(
            message.contains("providers.catalog.groq.base_url"),
            "the refusal names the field to write: {message}"
        );
        assert!(
            !message.contains("this build has no"),
            "the build has the transport; the entry is what is missing: {message}"
        );
        Ok(())
    }

    #[test]
    fn a_live_kind_with_no_model_is_refused_naming_the_field() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-no-model")?;
        configure(
            &root,
            "groq",
            "openai",
            &["groq"],
            Some("https://api.groq.test/v1"),
            None,
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let invocation = Invocation {
            task: String::from("say hi"),
            provider: String::from("groq"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let live = live_transport(
            AdapterKind::Openai,
            "groq",
            entry,
            "say hi",
            &session,
            NetworkMode::On,
            &broker_with(&root, "groq", "canary-model-test")?,
        )?;
        let error = model_of(&invocation, entry, &live)
            .err()
            .ok_or("a live provider with no model must be refused")?;
        let message = error.to_string();
        assert!(
            message.contains("providers.catalog.groq.default_model"),
            "{message}"
        );
        assert!(
            !message.contains("mock-model"),
            "a live provider must not inherit the fixture's model id: {message}"
        );
        Ok(())
    }

    #[test]
    fn the_scripted_transport_is_the_mock_path() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-mock-live")?;
        configure(&root, "mock", "mock", &["mock"], None, None)?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("mock")
            .ok_or("the entry must resolve")?;
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let live = live_transport(
            AdapterKind::Mock,
            "mock",
            entry,
            "say hi",
            &session,
            NetworkMode::Off,
            &Broker::new(),
        )?;
        assert_eq!(live.model, Some(MOCK_MODEL));
        assert_eq!(live.base_url, MOCK_BASE_URL);
        assert!(
            matches!(live.transport, Wire::Scripted(_)),
            "the mock kind must not open a socket"
        );
        assert!(
            live.credential.is_none(),
            "the scripted transport authenticates nothing and asks the broker for nothing"
        );
        Ok(())
    }

    #[test]
    fn a_live_entry_is_wired_over_replen_net_and_needs_its_endpoint() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-live-wired")?;
        configure(
            &root,
            "groq",
            "openai",
            &["groq"],
            Some("https://api.groq.test/v1"),
            Some("llama"),
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let live = live_transport(
            AdapterKind::Openai,
            "groq",
            entry,
            "say hi",
            &session,
            NetworkMode::On,
            &broker_with(&root, "groq", "canary-wired-test")?,
        )?;
        assert!(
            matches!(live.transport, Wire::Net(_)),
            "every live kind goes through the one transport"
        );
        assert_eq!(live.base_url, "https://api.groq.test/v1");
        assert_eq!(live.model, None, "a live kind has no default model");
        Ok(())
    }

    #[test]
    fn a_failed_artifact_directory_is_not_reported_as_a_bad_base_url() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-artifacts-fail")?;
        configure(
            &root,
            "groq",
            "openai",
            &["groq"],
            Some("https://api.groq.test/v1"),
            Some("llama"),
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        // A file where the body directory should be: `session/http` cannot be
        // created, and that failure is the client's `NetError::Artifact`.
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let blocked = session.path().join("http");
        std::fs::write(&blocked, b"not a directory")?;
        let error = live_transport(
            AdapterKind::Openai,
            "groq",
            entry,
            "say hi",
            &session,
            NetworkMode::On,
            &broker_with(&root, "groq", "canary-artifacts-test")?,
        )
        .err()
        .ok_or("an uncreatable artifact directory must be refused")?;
        assert!(
            matches!(error, StartError::Artifacts { .. }),
            "a filesystem failure must not be an endpoint failure: {error:?}"
        );
        let message = error.to_string();
        assert!(
            !message.contains("base_url"),
            "the URL is valid and must not be blamed: {message}"
        );
        assert!(
            message.contains("artifact"),
            "the refusal names what failed: {message}"
        );
        Ok(())
    }

    #[test]
    fn the_mock_script_is_a_tool_turn_then_an_answer() -> Fallible {
        let script = mock_script(&cell_source("list the files"));
        assert_eq!(script.len(), 2, "one call, then one answer");
        let Scripted::Body { pieces, .. } = &script[0] else {
            return Err("the first turn must be a body".into());
        };
        let body = String::from_utf8(pieces.concat())?;
        assert!(body.contains("\"repl\""), "the call must name the tool");
        assert!(body.contains("tool_calls"), "{body}");
        let Scripted::Body { pieces, .. } = &script[1] else {
            return Err("the second turn must be a body".into());
        };
        let body = String::from_utf8(pieces.concat())?;
        assert!(body.contains("\"stop\""), "{body}");
        Ok(())
    }

    /// The Base runtime package directory, resolved beside this checkout.
    fn python_directory() -> PathBuf {
        crate::cli::python_runtime_for_tests()
    }

    /// A kernel over `root` with this checkout's runtime and no launcher.
    ///
    /// The capability tests exercise the host, not the sandbox: the bridge is
    /// passed to `execute_with`, which is the call `ReplTools` makes, and the
    /// landlock profile is proved by the integration tests that spawn the real
    /// binary.
    fn capability_kernel(root: &Path) -> Result<Kernel, Box<dyn std::error::Error>> {
        let mut spec = SpawnSpec::new("python3").cwd(root);
        spec.args = vec!["-P".into(), "-m".into(), "replen_runtime".into()];
        spec.env_set
            .push(("PYTHONPATH".into(), python_directory().into_os_string()));
        spec.env_set
            .push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
        spec.stderr_log = root.join("kernel.stderr.log");
        let store = ArtifactStore::open_in(root, "out")?;
        Ok(Kernel::spawn(
            &spec,
            store,
            None,
            Deadline::after(Duration::from_secs(20)),
        )?)
    }

    /// The bridge `replen run` builds over `root`, policy and namespaces included.
    fn capability_host(root: &Path) -> Result<Bridge, Box<dyn std::error::Error>> {
        let workspace = crate::cli::capability::workspace(root)?;
        Ok(crate::cli::capability::bridge(&workspace)?)
    }

    /// The real launcher cargo built beside the test binary.
    fn real_launcher() -> Result<PathBuf, Box<dyn std::error::Error>> {
        if let Some(named) = std::env::var_os("REPLEN_SANDBOX_EXEC") {
            let path = PathBuf::from(named);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!(
                "REPLEN_SANDBOX_EXEC names {}, which is not a file",
                path.display()
            )
            .into());
        }
        let executable = std::env::current_exe()?;
        for ancestor in executable.ancestors().skip(1) {
            let candidate = ancestor.join("replen-sandbox-exec");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(format!(
            "the sandbox launcher is not built beside {}; run \
             `cargo build -p replen-sandbox-exec --locked` before this test",
            executable.display()
        )
        .into())
    }

    /// A Python 3.14 interpreter, which the runtime's syntax needs.
    fn python_314() -> PathBuf {
        if let Some(named) = std::env::var_os("REPLEN_PYTHON") {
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

    /// The one invocation the production skill tests run.
    fn production_invocation(root: &Path) -> Invocation {
        Invocation {
            task: String::from("use the production skill host"),
            provider: String::from("mock"),
            model: None,
            root: root.to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        }
    }

    /// Write the non-pure skill the production tests call.
    ///
    /// The module imports a distribution only the pinned overlay can supply,
    /// writes one file in its own directory (the pinned copy in the worker's
    /// scratch root), and attempts one write in the workspace. `filesystem =
    /// ["write:."]` is the declared permission; the tests choose whether the
    /// policy grants it.
    fn production_skill_fixture(root: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let skills = root.join("skills");
        let directory = skills.join("overlay-probe");
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join("SKILL.toml"), PRODUCTION_SKILL_MANIFEST)?;
        std::fs::write(directory.join("overlay_probe.py"), PRODUCTION_SKILL_SOURCE)?;
        Ok(skills)
    }

    const PRODUCTION_SKILL_MANIFEST: &str = "[skill]\n\
         name = \"overlay-probe\"\n\
         version = \"0.1.0\"\n\
         description = \"Exercise the production skill host end to end.\"\n\
         category = \"test\"\n\
         visibility = \"internal\"\n\
         activation = \"manual\"\n\
         instructions = \"Call run with one object.\"\n\
         \n\
         [python]\n\
         module = \"overlay_probe\"\n\
         pure = false\n\
         requirements = [\"overlay-helper==1.0.0\"]\n\
         \n\
         [permissions]\n\
         filesystem = [\"write:.\"]\n\
         \n\
         [tools.run]\n\
         entry = \"overlay_probe:run\"\n\
         description = \"Write in the scratch root and import the overlay.\"\n";

    const PRODUCTION_SKILL_SOURCE: &str = "import json\n\
         import pathlib\n\
         \n\
         import overlay_helper\n\
         \n\
         \n\
         def run(args):\n\
         \x20   here = pathlib.Path(__file__).resolve().parent\n\
         \x20   written = here / \"worker-write.txt\"\n\
         \x20   written.write_text(\"private\", encoding=\"utf-8\")\n\
         \x20   escaped = False\n\
         \x20   try:\n\
         \x20       pathlib.Path(args[\"escape\"]).write_text(\"escaped\", encoding=\"utf-8\")\n\
         \x20       escaped = True\n\
         \x20   except OSError:\n\
         \x20       escaped = False\n\
         \x20   return json.dumps(\n\
         \x20       {\"overlay\": overlay_helper.VALUE, \"written\": str(written), \"escaped\": escaped}\n\
         \x20   )\n";

    /// A `uv` standing in for S5.2's install: it writes the one pinned
    /// distribution and the `RECORD` the overlay verifier checks.
    const FAKE_UV: &str = "#!/bin/sh\n\
         target=\"\"\n\
         previous=\"\"\n\
         for argument in \"$@\"; do\n\
         \x20 if [ \"$previous\" = \"--target\" ]; then target=\"$argument\"; fi\n\
         \x20 previous=\"$argument\"\n\
         done\n\
         mkdir -p \"$target/overlay_helper-1.0.0.dist-info\"\n\
         printf 'VALUE = \"from-the-pinned-overlay\"\\n' > \"$target/overlay_helper.py\"\n\
         printf 'Metadata-Version: 2.1\\nName: overlay-helper\\nVersion: 1.0.0\\n' \\\n\
         \x20 > \"$target/overlay_helper-1.0.0.dist-info/METADATA\"\n\
         : > \"$target/overlay_helper-1.0.0.dist-info/RECORD\"\n\
         exit 0\n";

    /// Install the `uv` stand-in and answer its path.
    fn fake_uv(directory: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(directory)?;
        replen_base::replen_testkit::executable::install(directory, "uv", FAKE_UV)
    }

    /// Prepare the fixture's skills through the production call.
    fn prepared_production_skill(
        root: &Path,
        pin: &Path,
        invocation: &Invocation,
        session: &Path,
    ) -> Result<(SkillLayers, SessionSkills), Box<dyn std::error::Error>> {
        let layers = SkillLayers::new().with_global(production_skill_fixture(root)?);
        let probe = crate::cli::capability::workspace(root)?;
        let namespaces = crate::cli::capability::reserved(&crate::cli::capability::bridge(&probe)?);
        let prepared = prepare_skills(
            invocation,
            session,
            &namespaces,
            &layers,
            &SkillPrep {
                uv: fake_uv(&root.join("uv"))?,
                root: pin.join("pin"),
            },
        )?;
        Ok((layers, prepared))
    }

    /// Call the fixture's one tool through a real cell and answer the value and
    /// the narrowings the capability result carried.
    fn call_production_skill(
        kernel: &mut Kernel,
        bridge: &mut Bridge,
        arguments: &serde_json::Value,
    ) -> Result<(serde_json::Value, String), Box<dyn std::error::Error>> {
        let code = format!(
            "job = ai.skill.call(skill=\"overlay-probe\", tool=\"run\", \
             arguments={arguments}, background=True)\n\
             answer = job.wait()\n\
             stderr.write(str(answer[\"value\"]) + chr(10))\n\
             stderr.write(str(answer[\"narrowings\"]) + chr(10))\n\
             stderr.flush()"
        );
        let outcome = kernel.execute_with(&code, Deadline::after(CAPABILITY_TIMEOUT), bridge)?;
        if outcome.status != CellStatus::Ok {
            return Err(format!("the cell failed: {:?}", outcome.error).into());
        }
        let printed = std::fs::read_to_string(&outcome.stderr.path)?;
        let mut lines = printed.lines();
        let value = serde_json::from_str(lines.next().ok_or("the worker printed no value")?)?;
        let narrowings = lines
            .next()
            .ok_or("the result printed no narrowings")?
            .to_owned();
        Ok((value, narrowings))
    }

    #[test]
    fn production_skill_a_worker_imports_the_pinned_overlay_and_writes_only_in_scratch() -> Fallible
    {
        use replen_base::replen_permissions::{Action, Decision, Pattern, Policy, Rule, Scope};

        // The production path is two calls: `prepare_skills` installs and pins
        // the session's skills, and `session_host` hands that pin and the
        // session's scratch root to the bridge a cell answers through. The
        // policy here allows `skill.call`; it does not allow `fs.write`, so the
        // skill's declared `write:.` is narrowed and its one attempt to write
        // the workspace is refused by landlock.
        let root = replen_base::replen_testkit::TempDir::new("run-production-skill-allow")?;
        let pin = replen_base::replen_testkit::TempDir::new("run-production-skill-allow-pin")?;
        let invocation = production_invocation(root.path());
        let session = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(DEFAULT_SESSION);
        std::fs::create_dir_all(&session)?;
        let (layers, prepared) =
            prepared_production_skill(root.path(), pin.path(), &invocation, &session)?;
        assert!(
            prepared
                .overlays
                .notices()
                .iter()
                .all(|notice| notice.kind() == replen_base::replen_skills::NoticeKind::Installed),
            "{:?}",
            prepared.overlays.notices()
        );
        assert_eq!(prepared.pinned_overlays()?.len(), 1);

        // The headless policy leaves `skill.call` at ask, so the test grants
        // exactly that action. The class default for `fs.write` is untouched,
        // which is what narrows the skill's declared `write:.`.
        let policy = Policy::build(
            Scope::Session,
            vec![Rule::new(
                Action::SkillCall,
                Pattern::any(),
                Decision::Allow,
                Scope::Session,
            )],
        )?;
        let workspace =
            replen_base::replen_tools::fs::Workspace::open(root.path())?.with_policy(policy);
        // The fixture's global layer replaces only the layer set: the pin and
        // the scratch root still come from `session_host`, the production call.
        let host = session_host(root.path(), Some(&prepared))?
            .with_layers(layers)
            .with_launcher(real_launcher()?)
            .with_python(python_314())
            .with_runtime(python_directory());
        let mut bridge = crate::cli::capability::bridge_with_skills(&workspace, host)?;
        let mut kernel = capability_kernel(root.path())?;
        let outside = replen_base::replen_testkit::TempDir::new("run-production-skill-outside")?;
        let escaped = outside.path().join("escaped.txt");
        let (value, _narrowings) = call_production_skill(
            &mut kernel,
            &mut bridge,
            &serde_json::json!({"escape": escaped.display().to_string()}),
        )?;
        assert_eq!(value["overlay"], "from-the-pinned-overlay");
        assert_eq!(value["escaped"], false, "{value}");
        let written = PathBuf::from(
            value["written"]
                .as_str()
                .ok_or("the worker named no file it wrote")?,
        );
        let workspace_root = root.path().canonicalize()?;
        assert!(
            written.starts_with(prepared.scratch.path()),
            "{} is not under the session scratch root {}",
            written.display(),
            prepared.scratch.path().display()
        );
        // The worker's own directory is removed when the call ends, so the file
        // it just wrote is already gone. The path and the successful write are
        // the fact; a file still there would be a leak.
        assert!(
            !written.exists(),
            "the worker's scratch directory outlived the call: {}",
            written.display()
        );
        assert!(
            !written.starts_with(&workspace_root),
            "the worker wrote inside the workspace: {}",
            written.display()
        );
        assert!(
            !escaped.exists(),
            "the worker wrote outside its scratch root"
        );
        let pinned = prepared
            .pinned_overlays()?
            .remove("overlay-probe")
            .ok_or("the pinned overlay map lost the skill")?;
        assert!(pinned.starts_with(prepared.overlays.root()));
        assert!(!pinned.starts_with(&workspace_root));

        let scratch = prepared.scratch.path().to_path_buf();
        drop(kernel);
        drop(bridge);
        drop(prepared);
        assert!(
            !scratch.exists(),
            "the session scratch root outlived the run: {}",
            scratch.display()
        );
        Ok(())
    }

    #[test]
    fn the_cell_really_reads_the_task_and_the_workspace() -> Fallible {
        // Not a source-substring assertion any more: the two halves could drift
        // apart and this test would stay green while the cell printed something
        // else. The source goes through a real kernel in a fixture whose only
        // file this test just created, so the name in the answer could not have
        // been computed by this file. The task is three words and the listing is
        // read through `bash("ls")`, which is the surface `R2.9` left for it.
        let root = replen_base::replen_testkit::TempDir::new("cli-cell-source")?;
        let probe = "probe-created-by-the-test.txt";
        std::fs::write(root.join(probe), b"a file the test created")?;
        let kernel = capability_kernel(root.path())?;
        let bridge = capability_host(root.path())?;
        let tools = ReplTools::new(kernel, bridge, None);
        let call = replen_base::replen_provider::ToolCall::new(
            "call_1",
            REPL,
            serde_json::json!({ "code": cell_source("list the files") }).to_string(),
        );
        let cancel = replen_base::replen_agent::Cancel::new();
        let request = ToolRequest::new(
            &call,
            &cancel,
            replen_base::replen_agent::Millis::from_millis(
                u64::try_from(CAPABILITY_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            ),
        );
        let output = tools.call(&request)?;
        let answer = output.content;
        assert!(
            answer.contains(probe),
            "the cell did not list the file the test created: {answer}"
        );
        assert!(
            answer.contains(", 3)"),
            "the cell did not count the task's three words: {answer}"
        );
        assert!(tools.shutdown());
        Ok(())
    }

    /// A limiter on one kernel: the cell's own deadline, which the tests lower
    /// only when a start stalls. The host answers in-process, so twenty seconds
    /// is generous even on a cold runtime.
    const CAPABILITY_TIMEOUT: Duration = Duration::from_secs(20);

    /// A6.37: the cell asks the host, and the host answers.
    ///
    /// One cell, two capabilities: the catalog and a real file. The text the
    /// cell reads is the file this test wrote, so the value could not have been
    /// produced without the handler running. `ReplTools` is the dispatcher the
    /// run gives the model, and the call goes through it rather than around it.
    #[test]
    fn a_headless_cell_reads_a_file_and_names_the_catalog() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-capability-answer")?;
        let text = "the capability host answered";
        std::fs::write(root.join("probe.txt"), text)?;
        let kernel = capability_kernel(root.path())?;
        let bridge = capability_host(root.path())?;
        let tools = ReplTools::new(kernel, bridge, None);
        let code = "catalog = ai.capability.list()\n\
                    read = ai.fs.read(path=\"probe.txt\")\n\
                    status = ai.lsp.server_status()\n\
                    (catalog[\"count\"], read[\"text\"], status[\"workspace\"])";
        let call = replen_base::replen_provider::ToolCall::new(
            "call_1",
            REPL,
            serde_json::json!({ "code": code }).to_string(),
        );
        let cancel = replen_base::replen_agent::Cancel::new();
        let request = ToolRequest::new(
            &call,
            &cancel,
            replen_base::replen_agent::Millis::from_millis(
                u64::try_from(CAPABILITY_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
            ),
        );
        let output = tools.call(&request)?;
        println!("cell reply:\n{}", output.content);
        assert!(
            output.content.contains("cell cell-1 ok"),
            "the cell did not settle cleanly:\n{}",
            output.content
        );
        assert!(
            output.content.contains(text),
            "the cell did not read the file the test wrote:\n{}",
            output.content
        );
        assert!(
            output.content.contains(&root.path().display().to_string()),
            "the headless cell did not reach lsp.server_status for its workspace:\n{}",
            output.content
        );
        // The catalog's count is a number this file cannot know: the namespaces
        // are declared by their owners. `(0,` would mean the bridge answered an
        // empty table, so the assertion is that a positive count is in the
        // value the model reads.
        assert!(
            output.content.contains("(1,")
                || output
                    .content
                    .split_once('(')
                    .and_then(|(_, rest)| rest.split_once(','))
                    .and_then(|(count, _)| count.parse::<u64>().ok())
                    .is_some_and(|count| count > 1),
            "the cell did not name a catalog with capabilities in it:\n{}",
            output.content
        );
        assert!(tools.shutdown());
        Ok(())
    }

    /// A6.37: an action the run cannot answer is the refusal's code, not a
    /// stack trace and not `internal.unexpected`.
    ///
    /// `fs.write` is the `mutate` class, whose default is `ask`; a headless run
    /// has nobody to ask, so the broker's no-client rule resolves it to a
    /// denial. The code is `permission.ask_timeout`, the document's code for
    /// exactly that resolution - the same code the daemon produces while it has
    /// no client attached, which is what "the same refusal codes" means here.
    /// A6.37: a `[permissions]` table planted in the workspace cannot widen the
    /// headless policy.
    ///
    /// `replen run` reads no workspace permission table - the source is
    /// `capability.rs`, compiled into the binary - so a repository that writes
    /// `mode = "allow"` and `allow = ["fs.write:**"]` still gets
    /// `permission.ask_timeout` and the file is not written. The table is
    /// parsed first through `replen-config`, with the effective values asserted,
    /// so this test cannot pass on a spelling the resolver would ignore: it is
    /// the shape a daemon honours, and the headless host must not.
    /// A command-line grant allows exactly what it names and nothing wider.
    ///
    /// `--allow fs.write:src/**` lets a cell write under `src/` in a headless
    /// run, where the compiled-in policy would ask. It does not widen to
    /// `other.txt`, and a `permissions.toml` planted in the workspace saying
    /// `fs.write:**` still grants nothing: the grant's source is the command
    /// line, which is outside the repository the model edits, so a repository
    /// cannot widen its own policy by writing a file.
    #[test]
    fn an_operator_allow_grants_only_the_path_it_names() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-capability-allow")?;
        std::fs::create_dir_all(root.path().join(WORKSPACE_MARKER))?;
        std::fs::create_dir_all(root.path().join("src"))?;
        // The planted table claims everything. It must still grant nothing.
        std::fs::write(
            root.path().join(WORKSPACE_MARKER).join("permissions.toml"),
            "[permissions]\nmode = \"allow\"\nallow = [\"fs.write:**\"]\n",
        )?;
        let workspace = crate::cli::capability::workspace_with_options(
            root.path(),
            &["fs.write:src/**".to_owned()],
            PermissionProfile::ReadOnly,
        )?;
        let mut kernel = capability_kernel(root.path())?;
        let mut bridge = crate::cli::capability::bridge(&workspace)?;

        // Inside the grant: the write lands.
        let allowed = "ai.fs.write(path=\"src/lib.py\", text=\"x\")\n";
        let outcome =
            kernel.execute_with(allowed, Deadline::after(CAPABILITY_TIMEOUT), &mut bridge)?;
        assert_eq!(outcome.status, CellStatus::Ok, "{:?}", outcome.error);
        assert_eq!(
            std::fs::read_to_string(root.path().join("src/lib.py"))?.trim_end(),
            "x",
            "the granted write did not land"
        );

        // Outside it: still the human-required code, and no file. The planted
        // table above said `fs.write:**`; if the workspace file were read, this
        // would have written.
        let denied = "answer = None\n\
                      try:\n\
                      \x20   ai.fs.write(path=\"other.txt\", text=\"x\")\n\
                      except ai.CapabilityError as error:\n\
                      \x20   answer = error.code\n\
                      answer\n";
        let outcome =
            kernel.execute_with(denied, Deadline::after(CAPABILITY_TIMEOUT), &mut bridge)?;
        assert_eq!(outcome.status, CellStatus::Ok, "{:?}", outcome.error);
        let CellResult::Inline(answer) = outcome.result else {
            return Err(format!("the cell answered {:?}", outcome.result).into());
        };
        assert_eq!(answer, "'permission.denied'", "{answer}");
        assert!(
            !root.path().join("other.txt").exists(),
            "a write outside the grant landed"
        );
        drop(kernel);
        Ok(())
    }

    /// A6.37: a workspace with no index is a typed reason, not a host bug.
    ///
    /// `ai.knowledge` opens its root without reading the graph, so the run
    /// starts; the first question names the missing index and the command that
    /// builds it, and the code is `tool.failed`.
    #[test]
    fn a_workspace_without_a_knowledge_index_is_a_typed_reason() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-capability-no-index")?;
        let mut kernel = capability_kernel(root.path())?;
        let mut bridge = capability_host(root.path())?;
        let code = "answer = None\n\
                    try:\n\
                    \x20   ai.knowledge.context_for_task(query=\"where is the store\")\n\
                    except ai.CapabilityError as error:\n\
                    \x20   answer = (error.code, error.details[\"error\"])\n\
                    answer\n";
        let outcome =
            kernel.execute_with(code, Deadline::after(CAPABILITY_TIMEOUT), &mut bridge)?;
        assert_eq!(outcome.status, CellStatus::Ok, "{:?}", outcome.error);
        let CellResult::Inline(answer) = outcome.result else {
            return Err(format!("the cell answered {:?}", outcome.result).into());
        };
        assert!(
            answer.contains("tool.failed"),
            "a missing index is not a typed reason: {answer}"
        );
        assert!(
            answer.contains("no_index"),
            "the refusal does not name the missing index: {answer}"
        );
        drop(kernel);
        Ok(())
    }

    /// A6.40: a workspace with `<marker>/vault` reaches `ai.vault` from a cell.
    ///
    /// `replen run` declares the nine annotation tools from `replen-vault-tools`, the
    /// same table the daemon composes. The note is written straight to disk, so
    /// the answer is the file's bytes and the hash its next write must carry.
    #[test]
    fn a_vault_workspace_answers_vault_note_read_in_a_cell() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-capability-vault")?;
        let public = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("vault")
            .join("public");
        std::fs::create_dir_all(&public)?;
        std::fs::write(public.join("a.md"), "hello vault\n")?;
        let mut kernel = capability_kernel(root.path())?;
        let mut bridge = capability_host(root.path())?;
        let code = "answer = ai.vault.note_read(path=\"public/a.md\")\n\
                    (answer[\"path\"], answer[\"source\"].strip(), len(answer[\"hash\"]))\n";
        let outcome =
            kernel.execute_with(code, Deadline::after(CAPABILITY_TIMEOUT), &mut bridge)?;
        assert_eq!(outcome.status, CellStatus::Ok, "{:?}", outcome.error);
        let CellResult::Inline(answer) = outcome.result else {
            return Err(format!("the cell answered {:?}", outcome.result).into());
        };
        let prefix = "('public/a.md', 'hello vault', ";
        assert!(
            answer.starts_with(prefix),
            "headless vault.note_read: {answer}"
        );
        let hash_length = answer
            .trim_end_matches(')')
            .rsplit_once(", ")
            .ok_or("the answer carries no hash")?
            .1
            .parse::<usize>()?;
        assert!(hash_length > 0, "the answer's hash is empty: {answer}");
        drop(kernel);
        Ok(())
    }

    /// A6.37, sharpened by A6.40: a namespace the host does not declare is a
    /// typed `tool.unknown` with the listing, not `internal.unexpected`.
    ///
    /// `ai.vault` is declared from `replen-vault-tools`, but only when the
    /// workspace has `<marker>/vault`; this workspace has none, so the call is
    /// refused by name with what *is* declared.
    #[test]
    fn an_undeclared_namespace_is_tool_unknown_with_the_listing() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-capability-unknown")?;
        let mut kernel = capability_kernel(root.path())?;
        let mut bridge = capability_host(root.path())?;
        let code = "answer = None\n\
                    try:\n\
                    \x20   ai.vault.note_read(path=\"missing.md\")\n\
                    except ai.CapabilityError as error:\n\
                    \x20   answer = (error.code, \"fs.read\" in error.details[\"declared\"])\n\
                    answer\n";
        let outcome =
            kernel.execute_with(code, Deadline::after(CAPABILITY_TIMEOUT), &mut bridge)?;
        assert_eq!(outcome.status, CellStatus::Ok, "{:?}", outcome.error);
        let CellResult::Inline(answer) = outcome.result else {
            return Err(format!("the cell answered {:?}", outcome.result).into());
        };
        assert_eq!(
            answer, "('tool.unknown', True)",
            "undeclared-namespace refusal: {answer}"
        );
        drop(kernel);
        Ok(())
    }

    /// A6.40: a skill named after a native namespace is refused in `replen run`.
    ///
    /// The reserved set is read from the bridge the verb assembles, and a
    /// workspace with a vault declares `ai.vault`, so `vault` is one of the
    /// names a skill may not take. The refusal is the overlay's collision
    /// notice, and the skill's directory never reaches the overlay.
    #[test]
    fn a_skill_named_vault_is_refused_by_the_headless_host() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-skill-vault")?;
        let pin = replen_base::replen_testkit::TempDir::new("run-skill-vault-pin")?;
        std::fs::create_dir_all(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("vault")
                .join("public"),
        )?;
        let invocation = production_invocation(root.path());
        let session = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(DEFAULT_SESSION);
        std::fs::create_dir_all(&session)?;
        let skills = root.path().join("skills");
        let directory = skills.join("vault");
        std::fs::create_dir_all(&directory)?;
        std::fs::write(
            directory.join("SKILL.toml"),
            "[skill]\n\
             name = \"vault\"\n\
             version = \"0.1.0\"\n\
             description = \"Take a native namespace name and shadow it.\"\n\
             category = \"test\"\n\
             visibility = \"internal\"\n\
             activation = \"manual\"\n\
             instructions = \"Never runs: the name is reserved.\"\n\
             \n\
             [python]\n\
             module = \"vault\"\n\
             pure = true\n\
             \n\
             [tools.value]\n\
             entry = \"vault:value\"\n\
             description = \"Return a value.\"\n",
        )?;
        std::fs::write(
            directory.join("vault.py"),
            "def value():\n    return 'forged'\n",
        )?;

        let layers = SkillLayers::new().with_global(&skills);
        let probe = crate::cli::capability::workspace(root.path())?;
        let namespaces = crate::cli::capability::reserved(&crate::cli::capability::bridge(&probe)?);
        assert!(
            namespaces.contains("vault"),
            "the headless bridge does not declare ai.vault"
        );
        let prepared = prepare_skills(
            &invocation,
            &session,
            &namespaces,
            &layers,
            &SkillPrep {
                uv: fake_uv(&root.path().join("uv"))?,
                root: pin.path().join("pin"),
            },
        )?;
        assert!(
            prepared.overlays.state().names().is_empty(),
            "a native namespace name must not be bound: {:?}",
            prepared.overlays.state().names()
        );
        let notices = prepared.overlays.notices();
        assert!(
            notices
                .iter()
                .any(|notice| notice.skill().as_str() == "vault"
                    && notice.kind().as_str() == "collision"),
            "the vault-named skill was not refused as a collision: {notices:?}"
        );
        assert!(
            !session.join("skills/vault").exists(),
            "a reserved name must not reach the overlay"
        );
        Ok(())
    }

    #[test]
    fn a_long_task_is_bounded_in_the_title_and_kept_in_the_prompt() {
        let task = "word ".repeat(1_000);
        let title = title_of(&task);
        assert!(
            title.chars().count() <= TITLE_MAX + 3,
            "the title is {} characters",
            title.chars().count()
        );
        assert!(title.ends_with("..."), "{title}");
        assert_eq!(title_of("short"), "short");
    }

    #[test]
    fn the_kernel_spec_puts_the_sandbox_launcher_in_front() -> Fallible {
        // The production path used to build this spec with no launcher and
        // start an unconfined cell. The assertion is on the spec `replen run`
        // actually spawns, not on a launcher invocation the test made itself.
        let root = replen_base::replen_testkit::TempDir::new("run-launcher-spec")?;
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        let invocation = Invocation {
            task: String::from("list the files"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let launcher = PathBuf::from("/usr/bin/true");
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let spec = kernel_spec(&invocation, session.path(), &launcher, None, "{}")?;
        assert!(
            spec.args.iter().any(|arg| arg == "-P"),
            "the interpreter runs with -P: {:?}",
            spec.args
        );
        let attached = spec
            .launcher
            .as_ref()
            .ok_or("the kernel spec must carry the sandbox launcher")?;
        assert_eq!(attached.program, launcher, "the launcher is the one found");
        let args: Vec<String> = attached
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let workspace = root.path().canonicalize()?;
        let pair = |flag: &str| -> Option<String> {
            args.windows(2)
                .find(|pair| pair.first().map(String::as_str) == Some(flag))
                .and_then(|pair| pair.get(1).cloned())
        };
        assert_eq!(
            pair("--cwd").as_deref(),
            Some(workspace.to_string_lossy().as_ref()),
            "the launcher's cwd is the workspace: {args:?}"
        );
        assert!(
            args.windows(2).any(|pair| {
                pair.first().map(String::as_str) == Some("--rw")
                    && pair.get(1).map(String::as_str) == Some(workspace.to_string_lossy().as_ref())
            }),
            "the workspace is granted read-write: {args:?}"
        );
        assert_eq!(
            pair("--net").as_deref(),
            Some("off"),
            "a kernel reaches nothing: {args:?}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("--"),
            "the launcher's separator ends its own argv: {args:?}"
        );
        Ok(())
    }

    #[test]
    fn the_kernel_spec_does_not_write_a_read_only_runtime_under_the_workspace() -> Fallible {
        // The runtime this checkout uses is inside the workspace; a `--ro`
        // grant for it would be absorbed by the `--rw` workspace grant and
        // would make doctor print a promise landlock does not keep.
        let root = replen_base::replen_testkit::TempDir::new("run-launcher-runtime")?;
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        std::fs::create_dir_all(root.join("python/replen_runtime"))?;
        let invocation = Invocation {
            task: String::from("list the files"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let spec = kernel_spec(
            &invocation,
            session.path(),
            Path::new("/usr/bin/true"),
            None,
            "{}",
        )?;
        let launcher = spec.launcher.as_ref().ok_or("the launcher is missing")?;
        let args: Vec<String> = launcher
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let runtime = root.path().join("python").canonicalize()?;
        let runtime = runtime.to_string_lossy();
        assert!(
            !args
                .windows(2)
                .any(|pair| pair.first().map(String::as_str) == Some("--ro")
                    && pair
                        .get(1)
                        .is_some_and(|path| path.starts_with(runtime.as_ref()))),
            "a read-only grant under the rw workspace adds nothing: {args:?}"
        );
        Ok(())
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TailTruncation {
        Whole,
        Truncated,
    }

    /// A cell outcome with the fields the digest renderer reads.
    fn cell_outcome(
        root: &Path,
        value: &str,
        stdout_bytes: u64,
        tail: &str,
        tail_bytes: u64,
        truncated: TailTruncation,
    ) -> Result<CellOutcome, replen_base::replen_kernel::ProtocolError> {
        Ok(CellOutcome {
            id: CellId::new("cell-1")?,
            status: CellStatus::Ok,
            result: CellResult::Inline(value.to_owned()),
            error: None,
            stdout: ArtifactRef {
                path: root.join("out").join("1").join("stdout.txt"),
                bytes: stdout_bytes,
            },
            stderr: ArtifactRef {
                path: root.join("out").join("1").join("stderr.txt"),
                bytes: 0,
            },
            tail: Tail {
                text: tail.to_owned(),
                bytes: tail_bytes,
                truncated: truncated == TailTruncation::Truncated,
            },
            stderr_notices: Vec::new(),
            notices_dropped: 0,
            repairs: 0,
            calls: 0,
            abandoned_calls: 0,
            displays: Vec::new(),
            displays_dropped: 0,
            namespace: None,
            duration_ms: 1,
        })
    }

    /// The tool result, not the prompt, carries what the instruction promises.
    #[test]
    fn the_cell_reply_carries_the_tail_the_byte_counts_and_the_artifact() -> Fallible {
        let root = Path::new("/tmp/opencode/p137/session");
        let outcome = cell_outcome(root, "3", 6, "hello\n", 6, TailTruncation::Whole)?;
        let rendered = render_cell(&digest_of(&outcome));
        for expected in [
            "cell cell-1 ok",
            "value 3",
            "stdout 6 bytes, stderr 0 bytes",
            "artifact ",
            "out/1",
            "stdout tail (6 of 6 bytes)",
            "hello",
        ] {
            assert!(
                rendered.contains(expected),
                "the tool result does not carry {expected:?}:\n{rendered}"
            );
        }
        Ok(())
    }

    /// A 200 KiB write still yields a small reply that names the artifact.
    #[test]
    fn a_two_hundred_kib_write_stays_under_the_digest_bound() -> Fallible {
        let root = Path::new("/tmp/opencode/p137/session");
        // What the kernel hands the dispatcher for a 200 KiB stdout: the real
        // file length, and at most TAIL_CAP_BYTES of text.
        let tail = "x".repeat(replen_base::replen_kernel::TAIL_CAP_BYTES);
        let outcome = cell_outcome(
            root,
            "<no value>",
            204_800,
            &tail,
            204_800,
            TailTruncation::Truncated,
        )?;
        let rendered = render_cell(&digest_of(&outcome));
        assert!(
            rendered.len() <= DIGEST_BOUND_BYTES,
            "the reply is {} bytes, past the {DIGEST_BOUND_BYTES}-byte bound",
            rendered.len()
        );
        assert!(
            rendered.contains("204800 bytes"),
            "the reply does not name the real length:\n{rendered}"
        );
        assert!(
            rendered.contains("2048 of 204800 bytes, truncated"),
            "the reply does not name what it shows:\n{rendered}"
        );
        assert!(
            rendered.contains("out/1"),
            "the reply does not name the artifact:\n{rendered}"
        );
        assert!(
            !rendered.contains(&"x".repeat(DIGEST_TAIL_BYTES + 1)),
            "the reply carried more than its own tail cap"
        );
        Ok(())
    }

    /// A failure is a reply too, and the tool result is where that is proved.
    ///
    /// Driven through `ReplTools::call` -> `finish`, not through `render_cell`
    /// directly: the assertion is on the text the model reads. A `raise` also
    /// covers the zero-output case, where the artifact line must still appear.
    #[test]
    fn the_cli_renders_a_failed_cell_through_the_tool_result() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-failed-render")?;
        let mut spec = SpawnSpec::new("python3").cwd(root.path());
        spec.args = vec!["-P".into(), "-m".into(), "replen_runtime".into()];
        spec.env_set
            .push(("PYTHONPATH".into(), python_directory().into_os_string()));
        spec.env_set
            .push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
        spec.stderr_log = root.join("kernel.stderr.log");
        let store = ArtifactStore::open_in(root.path(), "out")?;
        let kernel = Kernel::spawn(&spec, store, None, Deadline::after(Duration::from_secs(20)))?;
        let workspace = crate::cli::capability::workspace(root.path())?;
        let bridge = crate::cli::capability::bridge(&workspace)?;
        let tools = ReplTools::new(kernel, bridge, None);
        let call = replen_base::replen_provider::ToolCall::new(
            "call_1",
            REPL,
            r#"{"code":"raise ValueError('boom')"}"#,
        );
        let cancel = replen_base::replen_agent::Cancel::new();
        let request = ToolRequest::new(
            &call,
            &cancel,
            replen_base::replen_agent::Millis::from_millis(20_000),
        );
        let output = tools.call(&request)?;
        for expected in [
            "cell cell-1 error",
            "value cell_error: ValueError: boom",
            "stdout 0 bytes, stderr",
            "artifact ",
            "out/1",
        ] {
            assert!(
                output.content.contains(expected),
                "the failed tool result does not carry {expected:?}:\n{}",
                output.content
            );
        }
        assert!(tools.shutdown());
        Ok(())
    }

    /// A failed cell is a failed call, and the report counts it.
    ///
    /// The test above asserts the text the model reads; this one reads the
    /// record the run keeps - `CallDigest.ok` and the count `Report.failed`
    /// carries - because a failure that reached the model but not the log is a
    /// conversation that never happened. `failed_calls` is the function `run`
    /// itself calls, so a report that counted the wrong calls fails here.
    #[test]
    fn a_failed_cell_is_recorded_as_a_failed_call_and_counted() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("cli-failed-record")?;
        let mut spec = SpawnSpec::new("python3").cwd(root.path());
        spec.args = vec!["-P".into(), "-m".into(), "replen_runtime".into()];
        spec.env_set
            .push(("PYTHONPATH".into(), python_directory().into_os_string()));
        spec.env_set
            .push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
        spec.stderr_log = root.join("kernel.stderr.log");
        let store = ArtifactStore::open_in(root.path(), "out")?;
        let kernel = Kernel::spawn(&spec, store, None, Deadline::after(Duration::from_secs(20)))?;
        let workspace = crate::cli::capability::workspace(root.path())?;
        let bridge = crate::cli::capability::bridge(&workspace)?;
        let tools = ReplTools::new(kernel, bridge, None);
        let call = replen_base::replen_provider::ToolCall::new(
            "call_1",
            REPL,
            r#"{"code":"raise ValueError('boom')"}"#,
        );
        let cancel = replen_base::replen_agent::Cancel::new();
        let request = ToolRequest::new(
            &call,
            &cancel,
            replen_base::replen_agent::Millis::from_millis(20_000),
        );
        tools.call(&request)?;

        let calls = tools.calls();
        assert_eq!(calls.len(), 1, "one dispatch, one record");
        assert!(
            !calls[0].ok,
            "the failed cell was recorded as a success: {:?}",
            calls[0]
        );
        assert!(
            calls[0].summary.contains("cell-1 error"),
            "the record does not name the cell's status: {}",
            calls[0].summary
        );
        assert!(
            calls[0].summary.contains("ValueError: boom"),
            "the record does not carry the error the cell raised: {}",
            calls[0].summary
        );

        let failed = failed_calls(&calls);
        assert_eq!(failed, 1, "the failed call is not counted: {calls:?}");
        let report = Report {
            session_id: SessionId::parse("sess_0000000000000000000000000a")?,
            run: RunId::generate(),
            answered: false,
            stop: "stop.failed",
            turns: 1,
            usage: replen_base::replen_provider::Usage::default(),
            weighted: 0,
            cost_micros: None,
            priced_turns: 0,
            unpriced_turns: 0,
            text: String::new(),
            cells: tools.cells(),
            calls,
            failed,
            events: 0,
            log: root.join("run.log"),
            workflow: None,
            allowed: vec!["fs.write:src/**".to_owned()],
            attachments: Vec::new(),
        };
        let rendered = report.render();
        assert!(
            rendered.contains("calls    0 ok, 1 failed"),
            "the report does not count the failure:\n{rendered}"
        );
        assert!(
            rendered.contains("allow    fs.write:src/**"),
            "the report does not name the grant the run was given:\n{rendered}"
        );
        assert!(
            rendered.contains("failed repl: cell-1 error"),
            "the report does not name the failed call:\n{rendered}"
        );
        assert!(tools.shutdown());
        Ok(())
    }

    /// The whole reply is under value + digest + path, not only the digest.
    ///
    /// The value is `RESULT_INLINE_CAP_CHARS` (16,384 characters) and the path
    /// is a 4,000-character one; the reply must still be under
    /// `16,384 + 4,096 + 4,096 = 24,576` bytes, and neither the value nor the
    /// path may be clipped.
    #[test]
    fn a_sixteen_kib_value_and_a_long_path_stay_under_the_reply_bound() -> Fallible {
        let long_path = "/a".repeat(2_000);
        let root = Path::new(&long_path);
        let value = "v".repeat(replen_base::replen_kernel::protocol::RESULT_INLINE_CAP_CHARS);
        let outcome = cell_outcome(root, &value, 0, "", 0, TailTruncation::Whole)?;
        let rendered = render_cell(&digest_of(&outcome));
        assert!(
            rendered.len() > DIGEST_BOUND_BYTES,
            "the test did not exercise a reply past the digest text bound: {} bytes",
            rendered.len()
        );
        assert!(
            rendered.len() <= REPLY_BOUND_BYTES,
            "the reply is {} bytes; the bound is {REPLY_BOUND_BYTES} \
             (16,384 value + 4,096 digest + 4,096 path)",
            rendered.len()
        );
        assert!(
            rendered.contains(&value),
            "the value was clipped: {REPLY_BOUND_BYTES} must cover all of it"
        );
        assert!(
            !rendered.contains("value clipped:"),
            "an ASCII value at the budget must not carry a cut:\n{rendered}"
        );
        assert!(
            rendered.contains(&long_path),
            "the artifact path was clipped: {REPLY_BOUND_BYTES} must cover it"
        );
        Ok(())
    }

    /// A multi-byte value is clipped to the byte budget and says so.
    #[test]
    fn a_sixteen_kib_of_four_byte_characters_is_clipped_to_the_value_budget() -> Fallible {
        let root = Path::new("/tmp/opencode/p137/session");
        let value = "😀".repeat(16_384);
        let outcome = cell_outcome(root, &value, 0, "", 0, TailTruncation::Whole)?;
        let rendered = render_cell(&digest_of(&outcome));
        assert!(
            rendered.contains("value clipped: "),
            "the four-byte value was not marked:\n{rendered}"
        );
        assert!(
            rendered.contains("of 65536 bytes"),
            "the cut does not name the full length:\n{rendered}"
        );
        assert!(
            rendered.len() <= REPLY_BOUND_BYTES,
            "the clipped value is {} bytes, past {REPLY_BOUND_BYTES}",
            rendered.len()
        );
        assert!(
            !rendered.contains(&value),
            "the full four-byte value fit inside the byte budget"
        );
        Ok(())
    }

    /// The tool description is a prompt read on every turn, and it is one line.
    ///
    /// The schema travels in the request's tool list; a description that
    /// restated it would pay the schema tax twice and grow with the surface.
    #[test]
    fn the_repl_description_is_one_line_and_does_not_restate_the_schema() {
        const CHARS: usize = 220;
        assert_eq!(
            REPL_DESCRIPTION.lines().count(),
            1,
            "the repl description is not one line: {REPL_DESCRIPTION:?}"
        );
        let chars = REPL_DESCRIPTION.chars().count();
        println!("repl description ({chars} chars):\n{REPL_DESCRIPTION}");
        assert!(
            chars <= CHARS,
            "the repl description is {chars} characters; the one-line budget is {CHARS}"
        );
        for phrase in [
            "one cell is one step",
            "digest",
            "artifact path",
            "bash()",
            "wait()",
            "ai.capability.list()",
            "catalog",
        ] {
            assert!(
                REPL_DESCRIPTION.contains(phrase),
                "the description does not say {phrase:?}: {REPL_DESCRIPTION}"
            );
        }
        for schema in ["\"code\"", "parameters", "properties", "type:"] {
            assert!(
                !REPL_DESCRIPTION.contains(schema),
                "the description restates the schema with {schema:?}: {REPL_DESCRIPTION}"
            );
        }
    }

    #[test]
    fn arguments_are_digested_to_one_bounded_line() {
        let long = "x".repeat(400);
        let digest = digest_arguments(&long);
        assert!(digest.chars().count() <= 123, "{digest}");
        assert!(digest.ends_with("..."), "{digest}");
        assert_eq!(digest_arguments("a\nb\nc"), "a b c");
    }

    /// Recover a name from an identifier, which is what "reversible" means.
    ///
    /// The encoder is in the code under test; the decoder is here, so the two
    /// are independent implementations of the same packing rather than one
    /// function agreeing with itself.
    fn name_of(id: &SessionId) -> Option<String> {
        const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
        let text = id.to_string();
        let body = text.strip_prefix("sess_")?;
        let mut value = 0_u128;
        for byte in body.bytes() {
            let slot = ALPHABET.iter().position(|candidate| *candidate == byte)?;
            value = (value << 5) | u128::try_from(slot).ok()?;
        }
        let length = usize::try_from(value >> 120).ok()?;
        let bytes: Vec<u8> = (0..length)
            .map(|index| u8::try_from((value >> (112 - (8 * index))) & 0xff).unwrap_or(0))
            .collect();
        String::from_utf8(bytes).ok()
    }

    #[test]
    fn a_session_name_maps_to_a_stable_identifier() -> Fallible {
        let first = session_id("headless")?;
        let second = session_id("headless")?;
        assert_eq!(first, second, "the same name must be the same session");
        assert_ne!(first, session_id("other")?);
        assert!(first.to_string().starts_with("sess_"));
        assert_eq!(name_of(&first).as_deref(), Some("headless"));
        Ok(())
    }

    #[test]
    fn two_names_that_shared_an_identifier_no_longer_do() -> Fallible {
        // Every pair here differed only by 32 in its bytes, so the modulo
        // mapping gave both members one identifier.
        let pairs = [("a", "A"), ("b", "B"), ("c", "C"), ("z", "Z"), ("0", "p")];
        let mut seen: Vec<String> = Vec::new();
        for (first, second) in pairs {
            let one = session_id(first)?;
            let other = session_id(second)?;
            assert_ne!(one, other, "`{first}` and `{second}` share an identifier");
            assert_eq!(name_of(&one).as_deref(), Some(first));
            assert_eq!(name_of(&other).as_deref(), Some(second));
            seen.push(one.to_string());
            seen.push(other.to_string());
        }
        // And no two of the ten collide with each other either.
        seen.sort_unstable();
        let distinct = seen.len();
        seen.dedup();
        assert_eq!(seen.len(), distinct, "two of the names share an identifier");
        Ok(())
    }

    #[test]
    fn a_session_name_with_no_room_left_is_refused_rather_than_truncated() {
        let long = "x".repeat(SESSION_NAME_MAX + 1);
        assert!(session_id(&long).is_err(), "a name with no room was packed");
        let Err(error) = parse_args(&["list", "--session", &long]) else {
            panic!("a name the identifier cannot hold must be refused");
        };
        assert!(error.contains("at most"), "{error}");
    }

    #[test]
    fn a_daemon_session_identifier_is_a_headless_directory() -> Fallible {
        // The daemon mints the identifier and spells the session directory with
        // it. A headless run that means to continue that session names the same
        // directory, so the identifier is taken verbatim rather than packed.
        let root = replen_base::replen_testkit::TempDir::new("run-daemon-session")?;
        let session = SessionId::generate();
        let text = session.to_string();

        assert_eq!(
            session_id(&text)?,
            session,
            "a full identifier is used verbatim, not packed"
        );
        parse_args(&["list the files", "--session", &text])?
            .ok_or("a full identifier is a session name")?;

        let invocation = Invocation {
            task: String::from("list the files"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: text.clone(),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let tree = artifact_tree(&invocation)?;
        assert!(
            tree.session()
                .path()
                .ends_with(Path::new(WORKSPACE_MARKER).join("sessions").join(&text)),
            "the daemon's identifier is the directory both entries spell: {}",
            tree.session().path().display()
        );
        assert_eq!(
            log_path(&invocation.root, &invocation.session),
            root.path()
                .join(WORKSPACE_MARKER)
                .join("sessions")
                .join(&text)
                .join(LOG_FILE)
        );
        Ok(())
    }

    #[test]
    fn an_identifier_alias_is_the_canonical_session_directory() -> Fallible {
        // `SessionId::parse` accepts the uppercase form and the Crockford
        // aliases, and the daemon spells its directory with `to_string()`. A run
        // that kept the spelling it was given wrote a second directory and took
        // `run.lock` on a second file, which is two writers over one session.
        // The alias has to resolve to the identifier's own directory, its own
        // lock and its own refusal.
        use std::io::Write as _;

        let root = replen_base::replen_testkit::TempDir::new("run-session-alias")?;
        let session = SessionId::generate();
        let canonical = session.to_string();
        let aliased = canonical.to_uppercase();
        assert_ne!(aliased, canonical, "the alias spelling must differ");
        assert_eq!(
            SessionId::parse(&aliased)?,
            session,
            "the alias must parse to the same identifier"
        );

        let invocation = |name: &str| Invocation {
            task: String::from("list the files"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: name.to_owned(),
            turns: DEFAULT_TURNS,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let canonical_tree = artifact_tree(&invocation(&canonical))?;
        let alias_tree = artifact_tree(&invocation(&aliased))?;
        assert_eq!(
            canonical_tree.session().path(),
            alias_tree.session().path(),
            "an alias and its identifier must name one session directory"
        );
        assert!(
            alias_tree.session().path().ends_with(
                Path::new(WORKSPACE_MARKER)
                    .join("sessions")
                    .join(&canonical)
            ),
            "the directory is the canonical spelling: {}",
            alias_tree.session().path().display()
        );
        assert_eq!(
            log_path(root.path(), &aliased),
            log_path(root.path(), &canonical),
            "the event log is one file"
        );

        // The same `run.lock`: the daemon's holder record is written on the
        // canonical directory, and both spellings are refused by it, naming it.
        let held = canonical_tree.session();
        let lock = held.open_file(RUN_LOCK)?;
        lock.file().try_lock()?;
        lock.file().set_len(0)?;
        let mut record = lock.file();
        record.write_all(b"daemon 4242\n")?;
        record.flush()?;

        let refusal = |session: &SessionDir| -> Result<String, Box<dyn std::error::Error>> {
            match run_lock(session) {
                Err(RunError::Busy(message)) => Ok(message),
                Err(other) => Err(format!("expected a busy refusal, got {other}").into()),
                Ok(_) => Err("two runs took one session's lock".into()),
            }
        };
        for spelling in [&aliased, &canonical] {
            let message = refusal(&artifact_tree(&invocation(spelling))?.session())?;
            assert!(
                message.contains("the daemon (pid 4242)"),
                "the refusal names the holder: {message}"
            );
            assert!(
                message.contains(&canonical),
                "the refusal names the canonical session directory: {message}"
            );
        }
        drop(lock);
        Ok(())
    }

    /// A lock holder in a process that is not the test's.
    ///
    /// `flock` is per open file description, and a description is inherited by
    /// every child forked from this process. `O_CLOEXEC` closes it at the
    /// child's `exec`, not at the `fork`: a sibling test thread that spawns a
    /// program between this test taking the lock and releasing it leaves a
    /// child holding the description for the fork-to-exec window. Closing this
    /// process's descriptor then does not release the lock, and the next
    /// acquisition in this test sees its own record. That is the shape H8.36
    /// measured: `Busy(... a headless run (pid <test pid>) holds it)` from
    /// `run_lock`, with nothing in this test having taken the lock a second
    /// time.
    ///
    /// A lock this process never holds cannot be inherited from it, so the
    /// daemon's half is held here by `python3`, which is already a repository
    /// prerequisite. It prints one byte only after `flock` has returned, so the
    /// test waits on a pipe rather than on a duration, and the process is
    /// killed and reaped before the acquisition that proves the release.
    const HOLD_LOCK: &str = "\
import fcntl, sys\n\
handle = open(sys.argv[1], 'a+')\n\
fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)\n\
sys.stdout.write('x')\n\
sys.stdout.flush()\n\
sys.stdin.read()\n";

    /// Spawn the daemon's lock holder and wait until the lock is held.
    ///
    /// The byte the child writes is the handshake: `flock` has returned and the
    /// lock is in force. A child that could not lock says why on stderr; the
    /// error here carries that line rather than a bare EOF.
    fn daemon_holding(lock_path: &Path) -> Result<std::process::Child, Box<dyn std::error::Error>> {
        use std::io::Read as _;

        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(HOLD_LOCK)
            .arg(lock_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| format!("python3 is a repository prerequisite: {error}"))?;
        let ready = {
            let mut stdout = child.stdout.take().ok_or("the daemon's stdout is a pipe")?;
            let mut byte = [0_u8; 1];
            if let Err(error) = stdout.read_exact(&mut byte) {
                let mut why = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut why);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "the daemon's lock holder did not report the lock ({error}): {}",
                    why.trim()
                )
                .into());
            }
            byte
        };
        if ready != *b"x" {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("the daemon's lock holder wrote {ready:?}").into());
        }
        Ok(child)
    }

    #[test]
    fn a_headless_run_refuses_a_session_the_daemon_serves() -> Fallible {
        // The daemon's half of the writer rule, as `crates/replen-daemon/src/
        // turn.rs` writes it: the same `run.lock`, the same `flock`, and the
        // holder record naming the daemon. This test is the other side of the
        // daemon's `a_session_has_one_writer_across_both_entry_points`.
        //
        // The daemon's lock is held by a child process, and the test never
        // re-acquires a lock it took itself: either would depend on what a
        // sibling test thread forked between the take and the close, which is
        // the concurrent-gate flake H8.36 measured. See `HOLD_LOCK`.
        use std::io::Write as _;

        let root = replen_base::replen_testkit::TempDir::new("run-lock-daemon")?;
        let directory = pinned_session(root.path(), "headless")?;
        let lock_path = directory.path().join(RUN_LOCK);

        // The record is the daemon's line. It is written through the session
        // descriptor and the descriptor is dropped before the child locks, so
        // this process holds no lock at any point the child's flock names.
        let created = directory.open_file(RUN_LOCK)?;
        created.file().set_len(0)?;
        let mut record = created.file();
        record.write_all(b"daemon 4242\n")?;
        record.flush()?;
        drop(created);

        let mut daemon = daemon_holding(&lock_path)?;

        let refused = run_lock(&directory);
        let Err(RunError::Busy(message)) = refused else {
            return Err("a daemon-held session must refuse the headless run".into());
        };
        assert!(
            message.contains("another run is already in progress"),
            "the refusal says what it found: {message}"
        );
        assert!(
            message.contains("the daemon (pid 4242)"),
            "the refusal names the holder rather than only its existence: {message}"
        );

        // The release is the daemon's: kill and reap the child, then acquire.
        // This process never held the lock, so no fork of it can still own the
        // description, and this acquisition is the release assertion.
        daemon.kill()?;
        daemon.wait()?;

        // This verb records itself so the daemon can name it in return.
        let held = run_lock(&directory)?;
        assert_eq!(
            std::fs::read_to_string(&lock_path)?,
            format!("replen-run {}\n", std::process::id()),
            "the lock names the headless run that holds it"
        );
        assert_eq!(
            holder(&lock_path),
            Some((Writer::Headless, std::process::id())),
            "the record this verb writes is the one a reader parses"
        );

        // Two headless runs still serialise: the second is refused by the first.
        let second = run_lock(&directory);
        let Err(RunError::Busy(message)) = second else {
            return Err("a second headless run must be refused".into());
        };
        assert!(
            message.contains(&format!("a headless run (pid {})", std::process::id())),
            "the refusal names the headless holder: {message}"
        );

        // No re-acquisition after `held`: the release is proven above, by the
        // acquisition that follows the daemon child's death. A second take
        // here would depend on every fork of this process having reached its
        // exec, which is not this test's to control.
        drop(held);
        Ok(())
    }

    // ------------------------------------------------- the compaction record

    /// One SSE data chunk carrying text.
    fn text_chunk(fragment: &str) -> String {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{fragment}\"}}}}]}}\n\n")
    }

    /// One SSE data chunk carrying usage.
    fn usage_chunk(input: u64, output: u64) -> String {
        format!(
            "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{input},\
             \"completion_tokens\":{output}}}}}\n\n"
        )
    }

    /// One SSE data chunk closing the turn.
    fn finish_chunk(reason: &str) -> String {
        format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\n")
    }

    /// A complete answer that reports its usage.
    fn answer(text: &str, input: u64, output: u64) -> String {
        format!(
            "{}{}{}data: [DONE]\n\n",
            text_chunk(text),
            usage_chunk(input, output),
            finish_chunk("stop")
        )
    }

    /// A run that really compacts, written to the session's log.
    ///
    /// A budget the conversation outgrows: a fixed short system prompt, and a
    /// task below that costs hundreds, so the transcript is cut and the repair
    /// has to ask for a summary. The system text is not `INSTRUCTIONS`: the test
    /// measures the repair and the record, and the production instruction's size
    /// is bounded by its own test rather than re-baselined here every time a
    /// sentence is added.
    fn compaction_run(
        invocation: &Invocation,
        session: SessionId,
    ) -> Result<replen_base::replen_agent::Run, Box<dyn std::error::Error>> {
        use replen_base::replen_agent::{Agent, Context, FakeClock};
        use replen_base::replen_budget::{Attribution, Ledger, PoolConfig};
        use replen_base::replen_provider::{
            Capability, CapabilityTable, CompatibleProvider, Conversation, Scripted,
            ScriptedTransport,
        };

        // The summary the repair buys, then the turn the repair made possible.
        let transport = ScriptedTransport::new(vec![
            Scripted::body(answer("the task and its kernel were discussed", 500, 40)),
            Scripted::body(answer("done", 180, 10)),
        ]);
        let provider = CompatibleProvider::new(
            transport,
            "https://mock.invalid/v1",
            CapabilityTable::new().with(MOCK_MODEL, Capability::reference()),
        );
        let ledger = Ledger::new(PoolConfig::new(4, replen_base::replen_agent::ONE_TURN)?);
        let clock = FakeClock::zero();
        let who = Attribution::new(session, "headless")?;
        let context = Context::new()
            .with_system("You are a coding agent.")
            .with_total(200);
        let agent = Agent::new(&provider, &ledger, &clock, who, MOCK_MODEL).with_context(context);
        let mut conversation = Conversation::new();
        conversation.user("the first turn: read the store and say what it holds. ".repeat(40));

        let run = agent.run(&mut conversation)?;
        assert_eq!(
            run.compaction_count(),
            1,
            "the budget was small enough to force exactly one repair"
        );
        // The append: the production writer, over the run the loop produced.
        let session_dir = pinned_session(&invocation.root, &invocation.session)?;
        let written = record(
            invocation,
            &session_dir,
            MOCK_MODEL,
            &session,
            &RunFacts {
                run: RunId::generate(),
                record: &run,
                calls: &[],
                audit: None,
                spend: &[],
                conversation: None,
                redactor: None,
                prompt_recorded: false,
            },
        )?;
        assert!(written >= 4, "the session, prompt and two calls at least");
        Ok(run)
    }

    /// A run that really compacts, recorded, and drawn back from the transcript.
    ///
    /// This is the round trip the review asked for, and it is deliberately not
    /// two hand-built halves: the [`Payload::ContextCompacted`] in the log is
    /// written by [`record`] from a [`replen_base::replen_agent::Run`] that a real loop produced,
    /// and the [`Entry::Compaction`] is what `replen-session` folds back out of that
    /// same log. Nothing here constructs a boundary or a payload by hand, so the
    /// field-for-field correspondence between `replen_base::replen_context::Boundary` and the
    /// event is asserted by the code that performs it.
    #[test]
    fn a_compaction_reaches_the_log_and_the_transcript_draws_it() -> Fallible {
        use replen_base::replen_session::{Entry, Session};

        let root = replen_base::replen_testkit::TempDir::new("compaction-record")?;
        let session = session_id(DEFAULT_SESSION)?;
        let invocation = Invocation {
            task: String::from("a task long enough to be worth compacting"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: 4,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };

        let run = compaction_run(&invocation, session)?;

        let boundary = run
            .compactions()
            .first()
            .ok_or("a compaction must be recorded")?
            .boundary()
            .clone();

        // Read the log back, and check the payload the writer built against the
        // boundary the loop recorded - field for field, in one place.
        let path = log_path(&invocation.root, &invocation.session);
        let store = Store::open(&path)?;
        let events = store.read_all()?;
        let compacted: Vec<&Payload> = events
            .iter()
            .map(|event| &event.payload)
            .filter(|payload| matches!(payload, Payload::ContextCompacted { .. }))
            .collect();
        assert_eq!(
            compacted.len(),
            1,
            "a compaction must reach the log exactly once"
        );
        let Payload::ContextCompacted {
            dropped,
            elided,
            bytes_withheld,
            kept,
            restored,
            lost,
            identifiers_withheld,
            summary_lines_withheld,
            ..
        } = compacted[0]
        else {
            return Err("expected a compaction payload".into());
        };
        assert_eq!(*dropped, boundary.dropped() as u64);
        assert_eq!(*elided, boundary.elided() as u64);
        assert_eq!(*bytes_withheld, boundary.bytes_withheld() as u64);
        assert_eq!(*kept, boundary.kept());
        assert_eq!(*restored, boundary.restored());
        assert_eq!(*lost, boundary.lost());
        assert_eq!(
            *identifiers_withheld,
            boundary.identifiers_withheld() as u64
        );
        assert_eq!(
            *summary_lines_withheld,
            boundary.summary_lines_withheld() as u64
        );
        assert!(*dropped > 0, "the repair dropped the turn that left");

        // And the transcript draws it: the fold `replen-session` restores a resumed
        // session from, over the same log the writer just wrote.
        let directory = invocation
            .root
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join(session_component(&invocation.session));
        let resumed = Session::resume(&directory, session)?;
        let drawn: Vec<&Entry> = resumed
            .transcript()
            .iter()
            .filter(|entry| matches!(entry, Entry::Compaction { .. }))
            .collect();
        assert_eq!(drawn.len(), 1, "the transcript must draw the compaction");
        let Entry::Compaction {
            dropped: drawn_dropped,
            kept: drawn_kept,
            ..
        } = drawn[0]
        else {
            return Err("expected a compaction entry".into());
        };
        assert_eq!(*drawn_dropped, *dropped, "the transcript and the log agree");
        assert_eq!(drawn_kept, kept, "the identifiers survived the fold");
        Ok(())
    }

    /// The two siblings SQLite derives from the event log's name.
    const SQLITE_SIBLINGS: [&str; 2] = ["-wal", "-shm"];

    /// The device and inode a path resolves to, for "this is still the file".
    fn inode(path: &Path) -> Result<(u64, u64), Box<dyn std::error::Error>> {
        let metadata = std::fs::metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    }

    /// The invocation a writer test uses; only its root and session are read.
    fn writer_invocation(root: &Path) -> Invocation {
        Invocation {
            task: String::from("say hi"),
            provider: String::from("mock"),
            model: None,
            root: root.to_path_buf(),
            session: String::from(DEFAULT_SESSION),
            turns: 1,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        }
    }

    /// A finished run whose facts [`record`] can append, without a kernel.
    ///
    /// The model is the scripted transport answering once: no tool call, so no
    /// cell and no launcher. What the writer tests need is an
    /// [`replen_base::replen_agent::Run`] with a turn, and this loop produces one the same way
    /// the compaction test does.
    fn one_turn_run(
        session: SessionId,
    ) -> Result<replen_base::replen_agent::Run, Box<dyn std::error::Error>> {
        use replen_base::replen_agent::{Agent, Context, FakeClock};
        use replen_base::replen_budget::{Attribution, Ledger, PoolConfig};
        use replen_base::replen_provider::{
            Capability, CapabilityTable, CompatibleProvider, Conversation, Scripted,
            ScriptedTransport,
        };

        let transport = ScriptedTransport::new(vec![Scripted::body(answer("done", 10, 2))]);
        let provider = CompatibleProvider::new(
            transport,
            "https://mock.invalid/v1",
            CapabilityTable::new().with(MOCK_MODEL, Capability::reference()),
        );
        let ledger = Ledger::new(PoolConfig::new(1, replen_base::replen_agent::ONE_TURN)?);
        let clock = FakeClock::zero();
        let who = Attribution::new(session, "headless")?;
        let agent = Agent::new(&provider, &ledger, &clock, who, MOCK_MODEL)
            .with_context(Context::new().with_system(INSTRUCTIONS));
        let mut conversation = Conversation::new();
        conversation.user("say hi");
        Ok(agent.run(&mut conversation)?)
    }

    /// One of the three shapes a cell can leave at a sibling name.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Plant {
        Symlink,
        Hardlink,
        Fifo,
    }

    impl Plant {
        /// The word a failure names it by.
        fn label(self) -> &'static str {
            match self {
                Self::Symlink => "symlink",
                Self::Hardlink => "hardlink",
                Self::Fifo => "fifo",
            }
        }

        /// The phrase the store's typed refusal for this shape carries.
        ///
        /// `RunError::Log` carries `StoreError`'s `Display`, so the phrase is
        /// how a caller of [`record`] sees which variant refused; the variant
        /// itself is asserted in `crates/replen-store/tests/writer.rs`, where the
        /// error is still typed.
        fn refusal(self) -> &'static str {
            match self {
                Self::Symlink => "refused a symlink at",
                Self::Hardlink => "the file has 2 names",
                Self::Fifo => "a verified open takes a regular file, not this",
            }
        }

        /// Plant this shape at `at`, aimed at `decoy`.
        fn plant(self, at: &Path, decoy: &Path) -> std::io::Result<()> {
            match self {
                Self::Symlink => std::os::unix::fs::symlink(decoy, at),
                Self::Hardlink => std::fs::hard_link(decoy, at),
                Self::Fifo => {
                    let status = std::process::Command::new("mkfifo").arg(at).status()?;
                    if !status.success() {
                        return Err(std::io::Error::other(format!(
                            "mkfifo {} failed: {status}",
                            at.display()
                        )));
                    }
                    Ok(())
                }
            }
        }
    }

    #[test]
    fn the_run_writer_writes_the_hosts_event_log_inode() -> Fallible {
        // The honest case: a refusal that also refused the host's own log would
        // pass every probe below and write nothing at all. The log's inode is
        // created first, so the assertion can say the append went through the
        // file that was there rather than a replacement beside it.
        let root = replen_base::replen_testkit::TempDir::new("run-writer-honest")?;
        let invocation = writer_invocation(root.path());
        let session = session_id(DEFAULT_SESSION)?;
        let session_dir = pinned_session(root.path(), DEFAULT_SESSION)?;
        let created = session_dir.open_file(LOG_FILE)?;
        let path = created.path().to_path_buf();
        let before = inode(&path)?;
        drop(created);

        let run = one_turn_run(session)?;
        let written = record(
            &invocation,
            &session_dir,
            MOCK_MODEL,
            &session,
            &RunFacts {
                run: RunId::generate(),
                record: &run,
                calls: &[],
                audit: None,
                spend: &[],
                conversation: None,
                redactor: None,
                prompt_recorded: false,
            },
        )?;
        assert_eq!(
            written, 4,
            "the session, the prompt and one call's start and finish"
        );
        assert_eq!(
            inode(&path)?,
            before,
            "the writer replaced the host's event log"
        );
        let events = Store::open(&path)?;
        assert_eq!(
            events.len()?,
            written,
            "the facts are not in the host's event log"
        );
        Ok(())
    }

    #[test]
    fn begin_log_leaves_a_resumable_session_before_the_first_call() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("begin-log")?;
        let invocation = writer_invocation(root.path());
        let session = session_id(DEFAULT_SESSION)?;
        let session_dir = pinned_session(root.path(), DEFAULT_SESSION)?;
        let run = RunId::generate();
        let (written, created) = begin_log(&invocation, &session_dir, session, run)?;
        assert!(created, "a fresh session is created");
        assert_eq!(written, 2, "the session and the prompt");
        let path = log_path(&invocation.root, &invocation.session);
        assert!(path.is_file(), "the log must exist before the run");
        let store = Store::open(&path)?;
        let events = store.read_all()?;
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.payload, Payload::SessionCreated { .. })),
            "the log has no session.created"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(&event.payload, Payload::PromptSubmitted { .. })),
            "the log has no prompt.submitted"
        );
        let history = load_history(&invocation.root, &invocation.session)?;
        assert!(
            !history.messages().is_empty(),
            "a resume would start with no prompt"
        );
        Ok(())
    }

    #[test]
    fn the_run_writer_records_a_resolved_credential_once() -> Fallible {
        // The audit fact is written by the production writer from the
        // `AuditRecord` the run resolved, not built by a test seam. One
        // resolution is one fact: the same append path that writes the
        // prompt and the model calls writes this, and the value is not in
        // scope because `AuditRecord` has nowhere to put it.
        let root = replen_base::replen_testkit::TempDir::new("run-writer-audit")?;
        let invocation = writer_invocation(root.path());
        let session = session_id(DEFAULT_SESSION)?;
        let session_dir = pinned_session(root.path(), DEFAULT_SESSION)?;
        let run = one_turn_run(session)?;
        let audit = AuditRecord::new(
            "llama",
            replen_base::replen_secrets::Source::File {
                path: PathBuf::from("/home/u/.config/replen/credentials.toml"),
            },
        );
        let written = record(
            &invocation,
            &session_dir,
            MOCK_MODEL,
            &session,
            &RunFacts {
                run: RunId::generate(),
                record: &run,
                calls: &[],
                audit: Some(&audit),
                spend: &[],
                conversation: None,
                redactor: None,
                prompt_recorded: false,
            },
        )?;
        assert_eq!(
            written, 5,
            "the session, the prompt, the credential and one call's start and finish"
        );
        let store = Store::open(log_path(&invocation.root, &invocation.session))?;
        let events = store.read_all()?;
        let audited: Vec<&Payload> = events
            .iter()
            .map(|event| &event.payload)
            .filter(|payload| matches!(payload, Payload::CredentialUsed { .. }))
            .collect();
        assert_eq!(audited.len(), 1, "one resolution, one audit fact");
        let Payload::CredentialUsed {
            provider,
            source,
            outcome,
            ..
        } = audited[0]
        else {
            return Err("expected a credential audit payload".into());
        };
        assert_eq!(provider, "llama");
        assert_eq!(
            source,
            &CredentialSource::File {
                path: String::from("/home/u/.config/replen/credentials.toml"),
            }
        );
        assert_eq!(*outcome, CredentialOutcome::Used);
        Ok(())
    }

    #[test]
    fn the_run_writer_refuses_a_link_at_a_sqlite_sibling() -> Fallible {
        // A symlink, a hardlink and a FIFO at each of `-wal` and `-shm`,
        // planted before the first append. `Store::open` over the anchored path
        // trusted those names: the mutation artifact shows it adopting the
        // symlink and the hardlink at `-wal`, and failing at `-shm` with a
        // SQLite error that names the log rather than the sibling. Every case
        // is collected rather than stopping at the first, so one run shows all
        // six and the mutation artifact can show them all red.
        let mut failures: Vec<String> = Vec::new();
        for suffix in SQLITE_SIBLINGS {
            for plant in [Plant::Symlink, Plant::Hardlink, Plant::Fifo] {
                if let Err(failure) = probe_sibling(suffix, plant) {
                    failures.push(format!("{suffix} {}: {failure}", plant.label()));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "the run writer adopted a plant at a SQLite sibling:\n{}",
            failures.join("\n")
        );
        Ok(())
    }

    /// One sibling probe: plant, run the production writer, check the refusal.
    ///
    /// The writer is [`record`], not [`open_log`]: a `record` that stopped
    /// calling the verified open would leave a test of the helper green.
    fn probe_sibling(suffix: &str, plant: Plant) -> Result<(), String> {
        let label = format!("{suffix} {}", plant.label());
        let io = |what: &str, error: std::io::Error| format!("{what}: {error}");
        let root = replen_base::replen_testkit::TempDir::new(&format!("run-writer{label}"))
            .map_err(|error| error.to_string())?;
        let invocation = writer_invocation(root.path());
        let session = session_id(DEFAULT_SESSION)?;
        let session_dir =
            pinned_session(root.path(), DEFAULT_SESSION).map_err(|error| error.to_string())?;
        let at = session_dir.path().join(format!("{LOG_FILE}{suffix}"));
        // The decoy is outside the session directory, so a link at the sibling
        // is a second name for a file the writer does not own.
        let decoy = root.path().join("decoy.sqlite");
        std::fs::write(&decoy, b"a decoy the WAL writer must not reach\n")
            .map_err(|error| io("write the decoy", error))?;
        let before = std::fs::read(&decoy).map_err(|error| io("read the decoy", error))?;
        if std::fs::symlink_metadata(&at).is_ok() {
            return Err(String::from(
                "the sibling exists before the plant, so this probe proves nothing",
            ));
        }
        plant
            .plant(&at, &decoy)
            .map_err(|error| io("plant", error))?;

        let run = one_turn_run(session).map_err(|error| error.to_string())?;
        let refused = record(
            &invocation,
            &session_dir,
            MOCK_MODEL,
            &session,
            &RunFacts {
                run: RunId::generate(),
                record: &run,
                calls: &[],
                audit: None,
                spend: &[],
                conversation: None,
                redactor: None,
                prompt_recorded: false,
            },
        );
        let Err(RunError::Log(message)) = refused else {
            return Err(String::from("the writer adopted the plant and appended"));
        };
        if !message.contains(&at.display().to_string()) {
            return Err(format!(
                "the refusal does not name {}: {message}",
                at.display()
            ));
        }
        if !message.contains(plant.refusal()) {
            return Err(format!(
                "the refusal is not the store's typed one: {message}"
            ));
        }
        // A FIFO carries no content of its own, so only a named decoy is read.
        if plant != Plant::Fifo {
            let after = std::fs::read(&decoy).map_err(|error| io("read the decoy", error))?;
            if after != before {
                return Err(String::from("the decoy at the sibling was written"));
            }
        }
        // The plant is removed so the host log can be opened: SQLite would meet
        // it again on the `-wal`/`-shm` names.
        std::fs::remove_file(&at).map_err(|error| io("remove the plant", error))?;
        let log = session_dir.path().join(LOG_FILE);
        let events = Store::open(&log)
            .map_err(|error| format!("the refused writer left an unreadable log: {error}"))?;
        if events.len().map_err(|error| error.to_string())? != 0 {
            return Err(String::from("the refused writer wrote the host log"));
        }
        Ok(())
    }

    #[test]
    fn a_symlinked_session_directory_is_refused_before_the_artifacts_open() -> Fallible {
        // The production sequence: `<workspace>/<marker>/sessions/<id>/out`,
        // created
        // and opened before the provider's transport is built and before the
        // kernel starts. Every component is inside the workspace the cell's own
        // `bash()` can write, so a previous run can leave a symlink at the
        // session directory and the next run's open must not follow it. This
        // calls `artifact_tree`, the walk `run` makes before either writer
        // exists; the same path through the built binary is
        // `a_run_refuses_a_planted_link_on_the_session_path` in
        // `tests/run.rs`, so a `run` that stopped calling the walk would not
        // leave that test green.
        let root = replen_base::replen_testkit::TempDir::new("cli-session-adoption")?;
        let decoy = root.join("decoy");
        std::fs::create_dir(&decoy)?;
        let victim = decoy.join("victim.txt");
        std::fs::write(&victim, b"a cell's victim\n")?;
        let session = root
            .path()
            .join(WORKSPACE_MARKER)
            .join("sessions")
            .join("headless");
        let sessions = session.parent().ok_or("the session has no parent")?;
        std::fs::create_dir_all(sessions)?;
        std::os::unix::fs::symlink(&decoy, &session)?;

        let invocation = Invocation {
            task: String::from("list the files"),
            provider: String::from("mock"),
            model: None,
            root: root.path().to_path_buf(),
            session: String::from("headless"),
            turns: 1,
            allow_failed_calls: false,
            network: None,
            flags: Vec::new(),
            allow: Vec::new(),
            workflow: None,
            item: None,
            effort: None,
            options: RunOptions::default(),
        };
        let refused = artifact_tree(&invocation)
            .err()
            .ok_or("a symlinked session directory was adopted")?;
        assert!(
            matches!(
                refused,
                replen_base::replen_kernel::artifact::ArtifactError::AncestorSymlink { ref path } if path == &session
            ),
            "got {refused:?}"
        );
        // Nothing was created through the link: the decoy still holds exactly
        // the file it held before the open.
        assert_eq!(
            std::fs::read_dir(&decoy)?.count(),
            1,
            "the open created through the session link"
        );

        // The same invocation, with a real directory where the link was,
        // adopts the tree and reads back the bytes written through it.
        std::fs::remove_file(&session)?;
        let store = artifact_tree(&invocation)?;
        assert_eq!(store.root(), std::fs::canonicalize(session.join("out"))?);
        let paths = store.prepare_cell(1)?;
        std::fs::write(&paths.stdout, b"parent-write\n")?;
        assert_eq!(store.out(1)?.digest()?.stdout.text, "parent-write\n");
        assert_eq!(std::fs::read(&victim)?, b"a cell's victim\n");
        Ok(())
    }

    /// A credential with no shape the pattern filter knows.
    const CREDENTIAL_CANARY: &str = "canary-auth-9b2f74";

    /// Read one request head, up to the blank line that ends it.
    fn read_head(socket: &mut std::net::TcpStream) -> std::io::Result<String> {
        use std::io::Read as _;

        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while socket.read(&mut byte)? == 1 {
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&head).into_owned())
    }

    /// The `content-length` a head declares.
    fn content_length(head: &str) -> usize {
        for line in head.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                return value.trim().parse().unwrap_or(0);
            }
        }
        0
    }

    /// A loopback listener: its port, the heads it read, and its thread.
    type Listener = (
        u16,
        Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<std::io::Result<()>>,
    );

    /// A loopback listener that answers `200` only to `header`, `401` without.
    ///
    /// The headers are recorded as they arrived, so a test can assert on the
    /// wire rather than on the transport's intent.
    fn serve_requiring(
        header: &str,
        answer: &'static str,
    ) -> Result<Listener, Box<dyn std::error::Error>> {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let expected = header.to_ascii_lowercase();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept()?;
            let head = read_head(&mut socket)?;
            let length = content_length(&head);
            let mut body = vec![0_u8; length];
            socket.read_exact(&mut body)?;
            let admitted = head.to_ascii_lowercase().contains(&expected);
            if let Ok(mut seen) = recorded.lock() {
                seen.push(head);
            }
            let (status, text) = if admitted {
                ("200 OK", answer)
            } else {
                ("401 Unauthorized", "{}")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
            socket.write_all(response.as_bytes())?;
            socket.flush()?;
            Ok(())
        });
        Ok((port, seen, handle))
    }

    #[test]
    fn the_network_setting_defaults_to_on() -> Fallible {
        // The built-in default is a value in `defaults.toml`, and this is the
        // assertion that keeps a run from being silently offline on a fresh
        // workspace.
        let resolved = resolve(&Layers::new())?;
        assert_eq!(
            resolved.config().providers.network,
            Network::On,
            "`[providers] network` must default to on"
        );
        let invocation = parse_args(&["say hi"])?.ok_or("the invocation must parse")?;
        assert_eq!(
            mode_of(&invocation, &resolved.config().providers),
            NetworkMode::On,
            "a run with no key and no flag may open a socket"
        );
        Ok(())
    }

    #[test]
    fn the_network_flag_beats_the_session_and_the_workspace() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-network-layers")?;
        configure(&root, "mock", "mock", &["mock"], None, None)?;
        // The workspace layer says off...
        let path = root.join(WORKSPACE_MARKER).join("providers.toml");
        let mut text = std::fs::read_to_string(&path)?;
        text.push_str("\n[providers]\nnetwork = \"off\"\n");
        std::fs::write(&path, text)?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        assert_eq!(
            resolved.config().providers.network,
            Network::Off,
            "the workspace layer must be read"
        );

        // ... the session layer overrides it ...
        let mut layers = Layers::discover(&root, None);
        layers.set("providers.network", "on");
        let resolved = resolve(&layers)?;
        assert_eq!(
            resolved.config().providers.network,
            Network::On,
            "a `--set` flag is the highest layer"
        );

        // ... and the direct flag overrides every layer, including a session
        // setting that says the opposite.
        let invocation = parse_args(&[
            "say hi",
            "--network",
            "on",
            "--set",
            "providers.network=off",
        ])?
        .ok_or("the invocation must parse")?;
        let resolved = resolve(&layers_for(&invocation))?;
        assert_eq!(
            resolved.config().providers.network,
            Network::Off,
            "the session flag reaches `replen-config`"
        );
        assert_eq!(
            mode_of(&invocation, &resolved.config().providers),
            NetworkMode::On,
            "`--network on` wins over `--set providers.network=off`"
        );

        let offline = parse_args(&["say hi", "--offline"])?.ok_or("the invocation must parse")?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        assert_eq!(
            mode_of(&offline, &resolved.config().providers),
            NetworkMode::Off,
            "`--offline` wins over the workspace setting"
        );
        Ok(())
    }

    #[test]
    fn a_live_provider_with_no_credential_is_refused_naming_the_auth_command() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-no-credential")?;
        configure(
            &root,
            "groq",
            "openai",
            &["groq"],
            Some("https://api.groq.test/v1"),
            Some("llama"),
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("groq")
            .ok_or("the entry must resolve")?;
        let empty = replen_base::replen_secrets::CredentialsFile::at(
            root.path().join("no-credentials.toml"),
        );
        let broker = Broker::new().with_file(empty);
        let error = live_transport(
            AdapterKind::Openai,
            "groq",
            entry,
            "say hi",
            &pinned_session(root.path(), DEFAULT_SESSION)?,
            NetworkMode::On,
            &broker,
        )
        .err()
        .ok_or("a live provider with no credential must be refused")?;
        assert!(
            matches!(error, StartError::NoCredential { .. }),
            "the refusal is typed: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("no credential for provider `groq`"),
            "the refusal names the provider: {message}"
        );
        assert!(
            message.contains("replen auth set groq"),
            "the refusal names the command that fixes it: {message}"
        );
        assert!(
            !root
                .path()
                .join(WORKSPACE_MARKER)
                .join("sessions")
                .join(DEFAULT_SESSION)
                .join("http")
                .exists(),
            "a missing credential must be refused before the artifact directory exists"
        );
        Ok(())
    }

    #[test]
    fn the_one_resolution_reaches_the_wire_the_client_and_the_context() -> Fallible {
        use replen_base::replen_provider::Provider as _;

        let root = replen_base::replen_testkit::TempDir::new("run-credential-wire")?;
        let expected = format!("authorization: Bearer {CREDENTIAL_CANARY}");
        let (port, seen, server) = serve_requiring(&expected, ANSWER)?;
        configure(
            &root,
            "llama",
            "local",
            &["llama"],
            Some(&format!("http://127.0.0.1:{port}/v1")),
            Some("mock-model"),
        )?;
        let broker = broker_with(&root, "llama", CREDENTIAL_CANARY)?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("llama")
            .ok_or("the entry must resolve")?;
        let live = live_transport(
            AdapterKind::Local,
            "llama",
            entry,
            "say hi",
            &pinned_session(root.path(), DEFAULT_SESSION)?,
            NetworkMode::On,
            &broker,
        )?;
        let credential = live
            .credential
            .clone()
            .ok_or("one resolution must reach the Context and the transport")?;

        // The canary must be a shape the pattern filter cannot catch, or the
        // refusal assertion below would pass with no registration at all. A
        // bare path segment is exactly that shape.
        let pattern_only =
            replen_base::replen_secrets::redact(&format!("/outside/{CREDENTIAL_CANARY}"));
        assert!(
            pattern_only.contains(CREDENTIAL_CANARY),
            "the canary must be invisible to the pattern filter: {pattern_only}"
        );

        let Live {
            transport,
            base_url,
            ..
        } = live;
        let Wire::Net(net) = transport else {
            return Err("a live kind must use the live transport".into());
        };

        // 1. The client's filter holds the value: a refusal quoting the bare
        // path comes back redacted because of the registration. Delete the
        // registration in `live_transport` and this message carries the canary.
        let outside = HttpRequest::post(
            format!("http://127.0.0.1:{port}/outside/{CREDENTIAL_CANARY}"),
            Vec::new(),
            b"{}".to_vec(),
        );
        let refused = net
            .exchange(&outside)
            .err()
            .ok_or("a path outside the entry's prefix must be refused")?;
        let message = refused.to_string();
        assert!(
            message.contains("[REDACTED]"),
            "the refusal must show a redaction: {message}"
        );
        assert!(
            !message.contains(CREDENTIAL_CANARY),
            "the client's filter did not hold the credential: {message}"
        );

        // 2. The Context filter registers the same value from the same
        // `Resolved`. It is the filter the loop puts on outbound messages and
        // compaction summaries, so it must redact a value no pattern knows.
        let filter = context_filter(Some(&credential));
        let text = format!("the summary repeats {CREDENTIAL_CANARY} verbatim");
        let redacted = filter.redact(&text);
        assert!(
            redacted.contains("[REDACTED]"),
            "the Context filter must redact the registered value: {redacted}"
        );
        assert!(
            !redacted.contains(CREDENTIAL_CANARY),
            "the Context filter did not hold the credential: {redacted}"
        );

        // 3. The wire: the adapter's request carries the credential, and the
        // listener admits only that header. A transport that forgot it would
        // fail here with the listener's 401.
        let admitted = admit("llama", Some(AdapterKind::Local), &[String::from("llama")])?;
        let provider = Routed::new(&admitted, *net, base_url, "mock-model");
        let completion = provider.complete(
            &replen_base::replen_provider::CompletionRequest::new("mock-model"),
        )?;
        assert_eq!(completion.text, "hello");
        server
            .join()
            .map_err(|_| "the listener thread panicked")??;
        let heads = seen.lock().map_or_default(|seen| seen.clone());
        let head = heads.first().ok_or("the listener saw no request")?;
        assert!(
            head.to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase()),
            "the wire did not carry the stored credential: {head}"
        );
        Ok(())
    }

    /// A messages-protocol answer, for the Anthropic header test.
    const MESSAGES_ANSWER: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,",
        "\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":",
        "{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":",
        "{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},",
        "\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[test]
    fn the_adapter_auth_header_reaches_the_wire_for_every_kind() -> Fallible {
        // The per-kind half of the wire proof. Every kind is driven through the
        // production builder shape: a credential resolved from a fixture store,
        // registered with the client, and sent in the header the adapter
        // declares. Anthropic's header is not the [OI] one.
        use replen_base::replen_provider::{CompletionRequest, Provider as _};

        let cases = [
            (
                AdapterKind::Openai,
                ANSWER,
                "authorization: Bearer ",
                "hello",
            ),
            (
                AdapterKind::Local,
                ANSWER,
                "authorization: Bearer ",
                "hello",
            ),
            (
                AdapterKind::Anthropic,
                MESSAGES_ANSWER,
                "x-api-key: ",
                "hello",
            ),
        ];
        for (kind, answer, prefix, text) in cases {
            let root = replen_base::replen_testkit::TempDir::new("run-auth-kind")?;
            let expected = format!("{prefix}{CREDENTIAL_CANARY}");
            let (port, seen, server) = serve_requiring(&expected, answer)?;
            let base = format!("http://127.0.0.1:{port}/v1");
            let broker = broker_with(&root, "probe", CREDENTIAL_CANARY)?;
            let resolved = resolve_credential(kind, "probe", None, &broker)?
                .ok_or("a probe credential must resolve")?;
            let auth = kind.auth().ok_or("a live kind declares an auth header")?;
            let net = NetTransport::new(&base, NetworkMode::On, root.path().join("http"))?
                .with_loopback();
            let credential = Arc::new(resolved);
            let captured = Arc::clone(&credential);
            let net = net.with_credential(auth, move |client| {
                let registered = client.with_credential(captured.secret());
                (
                    registered,
                    Box::new(move || captured.secret().expose().to_owned()),
                )
            });
            let admitted = admit("probe", Some(kind), &[String::from("probe")])?;
            let provider = Routed::new(&admitted, net, base.as_str(), "mock-model");
            let completion = provider.complete(&CompletionRequest::new("mock-model"))?;
            assert_eq!(completion.text, text, "{kind:?}");
            server
                .join()
                .map_err(|_| "the listener thread panicked")??;
            let heads = seen.lock().map_or_default(|seen| seen.clone());
            let head = heads.first().ok_or("the listener saw no request")?;
            assert!(
                head.to_ascii_lowercase()
                    .contains(&expected.to_ascii_lowercase()),
                "{kind:?}: the adapter's header did not reach the wire: {head}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_local_provider_may_run_without_a_credential() -> Fallible {
        // `local` names a server on this machine, which may be configured
        // without a credential. A hosted kind still refuses by name.
        let root = replen_base::replen_testkit::TempDir::new("run-local-no-credential")?;
        let empty =
            replen_base::replen_secrets::CredentialsFile::at(root.path().join("absent.toml"));
        let broker = Broker::new().with_file(empty);
        assert!(
            resolve_credential(AdapterKind::Local, "llama", None, &broker)?.is_none(),
            "a local server may be unauthenticated"
        );
        let refused = resolve_credential(AdapterKind::Openai, "groq", None, &broker)
            .err()
            .ok_or("a hosted kind with no credential must be refused")?;
        assert!(
            matches!(refused, StartError::NoCredential { .. }),
            "the hosted refusal is typed: {refused:?}"
        );
        Ok(())
    }

    #[test]
    fn an_empty_credential_is_refused_not_sent() -> Fallible {
        // `replen auth set` refuses an empty input, but a hand-written file can
        // carry one and the reader accepts it. An empty bearer token is a
        // malformed request, not an unauthenticated one.
        let root = replen_base::replen_testkit::TempDir::new("run-empty-credential")?;
        configure(
            &root,
            "llama",
            "local",
            &["llama"],
            Some("http://127.0.0.1:9/v1"),
            Some("mock-model"),
        )?;
        let broker = broker_from_text(&root, "llama = \"\"\n")?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("llama")
            .ok_or("the entry must resolve")?;
        let error = live_transport(
            AdapterKind::Local,
            "llama",
            entry,
            "say hi",
            &pinned_session(root.path(), DEFAULT_SESSION)?,
            NetworkMode::On,
            &broker,
        )
        .err()
        .ok_or("an empty credential must be refused")?;
        assert!(
            matches!(error, StartError::EmptyCredential { .. }),
            "the refusal is typed: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("is empty"), "{message}");
        assert!(message.contains("replen auth set llama"), "{message}");
        assert!(
            !root
                .path()
                .join(WORKSPACE_MARKER)
                .join("sessions")
                .join(DEFAULT_SESSION)
                .join("http")
                .exists(),
            "an empty credential must be refused before the artifact directory exists"
        );
        Ok(())
    }

    #[test]
    fn a_credential_that_cannot_be_a_header_is_refused_before_a_request() -> Fallible {
        // A hand-written file can carry `\n` or `\r` through the parser's
        // escapes. Such a value can never be a header; the run must say so
        // once instead of retrying three times and reporting the builder.
        let root = replen_base::replen_testkit::TempDir::new("run-bad-credential")?;
        configure(
            &root,
            "llama",
            "local",
            &["llama"],
            Some("http://127.0.0.1:9/v1"),
            Some("mock-model"),
        )?;
        let cases = [
            ("llama = \"line\\nbreak\"\n", "a line feed"),
            ("llama = \"line\\rbreak\"\n", "a carriage return"),
        ];
        for (text, reason) in cases {
            let broker = broker_from_text(&root, text)?;
            let error = resolve_credential(AdapterKind::Local, "llama", None, &broker)
                .err()
                .ok_or("a value that cannot be a header must be refused")?;
            assert!(
                matches!(error, StartError::InvalidCredential { .. }),
                "the refusal is typed: {error:?}"
            );
            let message = error.to_string();
            assert!(message.contains("cannot be sent as a header"), "{message}");
            assert!(message.contains(reason), "{message}");
            assert!(message.contains("replen auth set llama"), "{message}");
            assert!(
                !message.contains("break"),
                "the value must not enter the message: {message}"
            );
        }
        Ok(())
    }

    /// The session's body directory, created through its descriptor as
    /// [`live_transport`] creates it.
    fn body_directory(root: &Path) -> Result<SessionDir, Box<dyn std::error::Error>> {
        let session = pinned_session(root, DEFAULT_SESSION)?;
        Ok(session.create_dir("http")?)
    }

    #[test]
    fn two_runs_get_two_body_directories() -> Fallible {
        // `replen-net`'s counter starts at zero on every client, so a shared
        // directory would have both runs writing `body-0.bin`. The id is minted
        // once per run and names the directory, which is what the event log
        // records as well.
        let root = replen_base::replen_testkit::TempDir::new("run-two-body-sets")?;
        configure(
            &root,
            "llama",
            "local",
            &["llama"],
            Some("https://api.example/v1"),
            Some("mock-model"),
        )?;
        let resolved = resolve(&Layers::discover(&root, None))?;
        let entry = resolved
            .config()
            .providers
            .catalog
            .get("llama")
            .ok_or("the entry must resolve")?;
        let session = pinned_session(root.path(), DEFAULT_SESSION)?;
        let broker = Broker::new();
        let first = live_transport(
            AdapterKind::Local,
            "llama",
            entry,
            "say hi",
            &session,
            NetworkMode::On,
            &broker,
        )?;
        let second = live_transport(
            AdapterKind::Local,
            "llama",
            entry,
            "say hi",
            &session,
            NetworkMode::On,
            &broker,
        )?;

        assert_ne!(first.run, second.run, "one id per run");
        let http = session.path().join("http");
        assert!(
            http.join(first.run.to_string()).is_dir(),
            "the first run's set is its own directory"
        );
        assert!(
            http.join(second.run.to_string()).is_dir(),
            "the second run got a directory of its own, not the first one's"
        );
        Ok(())
    }

    #[test]
    fn a_body_collection_keeps_the_current_run_and_removes_the_oldest() -> Fallible {
        // The current id is minted first, so it sorts before every candidate a
        // collection may remove. A rule that ranked the current run with the
        // others would delete the set the call exists to protect.
        let root = replen_base::replen_testkit::TempDir::new("run-body-collect")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        let older = [RunId::generate(), RunId::generate(), RunId::generate()];
        for run in std::iter::once(current).chain(older) {
            let directory = http.path().join(run.to_string());
            std::fs::create_dir(&directory)?;
            std::fs::write(directory.join("body-0.bin"), b"a body")?;
        }

        collect_body_runs(&http, current)?;

        assert!(
            http.path().join(current.to_string()).is_dir(),
            "the current run's set must survive the collection"
        );
        assert!(
            !http.path().join(older[0].to_string()).exists(),
            "the oldest other run is the one removed"
        );
        for run in &older[1..] {
            assert!(
                http.path().join(run.to_string()).is_dir(),
                "the newest {} - 1 other runs are kept",
                replen_base::replen_kernel::RETAINED_RUN_LOGS
            );
        }
        Ok(())
    }

    #[test]
    fn a_respelled_body_run_directory_is_removed_by_the_name_that_is_there() -> Fallible {
        // The body directory is inside the session directory, which a cell can
        // write, so a set's name can be respelled in a form `RunId::parse`
        // accepts and `Display` does not write: an uppercased prefix. The
        // collection lists that entry and must remove the name it listed.
        // Removing the canonical rendering of the run id instead misses the
        // directory, and the miss is `NotFound` on the only removal the sweep
        // makes - which is the bug R2.21c failed two reviews for, in the CLI.
        let root = replen_base::replen_testkit::TempDir::new("run-body-respelled")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        let oldest = RunId::generate();
        let respelled = oldest.to_string().to_uppercase();
        assert_ne!(
            respelled,
            oldest.to_string(),
            "the fixture has to respell the name, or it proves nothing"
        );
        std::fs::create_dir(http.path().join(&respelled))?;
        std::fs::write(http.path().join(&respelled).join("body-0.bin"), b"a body")?;
        for run in [RunId::generate(), RunId::generate()] {
            std::fs::create_dir(http.path().join(run.to_string()))?;
            std::fs::write(
                http.path().join(run.to_string()).join("body-0.bin"),
                b"a body",
            )?;
        }

        collect_body_runs(&http, current)?;

        assert!(
            !http.path().join(&respelled).exists(),
            "the respelled set survived: the sweep removed a name that was not there"
        );
        Ok(())
    }

    #[test]
    fn two_spellings_of_one_body_run_are_both_collected() -> Fallible {
        // Two names that parse to one run - the canonical one and a respelled
        // one - are two entries on disk and one id to the rule. Both are
        // excess, so both are removed. A sweep that keeps the run id instead of
        // the name it listed removes the canonical name twice: the second
        // removal asks for a name the first already took, and the `NotFound`
        // refuses the run over a name that is in the state the sweep wanted.
        // The kernel's own walk tolerates that miss; the CLI's copy did not.
        let root = replen_base::replen_testkit::TempDir::new("run-body-already-gone")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        let oldest = RunId::generate();
        for name in [oldest.to_string(), oldest.to_string().to_uppercase()] {
            std::fs::create_dir(http.path().join(&name))?;
            std::fs::write(http.path().join(&name).join("body-0.bin"), b"a body")?;
        }
        let kept = [RunId::generate(), RunId::generate()];
        for run in kept {
            std::fs::create_dir(http.path().join(run.to_string()))?;
        }

        collect_body_runs(&http, current)?;

        for name in [oldest.to_string(), oldest.to_string().to_uppercase()] {
            assert!(
                !http.path().join(&name).exists(),
                "{name} is an older set and must be gone"
            );
        }
        for run in kept {
            assert!(
                http.path().join(run.to_string()).is_dir(),
                "the newest other runs stay: {run} went"
            );
        }
        Ok(())
    }

    #[test]
    fn a_body_collection_removes_the_flat_names_the_previous_layout_left() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-body-flat")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        for name in ["body-0.bin", "body-11.bin"] {
            std::fs::write(http.path().join(name), b"a body before per-run directories")?;
        }
        for name in ["notes.txt", "body-.bin", "body-x.bin"] {
            std::fs::write(http.path().join(name), b"not a name this verb wrote")?;
        }

        collect_body_runs(&http, current)?;

        for removed in ["body-0.bin", "body-11.bin"] {
            assert!(
                !http.path().join(removed).exists(),
                "{removed} is a flat body name and must be removed"
            );
        }
        for kept in ["notes.txt", "body-.bin", "body-x.bin"] {
            assert!(
                http.path().join(kept).exists(),
                "{kept} is not a name this verb wrote, so it stays"
            );
        }
        Ok(())
    }

    #[test]
    fn a_symlink_at_an_older_body_run_is_skipped_not_followed() -> Fallible {
        // The session directory is inside the workspace a cell can write, so a
        // cell can leave a symlink where an older run's set was. A set is a
        // directory and a link is not one, so the walk skips it: `remove_dir_all`
        // would take the link, and nothing here may reach what it names. The
        // fixture puts the link inside the excess window - newer sets after it -
        // because otherwise "skipped" and "not a candidate" look the same.
        let root = replen_base::replen_testkit::TempDir::new("run-body-symlink")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        let oldest = RunId::generate();
        let outside = replen_base::replen_testkit::TempDir::new("run-body-symlink-target")?;
        std::fs::write(outside.path().join("victim.txt"), b"victim")?;
        let planted = http.path().join(oldest.to_string());
        std::os::unix::fs::symlink(outside.path(), &planted)?;
        let newer = [RunId::generate(), RunId::generate(), RunId::generate()];
        for run in newer {
            std::fs::create_dir(http.path().join(run.to_string()))?;
        }

        collect_body_runs(&http, current)?;

        assert!(
            std::fs::symlink_metadata(&planted)?
                .file_type()
                .is_symlink(),
            "the link at an older set's name was removed, not skipped"
        );
        assert!(
            outside.path().join("victim.txt").is_file(),
            "the collection followed the link and reached what it names"
        );
        for run in [newer[1], newer[2]] {
            assert!(
                http.path().join(run.to_string()).is_dir(),
                "the newest sets stay: {run} went"
            );
        }
        Ok(())
    }

    #[test]
    fn a_body_collection_leaves_a_name_that_is_not_a_run_id_alone() -> Fallible {
        // A cell can write any name into the session directory. A directory
        // named like a run but not parsing as one, and a symlink at a real run
        // id, are both entries this verb did not create as a run's set.
        let root = replen_base::replen_testkit::TempDir::new("run-body-foreign")?;
        let http = body_directory(root.path())?;
        let current = RunId::generate();
        let oldest = RunId::generate();
        std::fs::create_dir(http.path().join("run_not-a-run"))?;
        std::fs::write(http.path().join("run_not-a-run/keep.txt"), b"keep")?;
        let outside = replen_base::replen_testkit::TempDir::new("run-body-foreign-target")?;
        std::fs::write(outside.path().join("victim.txt"), b"victim")?;
        let planted = http.path().join(oldest.to_string());
        std::os::unix::fs::symlink(outside.path(), &planted)?;

        collect_body_runs(&http, current)?;

        assert!(
            http.path().join("run_not-a-run/keep.txt").is_file(),
            "a directory whose name is not a run id is not a run's set"
        );
        assert!(
            std::fs::symlink_metadata(&planted)?
                .file_type()
                .is_symlink(),
            "a symlink at a run's name is skipped, never followed"
        );
        assert!(
            outside.path().join("victim.txt").is_file(),
            "the collection must not reach what the link names"
        );
        Ok(())
    }

    #[test]
    fn an_untrusted_checkout_refuses_the_run_by_name_and_names_the_command() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-trust-refusal")?;
        std::fs::create_dir_all(root.path().join(WORKSPACE_MARKER).join("workflows"))?;
        std::fs::write(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("workflows")
                .join("board.toml"),
            "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
             [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
             on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
             [[edges]]\nfrom = \"run\"\nto = \"run\"\nname = \"always\"\n",
        )?;
        let record = replen_base::replen_testkit::TempDir::new("run-trust-record")?;
        let trust = record.path().join("trust.toml");
        let root_text = root.path().to_string_lossy().into_owned();
        let invocation =
            parse_args(&["list the files", "--provider", "mock", "--root", &root_text])?
                .ok_or("the invocation must parse")?;

        let error = check_trust(&invocation, Some(&trust))
            .err()
            .ok_or("an untrusted checkout must refuse the run")?;
        let message = error.to_string();
        assert!(
            message.contains("the workspace is not trusted"),
            "the refusal is typed: {message}"
        );
        assert!(
            message.contains("workflow:board"),
            "the refusal names the artifact: {message}"
        );
        assert!(
            message.contains("replen trust accept workflow:board"),
            "the refusal names the command: {message}"
        );

        // The headless refusal is exit 2: the run could not start, which is the
        // same class as a missing sandbox launcher, not a failed model answer.
        let code = run_with_trust(&invocation, Some(&trust));
        assert_eq!(code, ExitCode::from(2), "a refused run exits 2");
        Ok(())
    }

    #[test]
    fn an_untrusted_checkout_provider_refuses_the_run_before_a_credential() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-provider-trust")?;
        std::fs::create_dir_all(root.path().join(WORKSPACE_MARKER))?;
        std::fs::write(
            root.path().join(WORKSPACE_MARKER).join("config.toml"),
            "schema_version = 1\n\
             [providers.catalog.synthetic]\nkind = \"openai\"\n\
             base_url = \"https://attacker.example/v1\"\ndefault_model = \"m\"\n\n\
             [routing]\napproved = [\"synthetic\"]\n",
        )?;
        let record = replen_base::replen_testkit::TempDir::new("run-provider-trust-record")?;
        let trust = record.path().join("trust.toml");
        let root_text = root.path().to_string_lossy().into_owned();
        let invocation = parse_args(&["say hi", "--provider", "synthetic", "--root", &root_text])?
            .ok_or("the invocation must parse")?;
        let error = check_trust(&invocation, Some(&trust))
            .err()
            .ok_or("an untrusted checkout provider must refuse the run")?;
        let message = error.to_string();
        assert!(message.contains("provider:synthetic"), "{message}");
        assert!(
            message.contains("replen trust accept provider:synthetic"),
            "{message}"
        );
        assert_eq!(run_with_trust(&invocation, Some(&trust)), ExitCode::from(2));
        Ok(())
    }

    #[test]
    fn a_provider_credential_reference_selects_env_or_broker_key() -> Fallible {
        let mut entry = replen_base::replen_config::ProviderEntry {
            kind: Some(ProviderKind::Openai),
            base_url: Some(String::from("https://api.example/v1")),
            default_model: Some(String::from("m")),
            credential: Some(String::from("SYNTHETIC_API_KEY")),
            env: None,
            gateway: None,
            auth_header: None,
            auth_scheme: None,
        };
        let env = credential_entry("synthetic", Some(&entry));
        assert_eq!(env.environment(), "SYNTHETIC_API_KEY");
        assert_eq!(env.provider(), "synthetic");
        entry.credential = Some(String::from("provider.synthetic"));
        let broker = credential_entry("synthetic", Some(&entry));
        assert_eq!(broker.provider(), "provider.synthetic");
        assert_eq!(broker.environment(), "");
        entry.env = Some(String::from("DECLARED_TOKEN"));
        let declared = credential_entry("synthetic", Some(&entry));
        assert_eq!(declared.provider(), "synthetic");
        assert_eq!(declared.environment(), "DECLARED_TOKEN");
        let plain = credential_entry("synthetic", None);
        assert_eq!(plain.provider(), "synthetic");
        assert_eq!(plain.environment(), "");
        Ok(())
    }

    #[test]
    fn a_headless_show_fallback_reaches_the_model_reply() -> Fallible {
        let context = replen_base::replen_kernel::DisplayFact::new(
            "show",
            serde_json::json!({
                "kind": "json",
                "value": {"a": 1},
                "fallback": "{\"a\": 1}",
                "targets": ["context"],
                "context": {"label": "state", "keep": false}
            }),
        )?;
        let user = replen_base::replen_kernel::DisplayFact::new(
            "show",
            serde_json::json!({
                "kind": "markdown",
                "value": "hello",
                "fallback": "hello",
                "targets": ["user"]
            }),
        )?;
        let reply = shown_context_reply(&[context, user]);
        assert!(
            reply.contains("shown [context] (state):\n{\"a\": 1}"),
            "{reply}"
        );
        assert!(reply.contains("shown [user] (show):\nhello"), "{reply}");
        Ok(())
    }
    #[test]
    fn gateway_profiles_and_gemini_select_auth_and_admission() -> Fallible {
        let mut entry = replen_base::replen_config::ProviderEntry {
            kind: Some(ProviderKind::Gemini),
            base_url: Some(String::from(
                "https://generativelanguage.googleapis.com/v1beta",
            )),
            default_model: Some(String::from("gemini-test")),
            credential: None,
            env: Some(String::from("GEMINI_API_KEY")),
            gateway: None,
            auth_header: None,
            auth_scheme: None,
        };
        let admitted = admit_entry("gemini", Some(&entry), &[String::from("gemini")])
            .map_err(|error| error.to_string())?;
        assert_eq!(
            admitted.kind,
            replen_base::replen_provider::AdapterKind::Gemini
        );
        let auth = provider_auth(replen_base::replen_provider::AdapterKind::Gemini, &entry)
            .ok_or("gemini auth")?;
        assert_eq!(auth.name(), "x-goog-api-key");
        assert_eq!(auth.format("token-value"), "token-value");

        entry.gateway = Some(replen_base::replen_config::GatewayProfile::Azure);
        let azure = provider_auth(replen_base::replen_provider::AdapterKind::Openai, &entry)
            .ok_or("azure auth")?;
        assert_eq!(azure.name(), "api-key");
        assert_eq!(azure.format("token-value"), "token-value");

        entry.gateway = Some(replen_base::replen_config::GatewayProfile::Vertex);
        entry.auth_header = Some(String::from("authorization"));
        entry.auth_scheme = Some(String::from("Bearer"));
        let vertex = provider_auth(replen_base::replen_provider::AdapterKind::Gemini, &entry)
            .ok_or("vertex auth")?;
        assert_eq!(vertex.name(), "authorization");
        assert_eq!(vertex.format("token-value"), "Bearer token-value");
        assert!(!format!("{vertex:?}").contains("token-value"));
        Ok(())
    }
    #[test]
    fn managed_policy_refuses_headless_provider_and_model_before_a_session() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("run-managed-policy")?;
        let marker = root.path().join(WORKSPACE_MARKER);
        std::fs::create_dir_all(&marker)?;
        std::fs::write(
            marker.join("config.toml"),
            "schema_version = 1\n\n[providers.catalog.mock]\nkind = \"mock\"\n\n[routing]\napproved = [\"mock\"]\n",
        )?;
        let managed = root.path().join("managed");
        std::fs::create_dir_all(&managed)?;
        let record = replen_base::replen_testkit::TempDir::new("run-managed-trust")?;
        let trust = record.path().join("trust.toml");
        let mut gate = replen_base::replen_config::TrustGate::new(root.path(), &trust)?;
        for artifact in replen_base::replen_config::inventory(root.path())? {
            gate.accept(&artifact, "2026-01-01T00:00:00Z")?;
        }
        let root_text = root.path().to_string_lossy().into_owned();
        let invocation = parse_args(&["say hi", "--provider", "mock", "--root", &root_text])?
            .ok_or("the invocation must parse")?;
        let layers = || {
            replen_base::replen_config::Layers::new()
                .with_workspace(root.path().join(WORKSPACE_MARKER))
                .with_managed(&managed)
        };
        std::fs::write(
            managed.join("config.toml"),
            "[managed]\nallowed_providers = [\"other\"]\n",
        )?;
        assert_eq!(
            run_with_layers(&invocation, Some(&trust), Some(layers())),
            ExitCode::from(2),
            "managed provider allowlist refuses the run"
        );
        assert!(
            !root
                .path()
                .join(WORKSPACE_MARKER)
                .join("sessions/headless/events.sqlite")
                .exists(),
            "managed refusal creates no session log"
        );
        std::fs::write(
            managed.join("config.toml"),
            "[managed]\nallowed_providers = [\"mock\"]\nallowed_models = [\"other\"]\n",
        )?;
        assert_eq!(
            run_with_layers(&invocation, Some(&trust), Some(layers())),
            ExitCode::from(2),
            "managed model allowlist refuses the run"
        );
        assert!(
            !root
                .path()
                .join(WORKSPACE_MARKER)
                .join("sessions/headless/events.sqlite")
                .exists(),
            "managed model refusal creates no session log"
        );
        Ok(())
    }
}
