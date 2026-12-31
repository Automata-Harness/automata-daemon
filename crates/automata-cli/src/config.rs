//! `automata config`: inspect, validate and edit the layered configuration.
//!
//! Three verbs:
//!
//! - `automata config explain <key>` prints the effective value, the layer that set
//!   it, and the lower layers it overrode. A child of an open map that no layer
//!   sets answers `unset` with the file a write would create it in, so the CLI
//!   and the daemon's `config.explain` agree about a key both can write.
//! - `automata config check` resolves every layer and reports whether the
//!   configuration is readable.
//! - `automata config set <key> <value>` writes one key in one layer. The workspace
//!   layer is the default; `--global` writes the user's layer, because a person
//!   at a shell is not the surface handed to someone else (ADR-0012 decision 4).
//!   The project layer is not a write target, and a key path that names the
//!   credentials store is refused by name: adding a credential stays
//!   `automata auth set`.
//!
//! `check` takes `--unknown-key-fails`, which is what the evidence for F0.4
//! runs: it plants a document with an unknown key and asserts that the refusal
//! names the file, the line and the key. It exists so that the claim "an
//! unknown key is an error" is a command with an exit code rather than a
//! sentence in a document.
//!
//! `explain` and `check` write only to stdout and stderr; even the
//! `--unknown-key-fails` proof parses its document in memory, so checking a
//! configuration never writes to the workspace or to a scratch directory. `set`
//! writes the layer it was asked for, through the
//! same surgical writer the daemon uses, so a comment block cannot be lost and
//! a failed write leaves the file as it was.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use automata_config::{
    BootstrapError, ConfigError, Document, Explanation, Layer, Layers, Origin, SettingValue,
    WriteError, Writer, defaults_table, ensure_global, ensure_startup_for, ensure_workspace,
    known_paths, parse_value, resolve, schema_export,
};

use crate::output;

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Explain one key.
    Explain {
        /// The dotted key.
        key: String,
    },
    /// Resolve every layer and report.
    Check {
        /// Whether to also prove that an unknown key is refused.
        unknown_key_fails: bool,
    },
    /// Write one key in one layer.
    Set {
        /// The dotted key.
        key: String,
        /// The value as the operator typed it.
        value: String,
        /// The layer to write.
        layer: Layer,
    },
    /// Create the minimal canonical pair in the workspace or global layer.
    Generate {
        /// Write the global layer instead of the workspace layer.
        global: bool,
    },
    /// Run startup migration/generation across global, existing ancestors and
    /// the active workspace layer.
    Migrate {
        /// Limit migration to the global layer.
        global: bool,
        /// Migrate the legacy `$XDG_CONFIG_HOME/automata` global directory.
        legacy_global: bool,
    },
    /// Print the values the layers override relative to built-in defaults.
    Diff,
    /// Print the versioned JSON Schema for config or permissions.
    Schema {
        /// Export the policy (`permissions.toml`) schema instead.
        permissions: bool,
    },
    /// Print the usage text.
    Help,
}

/// Why the command line did not parse.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(
    /// What to tell the operator.
    pub String,
);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The usage text.
pub const USAGE: &str = "\
usage: automata config <verb> [options]

verbs:
  explain <key>        print the effective value, the layer that set it, and
                       the values it overrode
  check | validate     resolve every layer and report whether it is readable
  set <key> <value>    write one key in the workspace layer, or in the global
                       layer with --global; the value is TOML-shaped, so
                       `false`, `90` and a list are typed, and a bare word is
                       a string
  generate             create the minimal canonical config.toml and
                       permissions.toml pair (global with --global)
  migrate              migrate legacy split files and generate missing files
                       across global, existing ancestor and active workspace
                       layers; --legacy-global moves $XDG_CONFIG_HOME/automata
                       into the canonical global layer
  diff                 print keys the layers override against built-in defaults
  schema --json        print the JSON Schema for config.toml (use --permissions
                       for permissions.toml)

options:
  --root <dir>         the workspace root (default: the current directory)
  --project <name>     add a project layer, <root>/<marker>/projects/<name>
  --global             (set|generate|migrate) target the user's layer
  --legacy-global      (migrate) move the legacy XDG global config into the
                       canonical global layer
  --set <key>=<value>  a session flag, the highest layer; repeatable
  --unknown-key-fails  (check) prove that an unknown key is refused
  --json               (schema) emit the versioned JSON Schema
  --permissions        (schema) emit the permissions.toml schema
  -h, --help           this text
";

/// Everything the command line contributed.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// The verb.
    pub command: Command,
    /// The workspace root.
    pub root: PathBuf,
    /// The project layer, when one was named.
    pub project: Option<String>,
    /// The session flags, as `key=value`.
    pub flags: Vec<(String, String)>,
}

/// Parse the arguments after `automata`.
///
/// A flag is taken as `key=value`; a flag without `=` is a usage error rather
/// than a flag with an empty value, because the second is never what was meant.
///
/// # Errors
///
/// [`UsageError`] naming the flag or the missing verb when the words after
/// `automata config` do not parse.
pub fn parse<I, S>(args: I) -> Result<Invocation, UsageError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());

    let mut root: Option<PathBuf> = None;
    let mut project: Option<String> = None;
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut unknown_key_fails = false;
    let mut global = false;
    let mut legacy_global = false;
    let mut json_out = false;
    let mut permissions_schema = false;
    let mut positional: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => {
                return Ok(Invocation {
                    command: Command::Help,
                    root: root.unwrap_or_else(current_dir),
                    project,
                    flags,
                });
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--root needs a directory".to_owned()))?;
                root = Some(PathBuf::from(value.as_ref()));
            }
            "--project" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--project needs a name".to_owned()))?;
                project = Some(value.as_ref().to_owned());
            }
            "--set" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--set needs key=value".to_owned()))?;
                flags.push(split_flag(value.as_ref())?);
            }
            "--unknown-key-fails" => unknown_key_fails = true,
            "--global" => global = true,
            "--legacy-global" => legacy_global = true,
            "--json" => json_out = true,
            "--permissions" => permissions_schema = true,
            other if other.starts_with("--") => {
                return Err(UsageError(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_owned()),
        }
    }

    let schema = match (json_out, permissions_schema) {
        (true, true) => SchemaOutput::JsonPermissions,
        (true, false) => SchemaOutput::Json,
        (false, true) => SchemaOutput::Permissions,
        (false, false) => SchemaOutput::None,
    };
    let modes = Modes {
        unknown_key_fails,
        global,
        legacy_global,
        schema,
    };
    let command = resolve_verb(
        verb.as_deref(),
        positional,
        project.as_ref(),
        &flags,
        &modes,
    )?;

    if legacy_global && !matches!(command, Command::Migrate { .. }) {
        return Err(UsageError(
            "--legacy-global is only valid with `automata config migrate`".to_owned(),
        ));
    }
    Ok(Invocation {
        command,
        root: root.unwrap_or_else(current_dir),
        project,
        flags,
    })
}

/// The switches collected by `parse` that change what a verb means.
struct Modes {
    unknown_key_fails: bool,
    global: bool,
    legacy_global: bool,
    schema: SchemaOutput,
}

/// The schema output the `--json` and `--permissions` flags select.
#[derive(Clone, Copy)]
enum SchemaOutput {
    None,
    Json,
    Permissions,
    JsonPermissions,
}

impl SchemaOutput {
    const fn json(self) -> bool {
        matches!(self, Self::Json | Self::JsonPermissions)
    }

    const fn permissions(self) -> bool {
        matches!(self, Self::Permissions | Self::JsonPermissions)
    }
}

/// Turn the verb and the words collected for it into one [`Command`].
fn resolve_verb(
    verb: Option<&str>,
    positional: Vec<String>,
    project: Option<&String>,
    flags: &[(String, String)],
    modes: &Modes,
) -> Result<Command, UsageError> {
    match verb {
        Some("explain") => {
            let key = positional.into_iter().next().ok_or_else(|| {
                UsageError("explain needs a key, for example `git.history`".to_owned())
            })?;
            Ok(Command::Explain { key })
        }
        Some("check" | "validate" | "doctor") => Ok(Command::Check {
            unknown_key_fails: modes.unknown_key_fails,
        }),
        Some("set") => set_command(
            positional,
            project,
            flags,
            if modes.global {
                Layer::Global
            } else {
                Layer::Workspace
            },
        ),
        Some("generate") => {
            if !positional.is_empty() {
                return Err(UsageError(
                    "generate takes no positional arguments".to_owned(),
                ));
            }
            Ok(Command::Generate {
                global: modes.global,
            })
        }
        Some("migrate") => {
            if !positional.is_empty() {
                return Err(UsageError(
                    "migrate takes no positional arguments".to_owned(),
                ));
            }
            Ok(Command::Migrate {
                global: modes.global,
                legacy_global: modes.legacy_global,
            })
        }
        Some("diff") => {
            if !positional.is_empty() {
                return Err(UsageError("diff takes no positional arguments".to_owned()));
            }
            Ok(Command::Diff)
        }
        Some("schema") => {
            if !positional.is_empty() {
                return Err(UsageError(
                    "schema takes no positional arguments".to_owned(),
                ));
            }
            if !modes.schema.json() {
                return Err(UsageError(
                    "schema needs --json (JSON is only for schemas and machine output)".to_owned(),
                ));
            }
            Ok(Command::Schema {
                permissions: modes.schema.permissions(),
            })
        }
        Some("-h" | "--help") => Ok(Command::Help),
        Some(other) => Err(UsageError(format!("unknown verb `{other}`"))),
        // A verb that was named without its subcommand did nothing, so it must
        // not exit 0: `automata config` alone printed a help screen and reported
        // success, which reads as "the configuration is fine".
        None => Err(UsageError(
            "config needs a verb: `automata config explain <key>` or `automata config check`"
                .to_owned(),
        )),
    }
}
/// Build the `set` command from its positionals and flags.
fn set_command(
    positional: Vec<String>,
    project: Option<&String>,
    flags: &[(String, String)],
    layer: Layer,
) -> Result<Command, UsageError> {
    let mut positional = positional.into_iter();
    let key = positional
        .next()
        .ok_or_else(|| UsageError("set needs a key, for example `git.history`".to_owned()))?;
    let value = positional.next().ok_or_else(|| {
        UsageError(format!(
            "set needs a value after `{key}`, for example `automata config set {key} squash`"
        ))
    })?;
    if positional.next().is_some() {
        return Err(UsageError(
            "set takes one key and one value; quote a value that contains spaces".to_owned(),
        ));
    }
    if project.is_some() {
        return Err(UsageError(
            "a project layer is not a write target: `set` writes the workspace layer, \
             or the global layer with --global"
                .to_owned(),
        ));
    }
    if !flags.is_empty() {
        return Err(UsageError(
            "`--set` is a session flag for `explain` and `check`; `config set` takes the \
             key and value as arguments"
                .to_owned(),
        ));
    }
    Ok(Command::Set { key, value, layer })
}

/// Split `key=value` into its two halves.
fn split_flag(flag: &str) -> Result<(String, String), UsageError> {
    match flag.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_owned(), value.to_owned())),
        _ => Err(UsageError(format!(
            "`--set {flag}` is not key=value, for example `--set git.history=squash`"
        ))),
    }
}

/// The current directory, or `.` when it cannot be read.
fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Build the layer set an invocation describes.
#[must_use]
pub fn layers(invocation: &Invocation) -> Layers {
    let mut layers = Layers::discover(&invocation.root, invocation.project.as_deref());
    for (key, value) in &invocation.flags {
        layers.set(key.clone(), value.clone());
    }
    layers
}

/// Run the command and return the process exit code.
///
/// Exit codes: 0 success, 1 the configuration is wrong, 2 the command could
/// not run. The distinction matters: 1 means the operator's configuration is
/// wrong, 2 means the tool could not answer the question at all. A usage error
/// is 2, the same as every other verb: a command line that did not parse never
/// reached the configuration.
pub fn run(invocation: &Invocation) -> ExitCode {
    match &invocation.command {
        Command::Help => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        Command::Explain { key } => match explain(invocation, key) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                output::err(&format!("automata config explain: {error}\n"));
                ExitCode::FAILURE
            }
        },
        Command::Check { unknown_key_fails } => finish_report(
            "check",
            check(
                invocation,
                if *unknown_key_fails {
                    UnknownKeyCheck::Fail
                } else {
                    UnknownKeyCheck::Allow
                },
            ),
            ExitCode::FAILURE,
        ),
        Command::Set { key, value, layer } => finish_report(
            "set",
            set(invocation, key, value, *layer),
            ExitCode::FAILURE,
        ),
        Command::Generate { global } => finish_bootstrap(
            "generate",
            generate(
                invocation,
                if *global {
                    Layer::Global
                } else {
                    Layer::Workspace
                },
            ),
        ),
        Command::Migrate {
            global,
            legacy_global,
        } => finish_bootstrap(
            "migrate",
            migrate(
                invocation,
                if *legacy_global {
                    MigrationTarget::LegacyGlobal
                } else if *global {
                    MigrationTarget::Global
                } else {
                    MigrationTarget::Workspace
                },
            ),
        ),
        Command::Diff => finish_report("diff", diff(invocation), ExitCode::FAILURE),
        Command::Schema { permissions } => {
            let schema = if *permissions {
                schema_export::permissions_schema_json()
            } else {
                schema_export::config_schema_json()
            };
            match serde_json::to_string_pretty(&schema) {
                Ok(text) => {
                    output::out(&format!("{text}\n"));
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    output::err(&format!("automata config schema: {error}\n"));
                    ExitCode::from(2)
                }
            }
        }
    }
}

fn finish_report<E: std::fmt::Display>(
    label: &str,
    result: Result<String, E>,
    failure: ExitCode,
) -> ExitCode {
    match result {
        Ok(report) => {
            output::out(&report);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata config {label}: {error}\n"));
            failure
        }
    }
}

fn finish_bootstrap(label: &str, result: Result<String, BootstrapError>) -> ExitCode {
    match result {
        Ok(report) => {
            output::out(&report);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata config {label}: {error}\n"));
            exit_for_bootstrap(&error)
        }
    }
}

fn exit_for_bootstrap(error: &BootstrapError) -> ExitCode {
    match error {
        BootstrapError::Io { .. } => ExitCode::from(2),
        _ => ExitCode::FAILURE,
    }
}

fn render_bootstrap_report(report: &automata_config::Report) -> String {
    let mut out = String::new();
    for warning in &report.warnings {
        let _ = writeln!(out, "warning {warning}");
    }
    if !report.changed() {
        if report.warnings.is_empty() {
            out.push_str("no changes; canonical configuration is current\n");
        }
        return out;
    }
    for path in &report.created {
        let _ = writeln!(out, "created {}", path.display());
    }
    for path in &report.migrated {
        let _ = writeln!(out, "migrated {}", path.display());
    }
    for path in &report.backups {
        let _ = writeln!(out, "backup {}", path.display());
    }
    out
}

fn generate(invocation: &Invocation, layer: Layer) -> Result<String, BootstrapError> {
    let report = if layer == Layer::Global {
        ensure_global()?
    } else {
        ensure_workspace(&invocation.root)?
    };
    Ok(render_bootstrap_report(&report))
}

#[derive(Clone, Copy)]
enum MigrationTarget {
    LegacyGlobal,
    Global,
    Workspace,
}

fn migrate(invocation: &Invocation, target: MigrationTarget) -> Result<String, BootstrapError> {
    let report = match target {
        MigrationTarget::LegacyGlobal => automata_config::migrate_legacy_global()?,
        MigrationTarget::Global => ensure_global()?,
        MigrationTarget::Workspace => ensure_startup_for(&invocation.root)?,
    };
    Ok(render_bootstrap_report(&report))
}

fn diff(invocation: &Invocation) -> Result<String, ConfigError> {
    let resolved = resolve(&layers(invocation))?;
    let mut out = String::new();
    for warning in resolved.warnings() {
        let _ = writeln!(out, "warning {warning}");
    }
    for (key, settings) in resolved.settings() {
        let Some(winning) = settings.last() else {
            continue;
        };
        let overridden = !matches!(winning.layer, Origin::Builtin);
        if overridden {
            let _ = writeln!(out, "{key} = {}  [{}]", winning.value, winning.layer);
        }
    }
    if out.is_empty() {
        out.push_str("no keys overridden; effective configuration equals built-in defaults\n");
    }
    Ok(out)
}

/// Write one key in one layer, and report the file that changed.
///
/// The hash is read immediately before the write, so the check is "nothing
/// changed between this process's read and its write" rather than a lost
/// update: the CLI has no second client to lose to, and a person at a shell
/// should not have to paste a hash.
fn set(invocation: &Invocation, key: &str, value: &str, layer: Layer) -> Result<String, SetError> {
    let writer = match layer {
        Layer::Workspace => Writer::workspace(&invocation.root),
        Layer::Global => Writer::global().ok_or(SetError::NoGlobal)?,
    }
    .canonical();
    let expected = writer.hash_for(key)?;
    let outcome = writer.set(key, &parse_value(value), expected.as_deref())?;
    Ok(format!(
        "wrote {}\n{} = {}\n",
        outcome.path.display(),
        key,
        match &parse_value(value) {
            SettingValue::String(text) => text.clone(),
            other => other.to_string(),
        }
    ))
}

/// Why `config set` could not write.
#[derive(Debug)]
pub enum SetError {
    /// No global configuration directory is known.
    NoGlobal,
    /// The layer writer refused.
    Write(WriteError),
}

impl std::fmt::Display for SetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGlobal => formatter.write_str(
                "no global configuration directory: set HOME or AUTOMATA_HOME, or write the \
                 workspace layer without --global",
            ),
            Self::Write(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for SetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            Self::NoGlobal => None,
        }
    }
}

impl From<WriteError> for SetError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

/// Resolve the layers and print one key's explanation.
fn explain(invocation: &Invocation, key: &str) -> Result<(), ExplainError> {
    if let Ok(resolved) = resolve(&layers(invocation)) {
        for warning in resolved.warnings() {
            output::err(&format!("warning {warning}\n"));
        }
    }
    let explanation = explanation(invocation, key)?;
    output::out(&format!("{}\n", render_explanation(&explanation)));
    Ok(())
}

/// The explanation for one key, including a key no layer sets yet.
///
/// A child of an open map - `providers.catalog.groq.kind`,
/// `routing.models.<name>.context` - has no value in any layer until someone
/// writes one, and the resolver has nothing to answer for it. The writer does:
/// the value is `unset`, the layer is the file a `config set` would target, and
/// the daemon's `config.explain` answers the same thing. Without this branch the
/// CLI's `explain` and the daemon would disagree about a key both of them can
/// write.
fn explanation(invocation: &Invocation, key: &str) -> Result<Explanation, ExplainError> {
    let resolved = resolve(&layers(invocation))?;
    match resolved.explain(key) {
        Ok(explanation) => Ok(explanation),
        Err(error) => match Writer::workspace(&invocation.root)
            .canonical()
            .explain_unset(key)
        {
            Ok(Some(unset)) => Ok(unset),
            Ok(None) => Err(ExplainError::Config(error)),
            Err(source) => Err(ExplainError::Write(source)),
        },
    }
}

/// Why `config explain` could not answer.
#[derive(Debug)]
pub enum ExplainError {
    /// The configuration itself is wrong.
    Config(ConfigError),
    /// The writer refused the key on its way to an unset explanation.
    Write(WriteError),
}

impl std::fmt::Display for ExplainError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => write!(formatter, "{error}"),
            Self::Write(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ExplainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Write(error) => Some(error),
        }
    }
}

impl From<ConfigError> for ExplainError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

/// Render an explanation as the three lines the item asks for.
///
/// Kept separate from `Explanation::render` so the CLI owns its output format
/// and the library owns the data.
fn render_explanation(explanation: &Explanation) -> String {
    let mut out = format!("key      {}", explanation.key);
    let _ = write!(out, "\nvalue    {}", explanation.value);
    let _ = write!(out, "\nlayer    {}", explanation.layer);
    if explanation.alternatives.is_empty() {
        out.push_str("\noverrode (nothing)");
    } else {
        for alternative in &explanation.alternatives {
            let _ = write!(
                out,
                "\noverrode {} [{}]",
                alternative.value, alternative.layer
            );
        }
    }
    out
}

/// The resolve result a `config check` reports.
///
/// The files the resolver read, in the order it consulted them, and how many
/// keys are in force. A check that resolves is valid; a check that does not is
/// the `ConfigError` the resolver raised. The CLI and the daemon's `config.check`
/// both build it through [`check_resolved`], so a row on the config sheet and a
/// line from the terminal cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The files the resolver read, in consultation order.
    pub origins: Vec<String>,
    /// How many keys are in force across the layers.
    pub keys: usize,
    /// Non-fatal resolution warnings.
    pub warnings: Vec<String>,
}

/// Resolve every layer and report what was read.
///
/// Shared by `automata config check` and the daemon's `config.check`, so the two
/// answer from one resolve rather than two.
///
/// # Errors
///
/// [`ConfigError`] when a layer cannot be read or resolved; the error names the
/// file, the line and the key.
pub fn check_resolved(layers: &Layers) -> Result<Check, ConfigError> {
    let resolved = resolve(layers)?;
    Ok(Check {
        origins: resolved
            .consulted()
            .iter()
            .map(std::string::ToString::to_string)
            .collect(),
        keys: resolved.settings().len(),
        warnings: resolved.warnings().to_vec(),
    })
}

/// Resolve every layer, report what was read, and optionally prove that an
/// unknown key is refused.
#[derive(Clone, Copy)]
enum UnknownKeyCheck {
    Allow,
    Fail,
}

fn check(
    invocation: &Invocation,
    unknown_key_fails: UnknownKeyCheck,
) -> Result<String, CheckError> {
    let check = check_resolved(&layers(invocation))?;

    let mut out = String::new();
    for warning in &check.warnings {
        let _ = writeln!(out, "warning {warning}");
    }
    out.push_str("layers read:\n");
    for origin in &check.origins {
        let _ = writeln!(out, "  {origin}");
    }
    let _ = writeln!(out, "keys in force: {}", check.keys);

    if matches!(unknown_key_fails, UnknownKeyCheck::Fail) {
        prove_unknown_key_fails()?;
        out.push_str("unknown key refused: yes\n");
    }

    out.push_str("configuration is valid\n");
    Ok(out)
}

/// The extra refusals `check` can produce.
#[derive(Debug)]
pub enum CheckError {
    /// The configuration itself is wrong.
    Config(ConfigError),
    /// The unknown-key proof could not run or did not fail as it must.
    Proof(String),
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => write!(f, "{error}"),
            Self::Proof(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CheckError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Proof(_) => None,
        }
    }
}

impl From<ConfigError> for CheckError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

/// Parse a document with an unknown key and assert the refusal names the file,
/// the line and the key.
///
/// This is the self-check behind the item's evidence. It parses the document in
/// memory with the same [`Document::parse`] the resolver calls on every layer,
/// so the proof touches no filesystem at all: it cannot write to the workspace,
/// and a non-test build reads no test temp root.
fn prove_unknown_key_fails() -> Result<(), CheckError> {
    const FILE: &str = "git.toml";

    let known = known_paths(&defaults_table()?);
    // A table header and an inline table are located by different scans, and
    // an inline table was the shape that used to name no line at all. Both
    // must name the file, the line and the key.
    refuse_unknown_key(
        FILE,
        "[git]\nhistory = \"merge\"\nno_such_key = true\n",
        3,
        "git.no_such_key",
        &known,
    )?;
    refuse_unknown_key(
        FILE,
        "git = { history = \"merge\", bogus = 1 }\n",
        1,
        "git.bogus",
        &known,
    )
}

/// Parse one document with an unknown key and assert the refusal names the
/// file, the line and the key.
fn refuse_unknown_key(
    file: &str,
    text: &str,
    line: usize,
    key: &str,
    known: &std::collections::BTreeSet<String>,
) -> Result<(), CheckError> {
    match Document::parse(Origin::file(file), text, known) {
        Ok(_) => Err(CheckError::Proof(format!(
            "an unknown key in {file} was accepted; it must be refused"
        ))),
        Err(error) => {
            let named_file = error.path() == Some(std::path::Path::new(file));
            let named_line = error.line() == Some(line);
            let named_key = error.key() == Some(key);
            if named_file && named_line && named_key {
                Ok(())
            } else {
                Err(CheckError::Proof(format!(
                    "the refusal for {key} did not name the file, the line and the key: {error}"
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;
    use automata_core::WORKSPACE_MARKER;

    fn parse_args(args: &[&str]) -> Result<Invocation, UsageError> {
        parse(args.iter().copied())
    }

    #[test]
    fn explain_takes_a_key() -> Result<(), UsageError> {
        let invocation = parse_args(&["explain", "git.history"])?;
        assert_eq!(
            invocation.command,
            Command::Explain {
                key: "git.history".to_owned()
            }
        );
        Ok(())
    }

    #[test]
    fn explain_without_a_key_is_a_usage_error() {
        let Err(error) = parse_args(&["explain"]) else {
            panic!("explain without a key must fail");
        };
        assert!(error.to_string().contains("explain needs a key"), "{error}");
    }

    #[test]
    fn check_takes_the_unknown_key_flag() -> Result<(), UsageError> {
        let invocation = parse_args(&["check", "--unknown-key-fails"])?;
        assert_eq!(
            invocation.command,
            Command::Check {
                unknown_key_fails: true
            }
        );
        Ok(())
    }

    #[test]
    fn session_flags_are_collected_in_order() -> Result<(), UsageError> {
        let invocation = parse_args(&[
            "explain",
            "git.history",
            "--set",
            "git.history=squash",
            "--set",
            "coverage.enabled=false",
        ])?;
        assert_eq!(
            invocation.flags,
            vec![
                ("git.history".to_owned(), "squash".to_owned()),
                ("coverage.enabled".to_owned(), "false".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn layers_carry_the_root_the_project_and_the_session_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("cli-layers")?;
        let invocation = Invocation {
            command: Command::Check {
                unknown_key_fails: false,
            },
            root: root.path().to_path_buf(),
            project: Some("demo".to_owned()),
            flags: vec![("git.history".to_owned(), "squash".to_owned())],
        };

        let layers = layers(&invocation);
        let workspace = root.path().join(WORKSPACE_MARKER);
        let project = workspace.join("projects").join("demo");
        assert_eq!(layers.workspace_dir(), Some(workspace.as_path()));
        assert_eq!(layers.project_dir(), Some(project.as_path()));
        assert_eq!(
            layers.global_dir(),
            automata_config::global_config_dir().as_deref()
        );

        let resolved = resolve(&layers)?;
        let explanation = resolved.explain("git.history")?;
        assert_eq!(explanation.value, "squash");
        assert!(
            matches!(&explanation.layer, Origin::SessionFlag { flag } if flag == "git.history=squash"),
            "the --set flag must be the winning layer: {:?}",
            explanation.layer
        );
        Ok(())
    }

    #[test]
    fn a_flag_without_a_value_is_a_usage_error() {
        let Err(error) = parse_args(&["check", "--set", "git.history"]) else {
            panic!("a bare flag must fail");
        };
        assert!(error.to_string().contains("key=value"), "{error}");
    }

    #[test]
    fn an_unknown_option_is_a_usage_error() {
        let Err(error) = parse_args(&["check", "--frobnicate"]) else {
            panic!("an unknown option must fail");
        };
        assert!(error.to_string().contains("--frobnicate"), "{error}");
    }

    #[test]
    fn canonical_verbs_parse() -> Result<(), UsageError> {
        let generate = parse(["generate", "--global"])?;
        assert_eq!(generate.command, Command::Generate { global: true });
        let migrate = parse(["migrate"])?;
        assert_eq!(
            migrate.command,
            Command::Migrate {
                global: false,
                legacy_global: false
            }
        );
        let diff = parse(["diff"])?;
        assert_eq!(diff.command, Command::Diff);
        let schema = parse(["schema", "--json"])?;
        assert_eq!(schema.command, Command::Schema { permissions: false });
        let policy = parse(["schema", "--json", "--permissions"])?;
        assert_eq!(policy.command, Command::Schema { permissions: true });
        assert!(parse(["schema"]).is_err());
        assert_eq!(
            parse(["validate"])?.command,
            Command::Check {
                unknown_key_fails: false
            }
        );
        assert_eq!(
            parse(["doctor"])?.command,
            Command::Check {
                unknown_key_fails: false
            }
        );
        Ok(())
    }

    #[test]
    fn generate_creates_the_canonical_pair_and_schema_is_versioned()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("cli-config-generate")?;
        let invocation = Invocation {
            command: Command::Generate { global: false },
            root: root.path().to_path_buf(),
            project: None,
            flags: Vec::new(),
        };
        let report = generate(&invocation, Layer::Workspace)?;
        assert!(report.contains("created"), "{report}");
        assert!(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("config.toml")
                .is_file()
        );
        assert!(
            root.path()
                .join(WORKSPACE_MARKER)
                .join("permissions.toml")
                .is_file()
        );
        let second = generate(&invocation, Layer::Workspace)?;
        assert!(second.contains("no changes"), "{second}");
        let schema = serde_json::to_string(&automata_config::schema_export::config_schema_json())?;
        assert!(schema.contains("x-automata-schema-version"));
        let policy =
            serde_json::to_string(&automata_config::schema_export::permissions_schema_json())?;
        assert!(policy.contains("permissions.toml"));
        Ok(())
    }

    #[test]
    fn no_verb_is_a_usage_error_not_a_help_screen() {
        let Err(error) = parse_args(&[]) else {
            panic!("a bare `config` did nothing and must not report success");
        };
        assert!(error.to_string().contains("needs a verb"), "{error}");
    }

    #[test]
    fn an_explicit_help_flag_still_prints_the_usage() -> Result<(), UsageError> {
        let invocation = parse_args(&["--help"])?;
        assert_eq!(invocation.command, Command::Help);
        Ok(())
    }

    #[test]
    fn set_takes_a_key_a_value_and_the_workspace_layer_by_default() -> Result<(), UsageError> {
        let invocation = parse_args(&["set", "git.history", "squash"])?;
        assert_eq!(
            invocation.command,
            Command::Set {
                key: "git.history".to_owned(),
                value: "squash".to_owned(),
                layer: Layer::Workspace,
            }
        );
        Ok(())
    }

    #[test]
    fn set_global_writes_the_users_layer() -> Result<(), UsageError> {
        let invocation = parse_args(&["set", "git.history", "merge", "--global"])?;
        assert_eq!(
            invocation.command,
            Command::Set {
                key: "git.history".to_owned(),
                value: "merge".to_owned(),
                layer: Layer::Global,
            }
        );
        Ok(())
    }

    #[test]
    fn set_refuses_the_project_layer_and_session_flags() {
        let Err(error) = parse_args(&["set", "git.history", "merge", "--project", "demo"]) else {
            panic!("a project write must be refused");
        };
        let rendered = error.to_string();
        assert!(rendered.contains("not a write target"), "{rendered}");
        assert!(
            rendered.contains("workspace layer, or the global layer"),
            "the sentence must read as one sentence: {rendered}"
        );
        assert!(
            !rendered.contains("  "),
            "the sentence has the artifact of a missing line continuation: {rendered}"
        );

        let Err(error) = parse_args(&["set", "git.history", "merge", "--set", "a=b"]) else {
            panic!("a session flag beside set must be refused");
        };
        let rendered = error.to_string();
        assert!(rendered.contains("--set"), "{rendered}");
        assert!(
            rendered.contains("takes the key and value"),
            "the sentence must read as one sentence: {rendered}"
        );
        assert!(
            !rendered.contains("  "),
            "the sentence has the artifact of a missing line continuation: {rendered}"
        );
    }

    #[test]
    fn the_missing_global_refusal_reads_as_one_sentence() {
        let rendered = SetError::NoGlobal.to_string();
        assert!(
            rendered.contains("without --global"),
            "the refusal names the alternative: {rendered}"
        );
        assert!(
            !rendered.contains("  "),
            "the sentence has the artifact of a missing line continuation: {rendered}"
        );
    }

    #[test]
    fn set_needs_both_a_key_and_a_value() {
        let Err(error) = parse_args(&["set", "git.history"]) else {
            panic!("a set without a value must fail");
        };
        assert!(error.to_string().contains("needs a value"), "{error}");
        let Err(error) = parse_args(&["set"]) else {
            panic!("a set without a key must fail");
        };
        assert!(error.to_string().contains("needs a key"), "{error}");
        let Err(error) = parse_args(&["set", "a", "b", "c"]) else {
            panic!("a third positional must fail");
        };
        assert!(
            error.to_string().contains("one key and one value"),
            "{error}"
        );
    }

    #[test]
    fn set_writes_the_workspace_layer_through_the_surgical_writer()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("cli-config-set")?;
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        std::fs::write(
            root.join(WORKSPACE_MARKER).join("config.toml"),
            "# keep me\n[git]\nhistory = \"merge\"\n",
        )?;
        let invocation = Invocation {
            command: Command::Check {
                unknown_key_fails: false,
            },
            root: root.path().to_path_buf(),
            project: None,
            flags: Vec::new(),
        };
        let report = set(&invocation, "git.history", "rebase", Layer::Workspace)?;
        assert!(report.contains("git.history"), "{report}");
        assert!(report.contains("rebase"), "{report}");
        let text = std::fs::read_to_string(root.join(WORKSPACE_MARKER).join("config.toml"))?;
        assert!(
            text.starts_with("# keep me\n"),
            "the comment survived: {text}"
        );
        assert!(text.contains("history = \"rebase\""), "{text}");
        Ok(())
    }

    #[test]
    fn set_refuses_a_credential_key_by_name() -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("cli-config-credential")?;
        let invocation = Invocation {
            command: Command::Check {
                unknown_key_fails: false,
            },
            root: root.path().to_path_buf(),
            project: None,
            flags: Vec::new(),
        };
        let error = set(&invocation, "credentials.openai", "sk-x", Layer::Workspace)
            .err()
            .ok_or("a credential key was accepted")?;
        assert!(error.to_string().contains("not a setting"), "{error}");
        Ok(())
    }

    #[test]
    fn explain_answers_an_absent_open_map_child_with_its_write_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = automata_testkit::TempDir::new("cli-config-explain-unset")?;
        let invocation = Invocation {
            command: Command::Check {
                unknown_key_fails: false,
            },
            root: root.path().to_path_buf(),
            project: None,
            flags: Vec::new(),
        };
        let unset = explanation(&invocation, "providers.catalog.groq.kind")?;
        assert_eq!(unset.value, automata_config::UNSET);
        assert!(
            unset
                .layer
                .to_string()
                .ends_with(&format!("{WORKSPACE_MARKER}/config.toml")),
            "the file a write would create it in: {}",
            unset.layer
        );
        // The fallback is only for open-map children: a typo keeps the
        // resolver's refusal and its suggestion.
        let error = explanation(&invocation, "git.histroy")
            .err()
            .ok_or("a typo was explained as an editable key")?;
        assert!(error.to_string().contains("git.history"), "{error}");
        Ok(())
    }

    #[test]
    fn the_explanation_renders_the_value_and_the_layer() {
        let explanation = Explanation {
            key: "git.history".to_owned(),
            value: "merge".to_owned(),
            layer: automata_config::Origin::Builtin,
            alternatives: Vec::new(),
        };
        let rendered = render_explanation(&explanation);
        assert!(rendered.contains("git.history"), "{rendered}");
        assert!(rendered.contains("merge"), "{rendered}");
        assert!(rendered.contains("built-in defaults"), "{rendered}");
    }

    // ------------------------------------------------------ production scan

    /// The spellings a non-test build must never read, and the testkit call
    /// that hands it the same root.
    const TEST_TEMP_ROOT: [&str; 3] = [
        "AUTOMATA_TEST_TMPDIR",
        "/tmp/opencode",
        "automata_testkit::tempdir::root(",
    ];

    #[test]
    fn a_non_test_build_reads_no_test_temp_root() {
        let root = match std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        {
            Ok(root) => root,
            Err(error) => panic!("cannot resolve the repository root: {error}"),
        };
        let files = source_files(&root);
        assert!(
            files.len() > 50,
            "the scan walked only {} source files; it read nothing",
            files.len()
        );
        for old in [
            "crates/automata-cli/src/config.rs",
            "crates/automata-daemon/src/test_support.rs",
        ] {
            assert!(
                files.iter().any(|path| path.ends_with(old)),
                "the scan did not see {old}"
            );
        }

        let reads = temp_root_reads(&root);
        assert!(
            reads.is_empty(),
            "a non-test build must not read the test temp root:\n{}",
            reads.join("\n")
        );
    }

    #[test]
    fn the_scan_finds_a_planted_read_and_skips_test_code() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture = automata_testkit::TempDir::new("temp-root-scan")?;
        let src = fixture.path().join("crates/fake/src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(
            src.join("lib.rs"),
            "//! The root is `/tmp/opencode`, but a comment is not a read.\n\
             mod production;\n\
             #[cfg(test)]\n\
             mod tests;\n",
        )?;
        std::fs::write(
            src.join("production.rs"),
            "fn read() {\n    let _ = std::env::var_os(\"AUTOMATA_TEST_TMPDIR\");\n}\n",
        )?;
        std::fs::write(
            src.join("tests.rs"),
            "#[test]\nfn fixture() {\n    let _ = \"/tmp/opencode\";\n}\n",
        )?;

        let reads = temp_root_reads(fixture.path());
        assert_eq!(reads.len(), 1, "one production read, got {reads:?}");
        assert!(reads[0].contains("production.rs"), "{reads:?}");
        assert!(
            !reads.iter().any(|read| read.contains("tests.rs")),
            "a #[cfg(test)] module is not a production read: {reads:?}"
        );

        std::fs::write(src.join("production.rs"), "fn read() {}\n")?;
        assert!(
            temp_root_reads(fixture.path()).is_empty(),
            "the scan is still reading the old text"
        );
        Ok(())
    }

    #[test]
    fn the_scan_reads_production_code_after_an_inline_test_module()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("temp-root-after-inline")?;
        let src = fixture.path().join("crates/fake/src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(
            src.join("lib.rs"),
            "fn before() {}\n\
             \n\
             #[cfg(test)]\n\
             mod tests {\n\
             #[test]\n\
             fn fixture() {\n\
             let brace = \"} not the end of the module\";\n\
             let _ = \"/tmp/opencode\";\n\
             }\n\
             }\n\
             \n\
             fn after() {\n\
             let _ = std::env::var_os(\"AUTOMATA_TEST_TMPDIR\");\n\
             }\n",
        )?;

        let reads = temp_root_reads(fixture.path());
        assert_eq!(
            reads.len(),
            1,
            "one production read after the module, got {reads:?}"
        );
        assert!(reads[0].contains("lib.rs"), "{reads:?}");
        assert!(reads[0].contains("AUTOMATA_TEST_TMPDIR"), "{reads:?}");
        assert!(
            !reads[0].contains("/tmp/opencode"),
            "the inline test module is not production code: {reads:?}"
        );
        Ok(())
    }

    #[test]
    fn the_scan_counts_a_non_test_testkit_root_call() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("temp-root-testkit")?;
        let src = fixture.path().join("crates/fake/src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(
            src.join("lib.rs"),
            "mod support;\n\
             \n\
             #[cfg(test)]\n\
             mod tests {\n\
             #[test]\n\
             fn fixture() {\n\
             let _ = automata_testkit::tempdir::root();\n\
             }\n\
             }\n",
        )?;
        std::fs::write(
            src.join("support.rs"),
            "pub fn scratch() -> std::io::Result<std::path::PathBuf> {\n\
             automata_testkit::tempdir::root()\n\
             }\n",
        )?;

        let reads = temp_root_reads(fixture.path());
        assert_eq!(
            reads.len(),
            1,
            "one non-test testkit root call, got {reads:?}"
        );
        assert!(reads[0].contains("support.rs"), "{reads:?}");
        assert!(
            reads[0].contains("automata_testkit::tempdir::root"),
            "{reads:?}"
        );
        Ok(())
    }

    /// Every `.rs` file under `crates/*/src`, except the testkit.
    fn source_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let crates = root.join("crates");
        let entries = match std::fs::read_dir(&crates) {
            Ok(entries) => entries,
            Err(error) => panic!("cannot read {}: {error}", crates.display()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => panic!("cannot read an entry of {}: {error}", crates.display()),
            };
            let src = entry.path().join("src");
            if src.is_dir() {
                collect_rust(&src, &mut files);
            }
        }
        let testkit = root.join("crates/automata-testkit/src");
        files.retain(|path| !path.starts_with(&testkit));
        files.sort();
        files
    }

    fn collect_rust(directory: &Path, out: &mut Vec<PathBuf>) {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => panic!("cannot read {}: {error}", directory.display()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => panic!("cannot read an entry of {}: {error}", directory.display()),
            };
            let path = entry.path();
            if path.is_dir() {
                collect_rust(&path, out);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// The source files compiled only under `#[cfg(test)]`.
    fn test_only_sources(files: &[PathBuf]) -> BTreeSet<PathBuf> {
        let mut test_only = BTreeSet::new();
        loop {
            let mut changed = false;
            for path in files {
                let text = match std::fs::read_to_string(path) {
                    Ok(text) => text,
                    Err(error) => panic!("cannot read {}: {error}", path.display()),
                };
                let names = if test_only.contains(path) {
                    all_module_names(&text)
                } else {
                    test_modules(&text)
                        .into_iter()
                        .filter_map(|module| match module {
                            TestModule::File { name } => Some(name),
                            TestModule::Inline { .. } => None,
                        })
                        .collect()
                };
                for name in names {
                    for candidate in module_candidates(path, &name) {
                        if candidate.is_file() && test_only.insert(candidate) {
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                return test_only;
            }
        }
    }

    /// A module declaration the compiler keeps only when it builds tests.
    enum TestModule {
        /// `#[cfg(test)] mod name { ... }`: the bytes to skip in this file.
        Inline { start: usize, end: usize },
        /// `#[cfg(test)] mod name;`: the module's own file.
        File { name: String },
    }

    /// The `mod` declaration an attribute and a visibility introduce.
    struct Declaration<'a> {
        name: &'a str,
        /// Offset of the opening brace of an inline module body.
        body: Option<usize>,
        /// Offset of the semicolon of a `mod name;` declaration.
        semicolon: Option<usize>,
    }

    /// The `#[cfg(test)]` module declarations in `text`.
    ///
    /// A declaration starts at the attribute and covers the whole inline body,
    /// so the scan resumes after the module instead of cutting the file at the
    /// first attribute. A `mod name;` names a file `test_only_sources`
    /// resolves. An attribute on an item that is not a module is not a range:
    /// production code after it is still production.
    fn test_modules(text: &str) -> Vec<TestModule> {
        let masked = mask_non_code(text);
        let mut modules = Vec::new();
        let mut search = 0;
        while let Some(found) = masked[search..].find("#[cfg(test)]") {
            let start = search + found;
            let after = start + "#[cfg(test)]".len();
            match module_declaration(&masked, after) {
                Some(Declaration {
                    body: Some(body), ..
                }) => {
                    let end = matching_brace(&masked, body).unwrap_or(masked.len());
                    modules.push(TestModule::Inline { start, end });
                    search = end;
                }
                Some(Declaration {
                    name,
                    semicolon: Some(semicolon),
                    ..
                }) => {
                    modules.push(TestModule::File {
                        name: name.to_owned(),
                    });
                    search = semicolon + 1;
                }
                _ => search = after,
            }
        }
        modules
    }

    /// The source with comments, string literals and character literals
    /// blanked to spaces, keeping every byte offset.
    ///
    /// The structural parse runs on this text, so an attribute written inside
    /// a string, or a brace in a test's JSON, cannot move a module's end. The
    /// original text is still what the scan reads for the root spellings: a
    /// literal path is a read, a comment about one is not.
    fn mask_non_code(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut masked = bytes.to_vec();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    let start = index;
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                    blank_span(&mut masked[start..index]);
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    let start = index;
                    let mut depth = 0_u32;
                    while index < bytes.len() {
                        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                            depth += 1;
                            index += 2;
                        } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                            depth = depth.saturating_sub(1);
                            index += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            index += 1;
                        }
                    }
                    blank_span(&mut masked[start..index]);
                }
                b'"' => {
                    let start = index;
                    index += 1;
                    while index < bytes.len() {
                        if bytes[index] == b'\\' {
                            index = (index + 2).min(bytes.len());
                        } else if bytes[index] == b'"' {
                            index += 1;
                            break;
                        } else {
                            index += 1;
                        }
                    }
                    blank_span(&mut masked[start..index]);
                }
                b'\'' => index = char_literal_end(bytes, &mut masked, index),
                b'r' | b'b' | b'c' => {
                    if let Some(end) = raw_string_end(bytes, index) {
                        blank_span(&mut masked[index..end]);
                        index = end;
                    } else {
                        index += 1;
                    }
                }
                _ => index += 1,
            }
        }
        // Blanks are ASCII spaces over whole spans, so the mask is still valid
        // UTF-8; the lossy call only keeps this function free of a panic.
        String::from_utf8_lossy(&masked).into_owned()
    }

    /// The offset after a character literal at `start`, or `start + 1` when
    /// the quote introduces a lifetime.
    fn char_literal_end(bytes: &[u8], masked: &mut [u8], start: usize) -> usize {
        let index = start + 1;
        let Some(first) = bytes.get(index).copied() else {
            return start + 1;
        };
        let closing = if first == b'\\' {
            let mut cursor = index + 1;
            if bytes.get(cursor) == Some(&b'u') {
                cursor += 1;
                if bytes.get(cursor) == Some(&b'{') {
                    while cursor < bytes.len() && bytes[cursor] != b'}' {
                        cursor += 1;
                    }
                    cursor += 1;
                }
            } else {
                cursor += 1;
            }
            cursor
        } else {
            index + utf8_width(first)
        };
        if bytes.get(closing) != Some(&b'\'') {
            return start + 1;
        }
        let end = closing + 1;
        blank_span(&mut masked[start..end]);
        end
    }

    /// The offset after a raw string literal starting at `start`, if one does.
    fn raw_string_end(bytes: &[u8], start: usize) -> Option<usize> {
        let mut index = start;
        if matches!(bytes.get(index).copied(), Some(b'b' | b'c')) {
            index += 1;
        }
        if bytes.get(index) != Some(&b'r') {
            return None;
        }
        index += 1;
        let mut hashes = 0;
        while bytes.get(index) == Some(&b'#') {
            hashes += 1;
            index += 1;
        }
        if bytes.get(index) != Some(&b'"') {
            return None;
        }
        index += 1;
        while index < bytes.len() {
            if bytes[index] == b'"'
                && (0..hashes).all(|offset| bytes.get(index + 1 + offset) == Some(&b'#'))
            {
                return Some(index + 1 + hashes);
            }
            index += 1;
        }
        Some(bytes.len())
    }

    /// One UTF-8 scalar's width from its leading byte.
    fn utf8_width(byte: u8) -> usize {
        match byte {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xFF => 4,
            _ => 1,
        }
    }

    /// Replace every non-newline byte of a span with a space.
    fn blank_span(span: &mut [u8]) {
        for byte in span {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }

    /// The `mod` declaration following the attributes at `start`.
    fn module_declaration(masked: &str, start: usize) -> Option<Declaration<'_>> {
        let bytes = masked.as_bytes();
        let mut index = start;
        loop {
            index = skip_whitespace(bytes, index);
            if !masked[index..].starts_with("#[") {
                break;
            }
            index = skip_group(bytes, index, b'[', b']')?;
        }
        if masked[index..].starts_with("pub") {
            index = skip_whitespace(bytes, index + 3);
            if bytes.get(index) == Some(&b'(') {
                index = skip_group(bytes, index, b'(', b')')?;
            }
        }
        index = skip_whitespace(bytes, index);
        if !masked[index..].starts_with("mod") {
            return None;
        }
        index += 3;
        if matches!(bytes.get(index), Some(byte) if byte.is_ascii_alphanumeric() || *byte == b'_') {
            return None;
        }
        index = skip_whitespace(bytes, index);
        let name_start = index;
        while matches!(bytes.get(index), Some(byte) if byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            index += 1;
        }
        if index == name_start {
            return None;
        }
        let name = &masked[name_start..index];
        index = skip_whitespace(bytes, index);
        match bytes.get(index) {
            Some(b'{') => Some(Declaration {
                name,
                body: Some(index),
                semicolon: None,
            }),
            Some(b';') => Some(Declaration {
                name,
                body: None,
                semicolon: Some(index),
            }),
            _ => None,
        }
    }

    /// The offset after `needle`'s group, counting nested groups.
    fn skip_group(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
        let mut depth = 0_usize;
        let mut index = start;
        while index < bytes.len() {
            if bytes[index] == open {
                depth += 1;
            } else if bytes[index] == close {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            index += 1;
        }
        None
    }

    /// The offset after the brace that closes the one at `start`.
    fn matching_brace(masked: &str, start: usize) -> Option<usize> {
        let bytes = masked.as_bytes();
        let mut depth = 0_usize;
        for (offset, byte) in bytes[start..].iter().enumerate() {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(start + offset + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
        while matches!(
            bytes.get(index).copied(),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            index += 1;
        }
        index
    }

    /// Every `mod name;` declaration, whatever its attributes.
    fn all_module_names(text: &str) -> Vec<String> {
        let masked = mask_non_code(text);
        masked
            .lines()
            .filter_map(|line| module_name(line.trim()))
            .collect()
    }

    /// The module name in a `mod name;` declaration, with its visibility.
    fn module_name(line: &str) -> Option<String> {
        let line = match line.strip_prefix("pub") {
            Some(rest) => {
                let rest = rest.trim_start();
                match rest.strip_prefix('(') {
                    Some(inner) => {
                        let close = inner.find(')')?;
                        inner[close + 1..].trim_start()
                    }
                    None => rest,
                }
            }
            None => line,
        };
        let name = line.strip_prefix("mod ")?.strip_suffix(';')?.trim();
        if !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            Some(name.to_owned())
        } else {
            None
        }
    }

    /// The files a `mod name;` could name, beside the declaring file.
    fn module_candidates(parent: &Path, name: &str) -> Vec<PathBuf> {
        let directory = match parent.file_name().and_then(|file| file.to_str()) {
            Some("lib.rs" | "main.rs" | "mod.rs") => match parent.parent() {
                Some(directory) => directory.to_path_buf(),
                None => return Vec::new(),
            },
            _ => parent.with_extension(""),
        };
        vec![
            directory.join(format!("{name}.rs")),
            directory.join(name).join("mod.rs"),
        ]
    }

    /// Every line in a non-test build that names the test temp root.
    fn temp_root_reads(root: &Path) -> Vec<String> {
        let files = source_files(root);
        let test_only = test_only_sources(&files);
        let mut reads = Vec::new();
        for path in &files {
            if test_only.contains(path) {
                continue;
            }
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) => panic!("cannot read {}: {error}", path.display()),
            };
            // Test modules are ranges, not a suffix: a production helper after
            // an inline `mod tests { ... }` is still production code.
            let ranges: Vec<std::ops::Range<usize>> = test_modules(&text)
                .into_iter()
                .filter_map(|module| match module {
                    TestModule::Inline { start, end } => Some(start..end),
                    TestModule::File { .. } => None,
                })
                .collect();
            let relative = path.strip_prefix(root).unwrap_or(path);
            let mut offset = 0;
            for (number, line) in text.split('\n').enumerate() {
                let start = offset;
                offset += line.len() + 1;
                if ranges.iter().any(|range| range.contains(&start)) {
                    continue;
                }
                // A comment is prose about the root; only code can read it.
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if TEST_TEMP_ROOT.iter().any(|needle| line.contains(needle)) {
                    reads.push(format!(
                        "{}:{}: {}",
                        relative.display(),
                        number + 1,
                        line.trim()
                    ));
                }
            }
        }
        reads
    }

    #[test]
    fn migrate_accepts_legacy_global_and_refuses_it_elsewhere() -> Result<(), UsageError> {
        let invocation = parse(["migrate", "--legacy-global"])?;
        assert_eq!(
            invocation.command,
            Command::Migrate {
                global: false,
                legacy_global: true,
            }
        );
        let Err(error) = parse(["check", "--legacy-global"]) else {
            return Err(UsageError(String::from("check accepted --legacy-global")));
        };
        assert!(error.0.contains("--legacy-global"), "{error}");
        Ok(())
    }
}
