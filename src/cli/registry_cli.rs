// SPDX-License-Identifier: MIT OR Apache-2.0
//! CLI commands for the signed local plugin registry manager.

use std::path::PathBuf;
use std::process::ExitCode;

use replen_base::replen_plugins::PluginError;
use replen_base::replen_plugins::manager::{RegistryChange, RegistryManager, RegistryOptions};
use serde_json::json;

use crate::cli::output;

pub const USAGE: &str = "\
usage: replen plugins <registry verb> [options]

registry verbs:
  preview <package> --index <index.json> --trust <trust.toml>
  install <package> --index <index.json> --trust <trust.toml>
  update <package> --index <index.json> --trust <trust.toml>
  rollback <package> --index <index.json> --trust <trust.toml>
  disable <package>
  enable <package>

options:
  --root <dir>             workspace root (default: current directory)
  --index <file>           signed registry index JSON
  --trust <file>           operator plugin-trust TOML
  --version <semver>       exact package version (default newest)
  --host-version <semver>  host version checked for compatibility
  --manifest-version <n>   manifest schema version (default 2)
  --schema-version <n>     plugin/UI schema version (default 1)
  --preview                dry-run install/update without writing files
  --offline                accepted explicitly; local index needs no network
  --json                   emit one JSON object describing the change
  -h, --help               this text

exit codes:
  0  success
  1  registry refusal (signature, digest, revocation, compatibility, state)
  2  usage error or missing tool
";

struct Parsed {
    root: PathBuf,
    index: Option<PathBuf>,
    trust: Option<PathBuf>,
    version: Option<String>,
    host_version: String,
    manifest_version: u32,
    schema_version: u32,
    preview: bool,
    json: bool,
    help: bool,
    positional: Vec<String>,
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut parsed = Parsed {
        root: std::env::current_dir().map_err(|error| format!("cannot read cwd: {error}"))?,
        index: None,
        trust: None,
        version: None,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        manifest_version: 2,
        schema_version: 1,
        preview: false,
        json: false,
        help: false,
        positional: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let mut take_value = |flag: &str| -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg {
            "-h" | "--help" => parsed.help = true,
            "--preview" => parsed.preview = true,
            "--offline" => {}
            "--json" => parsed.json = true,
            "--root" => parsed.root = PathBuf::from(take_value(arg)?),
            "--index" => parsed.index = Some(PathBuf::from(take_value(arg)?)),
            "--trust" => parsed.trust = Some(PathBuf::from(take_value(arg)?)),
            "--version" => parsed.version = Some(take_value(arg)?),
            "--host-version" => parsed.host_version = take_value(arg)?,
            "--manifest-version" => {
                parsed.manifest_version = take_value(arg)?
                    .parse()
                    .map_err(|_| String::from("--manifest-version must be an integer"))?;
            }
            "--schema-version" => {
                parsed.schema_version = take_value(arg)?
                    .parse()
                    .map_err(|_| String::from("--schema-version must be an integer"))?;
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option '{flag}'"));
            }
            value => parsed.positional.push(value.to_owned()),
        }
        index += 1;
    }
    Ok(parsed)
}

fn usage_error(message: &str) -> ExitCode {
    output::err(&format!("replen plugins: {message}\n\n{USAGE}"));
    ExitCode::from(2)
}

fn change_json(change: &RegistryChange) -> serde_json::Value {
    json!({
        "action": change.action,
        "package": change.package,
        "from_version": change.from_version,
        "to_version": change.to_version,
        "digest": change.digest,
        "manifest_name": change.manifest_name,
        "capabilities": change.capabilities,
        "preview": change.preview,
    })
}

fn render_change(change: &RegistryChange, format: output::OutputFormat) -> String {
    if format == output::OutputFormat::Json {
        serde_json::to_string_pretty(&change_json(change)).unwrap_or_default()
    } else if change.preview {
        format!(
            "preview {} {}: {} -> {} (plugin {}, capabilities {:?})",
            change.action,
            change.package,
            change.from_version.as_deref().unwrap_or("none"),
            change.to_version.as_deref().unwrap_or("none"),
            change.manifest_name.as_deref().unwrap_or("unknown"),
            change.capabilities
        )
    } else {
        format!(
            "{} {}: {} -> {} (plugin {})",
            change.action,
            change.package,
            change.from_version.as_deref().unwrap_or("none"),
            change.to_version.as_deref().unwrap_or("none"),
            change.manifest_name.as_deref().unwrap_or("unknown")
        )
    }
}

fn refusal(error: &PluginError) -> ExitCode {
    output::err(&format!("replen plugins registry: {error}\n"));
    ExitCode::from(1)
}

fn manager_for(parsed: &Parsed) -> Result<RegistryManager, ExitCode> {
    let Some(index) = &parsed.index else {
        return Err(usage_error("--index <index.json> is required"));
    };
    let Some(trust) = &parsed.trust else {
        return Err(usage_error("--trust <trust.toml> is required"));
    };
    Ok(RegistryManager::new(&parsed.root, index, trust))
}

fn options_for(parsed: &Parsed) -> RegistryOptions<'_> {
    RegistryOptions {
        version: parsed.version.as_deref(),
        host_version: &parsed.host_version,
        manifest_version: parsed.manifest_version,
        schema_version: parsed.schema_version,
    }
}

/// Run one registry plugin command.
pub fn main(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage_error("a registry verb is required");
    };
    let parsed = match parse(rest) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&error),
    };
    if parsed.help || matches!(verb.as_str(), "-h" | "--help") {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    if parsed.positional.len() != 1 {
        return usage_error("exactly one package name is required");
    }
    let package = &parsed.positional[0];
    if !matches!(
        verb.as_str(),
        "install" | "update" | "rollback" | "preview" | "disable" | "enable"
    ) {
        return usage_error(&format!("unknown registry verb '{verb}'"));
    }
    let result: Result<RegistryChange, PluginError> =
        if matches!(verb.as_str(), "disable" | "enable") {
            let manager = RegistryManager::new(
                &parsed.root,
                parsed.index.clone().unwrap_or_default(),
                parsed.trust.clone().unwrap_or_default(),
            );
            if verb == "disable" {
                manager.disable(package)
            } else {
                manager.enable(package)
            }
        } else {
            let manager = match manager_for(&parsed) {
                Ok(manager) => manager,
                Err(code) => return code,
            };
            let options = options_for(&parsed);
            let preview_action = verb == "preview"
                || (parsed.preview && matches!(verb.as_str(), "install" | "update"));
            if preview_action {
                manager.preview(package, options)
            } else {
                match verb.as_str() {
                    "install" => manager.install(package, options),
                    "update" => manager.update(package, options),
                    "rollback" => manager.rollback(package, options),
                    _ => return usage_error(&format!("unknown registry verb '{verb}'")),
                }
            }
        };
    match result {
        Ok(change) => {
            output::out(&render_change(
                &change,
                if parsed.json {
                    output::OutputFormat::Json
                } else {
                    output::OutputFormat::Text
                },
            ));
            ExitCode::SUCCESS
        }
        Err(error) => refusal(&error),
    }
}
