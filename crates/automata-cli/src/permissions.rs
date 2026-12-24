//! `automata permissions explain`: why a permission request gets its decision.
//!
//! The command builds the same layered policies the daemon broker uses, asks
//! the broker one question, and prints the decision, the winning rule, every
//! rule that was considered, and the layers that contributed policy. It never
//! writes configuration or state.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use automata_config::{Layers, Origin, Resolved};
use automata_permissions::{Broker, Consumed, Decision, Explanation, Scope};

use crate::output;

/// The usage text.
pub const USAGE: &str = "\
usage: automata permissions explain <action> <resource> [options]

verbs:
  explain <action> <resource>
                       print the decision, winning rule, considered rules
                       and layers for one permission request
                       (for example: explain fs.write .git/config)

options:
  --root <dir>         the workspace root (default: the current directory)
  --project <name>     include one project layer under the workspace
  --set <key>=<value>  a session flag, the highest layer; repeatable
  --json               emit the explanation as versioned JSON
  -h, --help           this text
";

/// One parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The action, for example `fs.write`.
    pub action: String,
    /// The resource, for example `.git/config`.
    pub resource: String,
    /// The workspace root.
    pub root: PathBuf,
    /// Optional project layer name.
    pub project: Option<String>,
    /// Session config flags.
    pub flags: Vec<(String, String)>,
    /// Emit JSON instead of text.
    pub json: bool,
}

/// A command-line parse failure.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(
    /// What to tell the operator.
    pub String,
);

impl std::fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Parse the words after `automata permissions`.
///
/// # Errors
///
/// Returns [`UsageError`] when the verb is missing, a positional is missing,
/// or an option is malformed.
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
    let mut json = false;
    let mut positional: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => {
                return Err(UsageError(String::from("help requested")));
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError(String::from("--root needs a directory")))?;
                root = Some(PathBuf::from(value.as_ref()));
            }
            "--project" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError(String::from("--project needs a name")))?;
                project = Some(value.as_ref().to_owned());
            }
            "--set" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError(String::from("--set needs key=value")))?;
                let text = value.as_ref();
                let (key, value) = text
                    .split_once('=')
                    .filter(|(key, _)| !key.is_empty())
                    .ok_or_else(|| UsageError(format!("`--set {text}` is not key=value")))?;
                flags.push((key.to_owned(), value.to_owned()));
            }
            "--json" => json = true,
            other if other.starts_with("--") => {
                return Err(UsageError(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_owned()),
        }
    }
    if verb.as_deref() != Some("explain") {
        return Err(UsageError(String::from(
            "permissions needs the verb `explain`",
        )));
    }
    let mut positional = positional.into_iter();
    let action = positional.next().ok_or_else(|| {
        UsageError(String::from(
            "explain needs an action, for example fs.write",
        ))
    })?;
    let resource = positional.next().ok_or_else(|| {
        UsageError(String::from(
            "explain needs a resource, for example .git/config",
        ))
    })?;
    if positional.next().is_some() {
        return Err(UsageError(String::from(
            "explain takes one action and one resource",
        )));
    }
    Ok(Invocation {
        action,
        resource,
        root: root.unwrap_or_else(current_dir),
        project,
        flags,
        json,
    })
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The single answer the command renders.
#[derive(Debug)]
pub struct Report {
    /// The action asked about.
    pub action: String,
    /// The resource asked about.
    pub resource: String,
    /// The broker's decision.
    pub decision: Decision,
    /// The stable refusal code, when denied.
    pub code: Option<String>,
    /// The winning rule, rendered.
    pub winner: Option<String>,
    /// The winning rule's scope.
    pub scope: Option<String>,
    /// The class default for the action.
    pub default: Option<String>,
    /// Why the request was refused before a rule was read.
    pub refusal: Option<String>,
    /// Why the action is reserved to a human.
    pub authority: Option<String>,
    /// Rules that applied and did not win.
    pub considered: Vec<String>,
    /// Layers that contributed permission rules.
    pub layers: Vec<LayerLine>,
}

/// One layer's contribution to the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerLine {
    /// The file or flag that carried the table.
    pub origin: String,
    /// The broker scope the layer maps to.
    pub scope: String,
    /// The effective mode set by the layer, if any.
    pub mode: Option<String>,
    /// The declared allow entries.
    pub allow: Vec<String>,
    /// The declared ask entries.
    pub ask: Vec<String>,
    /// The declared deny entries.
    pub deny: Vec<String>,
}

/// Explain one request from the resolved configuration.
///
/// # Errors
///
/// Returns a message when the configuration or permission policy cannot be
/// built.
pub fn explain(invocation: &Invocation) -> Result<Report, String> {
    let mut layers = Layers::discover(&invocation.root, invocation.project.as_deref());
    for (key, value) in &invocation.flags {
        layers.set(key.clone(), value.clone());
    }
    let resolved = automata_config::resolve(&layers).map_err(|error| error.to_string())?;
    let policies =
        automata_config::policies(&resolved, &layers).map_err(|error| error.to_string())?;
    let broker = policies.into_iter().fold(
        Broker::new(&invocation.root).map_err(|error| error.to_string())?,
        Broker::with_policy,
    );
    let explanation = broker.check(
        &invocation.action,
        &invocation.resource,
        0,
        &Consumed::none(),
    );
    Ok(report(invocation, &resolved, &layers, &explanation))
}

fn report(
    invocation: &Invocation,
    resolved: &Resolved,
    layers: &Layers,
    explanation: &Explanation,
) -> Report {
    let layers = resolved
        .permission_layers()
        .iter()
        .filter(|layer| layer.origin != Origin::Builtin)
        .map(|layer| LayerLine {
            origin: layer.origin.to_string(),
            scope: scope_name(layer, layers),
            mode: layer
                .permissions
                .mode
                .map(|mode| format!("{mode:?}").to_lowercase()),
            allow: layer.permissions.allow.clone().unwrap_or_default(),
            ask: layer.permissions.ask.clone().unwrap_or_default(),
            deny: layer.permissions.deny.clone().unwrap_or_default(),
        })
        .collect();
    Report {
        action: invocation.action.clone(),
        resource: invocation.resource.clone(),
        decision: explanation.decision(),
        code: explanation.code().map(str::to_owned),
        winner: explanation
            .winner()
            .map(|candidate| candidate.rule().to_string()),
        scope: explanation
            .winner()
            .map(|candidate| candidate.rule().scope().as_str().to_owned()),
        default: explanation
            .default_decision()
            .map(|decision| decision.as_str().to_owned()),
        refusal: explanation.refusal().map(str::to_owned),
        authority: explanation
            .authority()
            .map(|authority| authority.as_str().to_owned()),
        considered: explanation
            .alternatives()
            .iter()
            .map(ToString::to_string)
            .collect(),
        layers,
    }
}

fn scope_name(layer: &automata_config::PermissionLayer, layers: &Layers) -> String {
    scope_for_layer(layer, layers).as_str().to_owned()
}

fn scope_for_layer(layer: &automata_config::PermissionLayer, layers: &Layers) -> Scope {
    match &layer.origin {
        Origin::Builtin | Origin::Managed(_) => Scope::Global,
        Origin::SessionFlag { .. } => Scope::Session,
        Origin::File(path) => {
            if let Some(project) = layers.project_dir()
                && path.starts_with(project)
            {
                return Scope::Project;
            }
            if let Some(workspace) = layers.workspace_dir()
                && path.starts_with(workspace)
            {
                return Scope::Workspace;
            }
            Scope::Global
        }
    }
}

/// Render a report as the lines an operator reads.
#[must_use]
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "action     {}", report.action);
    let _ = writeln!(out, "resource   {}", report.resource);
    let _ = writeln!(out, "decision   {}", report.decision);
    if let Some(code) = &report.code {
        let _ = writeln!(out, "code       {code}");
    }
    if let Some(default) = &report.default {
        let _ = writeln!(out, "default    {default}");
    }
    if let Some(refusal) = &report.refusal {
        let _ = writeln!(out, "refusal    {refusal}");
    }
    if let Some(authority) = &report.authority {
        let _ = writeln!(out, "authority  {authority}");
    }
    if let Some(winner) = &report.winner {
        let _ = writeln!(out, "rule       {winner}");
    }
    if let Some(scope) = &report.scope {
        let _ = writeln!(out, "scope      {scope}");
    }
    if report.considered.is_empty() {
        out.push_str("considered (none)\n");
    } else {
        for candidate in &report.considered {
            let _ = writeln!(out, "considered {candidate}");
        }
    }
    if report.layers.is_empty() {
        out.push_str("layers     (none; class defaults answer)\n");
    } else {
        for layer in &report.layers {
            let _ = writeln!(
                out,
                "layer      {} [{}] mode={} allow=[{}] ask=[{}] deny=[{}]",
                layer.origin,
                layer.scope,
                layer.mode.as_deref().unwrap_or("unset"),
                layer.allow.join(", "),
                layer.ask.join(", "),
                layer.deny.join(", ")
            );
        }
    }
    out
}

/// Render a report as machine JSON.
///
/// # Errors
///
/// Returns a serialization error, which for these plain values cannot happen.
pub fn render_json(report: &Report) -> Result<String, serde_json::Error> {
    let value = serde_json::json!({
        "schema_version": 1,
        "action": report.action,
        "resource": report.resource,
        "decision": report.decision.as_str(),
        "code": report.code,
        "default": report.default,
        "refusal": report.refusal,
        "authority": report.authority,
        "rule": report.winner,
        "scope": report.scope,
        "considered": report.considered,
        "layers": report.layers.iter().map(|layer| serde_json::json!({
            "origin": layer.origin,
            "scope": layer.scope,
            "mode": layer.mode,
            "allow": layer.allow,
            "ask": layer.ask,
            "deny": layer.deny,
        })).collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&value)
}

/// Run the command and return the process exit code.
pub fn run(invocation: &Invocation) -> ExitCode {
    match explain(invocation) {
        Ok(report) => {
            if invocation.json {
                match render_json(&report) {
                    Ok(text) => output::out(&format!("{text}\n")),
                    Err(error) => {
                        output::err(&format!("automata permissions explain: {error}\n"));
                        return ExitCode::from(2);
                    }
                }
            } else {
                output::out(&render(&report));
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata permissions explain: {error}\n"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_requires_explain_action_and_resource() {
        assert!(parse(["explain", "fs.write"]).is_err());
        assert!(parse(["list"]).is_err());
        let parsed = match parse([
            "explain",
            "fs.write",
            ".git/config",
            "--root",
            "/tmp/opencode/ws",
            "--json",
        ]) {
            Ok(value) => value,
            Err(error) => panic!("parse failed: {error}"),
        };
        assert_eq!(parsed.action, "fs.write");
        assert_eq!(parsed.resource, ".git/config");
        assert!(parsed.json);
    }

    #[test]
    fn explain_renders_winner_considered_rules_and_layers() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = automata_testkit::TempDir::new("permissions-cli-explain")?;
        let layer = directory.path().join(".automata");
        std::fs::create_dir_all(&layer)?;
        std::fs::write(
            layer.join("permissions.toml"),
            "schema_version = 1\n\n[permissions]\nmode = \"ask\"\nallow = [\"fs.write:**\"]\ndeny = [\"fs.write:.git/**\"]\n",
        )?;
        let invocation = Invocation {
            action: String::from("fs.write"),
            resource: String::from(".git/config"),
            root: directory.path().to_path_buf(),
            project: None,
            flags: Vec::new(),
            json: false,
        };
        let report = explain(&invocation).map_err(|error| format!("explain: {error}"))?;
        assert_eq!(report.decision, Decision::Deny);
        assert_eq!(report.code.as_deref(), Some("permission.denied"));
        assert!(
            report
                .winner
                .as_deref()
                .is_some_and(|rule| rule.contains(".git/**")),
            "winner must name the deny: {:?}",
            report.winner
        );
        assert!(
            report
                .considered
                .iter()
                .any(|candidate| candidate.contains("fs.write allow")
                    || candidate.contains("fs.write ask")),
            "considered rules must name the allow/ask beaten by the meet: {:?}",
            report.considered
        );
        assert!(
            report.layers.iter().any(|layer| layer.scope == "workspace"
                && layer.deny.contains(&String::from("fs.write:.git/**"))),
            "layers must name the workspace file and its rules: {:?}",
            report.layers
        );
        let text = render(&report);
        assert!(text.contains("decision   deny"), "{text}");
        assert!(text.contains("permission.denied"), "{text}");
        assert!(text.contains(".git/**"), "{text}");
        let json = render_json(&report)?;
        assert!(json.contains("\"schema_version\": 1"), "{json}");
        assert!(json.contains("\"decision\": \"deny\""), "{json}");
        Ok(())
    }

    #[test]
    fn explain_evaluates_session_flags() -> Result<(), Box<dyn std::error::Error>> {
        let directory = automata_testkit::TempDir::new("permissions-cli-flags")?;
        let layer = directory.path().join(".automata");
        std::fs::create_dir_all(&layer)?;
        std::fs::write(
            layer.join("permissions.toml"),
            "schema_version = 1\n\n[permissions]\nallow = [\"fs.write:**\"]\n",
        )?;
        let invocation = Invocation {
            action: String::from("fs.write"),
            resource: String::from("src/main.rs"),
            root: directory.path().to_path_buf(),
            project: None,
            flags: vec![(
                String::from("permissions.deny"),
                String::from("[\"fs.write:**\"]"),
            )],
            json: false,
        };
        let report = explain(&invocation).map_err(|error| format!("explain: {error}"))?;
        assert_eq!(report.decision, Decision::Deny, "session flag must narrow");
        Ok(())
    }
}
