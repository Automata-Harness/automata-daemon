//! `replen models explain`: the routing decision, and one provider's admission.
//!
//! Two questions, one verb, because an operator asking "why that model" and an
//! operator asking "may this provider be called" are reading the same surface:
//!
//! - `--role <role>` resolves the configuration, builds the catalogue from
//!   `[routing]`, routes the criteria the command line states, and prints the
//!   decision: the model chosen, its rank, the fallbacks behind it, and one line
//!   per candidate that lost with the reason it lost.
//! - `--provider <name>` prints the admission decision `ADR-0011` defines - the
//!   entry's kind, whether this build has an adapter for it, and whether
//!   `[routing.approved]` lists the provider - then the conformance verdict and
//!   one line per capability field, each marked `measured` or `default`. A
//!   provider with no fixture is never described as proven, and a refusal is
//!   printed verbatim rather than re-worded.
//!
//! # It reads, and never chooses for a run
//!
//! This is a report, not a dispatcher. It calls no provider and reserves
//! nothing: the whole point is that an operator can ask what routing *would* do
//! without spending a token of the pool. The choice a run makes is
//! `replen-routing`'s `Catalog::route`, and this verb calls exactly that function,
//! so the report cannot disagree with the run. Provider admission calls the
//! same `admit_entry` the run calls, so the two cannot disagree either.
//!
//! # Exit codes
//!
//! 0 when a model was chosen or a provider was admitted, 1 when nothing was
//! viable - the report then names every rejection, or the refusal, so the code
//! is a checkable fact and not just a status - and 2 when the command could not
//! run: a usage error, an unreadable configuration or an incomplete catalogue
//! entry. The three are the same three every verb here uses.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use replen_base::replen_config::{
    ConfigError, CostTier, Effective, Layers, Network, ProviderEntry, resolve,
};
use replen_base::replen_permissions::Action;
use replen_base::replen_provider::conformance::{self, Verdict};
use replen_base::replen_provider::discovery::{
    Fact, FactSource, ModelDeclaration, ModelProfile, ModelStore, PROBE_VERSION, ProbeOptions,
    fetch_model, fetch_models, probe_model, protocol_headers,
};
use replen_base::replen_provider::{
    AdapterKind, Field, NetTransport, NetworkMode, Protocol, Quirks,
};
use replen_base::replen_routing::{Catalog, Criteria, RouteError};
use replen_base::replen_secrets::Broker;
use replen_base::replen_tools::fs::Workspace;

use crate::cli::options::Options;
use crate::cli::output;
use crate::cli::run::{
    adapter_kind, admit_entry, config_kind_label, resolve_credential, transport_line,
};

/// The usage text.
pub const USAGE: &str = "\
usage: replen models <verb> [options]

verbs:
  explain              with --role, print the model routing would choose, the
                       fallbacks behind it, and why every other candidate was
                       rejected; with --provider, print one provider's
                       admission decision, quirk provenance and discovered
                       model facts
  discover <provider>  read GET /models and store declared metadata per model
  probe <provider> [model]
                       run bounded live probes for capabilities the listing
                       does not state and verify effort levels

options (explain):
  --role <role>        the role to route for
  --provider <name>    the provider to admit and explain
  --size <n>           the item weight, 1 to 6 (default: 2, an M item)
  --language <name>    the language the work is in
  --context <tokens>   how much context the work needs
  --vision             the work carries an image
  --max-cost <tier>    the dearest tier the work is worth: low, standard, high

options (discover/probe):
  --all                discover also fetches each model detail; probe runs
                       every listed model instead of the default one
  --refresh            probe again instead of using a fresh cached profile

shared options:
  --state-dir <dir>    use <dir> as the model profile store (default:
                       $XDG_STATE_HOME/replen/models)
  --root <dir>         the workspace root (default: the current directory)
  --project <name>     add a project layer, <root>/<marker>/projects/<name>
  --set <key>=<value>  a session flag, the highest layer; repeatable
  -h, --help           this text

exit codes:
  0  the verb did what it said
  1  nothing is viable, the provider was refused, or probing failed
  2  the command could not run: a usage error or an unreadable configuration
";

/// What the command was asked to explain.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Question {
    /// Which model routing would choose, or why the criteria could not be built.
    Route(Result<Criteria, String>),
    /// One provider's admission decision and quirks.
    Provider(String),
}

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explain {
    /// The question, either routing or one provider.
    question: Question,
    /// The shared options.
    options: Options,
    /// The project layer, when one was named.
    project: Option<String>,
    /// The session flags, as `key=value`.
    flags: Vec<(String, String)>,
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

impl std::error::Error for UsageError {}

/// The entry point, so `main` stays one line per verb.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    match args.first().map(String::as_str) {
        Some("discover") => return discover_main(&args[1..]),
        Some("probe") => return probe_main(&args[1..]),
        _ => {}
    }
    match parse(args) {
        Ok(invocation) => run(&invocation),
        Err(error) => {
            output::err(&format!("replen models: {error}\n\n{USAGE}"));
            ExitCode::from(2)
        }
    }
}

/// Parse the arguments after `replen models`.
///
/// A flag that is not on this list is refused rather than ignored, which is the
/// rule `options::parse` states: accepting an option and doing nothing with it
/// reports an answer to a question nobody asked.
///
/// # Errors
///
/// [`UsageError`] naming the flag that is wrong, its expected value, or the verb
/// this build does not have.
pub fn parse<I, S>(args: I) -> Result<Explain, UsageError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    match verb.as_deref() {
        Some("explain") => {}
        Some("-h" | "--help") | None => {
            return Ok(Explain {
                question: Question::Route(Err(String::from("no role or provider was given"))),
                options: Options {
                    help: true,
                    ..Options::default()
                },
                project: None,
                flags: Vec::new(),
            });
        }
        Some(other) => {
            return Err(UsageError(format!(
                "`{other}` is not a verb of `replen models`; the only one is `explain`"
            )));
        }
    }

    let mut options = Options::default();
    let mut project: Option<String> = None;
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut role: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut size: Option<u8> = None;
    let mut language: Option<String> = None;
    let mut context: Option<u32> = None;
    let mut vision = false;
    let mut max_cost: Option<CostTier> = None;
    // The criteria flags mean nothing when the question is about a provider;
    // accepting one and ignoring it would report an answer to a question nobody
    // asked, which is the rule `--json` is refused under below.
    let mut criteria_flags: Vec<&'static str> = Vec::new();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => options.help = true,
            "--role" => role = Some(take(&mut args, "--role")?),
            "--provider" => provider = Some(take(&mut args, "--provider")?),
            "--size" => {
                criteria_flags.push("--size");
                let value = take(&mut args, "--size")?;
                size = Some(value.parse::<u8>().map_err(|_| {
                    UsageError(format!("`--size {value}` is not a number from 1 to 6"))
                })?);
            }
            "--language" => {
                criteria_flags.push("--language");
                language = Some(take(&mut args, "--language")?);
            }
            "--context" => {
                criteria_flags.push("--context");
                let value = take(&mut args, "--context")?;
                context = Some(value.parse::<u32>().map_err(|_| {
                    UsageError(format!("`--context {value}` is not a token count"))
                })?);
            }
            "--vision" => {
                criteria_flags.push("--vision");
                vision = true;
            }
            "--max-cost" => {
                criteria_flags.push("--max-cost");
                let value = take(&mut args, "--max-cost")?;
                max_cost = Some(cost_tier(&value)?);
            }
            "--root" => options.root = take(&mut args, "--root")?.into(),
            "--project" => project = Some(take(&mut args, "--project")?),
            "--set" => flags.push(parse_setting(&take(&mut args, "--set")?)?),
            "--json" => {
                return Err(UsageError(String::from(
                    "`--json` is not offered: this verb prints a report, and a \
                     machine-readable one would be a second format to keep in step",
                )));
            }
            other => {
                return Err(UsageError(format!(
                    "`{other}` is not an option of `replen models explain`"
                )));
            }
        }
    }

    let question = question(
        provider,
        role.as_deref(),
        &criteria_flags,
        CriteriaInput {
            size,
            language: language.as_deref(),
            context,
            vision,
            max_cost,
        },
    )?;

    Ok(Explain {
        question,
        options,
        project,
        flags,
    })
}

/// One `--max-cost` value.
fn cost_tier(value: &str) -> Result<CostTier, UsageError> {
    match value {
        "low" => Ok(CostTier::Low),
        "standard" => Ok(CostTier::Standard),
        "high" => Ok(CostTier::High),
        other => Err(UsageError(format!(
            "`--max-cost {other}` is not a tier; the tiers are low, \
             standard and high"
        ))),
    }
}

/// One `--set` value, split at its `=`.
fn parse_setting(value: &str) -> Result<(String, String), UsageError> {
    match value.split_once('=') {
        Some((key, value)) => Ok((key.to_owned(), value.to_owned())),
        None => Err(UsageError(format!(
            "`--set {value}` needs a `key=value`; a flag without `=` is \
             never what was meant"
        ))),
    }
}

/// The criteria flags an `--role` question carries.
#[derive(Clone, Copy)]
struct CriteriaInput<'a> {
    size: Option<u8>,
    language: Option<&'a str>,
    context: Option<u32>,
    vision: bool,
    max_cost: Option<CostTier>,
}

/// The question the flags asked, or the usage error naming the conflict.
fn question(
    provider: Option<String>,
    role: Option<&str>,
    criteria_flags: &[&'static str],
    criteria: CriteriaInput<'_>,
) -> Result<Question, UsageError> {
    match (provider, role) {
        (Some(_), Some(_)) => Err(UsageError(String::from(
            "`--role` and `--provider` ask different questions; name one",
        ))),
        (Some(name), None) => {
            if let Some(flag) = criteria_flags.first() {
                return Err(UsageError(format!(
                    "`{flag}` describes a routing question and means nothing with \
                     `--provider`"
                )));
            }
            Ok(Question::Provider(name))
        }
        (None, Some(role)) => Ok(Question::Route(build_criteria(
            role,
            criteria.size,
            criteria.language,
            criteria.context,
            if criteria.vision {
                Vision::Requested
            } else {
                Vision::NotRequested
            },
            criteria.max_cost,
        ))),
        (None, None) => Ok(Question::Route(Err(String::from(
            "`--role` or `--provider` is required: one explains a routing decision, the \
             other a provider's admission",
        )))),
    }
}

/// The weight an M item carries, and the default when `--size` is not given.
const DEFAULT_SIZE: u8 = 2;

/// Build the criteria the command line stated.
///
/// The size is validated by [`Criteria::new`] and the rest are added in the
/// order the item lists them, so the report's rows appear in a fixed order
/// whatever order the flags were typed in.
#[derive(Clone, Copy)]
enum Vision {
    NotRequested,
    Requested,
}

fn build_criteria(
    role: &str,
    size: Option<u8>,
    language: Option<&str>,
    context: Option<u32>,
    vision: Vision,
    max_cost: Option<CostTier>,
) -> Result<Criteria, String> {
    let mut criteria = Criteria::new(role.to_owned(), size.unwrap_or(DEFAULT_SIZE))
        .map_err(|error| format!("{error}; the board's sizes are S=1, M=2, L=4 and XL=6"))?;
    if let Some(language) = language {
        criteria = criteria.with_language(language.to_owned());
    }
    if let Some(tokens) = context {
        criteria = criteria.with_context(tokens);
    }
    if matches!(vision, Vision::Requested) {
        criteria = criteria.with_vision();
    }
    if let Some(tier) = max_cost {
        criteria = criteria.with_cost_ceiling(tier);
    }
    Ok(criteria)
}

/// The value after a flag, or the usage error that names the flag.
fn take<I, S>(args: &mut I, flag: &str) -> Result<String, UsageError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    args.next()
        .map(|value| value.as_ref().to_owned())
        .ok_or_else(|| UsageError(format!("`{flag}` needs a value")))
}

/// Run the command and return the process exit code.
pub fn run(invocation: &Explain) -> ExitCode {
    if invocation.options.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    match &invocation.question {
        Question::Provider(name) => match explain_provider(invocation, name) {
            Ok((admitted, report)) => {
                output::out(&report);
                if admitted {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                output::err(&format!("replen models explain: {error}\n"));
                ExitCode::from(2)
            }
        },
        Question::Route(result) => {
            let criteria = match result {
                Ok(criteria) => criteria,
                Err(reason) => {
                    output::err(&format!("replen models explain: {reason}\n\n{USAGE}"));
                    return ExitCode::from(2);
                }
            };
            match explain(invocation, criteria) {
                Ok(chosen) => {
                    if chosen {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(error) => {
                    output::err(&format!("replen models explain: {error}\n"));
                    ExitCode::from(2)
                }
            }
        }
    }
}

/// The routing or admission report, as the CLI prints it and the daemon returns it.
///
/// `text` is the whole report - the label-and-value lines `Decision::explain`
/// and the provider renderer produce - so the daemon hands the client the same
/// bytes the terminal reads. `rejected` carries the routing rejections
/// separately, because U6 reads them as data rather than parsing the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainReport {
    /// Whether a model was chosen, or the provider admitted.
    pub chosen: bool,
    /// The whole report, newline-terminated lines and no trailing newline.
    pub text: String,
    /// Every rejected candidate, as `(name, reason)`, in routing order.
    pub rejected: Vec<(String, String)>,
}

/// Routing with stored endpoint profiles applied over the configured values.
///
/// Endpoint facts win over config for context, vision and efforts; config
/// fills an unknown fact. Operator policy fields (`cost`, `languages`,
/// `max_size`) are left as configured.
#[must_use]
pub fn effective_routing(config: &Effective) -> replen_base::replen_config::EffectiveRouting {
    let mut routing = config.routing.clone();
    for (key, route) in &mut routing.models {
        let provider = route.provider.clone().unwrap_or_default();
        let model = route.model.clone().unwrap_or_else(|| key.clone());
        let Some(profile) = stored_profile(config, &provider, &model) else {
            continue;
        };
        if let Some(context) = profile.context.effective(route.context).value {
            route.context = Some(context);
        }
        if let Some(vision) = profile.vision.effective(route.vision).value {
            route.vision = Some(vision);
        }
        if let Some(efforts) = profile.efforts.effective(route.efforts.clone()).value {
            route.efforts = Some(efforts);
        }
    }
    routing
}
/// Report a role's routing decision from criteria the caller built.
///
/// Shared by `replen models explain --role` and the daemon's `models.explain`, so
/// the report the sheet draws is the report the terminal prints.
///
/// # Errors
///
/// [`ReportError`] when the configuration does not resolve or the catalogue
/// cannot be read.
pub fn route_report(layers: &Layers, criteria: &Criteria) -> Result<ExplainReport, ReportError> {
    let resolved = resolve(layers)?;
    let routing = effective_routing(resolved.config());
    let catalog = Catalog::from_config(&routing)?;
    let decision = catalog.route(criteria);
    Ok(ExplainReport {
        chosen: decision.chosen().is_some(),
        text: decision.explain(),
        rejected: decision
            .rejected()
            .iter()
            .map(|rejection| (rejection.name().to_owned(), rejection.detail()))
            .collect(),
    })
}

/// Report a role's routing decision for `role` at `size`.
///
/// The `--role <role> --size <n>` form, with the other criteria at their
/// defaults. `size` is the board weight; `None` is `DEFAULT_SIZE`. A usage
/// failure (an unknown role or an out-of-range weight) is a `String`, the same
/// sentence the CLI prints.
///
/// # Errors
///
/// The usage sentence for a bad role or size, or the report's own error.
pub fn role_report(layers: &Layers, role: &str, size: Option<u8>) -> Result<ExplainReport, String> {
    let criteria = build_criteria(role, size, None, None, Vision::NotRequested, None)?;
    route_report(layers, &criteria).map_err(|error| error.to_string())
}

/// Resolve the configuration, route the criteria, and print the decision.
///
/// Answers whether a model was chosen, which is what the exit code reports.
fn explain(invocation: &Explain, criteria: &Criteria) -> Result<bool, ReportError> {
    let report = route_report(&layers(invocation), criteria)?;
    output::out(&format!("{}\n", report.text.trim_end()));
    Ok(report.chosen)
}

/// The label column every provider line uses.
///
/// Fifteen is `streaming_tools`, the longest capability field, so every line of
/// the report starts its value in the same column and a reader can scan it.
const LABEL_WIDTH: usize = 16;

/// One label-and-value line, with the label padded to [`LABEL_WIDTH`].
fn line(out: &mut String, label: &str, value: &str) {
    out.push_str(label);
    for _ in label.len()..LABEL_WIDTH {
        out.push(' ');
    }
    out.push_str(value);
    out.push('\n');
}

/// The sentence a conformance verdict earns in the report.
///
/// `proven` always says what proved it, and an absent fixture is stated rather
/// than left blank: the one failure this design must not have is an operator
/// believing a default was a measurement.
const fn conformance_line(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Proven => "proven: every fixture this provider has passes",
        Verdict::Failed => "failed: a fixture exists and the adapter does not satisfy it",
        Verdict::Unproven => "unproven",
        Verdict::Scripted => "scripted: no wire, so no fixture applies",
    }
}

/// Report one provider's admission decision and quirks.
///
/// The entry is read from the same resolved configuration the run reads, and
/// admission is `admit_entry`, which is the run's own function. A refusal is the
/// [`replen_base::replen_provider::Refusal`]'s `Display`, verbatim: a re-worded refusal would be
/// a second message to keep in step with the first.
///
/// Answers whether the provider was admitted, which is what the exit code
/// reports, and the report itself.
///
/// # Errors
///
/// [`ReportError`] when the configuration does not resolve or the catalogue
/// cannot be read.
pub fn provider_report(layers: &Layers, name: &str) -> Result<ExplainReport, ReportError> {
    let resolved = resolve(layers)?;
    let config = resolved.config();
    let entry = config.providers.catalog.get(name);
    let admission = admit_entry(name, entry, &config.routing.approved);
    // `admit_entry` maps the kind before it asks anything else, so this is the
    // same mapping the run uses. Every config kind has an adapter today; the
    // `Err` arm is a future seam for the day `replen-config` grows a kind.
    let mapped_kind = entry.and_then(|entry| entry.kind).map(adapter_kind);
    let mut out = String::new();

    line(&mut out, "provider", name);
    line(
        &mut out,
        "entry",
        &match entry {
            Some(_) => format!("providers.catalog.{name}"),
            None => String::from("not in `[providers.catalog]`"),
        },
    );
    // The decision first, then its three inputs, in ADR-0011's order.
    line(
        &mut out,
        "admission",
        if admission.is_ok() {
            "admitted"
        } else {
            "refused"
        },
    );
    let kind = entry.and_then(|entry| entry.kind);
    line(&mut out, "kind", kind.map_or("not set", config_kind_label));
    // The second admission input: does this build have an adapter for the kind?
    match &mapped_kind {
        Some(Ok(_)) => line(&mut out, "adapter", "this build has one"),
        Some(Err(refusal)) => line(&mut out, "adapter", &refusal.to_string()),
        None => line(&mut out, "adapter", "not asked: the entry names no kind"),
    }
    // The third: is the provider in the approved list, and where?
    let rank = config
        .routing
        .approved
        .iter()
        .position(|provider| provider == name);
    line(
        &mut out,
        "approved",
        &rank.map_or_else(
            || String::from("no"),
            |index| {
                format!(
                    "yes, rank {} of {}",
                    index + 1,
                    config.routing.approved.len()
                )
            },
        ),
    );

    // ADR-0011 decision 5 puts the verdict and the field provenance in the
    // report before any refusal, and an admission refusal does not erase the
    // row: the table is linked by this binary and the record is still what the
    // provider's fixtures say. A report that dropped them on the refused path
    // hid a measurement exactly where the operator was asking for one.
    let (verdict, quirks) = admission.as_ref().map_or_else(
        |_| {
            (
                conformance::record(name).map_or(Verdict::Unproven, |record| record.verdict),
                conformance::record(name).map_or_else(Quirks::conservative, |record| record.quirks),
            )
        },
        |admitted| (admitted.verdict, admitted.quirks),
    );
    line(&mut out, "conformance", conformance_line(verdict));
    if verdict == Verdict::Unproven {
        line(
            &mut out,
            "note",
            "no fixture in this build: every quirk below is a default, not a \
             measurement",
        );
    }
    let capability = quirks.capability();
    for field in Field::ALL {
        let value = field.value(&capability);
        let provenance = quirks.provenance(*field);
        line(&mut out, field.label(), &format!("{value:<9}{provenance}"));
    }
    // The transport fact belongs with the verdict, not with the admission: an
    // admitted provider can still be uncallable, and the reason has to say
    // which fact is missing. `transport_line` answers with the build's fact for
    // a kind it does not wire, and with the entry's fact for a live kind whose
    // `base_url` is absent; the run prints the same sentence for the same
    // entry. It follows the field lines, as it did before, and precedes the
    // refusal.
    match &mapped_kind {
        Some(Ok(kind)) => line(&mut out, "transport", &transport_line(name, *kind, entry)),
        Some(Err(_)) => line(
            &mut out,
            "transport",
            "not asked: this build has no adapter for the kind",
        ),
        None => line(&mut out, "transport", "not asked: the entry names no kind"),
    }

    append_profiles(&mut out, config, name);

    if let Err(refusal) = &admission {
        // Verbatim, and last: a re-worded refusal would be a second message to
        // keep in step with the first.
        line(&mut out, "reason", &refusal.to_string());
        return Ok(ExplainReport {
            chosen: false,
            text: out,
            rejected: Vec::new(),
        });
    }
    Ok(ExplainReport {
        chosen: true,
        text: out,
        rejected: Vec::new(),
    })
}

/// Print one provider's report, for the CLI.
fn explain_provider(invocation: &Explain, name: &str) -> Result<(bool, String), ReportError> {
    let report = provider_report(&layers(invocation), name)?;
    Ok((report.chosen, report.text))
}

/// The layers this command reads: the same five `replen config` reads.
fn layers(invocation: &Explain) -> Layers {
    let mut layers = Layers::discover(&invocation.options.root, invocation.project.as_deref());
    for (key, value) in &invocation.flags {
        layers.set(key.clone(), value.clone());
    }
    layers
}

/// One parsed `discover` or `probe` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActionArgs {
    provider: String,
    model: Option<String>,
    all: bool,
    refresh: bool,
    options: Options,
    project: Option<String>,
    flags: Vec<(String, String)>,
    store_dir: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum ModelPositional {
    Forbidden,
    Allowed,
}

fn parse_action(args: &[String], allow_model: ModelPositional) -> Result<ActionArgs, UsageError> {
    let mut iter = args.iter();
    let mut provider = None;
    let mut model = None;
    let mut all = false;
    let mut refresh = false;
    let mut options = Options::default();
    let mut project = None;
    let mut flags = Vec::new();
    let mut store_dir = None;
    while let Some(arg) = iter.next() {
        let arg = arg.as_str();
        match arg {
            "-h" | "--help" => options.help = true,
            "--all" => all = true,
            "--refresh" => refresh = true,
            "--root" => options.root = take(&mut iter, "--root")?.into(),
            "--project" => project = Some(take(&mut iter, "--project")?),
            "--set" => flags.push(parse_setting(&take(&mut iter, "--set")?)?),
            "--state-dir" => store_dir = Some(PathBuf::from(take(&mut iter, "--state-dir")?)),
            other if other.starts_with('-') => {
                return Err(UsageError(format!(
                    "`{other}` is not an option of `replen models`"
                )));
            }
            other => {
                if provider.is_none() {
                    provider = Some(other.to_owned());
                } else if matches!(allow_model, ModelPositional::Allowed) && model.is_none() {
                    model = Some(other.to_owned());
                } else {
                    return Err(UsageError(format!("unexpected argument `{other}`")));
                }
            }
        }
    }
    let help = options.help;
    let provider = provider.ok_or_else(|| {
        UsageError(if help {
            String::new()
        } else {
            String::from("a provider name is required")
        })
    })?;
    Ok(ActionArgs {
        provider,
        model,
        all,
        refresh,
        options,
        project,
        flags,
        store_dir,
    })
}

fn action_layers(invocation: &ActionArgs) -> Layers {
    let mut layers = Layers::discover(&invocation.options.root, invocation.project.as_deref());
    for (key, value) in &invocation.flags {
        layers.set(key.clone(), value.clone());
    }
    layers
}

struct DiscoveryEndpoint {
    transport: NetTransport,
    protocol: Protocol,
    base_url: String,
    provider_entry: ProviderEntry,
}

/// The workspace permission broker a live models verb answers against.
///
/// The policies are the same layered tables `permissions explain` uses, so a
/// grant or denial in config is the answer here too. There is no interactive
/// client: an `ask` settles to `permission.ask_timeout` rather than a silent allow.
fn action_workspace(
    invocation: &ActionArgs,
    layers: &Layers,
    resolved: &replen_base::replen_config::Resolved,
) -> Result<Workspace, String> {
    let mut workspace = Workspace::open(&invocation.options.root)
        .map_err(|refusal| format!("the workspace root: {refusal}"))?;
    let policies = replen_base::replen_config::policies(resolved, layers)
        .map_err(|error| error.to_string())?;
    for policy in policies {
        workspace = workspace.with_policy(policy);
    }
    workspace = workspace.with_network_allow(resolved.config().network.allow.clone());
    Ok(workspace)
}

/// Refuse a discovery request when the endpoint is not allowed by policy.
fn authorize_discovery_net(
    workspace: &Workspace,
    base_url: &str,
    verb: &str,
) -> Result<(), String> {
    let target =
        replen_base::replen_net::Target::parse(base_url).map_err(|error| error.to_string())?;
    let resource = target.resource().to_string();
    workspace
        .authorize_action(Action::NetHttp, &resource)
        .map_err(|refusal| {
            format!(
                "{verb}: net.http {resource} refused: {}; add a permissions allow rule for net.http:{resource}",
                refusal.message()
            )
        })
}

/// Refuse a billable probe when the model is not allowed by policy.
fn authorize_model_call(workspace: &Workspace, model: &str) -> Result<(), String> {
    workspace
        .authorize_action(Action::ModelCall, model)
        .map_err(|refusal| {
            format!(
                "model.call {model} refused: {}; add a permissions allow rule for model.call:{model}",
                refusal.message()
            )
        })
}

fn open_endpoint(
    resolved: &replen_base::replen_config::Resolved,
    provider: &str,
) -> Result<DiscoveryEndpoint, String> {
    let config = resolved.config();
    if !config.managed.allows_provider(provider) {
        return Err(format!(
            "provider `{provider}` is refused by managed policy; add it to managed.allowed_providers"
        ));
    }
    let entry = config
        .providers
        .catalog
        .get(provider)
        .cloned()
        .ok_or_else(|| format!("provider `{provider}` is not in `[providers.catalog]`"))?;
    let kind_cfg = entry
        .kind
        .ok_or_else(|| format!("provider `{provider}` has no `kind`"))?;
    if matches!(kind_cfg, replen_base::replen_config::ProviderKind::Mock) {
        return Err(format!(
            "provider `{provider}` is the scripted mock and has no endpoint to discover"
        ));
    }
    let kind = adapter_kind(kind_cfg).map_err(|error| error.to_string())?;
    if config.providers.network == Network::Off {
        return Err(format!(
            "provider `{provider}` is live and the network is off, so no request was sent"
        ));
    }
    let base_url = entry
        .base_url
        .clone()
        .filter(|url| !url.is_empty())
        .ok_or_else(|| format!("provider `{provider}` names no `base_url`"))?;
    let protocol = match kind {
        AdapterKind::Anthropic => Protocol::Messages,
        AdapterKind::Gemini => Protocol::Gemini,
        _ => Protocol::ChatCompletions,
    };
    let state_dir =
        replen_base::replen_config::state_dir(resolved).map_err(|error| error.to_string())?;
    let mut transport =
        NetTransport::new(&base_url, NetworkMode::On, state_dir.join("models-http"))
            .map_err(|error| error.to_string())?
            .with_deadline(Duration::from_secs(60));
    if kind == AdapterKind::Local {
        transport = transport.with_loopback();
    }
    let credential = resolve_credential(kind, provider, Some(&entry), &Broker::new())
        .map_err(|error| error.to_string())?;
    let transport = match credential {
        Some(credential) => {
            let auth = crate::cli::run::provider_auth(kind, &entry).ok_or_else(|| {
                format!("the `{}` adapter has no credential header", kind.label())
            })?;
            let secret = Arc::new(credential);
            transport.with_credential(auth, move |client| {
                let registered = client.with_credential(secret.secret());
                let reader = {
                    let secret = Arc::clone(&secret);
                    Box::new(move || secret.secret().expose().to_owned())
                };
                (registered, reader)
            })
        }
        None => transport,
    };
    Ok(DiscoveryEndpoint {
        transport,
        protocol,
        base_url,
        provider_entry: entry,
    })
}

fn action_store(invocation: &ActionArgs) -> Result<ModelStore, String> {
    invocation.store_dir.as_ref().map_or_else(
        || {
            ModelStore::default_store().ok_or_else(|| {
                String::from("no state directory (set HOME, XDG_STATE_HOME or --state-dir)")
            })
        },
        |dir| Ok(ModelStore::at(dir)),
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn merge_declaration(target: &mut ModelDeclaration, detail: ModelDeclaration) {
    if target.context.is_none() {
        target.context = detail.context;
    }
    if target.max_output.is_none() {
        target.max_output = detail.max_output;
    }
    if target.efforts.is_none() {
        target.efforts = detail.efforts;
    }
    if target.default_effort.is_none() {
        target.default_effort = detail.default_effort;
    }
    if target.vision.is_none() {
        target.vision = detail.vision;
    }
    if target.tools.is_none() {
        target.tools = detail.tools;
    }
    if target.streaming.is_none() {
        target.streaming = detail.streaming;
    }
    if target.reasoning.is_none() {
        target.reasoning = detail.reasoning;
    }
    if target.pricing.is_none() {
        target.pricing = detail.pricing;
    }
    if target.revision.is_none() {
        target.revision = detail.revision;
    }
}

fn merge_profile(
    store: &ModelStore,
    provider: &str,
    base_url: &str,
    declaration: &ModelDeclaration,
    protocol: Protocol,
    now: u64,
) -> Result<ModelProfile, String> {
    let mut profile = match store
        .get(provider, base_url, &declaration.id)
        .map_err(|error| error.to_string())?
    {
        Some(existing) if existing.protocol == protocol.into() && existing.is_current() => existing,
        _ => ModelProfile::new(
            provider,
            base_url,
            declaration.id.clone(),
            protocol,
            declaration.revision.clone(),
            now,
        ),
    };
    profile.protocol = protocol.into();
    profile.apply_declaration(declaration, now);
    Ok(profile)
}

fn route_for<'a>(
    config: &'a Effective,
    provider: &str,
    model: &str,
) -> Option<&'a replen_base::replen_config::ModelRoute> {
    config
        .routing
        .models
        .iter()
        .find(|(key, route)| {
            (key.as_str() == model || route.model.as_deref() == Some(model))
                && (route.provider.as_deref() == Some(provider) || route.provider.is_none())
        })
        .map(|(_, route)| route)
}

fn report_fact<T: std::fmt::Display + Clone + PartialEq>(
    out: &mut String,
    label: &str,
    fact: &Fact<T>,
    configured: Option<T>,
) {
    let effective = fact.effective(configured);
    let value = effective
        .value
        .as_ref()
        .map_or_else(|| String::from("unknown"), ToString::to_string);
    let source = effective.source.label();
    let kind = effective.kind.label();
    let mut line_text = format!("{value:<12} {source} ({kind})");
    if let Some(conflict) = &effective.conflict {
        let _ = write!(
            line_text,
            " conflict config={} endpoint={}",
            conflict.config, conflict.endpoint
        );
    }
    if let Some(evidence) = &effective.evidence
        && effective.source != FactSource::Config
    {
        let _ = write!(line_text, " — {evidence}");
    }
    line(out, label, &line_text);
}

/// A human-readable report for one profile, with config conflicts.
#[must_use]
pub fn profile_report(profile: &ModelProfile, config: &Effective) -> String {
    let route = route_for(config, &profile.provider, &profile.model);
    let mut out = String::new();
    line(
        &mut out,
        "model",
        &format!(
            "{} ({}, {})",
            profile.model, profile.provider, profile.base_url
        ),
    );
    line(&mut out, "observed", &profile.updated_at.to_string());
    line(
        &mut out,
        "probed",
        &if profile.probed {
            format!(
                "yes (probe version {})",
                profile.probe_version.unwrap_or(PROBE_VERSION)
            )
        } else {
            String::from("no (metadata only)")
        },
    );
    report_fact(
        &mut out,
        "context",
        &profile.context,
        route.and_then(|r| r.context),
    );
    report_fact(&mut out, "max_output", &profile.max_output, None::<u32>);
    report_efforts(&mut out, profile, route);
    report_fact(
        &mut out,
        "default_effort",
        &profile.default_effort,
        None::<String>,
    );
    report_fact(
        &mut out,
        "vision",
        &profile.vision,
        route.and_then(|r| r.vision),
    );
    report_fact(&mut out, "tools", &profile.tools, None::<bool>);
    report_fact(
        &mut out,
        "parallel_tools",
        &profile.parallel_tools,
        None::<bool>,
    );
    report_fact(&mut out, "streaming", &profile.streaming, None::<bool>);
    report_fact(
        &mut out,
        "strict_schema",
        &profile.strict_schema,
        None::<bool>,
    );
    report_fact(&mut out, "json_mode", &profile.json_mode, None::<bool>);
    report_fact(&mut out, "reasoning", &profile.reasoning, None::<bool>);
    report_cache(&mut out, profile);
    out
}
/// Which catalogue action a `models` subcommand runs.
#[derive(Clone, Copy)]
enum ActionKind {
    Discover,
    Probe,
}

impl ActionKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Discover => "replen models discover",
            Self::Probe => "replen models probe",
        }
    }

    const fn allows_model(self) -> bool {
        matches!(self, Self::Probe)
    }
}

/// The parsed action and the configuration it resolved against.
struct ActionSetup {
    invocation: ActionArgs,
    resolved: replen_base::replen_config::Resolved,
    endpoint: DiscoveryEndpoint,
    workspace: Workspace,
    store: ModelStore,
}

fn action_setup(args: &[String], kind: ActionKind) -> Result<ActionSetup, ExitCode> {
    let label = kind.label();
    let invocation = match parse_action(
        args,
        if kind.allows_model() {
            ModelPositional::Allowed
        } else {
            ModelPositional::Forbidden
        },
    ) {
        Ok(invocation) => invocation,
        Err(error) => {
            output::err(&format!("{label}: {error}\n\n{USAGE}"));
            return Err(ExitCode::from(2));
        }
    };
    if invocation.options.help {
        output::out(USAGE);
        return Err(ExitCode::SUCCESS);
    }
    let layers = action_layers(&invocation);
    let resolved = match resolve(&layers) {
        Ok(resolved) => resolved,
        Err(error) => {
            output::err(&format!("{label}: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    let endpoint = match open_endpoint(&resolved, &invocation.provider) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            output::err(&format!("{label}: {error}\n"));
            return Err(ExitCode::from(1));
        }
    };
    let workspace = match action_workspace(&invocation, &layers, &resolved) {
        Ok(workspace) => workspace,
        Err(error) => {
            output::err(&format!("{label}: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    if let Err(error) = authorize_discovery_net(&workspace, &endpoint.base_url, label) {
        output::err(&format!("{error}\n"));
        return Err(ExitCode::from(1));
    }
    let store = match action_store(&invocation) {
        Ok(store) => store,
        Err(error) => {
            output::err(&format!("{label}: {error}\n"));
            return Err(ExitCode::from(2));
        }
    };
    Ok(ActionSetup {
        invocation,
        resolved,
        endpoint,
        workspace,
        store,
    })
}
/// Report the effort levels and the conflict a route can add.
fn report_efforts(
    out: &mut String,
    profile: &ModelProfile,
    route: Option<&replen_base::replen_config::ModelRoute>,
) {
    let efforts_config = route.and_then(|r| r.efforts.clone());
    let efforts = profile.efforts.effective(efforts_config);
    let value = efforts.value.as_ref().map_or_else(
        || String::from("unknown"),
        |levels| {
            if levels.is_empty() {
                String::from("[]")
            } else {
                levels.join(",")
            }
        },
    );
    let mut details = format!(
        "{value:<12} {} ({})",
        efforts.source.label(),
        efforts.kind.label()
    );
    if let Some(conflict) = &efforts.conflict {
        let _ = write!(
            details,
            " conflict config={} endpoint={}",
            conflict.config.join(","),
            conflict.endpoint.join(",")
        );
    }
    line(out, "efforts", &details);
}

/// Report the cache fields and the evidence behind them.
fn report_cache(out: &mut String, profile: &ModelProfile) {
    let cache = profile
        .cache
        .effective(None::<replen_base::replen_provider::CacheReporting>);
    let cache_value = cache.value.map_or(
        "unknown",
        replen_base::replen_provider::CacheReporting::label,
    );
    let mut cache_line = format!(
        "{cache_value:<12} {} ({})",
        cache.source.label(),
        cache.kind.label()
    );
    if let Some(evidence) = &cache.evidence
        && cache.source != FactSource::Config
    {
        let _ = write!(cache_line, " — {evidence}");
    }
    line(out, "cache_fields", &cache_line);
}
/// Run `replen models discover`.
pub fn discover_main(args: &[String]) -> ExitCode {
    let ActionSetup {
        invocation,
        resolved,
        endpoint,
        workspace,
        store,
    } = match action_setup(args, ActionKind::Discover) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let headers = protocol_headers(endpoint.protocol);
    let mut declarations = match fetch_models(&endpoint.transport, &endpoint.base_url, &headers) {
        Ok(declarations) => declarations,
        Err(error) => {
            output::err(&format!("replen models discover: {error}\n"));
            return ExitCode::from(1);
        }
    };
    if invocation.all {
        for declaration in &mut declarations {
            if let Err(error) =
                authorize_discovery_net(&workspace, &endpoint.base_url, "replen models discover")
            {
                output::err(&format!("{error}\n"));
                return ExitCode::from(1);
            }
            if let Ok(detail) = fetch_model(
                &endpoint.transport,
                &endpoint.base_url,
                &declaration.id,
                &headers,
            ) {
                merge_declaration(declaration, detail);
            }
        }
    }
    declarations.retain(|declaration| resolved.config().managed.allows_model(&declaration.id));
    if declarations.is_empty() {
        output::err("replen models discover: the endpoint returned no allowed models\n");
        return ExitCode::from(1);
    }
    let now = unix_now();
    let config = resolved.config();
    let mut failures = 0;
    for declaration in &declarations {
        let profile = match merge_profile(
            &store,
            &invocation.provider,
            &endpoint.base_url,
            declaration,
            endpoint.protocol,
            now,
        ) {
            Ok(profile) => profile,
            Err(error) => {
                output::err(&format!("replen models discover: {error}\n"));
                failures += 1;
                continue;
            }
        };
        if let Err(error) = store.save(&profile) {
            output::err(&format!("replen models discover: {error}\n"));
            failures += 1;
            continue;
        }
        output::out(&profile_report(&profile, config));
    }
    if failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Run `replen models probe`.
pub fn probe_main(args: &[String]) -> ExitCode {
    let setup = match action_setup(args, ActionKind::Probe) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let headers = protocol_headers(setup.endpoint.protocol);
    let listed = match fetch_models(
        &setup.endpoint.transport,
        &setup.endpoint.base_url,
        &headers,
    ) {
        Ok(listed) => listed,
        Err(error) => {
            output::err(&format!("replen models probe: {error}\n"));
            return ExitCode::from(1);
        }
    };
    let targets: Vec<String> = if setup.invocation.all {
        listed
            .iter()
            .map(|declaration| declaration.id.clone())
            .collect()
    } else {
        let model = setup.invocation.model.as_ref().or(setup
            .endpoint
            .provider_entry
            .default_model
            .as_ref());
        let Some(model) = model else {
            output::err(
                "replen models probe: name a model, pass --all, or set providers.catalog.<name>.default_model\n",
            );
            return ExitCode::from(2);
        };
        vec![model.clone()]
    };
    if targets.is_empty() {
        output::err("replen models probe: the endpoint returned no models\n");
        return ExitCode::from(1);
    }
    let now = unix_now();
    let mut failed = 0;
    for target in &targets {
        if probe_target(&setup, target, &listed, &headers, now) {
            failed += 1;
        }
    }
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Probe one model and store its refreshed profile.
///
/// Returns whether the target failed, so the caller can count failures
/// without the loop body growing into a second command.
fn probe_target(
    setup: &ActionSetup,
    target: &str,
    listed: &[ModelDeclaration],
    headers: &[(String, String)],
    now: u64,
) -> bool {
    if !setup.resolved.config().managed.allows_model(target) {
        output::err(&format!(
            "replen models probe: {target}: model refused by managed policy; add it to managed.allowed_models\n"
        ));
        return true;
    }
    let mut declaration = listed
        .iter()
        .find(|declaration| declaration.id == *target)
        .cloned()
        .unwrap_or_else(|| {
            fetch_model(
                &setup.endpoint.transport,
                &setup.endpoint.base_url,
                target,
                headers,
            )
            .unwrap_or_else(|_| ModelDeclaration::id_only(target.to_owned()))
        });
    if setup.invocation.all
        && let Ok(detail) = fetch_model(
            &setup.endpoint.transport,
            &setup.endpoint.base_url,
            target,
            headers,
        )
    {
        merge_declaration(&mut declaration, detail);
    }
    let mut profile = match merge_profile(
        &setup.store,
        &setup.invocation.provider,
        &setup.endpoint.base_url,
        &declaration,
        setup.endpoint.protocol,
        now,
    ) {
        Ok(profile) => profile,
        Err(error) => {
            output::err(&format!("replen models probe: {error}\n"));
            return true;
        }
    };
    let config = setup.resolved.config();
    if !setup.invocation.refresh
        && profile.probed
        && profile.probe_version == Some(PROBE_VERSION)
        && profile.is_current()
    {
        output::out(&profile_report(&profile, config));
        return false;
    }
    if let Err(error) = authorize_model_call(&setup.workspace, target) {
        output::err(&format!("replen models probe: {target}: {error}\n"));
        return true;
    }
    if let Err(error) = authorize_discovery_net(
        &setup.workspace,
        &setup.endpoint.base_url,
        "replen models probe",
    ) {
        output::err(&format!("replen models probe: {target}: {error}\n"));
        return true;
    }
    match probe_model(
        &setup.endpoint.transport,
        &setup.endpoint.base_url,
        setup.endpoint.protocol,
        target,
        &declaration,
        &ProbeOptions::default(),
    ) {
        Ok(report) => {
            profile.apply_probe(&report);
            for error in &report.errors {
                output::err(&format!("replen models probe: {target}: {error}\n"));
            }
            if let Err(error) = setup.store.save(&profile) {
                output::err(&format!("replen models probe: {error}\n"));
                return true;
            }
            output::out(&profile_report(&profile, config));
            false
        }
        Err(error) => {
            output::err(&format!("replen models probe: {target}: {error}\n"));
            true
        }
    }
}

/// The stored profile for one configured provider/model pair.
///
/// Returns `None` when the machine store has no current record for the
/// endpoint; callers then fall back to configured values.
pub fn stored_profile(config: &Effective, provider: &str, model: &str) -> Option<ModelProfile> {
    let base_url = config
        .providers
        .catalog
        .get(provider)?
        .base_url
        .as_deref()?;
    ModelStore::default_store()?
        .get(provider, base_url, model)
        .ok()
        .flatten()
        .filter(ModelProfile::is_current)
}

/// Capability names this profile measured true, for display and protocol.
#[must_use]
pub fn profile_capabilities(profile: &ModelProfile) -> Vec<String> {
    let mut names = Vec::new();
    for (name, value) in [
        ("tools", profile.tools.value),
        ("parallel_tools", profile.parallel_tools.value),
        ("streaming_tools", profile.streaming.value),
        ("strict_schema", profile.strict_schema.value),
        ("json_mode", profile.json_mode.value),
        ("reasoning", profile.reasoning.value),
        ("image_input", profile.vision.value),
    ] {
        if value == Some(true) {
            names.push(String::from(name));
        }
    }
    if profile
        .cache
        .value
        .is_some_and(|cache| cache != replen_base::replen_provider::CacheReporting::None)
    {
        names.push(String::from("cache_fields"));
    }
    names
}

/// Configured values that disagree with the stored endpoint profile.
#[must_use]
pub fn profile_conflicts(
    profile: &ModelProfile,
    route: &replen_base::replen_config::ModelRoute,
) -> Vec<String> {
    let mut conflicts = Vec::new();
    if let Some(conflict) = profile.context.effective(route.context).conflict {
        conflicts.push(format!(
            "context: endpoint {} vs config {}",
            conflict.endpoint, conflict.config
        ));
    }
    if let Some(conflict) = profile.efforts.effective(route.efforts.clone()).conflict {
        conflicts.push(format!(
            "efforts: endpoint [{}] vs config [{}]",
            conflict.endpoint.join(","),
            conflict.config.join(",")
        ));
    }
    if let Some(conflict) = profile.vision.effective(route.vision).conflict {
        conflicts.push(format!(
            "vision: endpoint {} vs config {}",
            conflict.endpoint, conflict.config
        ));
    }
    conflicts
}
/// Stored profiles for one provider, for `explain --provider`.
fn append_profiles(out: &mut String, config: &Effective, provider: &str) {
    let Some(store) = ModelStore::default_store() else {
        return;
    };
    let Ok(profiles) = store.load() else {
        return;
    };
    for profile in profiles
        .iter()
        .filter(|profile| profile.provider == provider)
    {
        out.push('\n');
        out.push_str(&profile_report(profile, config));
    }
}
/// The two refusals the report can produce.
#[derive(Debug)]
pub enum ReportError {
    /// The configuration itself is wrong.
    Config(ConfigError),
    /// The catalogue cannot be read.
    Route(RouteError),
}

impl std::fmt::Display for ReportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => write!(f, "{error}"),
            Self::Route(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ReportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Route(error) => Some(error),
        }
    }
}

impl From<ConfigError> for ReportError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<RouteError> for ReportError {
    fn from(error: RouteError) -> Self {
        Self::Route(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{Explain, Question, UsageError, parse};
    use crate::cli::options::Options;
    use replen_base::replen_core::WORKSPACE_MARKER;
    use replen_base::replen_routing::Criteria;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    /// The routing criteria a parsed invocation carries.
    fn criteria(invocation: &Explain) -> Result<&Criteria, String> {
        match &invocation.question {
            Question::Route(result) => result.as_ref().map_err(Clone::clone),
            Question::Provider(_) => Err(String::from("a provider question has no criteria")),
        }
    }

    #[test]
    fn the_evidence_command_line_parses() -> Fallible {
        let invocation = parse(["explain", "--role", "implementation", "--size", "3"])?;
        let criteria = criteria(&invocation)?;
        assert_eq!(criteria.role(), "implementation");
        assert_eq!(criteria.size(), 3);
        Ok(())
    }

    #[test]
    fn every_criterion_reaches_the_criteria() -> Fallible {
        let invocation = parse([
            "explain",
            "--role",
            "implementation",
            "--size",
            "4",
            "--language",
            "rust",
            "--context",
            "200000",
            "--vision",
            "--max-cost",
            "standard",
        ])?;
        let criteria = criteria(&invocation)?;
        assert_eq!(criteria.size(), 4);
        assert_eq!(criteria.language(), Some("rust"));
        assert_eq!(criteria.context(), Some(200_000));
        assert!(criteria.needs_vision());
        assert_eq!(
            criteria.cost_ceiling(),
            Some(replen_base::replen_config::CostTier::Standard)
        );
        Ok(())
    }

    #[test]
    fn a_missing_role_is_a_usage_error() -> Fallible {
        let invocation = parse(["explain"])?;
        assert!(criteria(&invocation).is_err());
        Ok(())
    }

    #[test]
    fn a_weight_outside_the_board_range_is_refused() -> Fallible {
        let invocation = parse(["explain", "--role", "implementation", "--size", "9"])?;
        assert!(criteria(&invocation).is_err());
        Ok(())
    }

    #[test]
    fn a_flag_without_a_value_is_refused() {
        assert_eq!(
            parse(["explain", "--role"]),
            Err(UsageError(String::from("`--role` needs a value")))
        );
    }

    #[test]
    fn an_unknown_option_is_refused_rather_than_ignored() -> Fallible {
        let error = parse(["explain", "--role", "implementation", "--verbose"])
            .err()
            .ok_or("an unknown option was accepted")?;
        assert!(error.to_string().contains("--verbose"), "{error}");
        Ok(())
    }

    #[test]
    fn an_unknown_tier_names_the_tiers() -> Fallible {
        let error = parse(["explain", "--role", "implementation", "--max-cost", "cheap"])
            .err()
            .ok_or("an unknown tier was accepted")?;
        assert!(
            error.to_string().contains("low, standard and high"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn the_default_size_is_an_m_item() -> Fallible {
        let invocation = parse(["explain", "--role", "implementation"])?;
        assert_eq!(criteria(&invocation)?.size(), super::DEFAULT_SIZE);
        Ok(())
    }

    #[test]
    fn a_set_flag_needs_a_key_and_a_value() -> Fallible {
        let invocation = parse([
            "explain",
            "--role",
            "implementation",
            "--set",
            "routing.approved=x",
        ])?;
        assert_eq!(
            invocation.flags,
            [(String::from("routing.approved"), String::from("x"))]
        );
        assert!(parse(["explain", "--role", "r", "--set", "loose"]).is_err());
        Ok(())
    }

    #[test]
    fn a_provider_question_parses() -> Fallible {
        let invocation = parse(["explain", "--provider", "groq"])?;
        assert_eq!(
            invocation.question,
            Question::Provider(String::from("groq"))
        );
        Ok(())
    }

    #[test]
    fn role_and_provider_are_two_questions_and_the_command_takes_one() -> Fallible {
        let error = parse(["explain", "--role", "implementation", "--provider", "groq"])
            .err()
            .ok_or("two questions were accepted")?;
        assert!(error.to_string().contains("name one"), "{error}");
        Ok(())
    }

    #[test]
    fn a_routing_criterion_means_nothing_for_a_provider() -> Fallible {
        let error = parse(["explain", "--provider", "groq", "--size", "3"])
            .err()
            .ok_or("a routing flag was ignored")?;
        assert!(error.to_string().contains("--size"), "{error}");
        assert!(error.to_string().contains("--provider"), "{error}");
        Ok(())
    }

    #[test]
    fn help_prints_the_usage_and_exits_zero() -> Fallible {
        let invocation = parse(["explain", "--help"])?;
        assert!(invocation.options.help);
        let empty = Explain {
            question: Question::Route(Err(String::new())),
            options: Options {
                help: true,
                ..Options::default()
            },
            project: None,
            flags: Vec::new(),
        };
        assert_eq!(
            super::run(&empty),
            std::process::ExitCode::SUCCESS,
            "help must not fail"
        );
        Ok(())
    }

    /// Write one workspace-layer config that admits `name` as `kind`.
    fn configure(root: &std::path::Path, name: &str, kind: &str, approved: &[&str]) -> Fallible {
        std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
        let list = approved
            .iter()
            .map(|provider| format!("\"{provider}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.join(WORKSPACE_MARKER).join("providers.toml"),
            format!(
                concat!(
                    "[providers.catalog.{name}]\n",
                    "kind = \"{kind}\"\n",
                    "base_url = \"https://example.test/v1\"\n",
                    "default_model = \"m\"\n",
                    "\n[routing]\n",
                    "approved = [{list}]\n",
                ),
                name = name,
                kind = kind,
                list = list,
            ),
        )?;
        Ok(())
    }

    /// An invocation explaining one provider in `root`.
    fn provider_invocation(root: &std::path::Path, name: &str) -> Explain {
        Explain {
            question: Question::Provider(name.to_owned()),
            options: Options {
                root: root.to_path_buf(),
                ..Options::default()
            },
            project: None,
            flags: Vec::new(),
        }
    }

    #[test]
    fn live_discovery_and_probe_refuse_without_a_permission_grant() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-live-gate")?;
        configure(&root, "llama", "local", &["llama"])?;
        let args = [
            String::from("--root"),
            root.path().to_string_lossy().into_owned(),
            String::from("llama"),
        ];
        let invocation = super::parse_action(&args, super::ModelPositional::Allowed)?;
        let isolated = || {
            replen_base::replen_config::Layers::new()
                .with_workspace(root.path().join(WORKSPACE_MARKER))
        };
        let layers = isolated();
        let resolved = replen_base::replen_config::resolve(&layers)?;
        let workspace = super::action_workspace(&invocation, &layers, &resolved)?;
        for refused in [
            super::authorize_discovery_net(&workspace, "https://example.test/v1", "probe"),
            super::authorize_model_call(&workspace, "m"),
        ] {
            let message = refused.err().ok_or("default policy must refuse")?;
            assert!(
                message.contains("permission.denied") || message.contains("denied"),
                "{message}"
            );
            assert!(message.contains("allow rule"), "{message}");
        }
        std::fs::write(
            root.path().join(WORKSPACE_MARKER).join("permissions.toml"),
            "[permissions]\nallow = [\"net.http:https://example.test:443/v1\", \"model.call:*\"]\n",
        )?;
        let layers = isolated();
        let resolved = replen_base::replen_config::resolve(&layers)?;
        let workspace = super::action_workspace(&invocation, &layers, &resolved)?;
        super::authorize_discovery_net(&workspace, "https://example.test/v1", "probe")
            .map_err(std::io::Error::other)?;
        super::authorize_model_call(&workspace, "m").map_err(std::io::Error::other)?;
        Ok(())
    }

    #[test]
    fn a_provider_with_no_fixture_says_its_quirks_are_defaults() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-provider-unproven")?;
        configure(&root, "groq", "openai", &["groq"])?;
        let invocation = provider_invocation(&root, "groq");
        let (admitted, report) = super::explain_provider(&invocation, "groq")?;
        assert!(admitted);
        assert!(report.contains("admission       admitted"), "{report}");
        assert!(report.contains("kind            openai"), "{report}");
        assert!(
            report.contains("adapter         this build has one"),
            "{report}"
        );
        assert!(
            report.contains("approved        yes, rank 1 of 1"),
            "{report}"
        );
        assert!(report.contains("conformance     unproven"), "{report}");
        assert!(
            report.contains("no fixture in this build"),
            "the absence of a measurement must be stated: {report}"
        );
        // Every capability line is a default, and the conservative values are
        // the ones the ADR wrote down.
        assert!(
            report.contains("tools           yes      default"),
            "{report}"
        );
        assert!(
            report.contains("parallel_tools  no       default"),
            "{report}"
        );
        assert!(
            report.contains("streaming_tools yes      default"),
            "{report}"
        );
        assert!(
            report.contains("max_output      4096     default"),
            "{report}"
        );
        assert!(
            report.contains("wired: `replen-net` over the entry's `base_url`"),
            "the report must say how a run would reach it: {report}"
        );
        assert!(
            !report.contains("no `openai` transport"),
            "the build has an openai transport now, and the report must not deny it: {report}"
        );
        Ok(())
    }

    #[test]
    fn a_proven_provider_marks_only_measured_fields() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-provider-proven")?;
        configure(&root, "Anthropic", "anthropic", &["Anthropic"])?;
        let invocation = provider_invocation(&root, "Anthropic");
        let (admitted, report) = super::explain_provider(&invocation, "Anthropic")?;
        assert!(admitted);
        assert!(report.contains("conformance     proven"), "{report}");
        assert!(
            report.contains("reasoning_field budget   measured"),
            "{report}"
        );
        assert!(
            report.contains("max_output      4096     default"),
            "{report}"
        );
        Ok(())
    }

    #[test]
    fn a_provider_with_no_entry_prints_the_refusal_verbatim() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-provider-missing")?;
        let invocation = provider_invocation(&root, "groq");
        let (admitted, report) = super::explain_provider(&invocation, "groq")?;
        assert!(!admitted);
        assert!(report.contains("admission       refused"), "{report}");
        assert!(report.contains("not in `[providers.catalog]`"), "{report}");
        Ok(())
    }

    #[test]
    fn an_unapproved_provider_is_refused_in_the_report() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-provider-unapproved")?;
        configure(&root, "groq", "openai", &["other"])?;
        let invocation = provider_invocation(&root, "groq");
        let (admitted, report) = super::explain_provider(&invocation, "groq")?;
        assert!(!admitted);
        assert!(report.contains("approved        no"), "{report}");
        assert!(report.contains("routing.approved"), "{report}");
        Ok(())
    }
    #[test]
    fn managed_policy_refuses_provider_and_model_before_live_requests() -> Fallible {
        let root = replen_base::replen_testkit::TempDir::new("models-managed-policy")?;
        configure(&root, "llama", "local", &["llama"])?;
        let managed = root.path().join("managed");
        std::fs::create_dir_all(&managed)?;
        std::fs::write(
            managed.join("config.toml"),
            "[managed]\nallowed_providers = [\"other\"]\n",
        )?;
        let layers =
            replen_base::replen_config::Layers::discover(root.path(), None).with_managed(&managed);
        let resolved = replen_base::replen_config::resolve(&layers)?;
        let error = super::open_endpoint(&resolved, "llama")
            .err()
            .ok_or("managed provider allowlist must refuse discovery/probe")?;
        assert!(error.contains("managed policy"), "{error}");
        std::fs::write(
            managed.join("config.toml"),
            "[managed]\nallowed_providers = [\"llama\"]\nallowed_models = [\"m2\"]\n",
        )?;
        let resolved = replen_base::replen_config::resolve(&layers)?;
        assert!(super::open_endpoint(&resolved, "llama").is_ok());
        assert!(!resolved.config().managed.allows_model("m1"));
        assert!(resolved.config().managed.allows_model("m2"));
        Ok(())
    }
}
