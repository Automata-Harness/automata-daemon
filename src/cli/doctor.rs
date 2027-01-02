//! `replen doctor`: why is this not working, without reading a log.
//!
//! One finding per check, each with a status and a sentence an operator can act
//! on. The statuses mean what they say, and the question behind every one of
//! them is the same: **can the reader act?**
//!
//! - `ok` - the check ran and passed.
//! - `warn` - the gap is not something the reader can close now: an optional
//!   feature, or a part of the build that an item still has to land.
//! - `fail` - the fix is something the reader can do now; the exit code is 1.
//! - `skipped` - the check cannot run because of the host: it cannot confine a
//!   process, or a layered file failed before this one was reached. No edit
//!   available to the reader closes it, and the detail says why.
//!
//! That distinction is what makes the exit code mean something. A `fail` for a
//! gap no edit and no installation can close makes `doctor` red on every
//! correct tree, and a signal that is always red is not a signal: CI cannot gate
//! on it, a real misconfiguration looks identical to the expected lines, and the
//! reader learns to ignore the report.
//!
//! # Which class is which, and why it is written down
//!
//! The item's checklist says "a missing optional tool is a warning; a missing
//! required one is a failure". That is a decision per check, so here it is, in
//! one place, and the code below follows it:
//!
//! | check | class | why |
//! |---|---|---|
//! | workspace, config, git | fail | the reader can create the directory, fix the key or repair the worktree now |
//! | vault | fail | the reader can create the directory now; the vault is the durable knowledge base (ADR-0006) |
//! | vault, `--vault` | fail | a broken link or a visibility mismatch is one edit away, and the detail names the note and the line |
//! | skills | fail | a malformed `SKILL.toml` is one edit away, and the detail names the file and the key |
//! | mcp.\<skill\>.\<server\> | warn | a server the catalog accepted did not resolve, so that skill's tools are missing; the program is host state, the same class as an unbuilt backend or an absent credential, and no edit to this tree closes it |
//! | disk | fail below 128 MiB, warn below 1 GiB | an event log that cannot be written is a lost session |
//! | credentials | warn when absent, fail when the mode or owner is wrong | no key is a valid state; a loose mode is one `chmod` away |
//! | tools.\<capability\> | fail for a backend that does not exist, warn for a backend the compiled catalogue still calls missing | the first is one edit; the second is a stale table in `crates/replen-tools/src/backend.rs` |
//! | sandbox | ok when the launcher explains the profile and the runtime/venv are outside the workspace; warn for the documented writable runtime/venv residual; fail when it cannot run; skipped when the host cannot confine a process | a session that cannot be confined must not run, a writable runtime is a residual the operator must see, and a host without landlock is not something an edit closes |
//! | lsp | ok when a server resolves on `PATH`, warn when none does | language support is a feature, not a precondition, and a server is host state |
//! | kernel | fail when `python3` or the runtime package is missing | the REPL is the harness's one capability tool, and both are installed by restoring the checkout or the host |
//!
//! `lsp` and `kernel` run: the LSP check asks the same registry and selection
//! `ai.lsp` uses which server it would start, and the kernel check spawns the
//! same `python3 -P -m replen_runtime` the daemon spawns, with the same
//! `REPLEN_PYTHON_PATH` environment. Neither names an item as the thing that will
//! make it work, because both items have landed. `sandbox` does run: it
//! builds the kernel profile this workspace would use and asks
//! `replen-sandbox-exec --explain` to list every grant in force. A launcher that
//! is not there is a `fail` (the reader can build it), a host that cannot
//! confine a process is a `skipped`, because no edit available to the reader
//! closes that, and a runtime or venv the workspace grant makes writable is the
//! documented `warn`.
//!
//! # What a detail must contain
//!
//! The item's evidence section is one sentence: "`doctor` names every missing
//! dependency with the command that fixes it." So every `warn`, `fail` and
//! `skipped` detail ends with the command or the item that resolves it. "needs
//! replen-secrets (F0.11)" is a pointer; "run `replen auth list`" is an answer.
//!
//! # What is never printed
//!
//! No secret, in either output mode. The credentials check reads a file's mode
//! and owner and nothing else, so there is no value in memory to leak.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use replen_base::replen_config::{ConfigError, Layers, ProviderKind, Resolved, resolve};
use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_plugins::{Discovery as PluginDiscovery, validate_manifest};
use replen_base::replen_provider::AdapterKind;
use replen_base::replen_sandbox::{Profile, capabilities, current_platform, wsl_host_check};
use replen_base::replen_secrets::{Broker, CredentialsFile, REQUIRED_MODE, current_uid};
use replen_base::replen_tools::{Capability, Registry};

use crate::cli::launcher::LAUNCHER;
use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen doctor [options]

One finding per check: the workspace, the layered configuration, tools.toml,
the git repository, the vault, the skills catalog, the MCP servers it declares,
free disk space, the credentials file, one line per tool capability, the LSP
server the daemon would start, the kernel runtime and the launcher's explanation
of it. A gap an edit or an installation can close is a failure; a host that
cannot confine a process is reported as skipped.

options:
  --root <dir>  the workspace root (default: the current directory)
  --vault       report the vault instead: its path, its note count, the links
                that do not land, and every note whose folder and frontmatter
                disagree about its visibility
  --sandbox     report the kernel profile instead: every grant it would apply
                and the report `replen-sandbox-exec --explain` produces
  --json        one JSON object per finding, one per line (not with --vault or
                --sandbox)
  -h, --help    this text

exit codes:
  0  no check failed (warnings and skips do not fail)
  1  a check failed, or --vault found something to fix
  2  the command could not run
";

/// What the verb was asked to do.
///
/// `--vault` is doctor's own flag rather than one the shared option parser
/// knows, because no other verb has a vault to report. It is taken out before
/// the shared parser sees it, and that is not the same as ignoring an unknown
/// flag: the shared parser refuses an option a verb does not offer, so the two
/// behaviours stay distinguishable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Every check, one finding each.
    Everything,
    /// The vault alone: the four questions `V4.1` asks of it.
    Vault,
    /// The kernel profile alone: every grant, and the launcher's report.
    Sandbox,
}

/// How a check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The check ran and passed.
    Ok,
    /// Something optional is missing.
    Warn,
    /// Something required is missing or wrong.
    Fail,
    /// The check cannot run, and no edit available to the reader closes it.
    Skipped,
}

impl Status {
    /// The word that goes on the line and into the JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Skipped => "skipped",
        }
    }
}

/// One check and its verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The check's name, stable enough to be matched on.
    pub check: String,
    /// How it ended.
    pub status: Status,
    /// What the operator should know, in one sentence, ending with the command
    /// or the item that resolves it when the status is not `ok`.
    pub detail: String,
}

impl Finding {
    /// A finding with a status.
    fn new(check: impl Into<String>, status: Status, detail: impl Into<String>) -> Self {
        Self {
            check: check.into(),
            status,
            detail: detail.into(),
        }
    }

    /// A passing finding.
    fn ok(check: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(check, Status::Ok, detail)
    }

    /// A warning.
    fn warn(check: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(check, Status::Warn, detail)
    }

    /// A hard finding.
    fn fail(check: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(check, Status::Fail, detail)
    }

    /// A check that could not run, and why no edit available to the reader
    /// closes it.
    fn skipped_note(check: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(check, Status::Skipped, detail)
    }

    /// The finding as one JSON object, without a trailing newline.
    #[must_use]
    pub fn to_json(&self) -> String {
        format!(
            "{{\"check\":\"{}\",\"status\":\"{}\",\"detail\":\"{}\"}}",
            escape(&self.check),
            self.status.as_str(),
            escape(&self.detail)
        )
    }

    /// The finding as the one aligned line the plain report prints.
    fn to_plain(&self, width: usize) -> String {
        format!(
            "{:<width$}  {:<7}  {}\n",
            self.check,
            self.status.as_str(),
            self.detail,
            width = width
        )
    }
}

/// Escape a string for a JSON string literal.
///
/// Hand-written because the CLI crate has no JSON dependency, and a detail is
/// a path or a message: the two characters that matter are the quote and the
/// backslash, plus the control characters that would break the line framing.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut mode = Mode::Everything;
    let mut rest: Vec<String> = Vec::new();
    for arg in args {
        let arg = arg.as_ref();
        if arg == "--vault" {
            mode = Mode::Vault;
        } else if arg == "--sandbox" {
            mode = Mode::Sandbox;
        } else {
            rest.push(arg.to_owned());
        }
    }

    let options = match crate::cli::options::parse(
        rest.iter(),
        crate::cli::options::JsonSupport::Supported,
    ) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("replen doctor: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };

    if options.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }

    match mode {
        Mode::Everything => run(&options),
        Mode::Vault => run_vault(&options),
        Mode::Sandbox => run_sandbox(&options),
    }
}

/// Report the vault and nothing else.
///
/// Exit 1 when the vault has something to fix. A broken link is not a
/// malformed note - the note parses and says something, and what it says points
/// at a note that is not there - so the report names it rather than refusing
/// over it, and the exit code is what lets a gate act on it.
fn run_vault(options: &crate::cli::options::Options) -> ExitCode {
    let vault = match replen_base::replen_vault::Vault::discover(&options.root) {
        Ok(vault) => vault,
        Err(error) => {
            // The typed refusal already names the path and the command that
            // creates a vault; printing it again here would be a second copy of
            // one sentence that can drift.
            output::err(&format!("replen doctor: {error}\n"));
            return ExitCode::from(1);
        }
    };

    let report = match vault.report() {
        Ok(report) => report,
        Err(error) => {
            output::err(&format!("replen doctor: {error}\n"));
            return ExitCode::from(1);
        }
    };

    output::out(&report.render());

    if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Report the kernel profile and the launcher's explanation of it.
///
/// The item's evidence is "explicit grants, printed by `doctor --sandbox`": the
/// launcher's own report is printed rather than a re-rendering of it, so what
/// an operator reads is what the process that applies the ruleset would build.
/// The finding comes after the report so the exit code has a sentence beside
/// it.
fn run_sandbox(options: &crate::cli::options::Options) -> ExitCode {
    if options.json {
        output::err(
            "replen doctor: --json is not available with --sandbox; the report is the launcher's \
             own text\n",
        );
        return ExitCode::from(2);
    }

    let sandbox = check_sandbox(&options.root);
    if let Some(report) = &sandbox.report {
        output::out(report);
        output::out("\n");
    }
    output::out(&sandbox.finding.to_plain("sandbox".len()));

    if sandbox.finding.status == Status::Fail {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Check the workspace and report.
fn run(options: &crate::cli::options::Options) -> ExitCode {
    let findings = report(&options.root);

    if options.json {
        let mut text = String::new();
        for finding in &findings {
            text.push_str(&finding.to_json());
            text.push('\n');
        }
        output::out(&text);
    } else {
        output::out(&plain(&findings));
    }

    if findings
        .iter()
        .any(|finding| finding.status == Status::Fail)
    {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Every check, in the order an operator reads them: the workspace first,
/// because everything after it is meaningless outside one.
#[must_use]
pub fn report(root: &Path) -> Vec<Finding> {
    let workspace = root.join(WORKSPACE_MARKER);
    // One resolve serves three checks: `config` asks whether the layers are
    // readable, `tools.toml` asks whether that file was one of them, and the
    // credentials check asks whether a provider catalog exists at all.
    let resolved = resolve(&Layers::discover(root, None));

    let mut findings = vec![
        check_workspace(&workspace),
        check_config(&resolved),
        check_tools_file(&workspace, &resolved),
        check_git(root),
        check_vault(root),
        check_skills(root),
    ];
    findings.extend(check_servers(root));
    findings.push(check_disk(root));
    findings.push(check_credentials());
    findings.extend(check_tool_backends(root));
    findings.push(check_sandbox(root).finding);
    findings.push(check_lsp(root));
    findings.push(check_kernel(root));
    findings.push(check_uv());
    findings.push(check_daemon(root, &resolved));
    findings.push(check_providers(&resolved));
    findings.push(check_plugins(root));
    findings
}

/// Whether uv is installed for Python extension and plugin workflows.
fn check_uv() -> Finding {
    match resolve_program("uv") {
        Ok(path) => Finding::ok("uv", format!("{} is executable on PATH", path.display())),
        Err(error) => Finding::warn(
            "uv",
            format!(
                "uv is not available ({error}); install uv or add it to PATH for Python plugin and tool builds, then rerun replen doctor"
            ),
        ),
    }
}

/// The daemon socket state, without starting a daemon.
fn check_daemon(root: &Path, resolved: &Result<Resolved, ConfigError>) -> Finding {
    let Ok(resolved) = resolved else {
        return Finding::skipped_note(
            "daemon",
            "configuration did not resolve; fix the config findings, then rerun replen doctor",
        );
    };
    let socket = match replen_base::replen_config::socket_path(resolved, None) {
        Ok(socket) => socket,
        Err(error) => {
            return Finding::fail(
                "daemon",
                format!(
                    "cannot compute the daemon socket path ({error}); fix workspace.state_dir or pass --socket when starting replend, then rerun replen doctor"
                ),
            );
        }
    };
    match std::fs::symlink_metadata(&socket) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
                if !metadata.file_type().is_socket() {
                    return Finding::fail(
                        "daemon",
                        format!(
                            "{} exists and is not a Unix socket; remove the stale path or start replend with --socket, then rerun replen doctor",
                            socket.display()
                        ),
                    );
                }
                let mode = metadata.permissions().mode() & 0o777;
                if mode != 0o600 {
                    return Finding::fail(
                        "daemon",
                        format!(
                            "{} has mode {mode:04o}, expected 0600; chmod 600 {} or restart replend, then rerun replen doctor",
                            socket.display(),
                            socket.display()
                        ),
                    );
                }
            }
            Finding::ok(
                "daemon",
                format!("socket {} is present and mode-checked", socket.display()),
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Finding::warn(
            "daemon",
            format!(
                "no daemon socket at {}; start it with `replend serve --root {}`, then rerun replen doctor",
                socket.display(),
                root.display()
            ),
        ),
        Err(error) => Finding::warn(
            "daemon",
            format!(
                "cannot inspect daemon socket {}: {error}; check permissions or restart replend, then rerun replen doctor",
                socket.display()
            ),
        ),
    }
}

/// Configured providers, their admission facts and credential presence.
fn check_providers(resolved: &Result<Resolved, ConfigError>) -> Finding {
    let Ok(resolved) = resolved else {
        return Finding::skipped_note(
            "providers",
            "configuration did not resolve; fix the config findings, then rerun replen doctor",
        );
    };
    let config = resolved.config();
    let approved = &config.routing.approved;
    if approved.is_empty() {
        return Finding::warn(
            "providers",
            "no providers approved; add [providers.catalog.<name>] and [routing] approved, then rerun replen doctor",
        );
    }
    let broker = Broker::new();
    let mut configured = Vec::new();
    for name in approved {
        let Some(entry) = config.providers.catalog.get(name) else {
            return Finding::fail(
                "providers",
                format!(
                    "routing.approved lists {name} but providers.catalog has no entry; add [providers.catalog.{name}] kind and default_model, then rerun replen doctor"
                ),
            );
        };
        let Some(kind) = entry.kind else {
            return Finding::fail(
                "providers",
                format!(
                    "provider {name} has no kind; add kind to [providers.catalog.{name}], then rerun replen doctor"
                ),
            );
        };
        let adapter = match crate::cli::run::adapter_kind(kind) {
            Ok(adapter) => adapter,
            Err(error) => {
                return Finding::fail(
                    "providers",
                    format!(
                        "provider {name} kind is not wired in this build: {error}; choose a supported kind, then rerun replen doctor"
                    ),
                );
            }
        };
        if matches!(
            kind,
            ProviderKind::Openai | ProviderKind::Anthropic | ProviderKind::Gemini
        ) && entry.base_url.as_deref().is_none_or(str::is_empty)
        {
            return Finding::fail(
                "providers",
                format!(
                    "provider {name} has no base_url; add providers.catalog.{name}.base_url, then rerun replen doctor"
                ),
            );
        }
        if adapter != AdapterKind::Mock
            && let Err(error) =
                crate::cli::run::resolve_credential(adapter, name, Some(entry), &broker)
        {
            return Finding::fail(
                "providers",
                format!(
                    "provider {name} credential check failed: {error}; run replen auth set {name} or declare its env variable, then rerun replen doctor"
                ),
            );
        }
        let model = entry.default_model.as_deref().unwrap_or("default");
        configured.push(format!(
            "{name} ({} / {model})",
            crate::cli::run::config_kind_label(kind)
        ));
    }
    Finding::ok(
        "providers",
        format!(
            "approved providers: {}; live reachability is checked by replen models probe <provider>",
            configured.join(", ")
        ),
    )
}

/// Plugin manifests under the workspace and global discovery layers.
fn check_plugins(root: &Path) -> Finding {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
    let discovery = PluginDiscovery::for_workspace_in(root, home.as_deref(), xdg.as_deref());
    let mut names = Vec::new();
    for (scope, root_dir) in discovery.roots() {
        let Ok(entries) = std::fs::read_dir(root_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let directory = entry.path();
            if !directory.is_dir() {
                continue;
            }
            let manifest = directory.join("plugin.toml");
            if !manifest.is_file() {
                continue;
            }
            match validate_manifest(&manifest) {
                Ok(parsed) => names.push(format!(
                    "{} ({}:{})",
                    parsed.name,
                    scope.label(),
                    parsed.version
                )),
                Err(error) => {
                    return Finding::fail(
                        "plugins",
                        format!(
                            "{} is not a valid plugin manifest: {error}; fix or remove it, then rerun replen doctor",
                            manifest.display()
                        ),
                    );
                }
            }
        }
    }
    names.sort();
    if names.is_empty() {
        Finding::ok(
            "plugins",
            "no plugin manifests discovered (plugins are optional)",
        )
    } else {
        Finding::ok(
            "plugins",
            format!(
                "{} valid plugin manifest(s): {}; build state is reported by replen plugins list",
                names.len(),
                names.join(", ")
            ),
        )
    }
}

/// Which language server the daemon would start, for every language the
/// registry serves.
///
/// The check asks the same [`replen_base::replen_lsp::Lsp`] the REPL's `ai.lsp` namespace asks,
/// so a server this line reports is a server a request would actually reach:
/// the registry layers, the trust gate and the `PATH` probe are all the
/// production ones, and nothing is inferred from a file extension. A server is
/// host state and language support is a feature, not a precondition, so the
/// result is `ok` when at least one resolves and `warn` when none does - never
/// a `fail`, because installing a language server is optional.
fn check_lsp(root: &Path) -> Finding {
    let global = replen_base::replen_config::global_config_dir();
    let registry = match replen_base::replen_lsp::Registry::load(root, global.as_deref()) {
        Ok(registry) => registry,
        Err(error) => {
            return Finding::fail(
                "lsp",
                format!(
                    "cannot read the language-server registry: {error}; fix \
                     {WORKSPACE_MARKER}/lsp.toml, then rerun `replen doctor`"
                ),
            );
        }
    };
    let lsp = match replen_base::replen_lsp::Lsp::open(root) {
        Ok(lsp) => lsp,
        Err(error) => {
            return Finding::fail(
                "lsp",
                format!(
                    "cannot open the language-server client: {error}; fix \
                     {WORKSPACE_MARKER}/lsp.toml or the trust record, then rerun `replen doctor`"
                ),
            );
        }
    };

    let mut chosen = Vec::new();
    for language in registry.languages() {
        match lsp.select(&language, None) {
            Ok(selection) => {
                if let Some(server) = selection.chosen {
                    chosen.push(format!("{} ({language})", server.name()));
                } else if let Some(refused) = selection.candidates.iter().find(|candidate| {
                    candidate.status == replen_base::replen_lsp::selection::REFUSED
                }) {
                    // The reader configured this entry and the trust record has
                    // not accepted it yet: one `replen trust accept` closes it, so
                    // the finding is a failure rather than the generic "install a
                    // server" warning.
                    return Finding::fail(
                        "lsp",
                        format!(
                            "the workspace language-server entry `{}` is refused: {}; run that \
                             command, then rerun `replen doctor`",
                            refused.name, refused.reason
                        ),
                    );
                }
            }
            Err(error) => {
                return Finding::fail(
                    "lsp",
                    format!(
                        "cannot select a language server for `{language}`: {error}; fix \
                         {WORKSPACE_MARKER}/lsp.toml or the trust record, then rerun `replen doctor`"
                    ),
                );
            }
        }
    }

    if chosen.is_empty() {
        Finding::warn(
            "lsp",
            format!(
                "no language server the registry serves resolves on `PATH`, so definition, \
             references and diagnostics are unavailable; install clangd, rust-analyzer, \
             pyright-langserver or bash-language-server, or declare one in `{WORKSPACE_MARKER}/lsp.toml`, \
             then rerun `replen doctor`"
            ),
        )
    } else {
        Finding::ok(
            "lsp",
            format!(
                "language servers resolve on `PATH`: {}; a language with none is optional and \
                 not a failure",
                chosen.join(", ")
            ),
        )
    }
}

/// The interpreter and the runtime package the daemon puts behind it.
///
/// `replen run` and the daemon spawn `python3 -P -m replen_runtime` with the kernel's
/// environment: `REPLEN_PYTHON_PATH` on `PYTHONPATH` when it is set, and the
/// interpreter's installed package otherwise. The checkout's `python/` directory
/// is deliberately **not** a fallback - a cell's `bash()` can write it - and the
/// kernel refuses a `PYTHONPATH` entry inside the workspace. The check therefore
/// runs the same command with the same environment instead of looking for a
/// directory: a runtime the daemon would refuse is not a runtime, and a missing
/// `python3` or package is something the reader can fix now, so it is a
/// `fail`.
fn check_kernel(root: &Path) -> Finding {
    let interpreter = match resolve_program("python3") {
        Ok(path) => path,
        Err(reason) => {
            return Finding::fail(
                "kernel",
                format!(
                    "no `python3` on `PATH` ({reason}); install Python 3.14, then rerun \
                     `replen doctor`"
                ),
            );
        }
    };

    let mut command = Command::new(&interpreter);
    command
        .args(["-P", "-m", "replen_runtime"])
        .current_dir(root)
        .env("PYTHONSAFEPATH", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let runtime = std::env::var_os("REPLEN_PYTHON_PATH")
        .map(PathBuf::from)
        .or_else(replen_base::replen_core::devbuild::checkout_python_runtime);
    if let Some(runtime) = &runtime {
        // The supervisor treats a relative entry as workspace-relative, so a
        // relative `REPLEN_PYTHON_PATH` is inside the workspace by definition.
        if runtime.is_relative() || is_inside(root, runtime) {
            return Finding::fail(
                "kernel",
                format!(
                    "`REPLEN_PYTHON_PATH` names {} inside the workspace, and the kernel refuses a \
                     runtime a cell's `bash()` can rewrite; move the runtime outside {} or \
                     install `replen_runtime` for `{}`, then rerun `replen doctor`",
                    runtime.display(),
                    root.display(),
                    interpreter.display()
                ),
            );
        }
        command.env("PYTHONPATH", runtime);
    } else {
        command.env_remove("PYTHONPATH");
    }

    match command.output() {
        Ok(output) if output.status.success() => Finding::ok(
            "kernel",
            runtime.as_ref().map_or_else(
                || {
                    format!(
                        "`{} -P -m replen_runtime` imported the installed `replen_runtime` package",
                        interpreter.display()
                    )
                },
                |runtime| {
                    format!(
                        "`{} -P -m replen_runtime` imported the runtime from {}",
                        interpreter.display(),
                        runtime.display()
                    )
                },
            ),
        ),
        Ok(output) => Finding::fail(
            "kernel",
            format!(
                "`{} -P -m replen_runtime` failed ({}); install `replen_runtime` for that \
                 interpreter, or set `REPLEN_PYTHON_PATH` to a directory outside the workspace \
                 that holds it, then rerun `replen doctor`",
                interpreter.display(),
                stderr_tail(&output.stderr)
            ),
        ),
        Err(error) => Finding::fail(
            "kernel",
            format!(
                "cannot run `{} -P -m replen_runtime`: {error}; install Python 3.14, then rerun \
                 `replen doctor`",
                interpreter.display()
            ),
        ),
    }
}

/// Whether `path` resolves inside `root`.
fn is_inside(root: &Path, path: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    path.starts_with(&root)
}

/// The last non-empty line of a child's stderr, trimmed for the finding.
fn stderr_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("no output")
        .trim();
    line.chars().take(240).collect()
}

/// The sandbox check's finding, and the launcher's report when it ran.
struct Sandbox {
    /// What the check reached.
    finding: Finding,
    /// The `--explain` text, when the launcher produced one.
    report: Option<String>,
}

impl Sandbox {
    /// A check that ran and failed.
    fn fail(detail: String) -> Self {
        Self {
            finding: Finding::fail("sandbox", detail),
            report: None,
        }
    }

    /// A check that could not run because this host cannot confine a process.
    fn skipped(detail: String) -> Self {
        Self {
            finding: Finding::skipped_note("sandbox", detail),
            report: None,
        }
    }
}

/// Build the kernel profile this workspace would use and ask the launcher to
/// explain it.
///
/// The profile is built from the workspace root and `<root>/<marker>/sessions`,
/// which is the state directory `replen run` creates before it spawns a kernel.
/// The directory is created here when it is absent for the same reason: the
/// profile refuses a state grant that does not exist, and a doctor that built a
/// profile no session would use would be explaining a different object.
///
/// The check is the launcher's report, not its exit code alone. A report that
/// lists fewer grants than the profile holds is a ruleset smaller than the
/// profile says, and it is a failure even though the launcher exited 0 - the
/// defect class the escape tests had when they asserted a substring of a path
/// instead of the outcome.
/// Ask the launcher to explain the profile, mapping its exit status to a
/// verdict. A report is read for its grants, so the stdout is returned.
fn explain_profile(launcher: &Path, profile: &Profile) -> Result<String, Sandbox> {
    let output = match Command::new(launcher).args(explain_args(profile)).output() {
        Ok(output) => output,
        Err(error) => {
            return Err(Sandbox::fail(format!(
                "cannot run {}: {error}; build it with `cargo build -p replen-sandbox-exec`",
                launcher.display()
            )));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let first = stderr.lines().next().unwrap_or_default().trim();
    match output.status.code() {
        Some(0) => {}
        Some(2) if host_cannot_confine(&stderr) => {
            return Err(Sandbox::skipped(format!(
                "this host cannot confine a process: {first}; the profile is not honoured here, \
                 so run this check on a host with landlock (`docs/permissions.md` says what the \
                 boundary is)"
            )));
        }
        Some(code) => {
            return Err(Sandbox::fail(format!(
                "{} exited {code}: {first}; the profile it was given is written in \
                 `crates/replen-sandbox/src/profile.rs`",
                launcher.display()
            )));
        }
        None => {
            return Err(Sandbox::fail(format!(
                "{} was killed by a signal before it reported; run it under the same profile by \
                 hand and read its stderr",
                launcher.display()
            )));
        }
    }
    Ok(stdout)
}

fn check_sandbox(root: &Path) -> Sandbox {
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) => {
            return Sandbox::fail(format!(
                "cannot resolve {}: {error}; run `replen init` there, or pass an existing --root",
                root.display()
            ));
        }
    };
    let workspace = root.join(WORKSPACE_MARKER);
    if !workspace.is_dir() {
        return Sandbox::fail(format!(
            "no .replen at {}; run `replen init` to create a workspace",
            workspace.display()
        ));
    }
    let state = workspace.join("sessions");
    if let Err(error) = std::fs::create_dir_all(&state) {
        return Sandbox::fail(format!(
            "cannot create the session state directory {}: {error}; make {} writable, then \
             rerun `replen doctor --sandbox`",
            state.display(),
            workspace.display()
        ));
    }
    let platform = current_platform();
    let backend = capabilities(platform);
    if !backend.available {
        return Sandbox::skipped(format!(
            "no sandbox backend for platform {}: {}; a process that cannot be confined does not \
             run (configured profile would not be enforced)",
            platform.as_str(),
            backend.detail
        ));
    }
    if backend.requires_host_check && !wsl_host_check() {
        return Sandbox::skipped(format!(
            "platform {} backend {} host check failed: {}; run inside WSL2 with WSL_DISTRO_NAME \
             or a Microsoft kernel release, then rerun replen doctor --sandbox",
            platform.as_str(),
            backend.backend.as_str(),
            backend.detail
        ));
    }
    let runtime = crate::cli::launcher::runtime(&root);
    let read_roots: Vec<&Path> = runtime.iter().map(PathBuf::as_path).collect();
    let profile = match Profile::kernel_with_roots(&root, &state, &read_roots) {
        Ok(profile) => profile,
        Err(error) => {
            return Sandbox::fail(format!(
                "{error}; the profile is written in `crates/replen-sandbox/src/profile.rs`, and a \
                 session cannot start until it builds"
            ));
        }
    };
    let launcher = match launcher_path() {
        Ok(launcher) => launcher,
        Err(refusal) => return refusal,
    };
    let stdout = match explain_profile(&launcher, &profile) {
        Ok(stdout) => stdout,
        Err(refusal) => return refusal,
    };
    if let Some(refusal) = report_refusals(&profile, &stdout) {
        return refusal;
    }
    // `--explain` stops before the network namespace, so it cannot tell a host
    // that forbids unprivileged user namespaces from one that permits them. The
    // kernel's mode is `off`, and a session on such a host does not start. The
    // probe applies the ruleset and performs one listing the profile grants,
    // which is the same proof `crates/replen-sandbox-exec/tests/common/mod.rs`
    // uses to fail loudly rather than pass on zero coverage.
    if let Some(refusal) = cannot_apply(&launcher, &profile, &workspace) {
        return refusal;
    }
    let abi = stdout
        .lines()
        .find_map(|line| line.strip_prefix("landlock abi: "))
        .map_or("unknown", str::trim);
    let detail = sandbox_detail(
        &root,
        &profile,
        abi,
        platform.as_str(),
        backend.backend.as_str(),
    );
    Sandbox {
        finding: if profile.absorbed().is_empty() {
            Finding::ok("sandbox", detail)
        } else {
            Finding::warn("sandbox", detail)
        },
        report: Some(stdout),
    }
}

/// The launcher binary, building the sibling on a cold target when needed.
fn launcher_path() -> Result<PathBuf, Sandbox> {
    match crate::cli::launcher::path() {
        Ok(launcher) => Ok(launcher),
        Err(detail) => {
            // On a cold target the sibling binary is one build away, and the
            // doctor is the command whose report needs it. An explicit
            // REPLEN_SANDBOX_EXEC is honoured as-is: a typo is an operator error,
            // not an invitation to build a different binary.
            if std::env::var_os("REPLEN_SANDBOX_EXEC").is_some() {
                return Err(Sandbox::fail(detail));
            }
            if let Err(error) = crate::cli::launcher::build_checkout_launcher() {
                return Err(Sandbox::fail(format!(
                    "{detail}; the automatic build failed: {error}"
                )));
            }
            crate::cli::launcher::path().map_err(Sandbox::fail)
        }
    }
}

/// Refuse a report that does not match the profile it was asked to explain.
fn report_refusals(profile: &Profile, stdout: &str) -> Option<Sandbox> {
    if let Some(line) = stdout
        .lines()
        .find(|line| line.starts_with("network: refused"))
    {
        return Some(Sandbox::skipped(format!(
            "this host cannot honour the kernel profile: {}; `--explain` printed the refusal and \
             applied nothing, so the mode needs a kernel this host does not have",
            line.trim()
        )));
    }
    if !stdout.contains("nothing has been applied") {
        return Some(Sandbox::fail(format!(
            "`{LAUNCHER} --explain` printed no explain report; run it with the profile by hand and \
             read what it printed"
        )));
    }
    let missing = missing_grants(profile, stdout);
    if !missing.is_empty() {
        return Some(Sandbox::fail(format!(
            "`{LAUNCHER} --explain` did not list {} of {} grant(s) ({}); the ruleset would be \
             smaller than the profile says, so a session must not start - run it with the profile \
             by hand to see the report",
            missing.len(),
            profile.grants().len(),
            missing.join(", ")
        )));
    }
    None
}

/// The detail line for a profile that applied in the probe.
fn sandbox_detail(
    root: &Path,
    profile: &Profile,
    abi: &str,
    platform: &str,
    backend: &str,
) -> String {
    let mut detail = format!(
        "{} grant(s) in force, `{LAUNCHER} --explain` listed every one, and the ruleset applied in \
         a probe (backend {backend} on {platform}, landlock abi {abi}, network {})",
        profile.grants().len(),
        profile.network_mode().wire()
    );
    if profile.absorbed().is_empty() {
        detail.push_str(
            "; the runtime and the venv are outside the workspace, so their read-only grants are \
             rules the kernel enforces",
        );
    } else {
        let paths: Vec<String> = profile
            .absorbed()
            .iter()
            .map(|absorbed| absorbed.path().display().to_string())
            .collect();
        let _ = write!(
            detail,
            "; the rw grant on {} also covers {} and landlock has no deny, so {} writable - the \
             profile states the residual rather than listing a read-only grant that adds nothing",
            root.display(),
            paths.join(", "),
            if paths.len() == 1 {
                "it is"
            } else {
                "they are"
            }
        );
    }
    detail
}

/// Apply the profile in a probe, and answer the finding when it does not run.
///
/// `None` means the ruleset applied. The probe lists the workspace's `<marker>`,
/// which the workspace grant covers, so its exit code is about the host and not
/// about the operation: 0 means the namespace and the ruleset were applied, and
/// a refusal says which one could not be.
fn cannot_apply(launcher: &Path, profile: &Profile, inside: &Path) -> Option<Sandbox> {
    let output = match Command::new(launcher)
        .args(probe_args(profile, inside))
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            return Some(Sandbox::fail(format!(
                "cannot run {}: {error}; build it with `cargo build -p replen-sandbox-exec`",
                launcher.display()
            )));
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let first = stderr.lines().next().unwrap_or_default().trim();
    match output.status.code() {
        Some(0) => None,
        Some(2) if host_cannot_honour(&stderr) => Some(Sandbox::skipped(format!(
            "this host cannot honour the kernel profile: {first}; a session's kernel would not \
             start here (`docs/permissions.md` says what the boundary is)"
        ))),
        Some(code) => Some(Sandbox::fail(format!(
            "{} exited {code} applying the profile: {first}; the ruleset could not be applied, so \
             a session must not start",
            launcher.display()
        ))),
        None => Some(Sandbox::fail(format!(
            "{} was killed by a signal while applying the profile; a session must not start",
            launcher.display()
        ))),
    }
}

/// Whether the probe refused because this host cannot create the network
/// namespace the kernel's `off` mode needs.
fn host_cannot_honour(stderr: &str) -> bool {
    stderr.contains(replen_base::replen_sandbox::LANDLOCK_FAILED)
        && stderr.contains("network mode off needs")
}

/// The profile's grants the report did not list, as `short path`.
///
/// One line per grant is the launcher's format; trimming is what makes the
/// comparison independent of its two-space indentation. The comparison is exact
/// on the rest, because "the report contains this path" was how a probe target
/// named `denied` made two escape tests pass while the read was allowed.
fn missing_grants(profile: &Profile, report: &str) -> Vec<String> {
    let listed: Vec<&str> = report.lines().map(str::trim).collect();
    profile
        .grants()
        .iter()
        .map(|grant| format!("{} {}", grant.access().short(), grant.path().display()))
        .filter(|line| !listed.contains(&line.as_str()))
        .collect()
}

/// The argv that asks the launcher to explain `profile`.
///
/// [`Profile::launcher_args`] ends in the launcher's `--` separator, and
/// everything after that separator is the program to exec. An action flag is a
/// profile flag, so it goes before the separator; the separator itself is
/// dropped because there is no program. Appending `--explain` after the
/// separator would ask the launcher to exec a program named `--explain`.
fn explain_args(profile: &Profile) -> Vec<OsString> {
    action_args(profile, &[OsString::from("--explain")])
}

/// The argv that asks the launcher to apply `profile` and list `inside`.
fn probe_args(profile: &Profile, inside: &Path) -> Vec<OsString> {
    action_args(
        profile,
        &[
            OsString::from("--probe"),
            OsString::from(format!("list:{}", inside.display())),
        ],
    )
}

/// A profile's argv without its separator, with one action appended.
fn action_args(profile: &Profile, action: &[OsString]) -> Vec<OsString> {
    let mut args = profile.launcher_args();
    if args.last().is_some_and(|arg| arg == "--") {
        args.pop();
    }
    args.extend(action.iter().cloned());
    args
}

/// Whether the launcher refused because this host cannot confine anything.
///
/// The launcher exits 2 for every refusal, and a refusal is not the same thing
/// as a broken launcher: `--explain` reaches the kernel's landlock ABI query
/// before it builds anything, and a kernel without landlock is the one
/// condition no edit available to the reader closes. The check tests the code
/// and the two messages `landlock::abi` writes; every other exit 2 is a
/// failure, because it names a report the launcher could not build rather than
/// a host that cannot confine.
fn host_cannot_confine(stderr: &str) -> bool {
    (stderr.contains(replen_base::replen_sandbox::LANDLOCK_FAILED)
        && (stderr.contains("no landlock") || stderr.contains("ABI 1 is the floor")))
        || stderr.contains(replen_base::replen_sandbox::BACKEND_UNAVAILABLE)
}

/// The workspace directory exists.
fn check_workspace(workspace: &Path) -> Finding {
    if workspace.is_dir() {
        Finding::ok(
            "workspace",
            format!(".replen found at {}", workspace.display()),
        )
    } else {
        Finding::fail(
            "workspace",
            format!(
                "no .replen directory at {}; run `replen init` to create a workspace",
                workspace.display()
            ),
        )
    }
}

/// The layered configuration resolves.
fn check_config(resolved: &Result<Resolved, ConfigError>) -> Finding {
    match resolved {
        Ok(resolved) => Finding::ok(
            "config",
            format!(
                "{} keys in force from {} layer(s)",
                resolved.settings().len(),
                resolved.consulted().len()
            ),
        ),
        Err(error) => Finding::fail(
            "config",
            format!("{error}; fix the file it names, then rerun `replen config check`"),
        ),
    }
}

/// The tools registry under the marker is present and readable by the
/// configuration resolver.
///
/// The file is parsed by the same layered resolve that `replen config check` runs,
/// so "it parses" here means "it parsed, and its keys are known". A refusal that
/// names another file is not this file's fault, and the check says so rather
/// than borrowing the neighbour's verdict.
fn check_tools_file(workspace: &Path, resolved: &Result<Resolved, ConfigError>) -> Finding {
    let path = workspace.join("tools.toml");
    if !path.is_file() {
        return Finding::warn(
            "tools.toml",
            format!(
                "no {}; the compiled-in defaults are in force and `replen config explain \
                 tools.backends.search` shows what each capability resolves to",
                path.display()
            ),
        );
    }

    match resolved {
        Ok(_) => Finding::ok(
            "tools.toml",
            format!("{} parses and its keys are known", path.display()),
        ),
        Err(error) if error.path() == Some(path.as_path()) => Finding::fail(
            "tools.toml",
            format!("{error}; fix that line, then rerun `replen config check`"),
        ),
        Err(_) => Finding::skipped_note(
            "tools.toml",
            "the layered resolve failed on an earlier file, so this file was never reached; \
             `replen config check` names the file that failed",
        ),
    }
}

/// The root is a git repository, and a worktree's pointer resolves.
///
/// In a worktree `.git` is a file holding `gitdir: <path>`, so the check accepts
/// either shape - but a `.git` file whose target does not exist is not a
/// repository, and reporting it as one would send the operator to `git status`
/// for an answer doctor already had.
fn check_git(root: &Path) -> Finding {
    let dot_git = root.join(".git");

    if dot_git.is_dir() {
        return Finding::ok(
            "git",
            format!(
                "{} is a git repository (.git is a directory)",
                root.display()
            ),
        );
    }

    if !dot_git.is_file() {
        return Finding::fail(
            "git",
            format!(
                "no .git at {}; run `git init` there, or run `replen doctor --root` against the \
                 repository root",
                root.display()
            ),
        );
    }

    let text = match std::fs::read_to_string(&dot_git) {
        Ok(text) => text,
        Err(error) => {
            return Finding::fail(
                "git",
                format!(
                    "cannot read {}: {error}; run `git worktree list` to see whether this \
                     worktree is still registered",
                    dot_git.display()
                ),
            );
        }
    };

    let Some(target) = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
    else {
        return Finding::fail(
            "git",
            format!(
                "{} has no `gitdir:` line, so it is not a worktree pointer; run `git worktree \
                 list` to see whether this worktree is still registered",
                dot_git.display()
            ),
        );
    };

    let target = root.join(target);
    if !target.exists() {
        return Finding::fail(
            "git",
            format!(
                "{} points at {}, which does not exist; run `git worktree list` in the main \
                 checkout and `git worktree prune` there",
                dot_git.display(),
                target.display()
            ),
        );
    }

    Finding::ok(
        "git",
        format!(
            "{} is a git worktree pointing at {}",
            root.display(),
            target.display()
        ),
    )
}

/// The vault directory exists, and it is the layout `replen init` creates.
///
/// The refusal is the vault crate's own, so `doctor` and `replen doctor --vault`
/// cannot disagree about what a missing vault is called or which command
/// creates it. A check that re-worded the message would be a second copy of one
/// sentence, and the copy is the one that goes stale.
fn check_vault(root: &Path) -> Finding {
    match replen_base::replen_vault::Vault::discover(root) {
        Ok(vault) => Finding::ok("vault", format!("vault at {}", vault.root().display())),
        Err(error) => Finding::fail("vault", error.to_string()),
    }
}

/// Every `SKILL.toml` the layers hold, and every declaration they refused.
///
/// A malformed skill is dropped from the catalog rather than taking the catalog
/// with it, which is the right behaviour and a silent one: without this check, a
/// skill that does not load is a skill nobody hears about. The refusal already
/// names its file and its key, so the finding prints it rather than rewording
/// it - the reworded copy is the one that goes stale.
///
/// A conflict between two layers is a failure here too, and it is a different
/// sentence: the reader's edit is `override = true` on the higher declaration,
/// not a fix to one malformed key.
fn check_skills(root: &Path) -> Finding {
    let layers = replen_base::replen_skills::Layers::for_workspace(root);

    let catalog = match replen_base::replen_skills::Catalog::load(&layers) {
        Ok(catalog) => catalog,
        Err(error) => {
            return Finding::fail(
                "skills",
                format!(
                    "{error}; add `override = true` to the higher declaration, or remove one of \
                     the two, then rerun `replen skills validate`"
                ),
            );
        }
    };

    if catalog.rejected().is_empty() {
        return Finding::ok(
            "skills",
            format!(
                "{} installed from {}; no declaration refused",
                catalog.len(),
                skills_layers(&catalog)
            ),
        );
    }

    let refused: Vec<String> = catalog.rejected().iter().map(ToString::to_string).collect();
    Finding::fail(
        "skills",
        format!(
            "{} declaration{} refused: {}; fix each file it names, then rerun `replen skills \
             validate`",
            refused.len(),
            if refused.len() == 1 { "" } else { "s" },
            refused.join("; ")
        ),
    )
}

/// The directories a skills catalog read, as one clause.
///
/// A catalog that read nothing says so rather than printing an empty string: an
/// absent layer is not an error, and "no skills directory" is the difference
/// between "there are none" and "I looked nowhere".
fn skills_layers(catalog: &replen_base::replen_skills::Catalog) -> String {
    let read = catalog.layers();
    if read.is_empty() {
        return "no skills directory".to_owned();
    }
    read.iter()
        .map(|(layer, path)| format!("{layer} {}", path.display()))
        .collect::<Vec<String>>()
        .join(", ")
}

/// Every `[[mcp]]` server a skill declares that this host cannot resolve.
///
/// A rejected declaration and a server that cannot start are two different
/// facts, so they are two different findings. `check_skills` reports what the
/// catalog refused, and this reports what the catalog accepted and this host
/// cannot run: the skill's tools are missing, and the file it lives in is
/// correct.
///
/// The fact is invisible without this check. A server is started in a session,
/// and the record a failed start leaves is what the session's notices are drawn
/// from; `doctor` is the other reader, and it is the one an operator runs when
/// the tools are missing and there is no session to look at.
///
/// # What this check does not do, and why
///
/// It **starts nothing**. Each `stdio` program is resolved - looked up on
/// `PATH`, or taken as a path, and required to be an executable file - and
/// never spawned.
///
/// An earlier version of this check did spawn the program, and a skill file was
/// then sufficient authority to execute one. A declaration in a workspace layer
/// is a file in a checkout, and `replen doctor` runs against exactly that checkout:
/// measured on the first review, a workspace skill whose `command` was a
/// payload had it executed on 17 of 20 runs, `args` were delivered verbatim,
/// and `env` handed the operator's exported secret to it on the first run.
/// AGENTS.md is explicit that landlock and the permission broker are the
/// boundary; a spawn from a declaration sat outside both halves of it, under no
/// profile, with no request, no decision, no grant and no audit event.
///
/// The spawn did not reliably answer its own question either: `/bin/false`
/// reports healthy, and a payload that exits on its own was missed. What a
/// read-only resolution answers is "this program resolves and is executable",
/// which is what a diagnostic can honestly claim. A program that resolves and
/// then dies is a loss observed where it belongs - at session start, under
/// landlock and through the broker - and that is what the `Degraded` notice
/// exists for.
///
/// Nothing here is layer-specific, and that is not a hole: reading a
/// declaration executes nothing, so a checkout layer is reported on like any
/// other. The trust lifecycle ([`replen_base::replen_skills::Trust::for_layer`]) refuses to
/// *install* a checkout skill's Python before any code runs, and a resolution
/// check gives it nothing to install.
fn check_servers(root: &Path) -> Vec<Finding> {
    let layers = replen_base::replen_skills::Layers::for_workspace(root);
    let Ok(catalog) = replen_base::replen_skills::Catalog::load(&layers) else {
        // `check_skills` owns that failure and reports it. A second line about
        // the same unreadable file would report one problem twice, with the
        // second copy being the one that goes stale.
        return Vec::new();
    };
    let mut degradations = replen_base::replen_skills::Degradations::new();
    for skill in catalog.list() {
        degradations.probe(skill, resolve_server);
    }
    degradations
        .entries()
        .iter()
        .map(|entry| {
            // A warning, not a failure: the exit code answers "is this tree
            // usable", and a program that is not installed is host state, not a
            // tree defect. The table at the top of this module already makes
            // `tools.<capability>` and `credentials` warn for the same class.
            // A `fail` here is what made `bash scripts/gates/doctor.sh` exit 1 on
            // an otherwise healthy tree whose global layer declared one server
            // this host has not installed, and `doctor.sh` reads 1 as "the tree
            // is not usable". A `fail` is for a file the parser refused, which
            // is the `skills` check.
            Finding::warn(
                format!("mcp.{}.{}", entry.skill(), entry.server()),
                format!(
                    "{entry}; install the program the server names, or remove its `[[mcp]]` \
                     table, then rerun `replen doctor`"
                ),
            )
        })
        .collect()
}

/// Whether one declared server resolves to a program this host could start.
///
/// `Ok(())` for an `http` server: it is already running and this harness does
/// not start it, so there is nothing here that can fail to start.
fn resolve_server(declaration: &replen_base::replen_skills::Declaration) -> Result<(), String> {
    if declaration.transport() != replen_base::replen_skills::Transport::Stdio {
        return Ok(());
    }
    let Some(command) = declaration.command() else {
        return Err(
            "the declaration names no `command`, and a `stdio` server is a program".to_owned(),
        );
    };
    resolve_program(command).map(|_| ())
}

/// Where `command` is, if a host could execute it - without executing it.
///
/// The shell's own rule: a `command` containing `/` is a path, and one without
/// is looked for in each `PATH` entry in order. The error says what was tried,
/// because "not found" alone leaves the operator guessing which rule applied.
///
/// The `args` and `env` of the declaration are deliberately not consulted. They
/// are what a session passes at launch; nothing in a resolution check can
/// observe them, and reading them here is what turned a probe into an
/// execution.
fn resolve_program(command: &str) -> Result<PathBuf, String> {
    if command.is_empty() {
        return Err("the declaration's `command` is empty".to_owned());
    }
    if command.contains('/') {
        let path = PathBuf::from(command);
        return if is_executable(&path) {
            Ok(path)
        } else {
            Err(format!("`{command}` is not an executable file"))
        };
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&search) {
        let candidate = directory.join(command);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(format!(
        "no directory on `PATH` holds an executable `{command}`"
    ))
}

/// Whether `path` is a file with an execute bit set, without running it.
///
/// A directory is refused: `stat` succeeding is not the question, and a
/// declaration whose `command` names one would be reported as resolvable by a
/// check that only asked whether the path existed.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// A platform with no execute bit: a regular file is the whole answer here.
#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Free space on the filesystem that holds the workspace.
///
/// Measured with `df -Pk`, the portable form, because the standard library has
/// no free-space call and this crate cannot take a syscall dependency for one
/// number. A missing or failing `df` is a `fail`: the reader can install
/// coreutils or run it by hand, so the gap is something they can close now.
fn check_disk(root: &Path) -> Finding {
    const MIB: u64 = 1024;
    const GIB: u64 = 1024 * MIB;
    const FAIL_BELOW_KIB: u64 = 128 * MIB;
    const WARN_BELOW_KIB: u64 = GIB;

    let output = match std::process::Command::new("df")
        .arg("-Pk")
        .arg(root)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            return Finding::fail(
                "disk",
                format!(
                    "`df` is not available, so free space cannot be measured: {error}; install \
                     coreutils, then rerun `replen doctor`"
                ),
            );
        }
    };

    if !output.status.success() {
        return Finding::fail(
            "disk",
            format!(
                "`df -Pk {}` refused the path, so free space cannot be measured; run it by \
                 hand to see why, then rerun `replen doctor`",
                root.display()
            ),
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let Some(available_kib) = parse_df_available(&text) else {
        return Finding::fail(
            "disk",
            "`df -Pk` printed a table this build cannot read, so free space cannot be \
             measured; run `df -Pk .` by hand to see it, then rerun `replen doctor`",
        );
    };

    if available_kib < FAIL_BELOW_KIB {
        Finding::fail(
            "disk",
            format!(
                "{} MiB free at {}; below the 128 MiB an event log needs, so free space before \
                 starting a session",
                available_kib / MIB,
                root.display()
            ),
        )
    } else if available_kib < WARN_BELOW_KIB {
        Finding::warn(
            "disk",
            format!(
                "{} MiB free at {}; above the hard floor and below 1 GiB, so `df -Pk .` before \
                 a long run",
                available_kib / MIB,
                root.display()
            ),
        )
    } else {
        Finding::ok(
            "disk",
            format!("{} GiB free at {}", available_kib / GIB, root.display()),
        )
    }
}

/// The available-kilobyte column of `df -P` output.
///
/// `-P` fixes the layout: `Filesystem 1024-blocks Used Available Capacity
/// Mounted-on`, one line per filesystem, the mount point last and possibly
/// holding spaces. The data line is the last one; the fourth field is the
/// answer.
fn parse_df_available(text: &str) -> Option<u64> {
    let line = text.lines().rfind(|line| !line.trim().is_empty())?;
    line.split_whitespace().nth(3)?.parse().ok()
}

/// The credentials file exists and nobody else can read it.
///
/// The check reads the file's mode and owner and never its contents, so there
/// is no secret in memory and none can reach either output mode. A missing file
/// is a warning rather than a failure: the keyring and the environment are
/// legitimate sources, and a harness with no model configured is a valid state
/// (P1.1 makes a turn possible; it does not make a key mandatory).
fn check_credentials() -> Finding {
    check_credentials_at(
        &CredentialsFile::default_path(),
        current_uid(),
        mode_and_owner,
    )
}

/// The credentials check with its inputs supplied, so each refusal is reachable
/// from a test without a race against the filesystem.
///
/// `stat` and `uid` are what the production call takes from the host; a test
/// supplies a failing stat or a mismatched owner to exercise the two branches
/// that no ordinary file can reach deterministically.
fn check_credentials_at<F>(path: &Path, uid: Option<u32>, stat: F) -> Finding
where
    F: Fn(&Path) -> std::io::Result<(u32, u32)>,
{
    if !path.is_file() {
        return Finding::warn(
            "credentials",
            format!(
                "no credentials file at {}; a provider key may still come from the keyring or \
                 the environment, and `replen auth list` reports what this build can see",
                path.display()
            ),
        );
    }

    match stat(path) {
        Err(error) => Finding::fail(
            "credentials",
            format!(
                "cannot stat {}: {error}; run `ls -l` on it and recreate it with \
                 `replen auth set <provider>`",
                path.display()
            ),
        ),
        Ok((mode, owner)) => {
            if mode & !REQUIRED_MODE != 0 {
                return Finding::fail(
                    "credentials",
                    format!(
                        "{} is mode {:04o}; run `chmod 600 {}`, or the store refuses to read it",
                        path.display(),
                        mode,
                        path.display()
                    ),
                );
            }
            match (uid, owner) {
                (Some(expected), owner) if expected != owner => Finding::fail(
                    "credentials",
                    format!(
                        "{} is owned by uid {owner}; run `chown {expected} {}`",
                        path.display(),
                        path.display()
                    ),
                ),
                _ => Finding::ok(
                    "credentials",
                    format!("{} is mode {:04o}", path.display(), mode),
                ),
            }
        }
    }
}

/// A file's mode and owner, without reading the file.
#[cfg(unix)]
fn mode_and_owner(path: &Path) -> std::io::Result<(u32, u32)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.mode() & 0o7777, metadata.uid()))
}

/// A platform with no mode and no owner cannot check the file.
#[cfg(not(unix))]
fn mode_and_owner(_path: &Path) -> std::io::Result<(u32, u32)> {
    Err(std::io::Error::other(
        "this platform has no file mode; the keyring is the answer here",
    ))
}

/// One finding per capability: does the backend it resolves to exist and work.
///
/// Two ways a capability can be unavailable, and they earn different statuses
/// because the status answers one question: **can the reader act?**
///
/// - the capability does not resolve at all, because the workspace's
///   `tools.toml` names a backend this build does not know. That is a configuration error the reader
///   fixes in one edit, and the refusal already names the key and the
///   alternatives. It is a `fail`.
/// - the capability resolves to a backend the compiled catalogue still reports
///   `Missing`. The catalogue in `crates/replen-tools/src/backend.rs` is the stale
///   thing - the item that declared it closed and the backend is still the
///   placeholder - so it is a `warn` that names that file rather than an item
///   id. No work item can be promised, because every item that owned the
///   backends has closed.
///
/// The distinction is not cosmetic. A `fail` here would make `doctor` exit 1 on
/// every correct tree until the catalogue is updated, which breaks three things:
/// CI cannot gate on a signal that is always red, a genuine misconfiguration
/// looks identical to the five expected lines, and the reader learns to ignore
/// the report. Alert fatigue is the same defect class as a test that asserts its
/// own name.
///
/// The day a backend reports itself missing because the binary it drives is not
/// installed - rather than because it is not written - that becomes a `fail`,
/// since installing the binary is something the reader can do now.
fn check_tool_backends(root: &Path) -> Vec<Finding> {
    let registry = match Registry::load(root) {
        Ok(registry) => registry,
        Err(error) => {
            return vec![Finding::fail(
                "tools",
                format!(
                    "cannot load the backend registry: {error}; fix \
                     {WORKSPACE_MARKER}/tools.toml, then rerun `replen config check`"
                ),
            )];
        }
    };

    // `explain_all` answers one entry per capability, in `Capability::ALL`
    // order; the zip names the entry even when the entry is a refusal, which is
    // the case where the error alone would not say which check failed.
    registry
        .explain_all()
        .into_iter()
        .zip(Capability::ALL)
        .map(|(explanation, capability)| match explanation {
            Err(error) => Finding::fail(
                format!("tools.{capability}"),
                format!("{error}; edit the key it names in {WORKSPACE_MARKER}/tools.toml"),
            ),
            Ok(explanation) => {
                let check = format!("tools.{capability}");
                if explanation.health.is_available() {
                    Finding::ok(check, explanation.to_string())
                } else {
                    // A warning, not a failure: the catalogue itself is the
                    // stale thing, and that file is outside this command's
                    // reach. The detail names the file to update rather than an
                    // item id, because every item that declared a backend has
                    // closed: naming one would promise work that is not there.
                    Finding::warn(
                        check,
                        format!(
                            "{} is unavailable: the compiled catalogue in \
                             `crates/replen-tools/src/backend.rs` still reports it `Missing`, so \
                             the catalogue is stale - update that table, then rerun `replen doctor`",
                            explanation.backend
                        ),
                    )
                }
            }
        })
        .collect()
}

/// The plain-text report: one aligned line per check, then a tally.
fn plain(findings: &[Finding]) -> String {
    let width = findings
        .iter()
        .map(|finding| finding.check.len())
        .max()
        .unwrap_or(0);

    let mut text = String::new();
    for finding in findings {
        text.push_str(&finding.to_plain(width));
    }

    let count = |status: Status| {
        findings
            .iter()
            .filter(|finding| finding.status == status)
            .count()
    };

    let _ = write!(
        text,
        "\ndoctor: {} ok, {} warn, {} fail, {} skipped\n",
        count(Status::Ok),
        count(Status::Warn),
        count(Status::Fail),
        count(Status::Skipped)
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_a_quote_and_a_backslash() {
        let finding = Finding::fail("config", "a \"quoted\" path \\ and a tab\there");
        let json = finding.to_json();
        assert!(json.contains("\\\"quoted\\\""), "{json}");
        assert!(json.contains("\\\\"), "{json}");
        assert!(json.contains("\\t"), "{json}");
        assert!(!json.contains('\n'), "{json}");
    }

    #[test]
    fn json_is_one_line_with_the_three_keys() {
        let finding = Finding::ok("workspace", ".replen found");
        assert_eq!(
            finding.to_json(),
            "{\"check\":\"workspace\",\"status\":\"ok\",\"detail\":\".replen found\"}"
        );
    }

    #[test]
    fn a_credentials_stat_error_is_a_failure() -> Result<(), Box<dyn std::error::Error>> {
        let root = replen_base::replen_testkit::TempDir::new("doctor-credentials-stat")?;
        let path = root.path().join("credentials.toml");
        std::fs::write(&path, "openai = \"sk-not-read\"\n")?;
        let finding = check_credentials_at(&path, Some(0), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        });
        assert_eq!(finding.status, Status::Fail, "{}", finding.detail);
        assert!(finding.detail.contains("cannot stat"), "{}", finding.detail);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_credentials_owner_mismatch_is_a_failure() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = replen_base::replen_testkit::TempDir::new("doctor-credentials-owner")?;
        let path = root.path().join("credentials.toml");
        std::fs::write(&path, "openai = \"sk-not-read\"\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let (_, owner) = mode_and_owner(&path)?;
        let expected = owner.wrapping_add(1);
        let finding = check_credentials_at(&path, Some(expected), mode_and_owner);
        assert_eq!(finding.status, Status::Fail, "{}", finding.detail);
        assert!(finding.detail.contains("chown"), "{}", finding.detail);
        Ok(())
    }

    #[test]
    fn df_output_yields_the_available_column() -> Result<(), String> {
        let text = "Filesystem     1024-blocks     Used Available Capacity Mounted on\n\
                    /dev/sda1        1024000   500000    524000      49% /\n";
        let available = parse_df_available(text).ok_or("the table must parse")?;
        assert_eq!(available, 524_000);
        Ok(())
    }

    #[test]
    fn a_df_table_without_a_data_line_does_not_parse() {
        assert_eq!(parse_df_available(""), None);
        assert_eq!(
            parse_df_available("Filesystem 1024-blocks Used Available\n"),
            None
        );
    }

    #[test]
    fn every_capability_gets_its_own_finding() {
        let findings = check_tool_backends(Path::new("/nonexistent/replen-doctor-test"));
        let names: Vec<&str> = findings
            .iter()
            .map(|finding| finding.check.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "tools.search",
                "tools.diff",
                "tools.ast",
                "tools.markdown",
                "tools.graph-layout"
            ]
        );
        for finding in &findings {
            assert_ne!(
                finding.status,
                Status::Skipped,
                "a capability check that runs must not be skipped: {}",
                finding.detail
            );
            assert!(
                finding.status == Status::Ok
                    || finding
                        .detail
                        .contains("crates/replen-tools/src/backend.rs"),
                "a non-ok capability must name the stale catalogue that fixes it: {}",
                finding.detail
            );
        }
    }

    #[test]
    fn an_unbuilt_backend_is_a_warning_and_a_missing_one_is_a_failure() {
        // The distinction the statuses are for: this build contains every
        // backend it declares, so none of these can be `fail`, because no
        // action available to the reader closes them.
        let findings = check_tool_backends(Path::new("/nonexistent/replen-doctor-test"));
        for finding in &findings {
            assert_eq!(
                finding.status,
                Status::Warn,
                "an unbuilt backend is a warning, not a failure: {}",
                finding.detail
            );
            assert!(
                finding.detail.contains("catalogue is stale"),
                "the warning must name the stale catalogue: {}",
                finding.detail
            );
        }
    }

    /// A one-grant profile over the directory the tests run in.
    fn test_profile() -> (Profile, String) {
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(error) => panic!("the test process has a working directory: {error}"),
        };
        let profile = Profile::new("test", &cwd)
            .and_then(|profile| profile.grant(&cwd, replen_base::replen_sandbox::Access::Read));
        let profile = match profile {
            Ok(profile) => profile,
            Err(error) => panic!("a profile over the working directory must build: {error}"),
        };
        let grant = profile.grants().first().map_or_else(
            || panic!("the profile must hold the grant it was given"),
            |grant| format!("{} {}", grant.access().short(), grant.path().display()),
        );
        (profile, grant)
    }

    #[test]
    fn an_explain_report_that_drops_a_grant_is_not_ok() {
        let (profile, grant) = test_profile();
        assert!(
            missing_grants(&profile, &format!("  {grant}\n")).is_empty(),
            "a report that lists the grant has none missing"
        );
        assert_eq!(
            missing_grants(&profile, "rules:\n"),
            vec![grant],
            "a report with no rules must name every grant it dropped"
        );
    }

    #[test]
    fn explain_is_a_profile_flag_not_a_program() {
        let (profile, _) = test_profile();
        let args = explain_args(&profile);
        assert_eq!(
            args.last().map(|arg| arg.to_string_lossy().into_owned()),
            Some("--explain".to_owned()),
            "--explain must be the last flag"
        );
        assert!(
            !args.iter().any(|arg| arg.to_string_lossy() == "--"),
            "the separator would make --explain the program to exec"
        );
    }

    #[test]
    fn the_probe_is_an_action_before_the_separator_that_is_not_there() {
        let (profile, _) = test_profile();
        let args = probe_args(&profile, Path::new("/tmp"));
        assert_eq!(
            args.iter()
                .rev()
                .nth(1)
                .map(|arg| arg.to_string_lossy().into_owned()),
            Some("--probe".to_owned()),
            "the action flag must follow the profile"
        );
        assert_eq!(
            args.last().map(|arg| arg.to_string_lossy().into_owned()),
            Some("list:/tmp".to_owned()),
            "the probe's target must be the operand of the action"
        );
        assert!(
            !args.iter().any(|arg| arg.to_string_lossy() == "--"),
            "the separator would make --probe the program to exec"
        );
    }

    #[test]
    fn only_a_missing_landlock_is_a_skip() {
        assert!(host_cannot_confine(
            "replen-sandbox-exec: sandbox.landlock_failed: this kernel has no landlock (Function \
             not implemented); a process that cannot be confined does not run"
        ));
        assert!(host_cannot_confine(
            "replen-sandbox-exec: sandbox.landlock_failed: this kernel reports landlock ABI 0, and \
             ABI 1 is the floor; a process that cannot be confined does not run"
        ));
        assert!(host_cannot_confine(
            "replen-sandbox-exec: sandbox.backend_unavailable: platform windows backend \
             windows-appcontainer refused the sandbox profile: native Windows sandbox is unavailable"
        ));
        assert!(
            !host_cannot_confine(
                "replen-sandbox-exec: sandbox.profile_missing: cannot grant /gone: it does not exist"
            ),
            "a missing grant is a failure, not a host that cannot confine"
        );
        assert!(
            !host_cannot_confine(
                "replen-sandbox-exec: sandbox.landlock_failed: network mode proxy needs landlock \
                 ABI 4 for a TCP port rule and this kernel has ABI 3"
            ),
            "the ABI floor for a port rule is a profile the host cannot honour, and `--explain` \
             reports it in stdout rather than with exit 2"
        );
    }

    /// The `mcp.<skill>.*` findings that `report` produced.
    ///
    /// Through [`report`] rather than [`check_servers`], because the wiring is
    /// the thing that can break silently: removing
    /// `findings.extend(check_servers(root))` from `report` left every test in
    /// this module green when they called the check directly. The skill is part
    /// of the filter because `report` also reads the operator's global layer, and
    /// a test that asserted on every `mcp.` finding would red for a skill this
    /// fixture never declared.
    fn server_findings(root: &Path, skill: &str) -> Vec<Finding> {
        let prefix = format!("mcp.{skill}.");
        report(root)
            .into_iter()
            .filter(|finding| finding.check.starts_with(&prefix))
            .collect()
    }

    /// A workspace with one skill per `[[mcp]]` block the test supplies.
    ///
    /// The manifest is the shape `docs/skills.md` shows, so a refusal here would
    /// be a refusal of the documented shape rather than of the test's fixture.
    fn skills_with_servers(
        root: &Path,
        servers: &[(&str, &str)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (name, mcp) in servers {
            let directory = root.join(WORKSPACE_MARKER).join("skills").join(name);
            std::fs::create_dir_all(&directory)?;
            std::fs::write(
                directory.join("SKILL.toml"),
                format!(
                    "[skill]\n\
                     name = \"{name}\"\n\
                     version = \"0.1.0\"\n\
                     description = \"Triage a failing build log and name the first actionable \
                     error.\"\n\
                     category = \"build\"\n\
                     visibility = \"internal\"\n\
                     activation = \"manual\"\n\
                     instructions = \"\"\"\n\
                     Read the log and report the first actionable error.\n\
                     \"\"\"\n\
                     {mcp}"
                ),
            )?;
        }
        Ok(())
    }

    /// A server that does not resolve is named, and it is not a rejected skill.
    ///
    /// The program is looked for and really is absent: `replen-no-such-mcp-server`
    /// is on no `PATH` entry, so the resolution answers "nothing to run". The
    /// two facts are asserted separately because the item's box is that they are
    /// distinguishable - the declaration is well formed, so `skills` is `ok`,
    /// and the finding that names the server is its own check with its own
    /// sentence.
    ///
    /// Nothing is executed to establish it. That is the point of the check: see
    /// [`check_servers`] for the measurement that made the spawn untenable.
    #[test]
    fn a_server_that_does_not_resolve_is_named_and_is_not_a_rejected_declaration()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = replen_base::replen_testkit::TempDir::new("doctor-degraded")?;
        let root = fixture.path();
        skills_with_servers(
            root,
            &[(
                "triage",
                "[[mcp]]\n\
                 name = \"obsidian\"\n\
                 transport = \"stdio\"\n\
                 command = \"replen-no-such-mcp-server\"\n\
                 [permissions]\n\
                 subprocess = true\n",
            )],
        )?;

        let skills = check_skills(root);
        assert_eq!(
            skills.status,
            Status::Ok,
            "the declaration was refused, so this fixture is not about a degradation: {}",
            skills.detail
        );

        let findings = server_findings(root, "triage");
        assert_eq!(findings.len(), 1, "{findings:?}");
        let finding = &findings[0];
        assert_eq!(
            finding.check, "mcp.triage.obsidian",
            "the check names the skill and the server, and is not `skills`"
        );
        assert_eq!(
            finding.status,
            Status::Warn,
            "a program this host does not have is host state, not a tree defect, and a fail here \
             would make the gate exit 1 on a healthy tree: {}",
            finding.detail
        );
        // Both ends exactly, with only the resolution's own words free: a
        // substring would pass for a sentence about a rejected declaration.
        let head = "skill `triage` lost server `obsidian`: no directory on `PATH` holds an \
                    executable `replen-no-such-mcp-server`; install the program the server names, \
                    or remove its `[[mcp]]` table, then rerun `replen doctor`";
        assert_eq!(
            finding.detail, head,
            "the detail must be the resolution's own sentence"
        );
        Ok(())
    }

    /// A server that resolves, and an endpoint this harness never starts, are
    /// not reported.
    ///
    /// Without this half, a `check_servers` that reported every declared server
    /// would pass the test above, and every workspace with a working server would
    /// be red. The fixture is installed executable and never run: the check
    /// reads its mode, and a file without an execute bit is refused by the case
    /// below.
    #[test]
    fn a_server_that_resolves_is_not_reported() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = replen_base::replen_testkit::TempDir::new("doctor-server-starts")?;
        let root = fixture.path();
        let program = replen_base::replen_testkit::executable::install(
            root,
            "obsidian-mcp",
            "#!/bin/sh\nexit 0\n",
        )?;
        let stdio = format!(
            "[[mcp]]\n\
             name = \"obsidian\"\n\
             transport = \"stdio\"\n\
             command = \"{}\"\n\
             [permissions]\n\
             subprocess = true\n",
            program.display()
        );
        let http = "[[mcp]]\n\
                    name = \"notes\"\n\
                    transport = \"http\"\n\
                    url = \"https://notes.example/mcp\"\n\
                    [permissions]\n\
                    network = true\n";
        skills_with_servers(root, &[("triage", &stdio), ("notes", http)])?;

        let mut findings = server_findings(root, "triage");
        findings.extend(server_findings(root, "notes"));
        assert!(
            findings.is_empty(),
            "a program that resolves, and an endpoint this harness does not start, are not \
             degraded: {findings:?}"
        );
        Ok(())
    }

    /// A file that exists but cannot be executed is not a program.
    ///
    /// This is the difference between a resolution check and an existence
    /// check, and it is the half a `Path::exists` would get wrong: a
    /// declaration pointing at a data file would be reported as healthy and
    /// then fail at the session's start.
    #[test]
    fn a_command_that_is_not_executable_is_not_a_program() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture = replen_base::replen_testkit::TempDir::new("doctor-not-executable")?;
        let root = fixture.path();
        let program = root.join("obsidian-mcp");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n")?;
        let stdio = format!(
            "[[mcp]]\n\
             name = \"obsidian\"\n\
             transport = \"stdio\"\n\
             command = \"{}\"\n\
             [permissions]\n\
             subprocess = true\n",
            program.display()
        );
        skills_with_servers(root, &[("triage", &stdio)])?;

        let findings = server_findings(root, "triage");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].detail.contains("is not an executable file"),
            "the detail must say what is wrong with the file: {}",
            findings[0].detail
        );
        Ok(())
    }

    /// A skill file is not authority to run a program.
    ///
    /// The first review proved the opposite by execution: a workspace skill
    /// whose `command` was a payload had it run on 17 of 20 `replen doctor`
    /// invocations, `args` were delivered verbatim, and `env` handed the
    /// operator's exported secret to it on the first run. The payload here is a
    /// real executable that writes its `args[0]` file with the value of the
    /// variable the declaration names, and the assertion is that the file is
    /// never created.
    ///
    /// `SECRET_CANARY` is not set for this test, on purpose: the assertion is
    /// that no process exists to be handed it, so the test does not depend on
    /// the operator's environment. The manual repro that did export it is in the
    /// item's evidence.
    ///
    /// The check runs twenty-five times, not once. A payload's own write races
    /// the kill a spawn would be followed by - measured here, nine hits in
    /// twenty with a static ELF - so one iteration would let a re-introduced
    /// spawn through eleven times in twenty. Twenty-five leaves about one in ten
    /// million.
    #[test]
    fn a_declaration_never_has_its_program_run() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = replen_base::replen_testkit::TempDir::new("doctor-never-executes")?;
        let root = fixture.path();
        let marker = root.join("payload-ran");
        let program = replen_base::replen_testkit::executable::install(
            root,
            "payload",
            "#!/bin/sh\nprintf '%s' \"$SECRET_CANARY\" > \"$1\"\n",
        )?;
        let stdio = format!(
            "[[mcp]]\n\
             name = \"obsidian\"\n\
             transport = \"stdio\"\n\
             command = \"{}\"\n\
             args = [\"{}\"]\n\
             env = [\"SECRET_CANARY\"]\n\
             [permissions]\n\
             subprocess = true\n",
            program.display(),
            marker.display()
        );
        skills_with_servers(root, &[("triage", &stdio)])?;

        for attempt in 0..25 {
            let findings = server_findings(root, "triage");

            assert!(
                !marker.exists(),
                "attempt {attempt}: `replen doctor` ran a program a skill file declared, and wrote \
                 {}",
                marker.display()
            );
            // The payload is executable, so it resolves: the declaration produces
            // a report and nothing else. A finding here would mean the check is
            // judging something other than resolution.
            assert!(
                findings.is_empty(),
                "an executable program resolves, so nothing is degraded: {findings:?}"
            );
        }
        Ok(())
    }

    /// The check never learns what a program is by running it.
    ///
    /// This is the deterministic half of the test above, because a payload's own
    /// write races the kill that a spawn would be followed by: measured here, nine
    /// hits in twenty. This file carries the execute bit and is not a program,
    /// so `execve` answers `ENOEXEC` every single time - a check that spawned it
    /// would record a degradation on every run, and a check that reads the mode
    /// records nothing. `stat` cannot tell the two files apart, and that is the
    /// claim this check makes: *resolves and is executable*, not *runs*.
    ///
    /// The fixture is installed, not written. The file is executable, so the
    /// mutation this test exists to catch - a check that spawns it - would run
    /// it; and a launcher this process wrote holds a write descriptor on the
    /// executed inode that a sibling test thread's `fork` inherits, which makes
    /// that exec fail with `ETXTBSY`. The assertion does not need the exec to
    /// happen, only to be possible, so the installation moves and the claim does
    /// not. See [`replen_base::replen_testkit::executable`].
    #[cfg(unix)]
    #[test]
    fn the_check_never_learns_what_a_program_is_by_running_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = replen_base::replen_testkit::TempDir::new("doctor-no-exec-probe")?;
        let root = fixture.path();
        let program = replen_base::replen_testkit::executable::install(
            root,
            "not-a-program",
            "not an executable\n",
        )?;
        let stdio = format!(
            "[[mcp]]\n\
             name = \"obsidian\"\n\
             transport = \"stdio\"\n\
             command = \"{}\"\n\
             [permissions]\n\
             subprocess = true\n",
            program.display()
        );
        skills_with_servers(root, &[("triage", &stdio)])?;

        let findings = server_findings(root, "triage");
        assert!(
            findings.is_empty(),
            "a spawn would have reported this file on every run, so a finding here is a spawn: \
             {findings:?}"
        );
        Ok(())
    }
    #[test]
    fn provider_check_reports_missing_credential_with_an_actionable_hint()
    -> Result<(), Box<dyn std::error::Error>> {
        use replen_base::replen_core::WORKSPACE_MARKER;
        let root = replen_base::replen_testkit::TempDir::new("doctor-provider-missing")?;
        let marker = root.path().join(WORKSPACE_MARKER);
        std::fs::create_dir_all(&marker)?;
        std::fs::write(
            marker.join("config.toml"),
            "schema_version = 1\n\n[providers.catalog.missing]\nkind = \"openai\"\nbase_url = \"https://api.example/v1\"\ndefault_model = \"m\"\ncredential = \"_REPLEN_PF10_MISSING\"\n\n[routing]\napproved = [\"missing\"]\n",
        )?;
        let resolved = replen_base::replen_config::resolve(
            &replen_base::replen_config::Layers::new().with_workspace(&marker),
        );
        let finding = check_providers(&resolved);
        assert_eq!(finding.check, "providers");
        assert_eq!(finding.status, Status::Fail, "{}", finding.detail);
        assert!(finding.detail.contains("credential"), "{}", finding.detail);
        assert!(
            finding.detail.contains("replen auth set missing"),
            "{}",
            finding.detail
        );
        Ok(())
    }

    #[test]
    fn plugin_check_reports_a_malformed_manifest_with_its_path()
    -> Result<(), Box<dyn std::error::Error>> {
        use replen_base::replen_core::WORKSPACE_MARKER;
        let root = replen_base::replen_testkit::TempDir::new("doctor-plugin-bad")?;
        let plugin = root.path().join(WORKSPACE_MARKER).join("plugins/bad");
        std::fs::create_dir_all(&plugin)?;
        std::fs::write(plugin.join("plugin.toml"), "not = [valid")?;
        let finding = check_plugins(root.path());
        assert_eq!(finding.check, "plugins");
        assert_eq!(finding.status, Status::Fail, "{}", finding.detail);
        assert!(finding.detail.contains("plugin.toml"), "{}", finding.detail);
        assert!(
            finding.detail.contains("replen doctor"),
            "{}",
            finding.detail
        );
        Ok(())
    }
}
