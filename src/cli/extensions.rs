//! `replen extensions`: the three extension surfaces, split by purpose.
//!
//! - `skills`: standard Agent Skills (`SKILL.md`) parsed, discovered and listed
//!   across `.replen`, `.agents`, `.claude` and `.opencode` roots.
//! - `tools`: REPL-Tool packages (`tool.toml`) with typed entries and declared
//!   permissions.
//! - `mcp`: REPL-MCP server configuration (`repl-mcp.toml`), separate from
//!   skills and tools.
//! - `migrate`: one-way split of a legacy `SKILL.toml` into those three
//!   artifacts. New discovery never reads `SKILL.toml`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_agent_skills::{
    Catalog as SkillCatalog, Discovery as SkillDiscovery, Skill,
};
use std::collections::BTreeMap;

use replen_base::replen_config::{ConfigError, Layers as ConfigLayers, resolve as resolve_config};
use replen_base::replen_plugins::{
    BuildOutcome, BuildPolicy, Catalog as PluginCatalog, Discovery as PluginDiscovery,
    PluginBuildCache, PluginManifest, PluginOverride, PluginTarget, build_source_plugin,
    launch as plugin_launch, security as plugin_security,
};
use replen_base::replen_repl_mcp::{
    Config as McpConfig, Discovery as McpDiscovery, Scope as McpScope, Transport,
};
use replen_base::replen_repl_tools::{Catalog as ToolCatalog, Discovery as ToolDiscovery, Package};

use crate::cli::output;

const OK: u8 = 0;
const REFUSED: u8 = 1;
const CANNOT_RUN: u8 = 2;

pub(crate) const USAGE: &str = "\
usage: replen extensions <surface|migrate> <verb> [options]

surfaces and verbs:
  skills  list|show <name>|validate
  tools   list|show <name>|validate
  plugins list|show <name>|validate|build [name]|schema
  mcp     list|show <name>|validate
  migrate <legacy-skill-dir>

options:
  --root <dir>        workspace root (default: current directory)
  --surface tui|web|gui
                      filter plugin list/show/validate to a surface after
                      manifest targets intersect [extensions.plugins] config
  -h, --help          this text

exit codes:
  0  the command did what was asked and every declaration parsed
  1  a declaration was refused, or show named an unknown entry
  2  usage error or unreadable workspace
";

/// The main entry point for `replen extensions`.
pub fn main(args: &[String]) -> ExitCode {
    let Some(first) = args.first() else {
        return usage_error("a surface or verb is required");
    };
    if matches!(first.as_str(), "-h" | "--help") {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    let rest = &args[1..];
    match first.as_str() {
        "migrate" => migrate_command(rest),
        "skills" => skills_command(rest),
        "tools" => tools_command(rest),
        "plugins" => plugins_command(rest),
        "mcp" => mcp_command(rest),
        other => usage_error(&format!("unknown surface `{other}`")),
    }
}

#[derive(Debug)]
struct Parsed {
    root: PathBuf,
    positional: Vec<String>,
    help: bool,
    surface: Option<String>,
}

fn parse_options(args: &[String]) -> Result<Parsed, String> {
    let mut root = std::env::current_dir().map_err(|error| format!("cannot read cwd: {error}"))?;
    let mut positional = Vec::new();
    let mut help = false;
    let mut surface = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => help = true,
            "--root" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("`--root` needs a directory".to_owned());
                };
                root = PathBuf::from(value);
            }
            "--surface" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("`--surface` needs tui, web or gui".to_owned());
                };
                surface = Some(value.clone());
            }
            other if other.starts_with("--root=") => {
                root = PathBuf::from(other.trim_start_matches("--root="));
            }
            other if other.starts_with("--surface=") => {
                surface = Some(other.trim_start_matches("--surface=").to_owned());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => positional.push(other.to_owned()),
        }
        index += 1;
    }
    Ok(Parsed {
        root,
        positional,
        help,
        surface,
    })
}

fn usage_error(message: &str) -> ExitCode {
    output::err(&format!("replen extensions: {message}\n\n{USAGE}"));
    ExitCode::from(CANNOT_RUN)
}

fn skills_command(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage_error("skills needs a verb: list, show or validate");
    };
    let parsed = match parse_options(rest) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&format!("skills {verb}: {error}")),
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    let catalog = SkillCatalog::load(&SkillDiscovery::for_workspace(&parsed.root));
    match verb.as_str() {
        "list" => {
            if !parsed.positional.is_empty() {
                return usage_error("skills list takes no positional arguments");
            }
            let text = render_skills_list(&catalog);
            output::out(&text);
            exit_for(if catalog.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        "show" => {
            if parsed.positional.len() != 1 {
                return usage_error("skills show needs one skill name");
            }
            match render_skill_show(&catalog, &parsed.positional[0]) {
                Ok(text) => {
                    output::out(&text);
                    ExitCode::from(OK)
                }
                Err(error) => {
                    output::err(&format!("replen extensions skills show: {error}\n"));
                    ExitCode::from(REFUSED)
                }
            }
        }
        "validate" => {
            if !parsed.positional.is_empty() {
                return usage_error("skills validate takes no positional arguments");
            }
            let text = render_skills_validate(&catalog);
            output::out(&text);
            exit_for(if catalog.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        other => usage_error(&format!("unknown skills verb `{other}`")),
    }
}

fn tools_command(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage_error("tools needs a verb: list, show or validate");
    };
    let parsed = match parse_options(rest) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&format!("tools {verb}: {error}")),
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    let catalog = ToolCatalog::load(&ToolDiscovery::for_workspace(&parsed.root));
    match verb.as_str() {
        "list" => {
            if !parsed.positional.is_empty() {
                return usage_error("tools list takes no positional arguments");
            }
            output::out(&render_tools_list(&catalog));
            exit_for(if catalog.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        "show" => {
            if parsed.positional.len() != 1 {
                return usage_error("tools show needs one package name");
            }
            if let Some(package) = catalog.get(&parsed.positional[0]) {
                output::out(&render_tool_show(package));
                ExitCode::from(OK)
            } else {
                output::err(&format!(
                    "replen extensions tools show: unknown package `{}`\n",
                    parsed.positional[0]
                ));
                ExitCode::from(REFUSED)
            }
        }
        "validate" => {
            if !parsed.positional.is_empty() {
                return usage_error("tools validate takes no positional arguments");
            }
            output::out(&render_tools_validate(&catalog));
            exit_for(if catalog.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        other => usage_error(&format!("unknown tools verb `{other}`")),
    }
}

fn plugins_command(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage_error("plugins needs a verb: list, show, validate, build or schema");
    };
    let parsed = match parse_options(rest) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&format!("plugins {verb}: {error}")),
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    let catalog = PluginCatalog::load(&PluginDiscovery::for_workspace(&parsed.root));
    let surface = match parsed.surface.as_deref() {
        Some(name) => match PluginTarget::parse(name) {
            Some(surface) => Some(surface),
            None => return usage_error(&format!("unknown surface `{name}`: use tui, web or gui")),
        },
        None => None,
    };
    let overrides = match plugin_overrides(&parsed.root) {
        Ok(overrides) => overrides,
        Err(error) => {
            output::err(&format!("replen extensions plugins: {error}\n"));
            return ExitCode::from(REFUSED);
        }
    };
    match verb.as_str() {
        "list" => {
            if !parsed.positional.is_empty() {
                return usage_error("plugins list takes no positional arguments");
            }
            output::out(&render_plugins_list(&catalog, &overrides, surface));
            exit_for(if catalog.refused().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        "show" => {
            if parsed.positional.len() != 1 {
                return usage_error("plugins show needs one plugin name");
            }
            if let Some(plugin) = catalog.get(&parsed.positional[0]) {
                if let Some(surface) = surface
                    && !effective_applies(plugin, &overrides, surface)
                {
                    output::err(&format!(
                        "replen extensions plugins show: plugin '{}' is not active on surface `{}`\n",
                        plugin.name(),
                        surface.as_str()
                    ));
                    return ExitCode::from(REFUSED);
                }
                output::out(&render_plugin_show(plugin, &overrides));
                ExitCode::from(OK)
            } else {
                output::err(&format!(
                    "replen extensions plugins show: unknown plugin '{}'\n",
                    parsed.positional[0]
                ));
                ExitCode::from(REFUSED)
            }
        }
        "validate" => {
            if !parsed.positional.is_empty() {
                return usage_error("plugins validate takes no positional arguments");
            }
            let (text, invalid) = render_plugins_validate(&catalog, &overrides, surface);
            output::out(&text);
            exit_for(if catalog.refused().is_empty() || invalid {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        "build" => plugins_build(&parsed.root, &parsed.positional),
        "schema" => {
            if !parsed.positional.is_empty() || surface.is_some() {
                return usage_error("plugins schema takes no arguments");
            }
            match replen_base::replen_plugins::schema::plugin_schema_json() {
                Ok(schema) => {
                    output::out(&schema);
                    ExitCode::from(OK)
                }
                Err(error) => {
                    output::err(&format!("replen extensions plugins schema: {error}\n"));
                    ExitCode::from(REFUSED)
                }
            }
        }
        other => usage_error(&format!("unknown plugins verb '{other}'")),
    }
}

fn plugin_build_policies(root: &Path) -> Result<BTreeMap<String, BuildPolicy>, ConfigError> {
    let layers = ConfigLayers::discover(root, None);
    let resolved = resolve_config(&layers)?;
    Ok(resolved
        .config()
        .extensions
        .plugins
        .iter()
        .map(|(name, settings)| {
            let policy = match settings.build {
                replen_base::replen_config::PluginBuildPolicy::Auto => BuildPolicy::Auto,
                replen_base::replen_config::PluginBuildPolicy::Always => BuildPolicy::Always,
                replen_base::replen_config::PluginBuildPolicy::Never => BuildPolicy::Never,
            };
            (name.clone(), policy)
        })
        .collect())
}

fn plugin_cache_root(root: &Path) -> Result<PathBuf, String> {
    if let Some(value) = std::env::var_os("REPLEN_CACHE_DIR") {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Ok(path.join("plugins"));
        }
    }
    let layers = ConfigLayers::discover(root, None);
    let resolved = resolve_config(&layers).map_err(|error| error.to_string())?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = replen_base::replen_config::expand_tilde(
        Path::new(&resolved.config().workspace.cache_dir),
        home.as_deref(),
    )
    .ok_or_else(|| {
        format!(
            "workspace.cache_dir `{}` cannot be expanded",
            resolved.config().workspace.cache_dir
        )
    })?;
    Ok(base.join("plugins"))
}

fn plugins_build(root: &Path, requested: &[String]) -> ExitCode {
    if requested.len() > 1 {
        return usage_error("plugins build takes at most one plugin name");
    }
    let cache_root = match plugin_cache_root(root) {
        Ok(root) => root,
        Err(error) => {
            output::err(&format!("replen extensions plugins build: {error}\n"));
            return ExitCode::from(CANNOT_RUN);
        }
    };
    let cache = PluginBuildCache::new(cache_root);
    let policies = match plugin_build_policies(root) {
        Ok(policies) => policies,
        Err(error) => {
            output::err(&format!("replen extensions plugins build: {error}\n"));
            return ExitCode::from(REFUSED);
        }
    };
    let discovery = PluginDiscovery::for_workspace(root);
    let mut candidates: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (_, plugin_root) in discovery.roots() {
        let Ok(entries) = fs::read_dir(plugin_root) else {
            continue;
        };
        let mut directories: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        directories.sort();
        for directory in directories {
            let manifest_path = directory.join("plugin.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let Ok(manifest) = PluginManifest::load_source(&manifest_path) else {
                continue;
            };
            let directory_name = directory
                .file_name()
                .map_or_default(|name| name.to_string_lossy().to_string());
            if manifest.name != directory_name {
                continue;
            }
            candidates.entry(manifest.name).or_insert(directory);
        }
    }
    if let Some(name) = requested.first() {
        let Some(directory) = candidates.get(name) else {
            output::err(&format!(
                "replen extensions plugins build: unknown plugin `{name}`\n"
            ));
            return ExitCode::from(REFUSED);
        };
        let policy = policies.get(name).copied().unwrap_or_default();
        return match build_source_plugin(directory, &cache, policy) {
            Ok(outcome) => {
                output::out(&render_build_outcome(name, &outcome));
                ExitCode::from(OK)
            }
            Err(error) => {
                output::err(&format!(
                    "replen extensions plugins build: {name}: {error}\n"
                ));
                ExitCode::from(REFUSED)
            }
        };
    }
    let mut failed = false;
    for (name, directory) in &candidates {
        let policy = policies.get(name).copied().unwrap_or_default();
        match build_source_plugin(directory, &cache, policy) {
            Ok(outcome) => output::out(&render_build_outcome(name, &outcome)),
            Err(error) => {
                failed = true;
                output::err(&format!(
                    "replen extensions plugins build: {name}: {error}\n"
                ));
            }
        }
    }
    exit_for(if failed {
        ExitOutcome::Refused
    } else {
        ExitOutcome::Ok
    })
}

fn render_build_outcome(name: &str, outcome: &BuildOutcome) -> String {
    let report = outcome.report();
    let state = match outcome {
        BuildOutcome::Prebuilt(_) => "prebuilt",
        BuildOutcome::Cached(_) => "cached",
        BuildOutcome::Built(_) => "built",
    };
    format!(
        "{state}\t{name}\t{}\tdigest={}\tsource={}\tplatform={}\tgo={}\n",
        report.executable.display(),
        report.digest,
        report.source_hash,
        report.platform,
        report.go_version
    )
}

fn plugin_overrides(root: &Path) -> Result<BTreeMap<String, PluginOverride>, ConfigError> {
    let layers = ConfigLayers::discover(root, None);
    let resolved = resolve_config(&layers)?;
    Ok(resolved
        .config()
        .extensions
        .plugins
        .iter()
        .map(|(name, settings)| {
            (
                name.clone(),
                PluginOverride {
                    enabled: settings.enabled,
                    targets: settings.targets.clone(),
                },
            )
        })
        .collect())
}

fn effective_applies(
    plugin: &replen_base::replen_plugins::DiscoveredPlugin,
    overrides: &BTreeMap<String, PluginOverride>,
    surface: PluginTarget,
) -> bool {
    let Some(over) = overrides.get(plugin.name()) else {
        return plugin.manifest().targets_surface(surface);
    };
    if !over.enabled {
        return false;
    }
    if let Some(targets) = &over.targets {
        return plugin
            .manifest()
            .effective_targets(Some(targets))
            .is_ok_and(|effective| effective.contains(&surface));
    }
    plugin.manifest().targets_surface(surface)
}

fn render_effective_targets(
    plugin: &replen_base::replen_plugins::DiscoveredPlugin,
    overrides: &BTreeMap<String, PluginOverride>,
) -> String {
    let Some(over) = overrides.get(plugin.name()) else {
        return plugin
            .manifest()
            .ui_targets()
            .iter()
            .map(|target| target.as_str())
            .collect::<Vec<_>>()
            .join(",");
    };
    if !over.enabled {
        return String::from("disabled");
    }
    match plugin.manifest().effective_targets(over.targets.as_deref()) {
        Ok(targets) => targets
            .iter()
            .map(|target| target.as_str())
            .collect::<Vec<_>>()
            .join(","),
        Err(error) => format!("refused: {error}"),
    }
}

fn plugin_labels(
    plugin: &replen_base::replen_plugins::DiscoveredPlugin,
) -> (String, String, Option<String>, String, Option<String>) {
    let trust = plugin_security::load_operator_trust();
    let assessment = trust
        .and_then(|trust| plugin_security::assess_path(plugin.manifest(), plugin.path(), &trust));
    let (label, signature, trust_warning) = match assessment {
        Ok(value) => (value.label, value.signature, value.warning),
        Err(error) => (
            String::from("refused"),
            String::from("refused"),
            Some(error.to_string()),
        ),
    };
    let host_env = plugin_launch::host_environment();
    let (isolation, isolation_warning) =
        plugin_launch::isolation_preview(plugin.manifest(), &host_env);
    (
        label,
        signature,
        trust_warning,
        isolation,
        isolation_warning,
    )
}

fn render_plugins_list(
    catalog: &PluginCatalog,
    overrides: &BTreeMap<String, PluginOverride>,
    surface: Option<PluginTarget>,
) -> String {
    let mut text = String::new();
    let mut count = 0usize;
    for plugin in catalog.list() {
        if let Some(surface) = surface
            && !effective_applies(plugin, overrides, surface)
        {
            continue;
        }
        count += 1;
        let targets = plugin
            .manifest()
            .ui_targets()
            .iter()
            .map(|target| target.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let effective = render_effective_targets(plugin, overrides);
        let layer = plugin.scope().label();
        let (trust_label, signature, _, isolation, _) = plugin_labels(plugin);
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}\ttargets={}\teffective={}\t{}\t{}\ttrust={}\tsignature={}\tisolation={}",
            plugin.name(),
            layer,
            plugin.label(),
            plugin.manifest().entry,
            targets,
            effective,
            plugin.manifest().description,
            plugin.path().display(),
            trust_label,
            signature,
            isolation,
        );
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.refused() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{count} plugin(s), {} shadowed, {} refused",
        catalog.shadowed().len(),
        catalog.refused().len()
    );
    text
}

fn render_plugin_show(
    plugin: &replen_base::replen_plugins::DiscoveredPlugin,
    overrides: &BTreeMap<String, PluginOverride>,
) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "name: {}", plugin.name());
    let _ = writeln!(text, "version: {}", plugin.manifest().version);
    let _ = writeln!(text, "layer: {}", plugin.scope().label());
    let _ = writeln!(text, "source: {}", plugin.label());
    let _ = writeln!(text, "path: {}", plugin.path().display());
    let _ = writeln!(text, "entry: {}", plugin.manifest().entry);
    let _ = writeln!(text, "description: {}", plugin.manifest().description);
    let _ = writeln!(
        text,
        "targets: {}",
        plugin
            .manifest()
            .ui_targets()
            .iter()
            .map(|target| target.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(
        text,
        "effective targets: {}",
        render_effective_targets(plugin, overrides)
    );
    if let Some(over) = overrides.get(plugin.name()) {
        let _ = writeln!(text, "config override: enabled={}", over.enabled);
    }
    let _ = writeln!(
        text,
        "capabilities: {}",
        plugin.manifest().declared_capabilities().join(", ")
    );
    if let Some(digest) = &plugin.manifest().digest {
        let _ = writeln!(text, "digest: {digest}");
    }
    let (trust_label, signature, trust_warning, isolation, isolation_warning) =
        plugin_labels(plugin);
    let _ = writeln!(text, "trust: {trust_label}");
    let _ = writeln!(text, "signature: {signature}");
    let _ = writeln!(text, "isolation: {isolation}");
    if let Some(warning) = trust_warning.or(isolation_warning) {
        let _ = writeln!(text, "warning: {warning}");
    }
    text
}

fn render_plugins_validate(
    catalog: &PluginCatalog,
    overrides: &BTreeMap<String, PluginOverride>,
    surface: Option<PluginTarget>,
) -> (String, bool) {
    let mut text = String::new();
    let mut invalid = false;
    for plugin in catalog.list() {
        if let Some(surface) = surface
            && !effective_applies(plugin, overrides, surface)
        {
            continue;
        }
        let effective = render_effective_targets(plugin, overrides);
        let (trust_label, signature, _, isolation, _) = plugin_labels(plugin);
        if effective.starts_with("refused:") {
            invalid = true;
            let _ = writeln!(text, "config-refused\t{}\t{effective}", plugin.name());
        } else if trust_label == "refused" {
            invalid = true;
            let _ = writeln!(
                text,
                "trust-refused\t{}\t{}",
                plugin.name(),
                plugin_labels(plugin).2.unwrap_or_default()
            );
        } else if isolation == "refused" {
            invalid = true;
            let _ = writeln!(
                text,
                "launch-refused\t{}\t{}",
                plugin.name(),
                plugin_labels(plugin).4.unwrap_or_default()
            );
        } else {
            let _ = writeln!(
                text,
                "ok\t{}\t{}\ttargets={}\teffective={effective}\ttrust={trust_label}\tsignature={signature}\tisolation={isolation}",
                plugin.name(),
                plugin.label(),
                plugin
                    .manifest()
                    .ui_targets()
                    .iter()
                    .map(|target| target.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.refused() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{} ok, {} shadowed, {} refused",
        catalog.list().len(),
        catalog.shadowed().len(),
        catalog.refused().len()
    );
    (text, invalid)
}

fn mcp_command(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage_error("mcp needs a verb: list, show or validate");
    };
    let parsed = match parse_options(rest) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&format!("mcp {verb}: {error}")),
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    let config = McpConfig::load(&McpDiscovery::for_workspace(&parsed.root));
    match verb.as_str() {
        "list" => {
            if !parsed.positional.is_empty() {
                return usage_error("mcp list takes no positional arguments");
            }
            output::out(&render_mcp_list(&config));
            exit_for(if config.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        "show" => {
            if parsed.positional.len() != 1 {
                return usage_error("mcp show needs one server name");
            }
            if let Some(server) = config.get(&parsed.positional[0]) {
                output::out(&render_mcp_show(server));
                ExitCode::from(OK)
            } else {
                output::err(&format!(
                    "replen extensions mcp show: unknown server `{}`\n",
                    parsed.positional[0]
                ));
                ExitCode::from(REFUSED)
            }
        }
        "validate" => {
            if !parsed.positional.is_empty() {
                return usage_error("mcp validate takes no positional arguments");
            }
            output::out(&render_mcp_validate(&config));
            exit_for(if config.rejected().is_empty() {
                ExitOutcome::Ok
            } else {
                ExitOutcome::Refused
            })
        }
        other => usage_error(&format!("unknown mcp verb `{other}`")),
    }
}

fn migrate_command(args: &[String]) -> ExitCode {
    let parsed = match parse_options(args) {
        Ok(parsed) => parsed,
        Err(error) => return usage_error(&format!("migrate: {error}")),
    };
    if parsed.help {
        output::out(USAGE);
        return ExitCode::from(OK);
    }
    if parsed.positional.len() != 1 {
        return usage_error("migrate needs exactly one legacy skill directory");
    }
    match migrate_at(&parsed.root, Path::new(&parsed.positional[0])) {
        Ok(report) => {
            output::out(&report);
            ExitCode::from(OK)
        }
        Err(error) => {
            output::err(&format!("replen extensions migrate: {error}\n"));
            ExitCode::from(REFUSED)
        }
    }
}

#[derive(Clone, Copy)]
enum ExitOutcome {
    Ok,
    Refused,
}

fn exit_for(outcome: ExitOutcome) -> ExitCode {
    match outcome {
        ExitOutcome::Ok => ExitCode::from(OK),
        ExitOutcome::Refused => ExitCode::from(REFUSED),
    }
}

fn render_skills_list(catalog: &SkillCatalog) -> String {
    let mut text = String::new();
    for skill in catalog.list() {
        let _ = writeln!(
            text,
            "{}\t{}\t{}",
            skill.name(),
            skill.source().label(),
            skill.description().replace('\n', " ")
        );
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{} skill(s), {} shadowed, {} refused",
        catalog.len(),
        catalog.shadowed().len(),
        catalog.rejected().len()
    );
    text
}

fn render_skill_show(catalog: &SkillCatalog, name: &str) -> Result<String, String> {
    let skill = catalog
        .get(name)
        .ok_or_else(|| format!("unknown skill `{name}`"))?;
    Ok(render_skill(skill))
}

fn render_skill(skill: &Skill) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "name: {}", skill.name());
    if let Some(display) = skill.display_name() {
        let _ = writeln!(text, "display-name: {display}");
    }
    if !skill.warnings().is_empty() {
        let _ = writeln!(
            text,
            "compatibility-warnings: {}",
            skill.warnings().join("; ")
        );
    }
    let _ = writeln!(text, "source: {}", skill.source().label());
    let _ = writeln!(text, "path: {}", skill.path().display());
    let _ = writeln!(text, "description: {}", skill.description());
    if let Some(license) = skill.license() {
        let _ = writeln!(text, "license: {license}");
    }
    if let Some(compatibility) = skill.compatibility() {
        let _ = writeln!(text, "compatibility: {compatibility}");
    }
    if let Some(allowed_tools) = skill.allowed_tools() {
        let _ = writeln!(text, "allowed-tools (advisory only): {allowed_tools}");
    }
    for (key, value) in skill.metadata() {
        let _ = writeln!(text, "metadata.{key}: {value}");
    }
    if !skill.unknown_fields().is_empty() {
        let _ = writeln!(
            text,
            "unknown-fields (preserved): {}",
            skill.unknown_fields().join(", ")
        );
    }
    match skill.resources() {
        Ok(resources) if !resources.is_empty() => {
            let _ = writeln!(text, "resources: {}", resources.join(", "));
        }
        Ok(_) => {}
        Err(error) => {
            let _ = writeln!(text, "resources: error: {error}");
        }
    }
    let _ = writeln!(text, "--- instructions ---");
    text.push_str(skill.instructions());
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn render_skills_validate(catalog: &SkillCatalog) -> String {
    let mut text = String::new();
    for skill in catalog.list() {
        let _ = writeln!(
            text,
            "ok\t{}\t{}\t{} resource(s)",
            skill.name(),
            skill.source().label(),
            skill.resources().map_or(0, |resources| resources.len())
        );
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{} ok, {} shadowed, {} refused",
        catalog.len(),
        catalog.shadowed().len(),
        catalog.rejected().len()
    );
    text
}

fn render_tools_list(catalog: &ToolCatalog) -> String {
    let mut text = String::new();
    for package in catalog.list() {
        let _ = writeln!(
            text,
            "{}\t{}\ttools.{}\t{}",
            package.name(),
            package.source().label(),
            package.namespace(),
            package.description()
        );
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{} package(s), {} shadowed, {} refused",
        catalog.list().len(),
        catalog.shadowed().len(),
        catalog.rejected().len()
    );
    text
}

fn render_tool_show(package: &Package) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "name: {}", package.name());
    let _ = writeln!(text, "namespace: tools.{}", package.namespace());
    let _ = writeln!(text, "version: {}", package.version());
    let _ = writeln!(text, "source: {}", package.source().label());
    let _ = writeln!(text, "path: {}", package.path().display());
    let _ = writeln!(text, "description: {}", package.description());
    if !package.requirements().is_empty() {
        let _ = writeln!(text, "requirements: {}", package.requirements().join(", "));
    }
    let permissions = package.permissions();
    if permissions.is_empty() {
        let _ = writeln!(text, "permissions: none declared");
    } else {
        let _ = writeln!(
            text,
            "permissions: filesystem=[{}] network={} subprocess={}",
            permissions
                .filesystem()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            permissions.network(),
            permissions.subprocess()
        );
    }
    let _ = writeln!(text, "tools:");
    for tool in package.tools() {
        let _ = writeln!(
            text,
            "  {} -> {} ({})",
            package.binding(tool.name()),
            tool.entry(),
            tool.description()
        );
    }
    text
}

fn render_tools_validate(catalog: &ToolCatalog) -> String {
    let mut text = String::new();
    for package in catalog.list() {
        let _ = writeln!(
            text,
            "ok\t{}\t{}\t{} tool(s)",
            package.name(),
            package.source().label(),
            package.tools().len()
        );
    }
    for shadow in catalog.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in catalog.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    let _ = writeln!(
        text,
        "{} ok, {} shadowed, {} refused",
        catalog.list().len(),
        catalog.shadowed().len(),
        catalog.rejected().len()
    );
    text
}

fn render_mcp_list(config: &McpConfig) -> String {
    let mut text = String::new();
    for server in config.list() {
        let target = match server.transport() {
            Transport::Stdio => server.command().unwrap_or(""),
            Transport::Http => server.url().unwrap_or(""),
        };
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}",
            server.name(),
            server.transport().as_str(),
            target,
            server.source().label()
        );
    }
    for shadow in config.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in config.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    for warning in config.warnings() {
        let _ = writeln!(text, "warning\t{warning}");
    }
    let _ = writeln!(
        text,
        "{} server(s), {} shadowed, {} refused, {} warning(s)",
        config.list().len(),
        config.shadowed().len(),
        config.rejected().len(),
        config.warnings().len()
    );
    text
}

fn render_mcp_show(server: &replen_base::replen_repl_mcp::Server) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "name: {}", server.name());
    let _ = writeln!(text, "transport: {}", server.transport().as_str());
    let _ = writeln!(text, "source: {}", server.source().label());
    let _ = writeln!(text, "config: {}", server.source().path().display());
    match server.transport() {
        Transport::Stdio => {
            let _ = writeln!(text, "command: {}", server.command().unwrap_or(""));
            if !server.args().is_empty() {
                let _ = writeln!(text, "args: {}", server.args().join(" "));
            }
            if !server.env().is_empty() {
                let _ = writeln!(text, "env (names only): {}", server.env().join(", "));
            }
        }
        Transport::Http => {
            let _ = writeln!(text, "url: {}", server.url().unwrap_or(""));
            if let Some(credential) = server.credential() {
                let _ = writeln!(text, "credential (broker key): {credential}");
            }
        }
    }
    if !server.tools().is_empty() {
        let _ = writeln!(text, "tools: {}", server.tools().join(", "));
    }
    let _ = writeln!(text, "requires: {}", server.capability());
    text
}

fn render_mcp_validate(config: &McpConfig) -> String {
    let mut text = String::new();
    for server in config.list() {
        let _ = writeln!(
            text,
            "ok\t{}\t{}\t{}",
            server.name(),
            server.transport().as_str(),
            server.source().label()
        );
    }
    for shadow in config.shadowed() {
        let _ = writeln!(
            text,
            "shadowed\t{}\tkept={}\thidden={}",
            shadow.name(),
            shadow.kept().display(),
            shadow.shadowed().display()
        );
    }
    for error in config.rejected() {
        let _ = writeln!(text, "refused\t{error}");
    }
    for warning in config.warnings() {
        let _ = writeln!(text, "warning\t{warning}");
    }
    let _ = writeln!(
        text,
        "{} ok, {} shadowed, {} refused, {} warning(s)",
        config.list().len(),
        config.shadowed().len(),
        config.rejected().len(),
        config.warnings().len()
    );
    text
}

// ---------------------------------------------------------------- migration

/// Split one legacy `SKILL.toml` directory into the three artifacts.
///
/// The source is read once. Output goes under `root/.agents/skills/<name>/`
/// (standard skill), `root/.replen/repl-tools/<name>/` (when the legacy
/// declaration had Python tools), and `root/.replen/repl-mcp.toml` (when it
/// declared MCP servers).
///
/// # Errors
///
/// Returns a message naming the unreadable or invalid part of the legacy skill.
pub fn migrate_at(root: &Path, legacy_dir: &Path) -> Result<String, String> {
    let manifest_path = legacy_dir.join("SKILL.toml");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("cannot read {}: {error}", manifest_path.display()))?;
    let value: toml::Value = toml::from_str(&text)
        .map_err(|error| format!("{} is not valid TOML: {error}", manifest_path.display()))?;
    let skill = value
        .get("skill")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("{} has no [skill] table", manifest_path.display()))?;
    let name = required_str(skill, "name", "skill.name")?;
    let directory_name = legacy_dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    if name != directory_name {
        return Err(format!(
            "legacy skill name `{name}` does not match its directory `{directory_name}`"
        ));
    }
    replen_base::replen_agent_skills::validate_name(name)
        .map_err(|reason| format!("skill name: {reason}"))?;
    let description = required_str(skill, "description", "skill.description")?;
    let instructions = required_str(skill, "instructions", "skill.instructions")?;
    let license = skill.get("license").and_then(toml::Value::as_str);
    let version = skill
        .get("version")
        .and_then(toml::Value::as_str)
        .unwrap_or("0.1.0");

    let mut report = String::new();
    let skill_dir = root.join(".agents/skills").join(name);
    fs::create_dir_all(&skill_dir)
        .map_err(|error| format!("cannot create {}: {error}", skill_dir.display()))?;
    let mut skill_doc = String::from("---\n");
    let _ = writeln!(skill_doc, "name: {name}");
    let _ = writeln!(skill_doc, "description: {}", yaml_scalar(description));
    if let Some(license) = license {
        let _ = writeln!(skill_doc, "license: {}", yaml_scalar(license));
    }
    skill_doc.push_str("metadata:\n");
    let _ = writeln!(skill_doc, "  replen-migrated-from: SKILL.toml");
    let _ = writeln!(skill_doc, "  replen-version: {}", yaml_scalar(version));
    skill_doc.push_str("---\n\n");
    skill_doc.push_str(instructions);
    if !skill_doc.ends_with('\n') {
        skill_doc.push('\n');
    }
    let skill_path = skill_dir.join("SKILL.md");
    fs::write(&skill_path, skill_doc)
        .map_err(|error| format!("cannot write {}: {error}", skill_path.display()))?;
    let _ = writeln!(report, "wrote {}", skill_path.display());
    for directory in ["scripts", "references", "assets"] {
        let source = legacy_dir.join(directory);
        if source.is_dir() {
            copy_tree(&source, &skill_dir.join(directory))
                .map_err(|error| format!("cannot copy {directory}/: {error}"))?;
            let _ = writeln!(report, "copied {directory}/");
        }
    }

    let tools_table = value.get("tools").and_then(toml::Value::as_table);
    let python_table = value.get("python").and_then(toml::Value::as_table);
    let mut tool_written = false;
    if let Some(tools) = tools_table {
        if tools.is_empty() {
            // Nothing to split out.
        } else if let Some(python) = python_table {
            let module = required_str(python, "module", "python.module")?;
            let package_root = root.join(".replen/repl-tools").join(name);
            fs::create_dir_all(&package_root)
                .map_err(|error| format!("cannot create {}: {error}", package_root.display()))?;
            copy_module(legacy_dir, &package_root, module)?;
            let manifest_path = package_root.join("tool.toml");
            let manifest = render_tool_manifest(
                name,
                version,
                description,
                python,
                tools,
                value.get("permissions").and_then(toml::Value::as_table),
            );
            fs::write(&manifest_path, &manifest)
                .map_err(|error| format!("cannot write {}: {error}", manifest_path.display()))?;
            // Validate with the real parser before reporting success.
            replen_base::replen_repl_tools::parse_file(&manifest_path)
                .map_err(|error| format!("migrated tool manifest is invalid: {error}"))?;
            let _ = writeln!(report, "wrote {}", manifest_path.display());
            tool_written = true;
        } else {
            return Err(
                "legacy [tools.*] exists without [python]; cannot form a REPL-Tool package"
                    .to_owned(),
            );
        }
    }

    if value.get("permissions").is_some() && !tool_written {
        let _ = writeln!(
            report,
            "note: legacy [permissions] dropped (no REPL-Tool or MCP package to attach them to)"
        );
    }

    if let Some(servers) = value.get("mcp").and_then(toml::Value::as_array) {
        migrate_mcp_servers(root, servers, &mut report)?;
    }

    Ok(report)
}

/// Fold the legacy `[[mcp]]` entries into `repl-mcp.toml`.
fn migrate_mcp_servers(
    root: &Path,
    servers: &[toml::Value],
    report: &mut String,
) -> Result<(), String> {
    let config_path = root.join(".replen/repl-mcp.toml");
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut document = if config_path.is_file() {
        let existing = fs::read_to_string(&config_path)
            .map_err(|error| format!("cannot read {}: {error}", config_path.display()))?;
        toml::from_str::<toml::Value>(&existing)
            .map_err(|error| format!("{} is not valid TOML: {error}", config_path.display()))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let root_table = document
        .as_table_mut()
        .ok_or_else(|| "repl-mcp.toml root is not a table".to_owned())?;
    let servers_table = root_table
        .entry("servers".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "repl-mcp.toml `servers` is not a table".to_owned())?;
    for (index, raw) in servers.iter().enumerate() {
        let table = raw
            .as_table()
            .ok_or_else(|| format!("legacy [[mcp]] entry {index} is not a table"))?;
        let server_name = required_str(table, "name", "mcp.name")?;
        let migrated = migrate_mcp_table(table, server_name)
            .map_err(|error| format!("legacy [[mcp]] `{server_name}`: {error}"))?;
        servers_table.insert(server_name.to_owned(), toml::Value::Table(migrated));
    }
    let rendered = toml::to_string(&document)
        .map_err(|error| format!("cannot serialize repl-mcp.toml: {error}"))?;
    replen_base::replen_repl_mcp::parse_text(&rendered, &config_path, McpScope::Project)
        .map_err(|error| format!("migrated repl-mcp.toml is invalid: {error}"))?;
    fs::write(&config_path, rendered)
        .map_err(|error| format!("cannot write {}: {error}", config_path.display()))?;
    let _ = writeln!(report, "wrote {}", config_path.display());
    Ok(())
}

fn required_str<'a>(
    table: &'a toml::map::Map<String, toml::Value>,
    key: &str,
    label: &str,
) -> Result<&'a str, String> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .ok_or_else(|| format!("legacy {label} must be a string"))
}

fn yaml_scalar(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("\"{}\"", text.replace('"', "\\\"")))
}

fn toml_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("\"{}\"", text.replace('"', "\\\"")))
}

fn render_tool_manifest(
    name: &str,
    version: &str,
    description: &str,
    python: &toml::map::Map<String, toml::Value>,
    tools: &toml::map::Map<String, toml::Value>,
    permissions: Option<&toml::map::Map<String, toml::Value>>,
) -> String {
    let namespace = name.replace('-', "_");
    let mut manifest = String::from("[package]\n");
    let _ = writeln!(manifest, "name = {}", toml_string(name));
    let _ = writeln!(manifest, "namespace = {}", toml_string(&namespace));
    let _ = writeln!(manifest, "version = {}", toml_string(version));
    let _ = writeln!(manifest, "description = {}", toml_string(description));
    let requirements: Vec<String> = python
        .get("requirements")
        .and_then(toml::Value::as_array)
        .map_or_default(|values| {
            values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(toml_string)
                .collect()
        });
    let _ = writeln!(manifest, "requirements = [{}]", requirements.join(", "));
    manifest.push('\n');
    let mut names: Vec<&String> = tools.keys().collect();
    names.sort();
    for tool_name in names {
        let table = tools
            .get(tool_name)
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        let entry = table
            .get("entry")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        let tool_description = table
            .get("description")
            .and_then(toml::Value::as_str)
            .map_or_else(|| format!("Migrated tool {tool_name}."), str::to_owned);
        let _ = writeln!(manifest, "[tools.{tool_name}]");
        let _ = writeln!(manifest, "entry = {}", toml_string(entry));
        let _ = writeln!(manifest, "description = {}", toml_string(&tool_description));
        manifest.push('\n');
    }
    if let Some(permissions) = permissions {
        manifest.push_str("[permissions]\n");
        let filesystem: Vec<String> = permissions
            .get("filesystem")
            .and_then(toml::Value::as_array)
            .map_or_default(|values| {
                values
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(toml_string)
                    .collect()
            });
        let _ = writeln!(manifest, "filesystem = [{}]", filesystem.join(", "));
        let _ = writeln!(
            manifest,
            "network = {}",
            permissions
                .get("network")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
        );
        let _ = writeln!(
            manifest,
            "subprocess = {}",
            permissions
                .get("subprocess")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
        );
    }
    manifest
}

fn migrate_mcp_table(
    table: &toml::map::Map<String, toml::Value>,
    server_name: &str,
) -> Result<toml::map::Map<String, toml::Value>, String> {
    let transport = required_str(table, "transport", "mcp.transport")?;
    let mut out = toml::map::Map::new();
    out.insert(
        "transport".to_owned(),
        toml::Value::String(transport.to_owned()),
    );
    match transport {
        "stdio" => {
            let command = required_str(table, "command", "mcp.command")?;
            out.insert(
                "command".to_owned(),
                toml::Value::String(command.to_owned()),
            );
            if let Some(args) = table.get("args") {
                out.insert("args".to_owned(), args.clone());
            }
            if let Some(env) = table.get("env") {
                out.insert("env".to_owned(), env.clone());
            }
            if table.contains_key("url") || table.contains_key("credential") {
                return Err(format!(
                    "stdio server `{server_name}` carries an http-only field"
                ));
            }
        }
        "http" => {
            let url = required_str(table, "url", "mcp.url")?;
            out.insert("url".to_owned(), toml::Value::String(url.to_owned()));
            if let Some(credential) = table.get("credential") {
                out.insert("credential".to_owned(), credential.clone());
            }
            if table.contains_key("command")
                || table.contains_key("args")
                || table.contains_key("env")
            {
                return Err(format!(
                    "http server `{server_name}` carries a stdio-only field"
                ));
            }
        }
        other => {
            return Err(format!("transport `{other}` must be `stdio` or `http`"));
        }
    }
    if let Some(tools) = table.get("tools") {
        if !tools.is_array() {
            return Err("`tools` must be an array of names".to_owned());
        }
        out.insert("tools".to_owned(), tools.clone());
    }
    Ok(out)
}

fn copy_module(legacy_dir: &Path, package_dir: &Path, module: &str) -> Result<(), String> {
    if !module
        .split('.')
        .all(|part| !part.is_empty() && part.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "legacy python.module `{module}` is not a dotted identifier"
        ));
    }
    let relative = module.replace('.', "/");
    let file = legacy_dir.join(format!("{relative}.py"));
    if file.is_file() {
        let target = package_dir.join(format!("{relative}.py"));
        copy_file(&file, &target)?;
        return Ok(());
    }
    let package = legacy_dir.join(&relative);
    if package.is_dir() && package.join("__init__.py").is_file() {
        copy_tree(&package, &package_dir.join(&relative))?;
        return Ok(());
    }
    Err(format!(
        "legacy python.module `{module}` does not resolve to a file inside {}",
        legacy_dir.display()
    ))
}

fn copy_file(source: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    fs::copy(source, target).map(|_| ()).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            source.display(),
            target.display()
        )
    })
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    let entries = fs::read_dir(source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read entry: {error}"))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text == "__pycache__" || name_text.ends_with(".pyc") || name_text == "SKILL.toml" {
            continue;
        }
        let path = entry.path();
        let target_path = target.join(&name);
        if path.is_dir() {
            copy_tree(&path, &target_path)?;
        } else if path.is_file() {
            copy_file(&path, &target_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn write(path: &Path, text: &str) -> TestResult {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
        Ok(())
    }

    #[test]
    fn migrations_split_a_legacy_skill_into_all_three() -> TestResult {
        let dir = TempDir::new("extensions-migrate")?;
        let root = dir.path().join("repo");
        let legacy = dir.path().join("legacy/changelog-guard");
        write(
            &legacy.join("SKILL.toml"),
            r#"[skill]
name = "changelog-guard"
version = "0.2.0"
description = "Check that a changed crate carries a changelog entry."
instructions = """
Call needs_entry with the changed paths.
"""

[python]
module = "changelog_guard"
pure = false
requirements = ["tomli==2.0.1"]

[tools.needs_entry]
entry = "changelog_guard:needs_entry"
description = "Whether changed paths need a changelog entry."

[[mcp]]
name = "notes"
transport = "stdio"
command = "notes-mcp"
args = ["--vault", "notes"]
env = ["HOME"]
tools = ["search"]

[permissions]
filesystem = ["read:.", "write:docs/**"]
network = false
subprocess = true
"#,
        )?;
        write(
            &legacy.join("changelog_guard.py"),
            "def needs_entry(paths):\n    return bool(paths)\n",
        )?;
        write(&legacy.join("references/rules.md"), "rules\n")?;
        let report = migrate_at(&root, &legacy)?;
        assert!(report.contains("wrote"), "{report}");

        let skills = SkillCatalog::load(&SkillDiscovery::for_workspace_in(&root, None, None));
        let skill = skills.get("changelog-guard").ok_or("skill not migrated")?;
        assert!(skill.instructions().contains("needs_entry"));
        assert_eq!(
            skill.metadata().get("replen-version").map(String::as_str),
            Some("0.2.0")
        );
        assert_eq!(skill.resources()?, vec!["references/rules.md"]);

        let tools = ToolCatalog::load(&ToolDiscovery::for_workspace_in(&root, None, None));
        let package = tools.get("changelog-guard").ok_or("tool not migrated")?;
        assert_eq!(package.namespace(), "changelog_guard");
        assert_eq!(package.requirements(), ["tomli==2.0.1"]);
        assert!(package.tool("needs_entry").is_some());
        assert!(package.permissions().subprocess());
        assert_eq!(
            package.binding("needs_entry"),
            "tools.changelog_guard.needs_entry"
        );

        let mcp = McpConfig::load(&McpDiscovery::for_workspace_in(&root, None, None));
        let server = mcp.get("notes").ok_or("mcp not migrated")?;
        assert_eq!(server.command(), Some("notes-mcp"));
        assert_eq!(server.env(), ["HOME"]);
        assert!(mcp.validate().is_ok());
        Ok(())
    }

    #[test]
    fn migration_merges_into_existing_mcp_config() -> TestResult {
        let dir = TempDir::new("extensions-migrate-merge")?;
        let root = dir.path().join("repo");
        write(
            &root.join(".replen/repl-mcp.toml"),
            "[servers.existing]\ntransport = \"stdio\"\ncommand = \"existing\"\n",
        )?;
        let legacy = dir.path().join("legacy/notes-skill");
        write(
            &legacy.join("SKILL.toml"),
            r#"[skill]
name = "notes-skill"
version = "0.1.0"
description = "Use notes."
instructions = "Read notes."
"#,
        )?;
        // A second legacy skill with an HTTP server.
        let legacy2 = dir.path().join("legacy/web-skill");
        write(
            &legacy2.join("SKILL.toml"),
            r#"[skill]
name = "web-skill"
version = "0.1.0"
description = "Use web docs."
instructions = "Read docs."

[[mcp]]
name = "docs"
transport = "http"
url = "https://docs.example/mcp"
credential = "mcp.docs"
"#,
        )?;
        migrate_at(&root, &legacy)?;
        migrate_at(&root, &legacy2)?;
        let mcp = McpConfig::load(&McpDiscovery::for_workspace_in(&root, None, None));
        assert!(mcp.get("existing").is_some());
        assert_eq!(
            mcp.get("docs").and_then(|s| s.credential()),
            Some("mcp.docs")
        );
        assert_eq!(mcp.rejected().len(), 0, "{:?}", mcp.rejected());
        Ok(())
    }

    #[test]
    fn lists_shows_and_validates_standard_skills() -> TestResult {
        let dir = TempDir::new("extensions-skills-cli")?;
        let root = dir.path().join("repo");
        write(
            &root.join(".agents/skills/review/SKILL.md"),
            "---\nname: review\ndescription: Review a change. Use when reviewing.\n---\n# Review steps\n\nRead the diff.\n",
        )?;
        write(
            &root.join(".agents/skills/review/references/guide.md"),
            "guide\n",
        )?;
        let catalog = SkillCatalog::load(&SkillDiscovery::for_workspace_in(
            &root,
            Some(&dir.path().join("home")),
            None,
        ));
        let list = render_skills_list(&catalog);
        assert!(
            list.contains("review\tproject/.agents\tReview a change."),
            "{list}"
        );
        assert!(list.contains("1 skill(s), 0 shadowed, 0 refused"), "{list}");
        let shown = render_skill_show(&catalog, "review")?;
        assert!(shown.contains("resources: references/guide.md"), "{shown}");
        assert!(shown.contains("# Review steps"), "{shown}");
        let validated = render_skills_validate(&catalog);
        assert!(
            validated.contains("ok\treview\tproject/.agents\t1 resource(s)"),
            "{validated}"
        );
        assert!(render_skill_show(&catalog, "missing").is_err());
        Ok(())
    }

    #[test]
    fn lists_tools_and_mcp_and_reports_refusals() -> TestResult {
        let dir = TempDir::new("extensions-tools-mcp-cli")?;
        let root = dir.path().join("repo");
        write(
            &root.join(".replen/repl-tools/git-review/tool.toml"),
            "[package]\nname = \"git-review\"\ndescription = \"Review ranges.\"\n\n[tools.review_range]\nentry = \"git_review:review_range\"\ndescription = \"Review a range.\"\n\n[permissions]\nfilesystem = [\"read:.\"]\n",
        )?;
        write(
            &root.join(".replen/repl-tools/git-review/git_review.py"),
            "pass\n",
        )?;
        write(
            &root.join(".replen/repl-mcp.toml"),
            "[servers.notes]\ntransport = \"stdio\"\ncommand = \"notes-mcp\"\nenv = [\"HOME\"]\ntools = [\"search\"]\n",
        )?;
        let tools = ToolCatalog::load(&ToolDiscovery::for_workspace_in(
            &root,
            Some(&dir.path().join("home")),
            None,
        ));
        let tool_list = render_tools_list(&tools);
        assert!(
            tool_list.contains("git-review\tproject/repl-tools\ttools.git_review\tReview ranges."),
            "{tool_list}"
        );
        let package = tools.get("git-review").ok_or("package missing")?;
        let shown = render_tool_show(package);
        assert!(
            shown.contains("tools.git_review.review_range -> git_review:review_range"),
            "{shown}"
        );
        assert!(render_tools_validate(&tools).contains("1 ok, 0 shadowed, 0 refused"));

        let mcp = McpConfig::load(&McpDiscovery::for_workspace_in(
            &root,
            Some(&dir.path().join("home")),
            None,
        ));
        let mcp_list = render_mcp_list(&mcp);
        assert!(
            mcp_list.contains("notes\tstdio\tnotes-mcp\tproject"),
            "{mcp_list}"
        );
        let server = mcp.get("notes").ok_or("server missing")?;
        let shown = render_mcp_show(server);
        assert!(shown.contains("env (names only): HOME"), "{shown}");
        assert!(render_mcp_validate(&mcp).contains("1 ok, 0 shadowed, 0 refused"));

        write(
            &root.join(".replen/repl-mcp.toml"),
            "[servers.notes]\ntransport = \"stdio\"\ncommand = \"notes-mcp\"\nenv = [\"TOKEN=secret\"]\n",
        )?;
        let bad = McpConfig::load(&McpDiscovery::for_workspace_in(
            &root,
            Some(&dir.path().join("home")),
            None,
        ));
        let rendered = render_mcp_validate(&bad);
        assert!(rendered.contains("refused\t"), "{rendered}");
        assert!(
            rendered.contains("0 ok, 0 shadowed, 1 refused"),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn plugins_list_surface_intersects_manifest_and_config() -> TestResult {
        let dir = TempDir::new("extensions-plugin-surface")?;
        let root = dir.path().join("repo");
        write(
            &root.join(".replen/plugins/demo/plugin.toml"),
            "name = \"demo\"\nversion = \"0.1.0\"\nentry = \"demo\"\nmanifest_version = 2\n[ui.tui]\ncapabilities = [\"ui:pane\"]\n[ui.web]\ncapabilities = [\"ui:pane\"]\n",
        )?;
        write(
            &root.join(".replen/plugins/demo/demo"),
            "#!/bin/sh
",
        )?;
        write(
            &root.join(".replen/config.toml"),
            "schema_version = 1\n\n[extensions.plugins.demo]\nenabled = true\ntargets = [\"tui\"]\n",
        )?;
        let catalog = PluginCatalog::load(&PluginDiscovery::for_workspace_in(
            &root,
            Some(&dir.path().join("home")),
            None,
        ));
        let overrides = plugin_overrides(&root)?;
        let tui = render_plugins_list(&catalog, &overrides, Some(PluginTarget::Tui));
        assert!(tui.contains("demo"), "{tui}");
        assert!(tui.contains("targets=tui,web"), "{tui}");
        assert!(tui.contains("effective=tui"), "{tui}");
        let web = render_plugins_list(&catalog, &overrides, Some(PluginTarget::Web));
        assert!(
            !web.contains("demo"),
            "config narrowing must hide web: {web}"
        );
        let shown = render_plugin_show(catalog.get("demo").ok_or("plugin missing")?, &overrides);
        assert!(shown.contains("config override: enabled=true"), "{shown}");

        write(
            &root.join(".replen/config.toml"),
            "schema_version = 1\n\n[extensions.plugins.demo]\ntargets = [\"gui\"]\n",
        )?;
        let overrides = plugin_overrides(&root)?;
        let (validated, invalid) = render_plugins_validate(&catalog, &overrides, None);
        assert!(invalid, "{validated}");
        assert!(validated.contains("config-refused\tdemo"), "{validated}");
        Ok(())
    }

    #[test]
    fn options_parse_root_in_both_forms() -> TestResult {
        let parsed = parse_options(&["--root".to_owned(), "/tmp/a".to_owned(), "name".to_owned()])?;
        assert_eq!(parsed.root, PathBuf::from("/tmp/a"));
        assert_eq!(parsed.positional, ["name"]);
        let parsed = parse_options(&["--root=/tmp/b".to_owned()])?;
        assert_eq!(parsed.root, PathBuf::from("/tmp/b"));
        assert!(parse_options(&["--unknown".to_owned()]).is_err());
        Ok(())
    }
    #[test]
    fn plugins_build_compiles_source_into_configured_cache_and_honours_policy() -> TestResult {
        let dir = TempDir::new("extensions-plugin-build")?;
        let root = dir.path().join("repo");
        let cache = dir.path().join("cache");
        write(
            &root.join(".replen/plugins/demo/plugin.toml"),
            "name = \"demo\"\nversion = \"0.1.0\"\nentry = \"demo\"\nmanifest_version = 2\n[runtime]\ncapabilities = [\"tool:register\"]\n",
        )?;
        write(
            &root.join(".replen/plugins/demo/go.mod"),
            "module example.test/demo\n\ngo 1.22\n",
        )?;
        write(
            &root.join(".replen/plugins/demo/main.go"),
            "package main\nfunc main() {}\n",
        )?;
        write(
            &root.join(".replen/config.toml"),
            &format!(
                "schema_version = 1\n\n[workspace]\ncache_dir = \"{}\"\n",
                cache.display()
            ),
        )?;
        let code = plugins_build(&root, &[String::from("demo")]);
        assert_eq!(code, ExitCode::SUCCESS);
        let built_dir = cache.join("plugins").join("demo");
        assert!(
            built_dir.is_dir(),
            "cache directory created: {}",
            built_dir.display()
        );
        let entries: Vec<PathBuf> = fs::read_dir(&built_dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            entries
                .iter()
                .any(|path| path.is_dir() && path.join("metadata.json").is_file()),
            "build metadata recorded under {entries:?}"
        );
        assert!(
            !root.join(".replen/plugins/demo/demo").exists(),
            "build must never write into the tracked layer"
        );

        write(
            &root.join(".replen/config.toml"),
            &format!(
                "schema_version = 1\n\n[workspace]\ncache_dir = \"{}\"\n\n[extensions.plugins.demo]\nbuild = \"never\"\n",
                cache.display()
            ),
        )?;
        let refused = plugins_build(&root, &[String::from("demo")]);
        assert_eq!(refused, ExitCode::from(REFUSED));
        Ok(())
    }
}
