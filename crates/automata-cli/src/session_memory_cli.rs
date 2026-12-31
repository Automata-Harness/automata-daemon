// SPDX-License-Identifier: MIT OR Apache-2.0
//! CLI verbs for session search and opt-in persistent memory.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use automata_session::memory::{MemoryEntry, MemoryProvenance, MemoryScope};
use automata_session::search::SearchFilter;
use serde_json::json;

use crate::output;
use crate::session_memory::{MemoryService, MemoryToggle, SearchService};

pub const SEARCH_USAGE: &str = "\
usage: automata search <query> [options]

Search the local workspace session index. The index is derived from verified
session event logs and stored under .automata/state/search/.

options:
  --root <dir>            workspace root (default: current directory)
  --session <id>          filter one session
  --tool <name>           filter tool calls
  --status <status>       filter status
  --from-ms <n>           minimum timestamp
  --to-ms <n>             maximum timestamp
  --limit <n>             maximum hits (default 20)
  --retention-days <n>    prune documents older than n days before searching
  --now-ms <n>            timestamp used for retention pruning
  --include-archived      include archived sessions
  --include-deleted       include deleted sessions
  --include-redacted      include redacted documents (metadata-only match)
  --rebuild               rebuild index from event logs before searching
  --json                  emit JSON hits
  -h, --help              this text

exit codes: 0 success, 1 refusal, 2 usage";
pub const MEMORY_USAGE: &str = "\
usage: automata memory <verb> [options]

verbs:
  state                         print persisted policy/store
  enable [--scope a,b]          opt in (session,workspace,global)
  disable                       disable retrieval and remember
  remember <text> --id <id>     store a redacted entry
    [--scope session|workspace|global] [--workspace <label>] [--session <id>]
    [--seq <n>] [--confidence <0..=100>] [--tags a,b] [--now-ms <n>]
  retrieve <query>              retrieve scoped memories
    [--workspace <label>] [--session <id>] [--now-ms <n>]
  clear --scope <scope>         clear one scope [--workspace] [--session]
  delete <id>                   delete one entry

common options: --root <dir> --json -h/--help
exit codes: 0 success, 1 refusal, 2 usage";

#[derive(Clone, Copy, PartialEq, Eq)]
enum RebuildIndex {
    Skip,
    Run,
}

#[derive(Default)]
struct SearchIncludes {
    archived: bool,
    deleted: bool,
    redacted: bool,
}

struct Options {
    root: PathBuf,
    positionals: Vec<String>,
    session: Option<String>,
    workspace: Option<String>,
    tool: Option<String>,
    status: Option<String>,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    limit: usize,
    retention_days: Option<u32>,
    scope: Option<String>,
    id: Option<String>,
    seq: u64,
    confidence: u8,
    tags: Vec<String>,
    now_ms: u64,
    rebuild: RebuildIndex,
    includes: SearchIncludes,
    json: bool,
    help: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        root: std::env::current_dir().map_err(|error| error.to_string())?,
        positionals: Vec::new(),
        session: None,
        workspace: None,
        tool: None,
        status: None,
        from_ms: None,
        to_ms: None,
        limit: 20,
        retention_days: None,
        scope: None,
        id: None,
        seq: 1,
        confidence: 80,
        tags: Vec::new(),
        now_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
            }),
        rebuild: RebuildIndex::Skip,
        includes: SearchIncludes::default(),
        json: false,
        help: false,
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !apply_flag(&mut options, args, &mut index, arg)? {
            if arg.starts_with("--") {
                return Err(format!("unknown option '{arg}'"));
            }
            options.positionals.push(arg.to_owned());
        }
        index += 1;
    }
    Ok(options)
}

/// Read the value that follows a value-taking flag, advancing past it.
fn flag_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Parse a flag's numeric value, naming the flag in the error.
fn flag_number<T: std::str::FromStr>(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<T, String> {
    flag_value(args, index, flag)?
        .parse()
        .map_err(|_| format!("invalid {flag}"))
}

/// Apply one flag to the options; `false` means the argument is not a flag.
fn apply_flag(
    options: &mut Options,
    args: &[String],
    index: &mut usize,
    arg: &str,
) -> Result<bool, String> {
    match arg {
        "-h" | "--help" => options.help = true,
        "--rebuild" => options.rebuild = RebuildIndex::Run,
        "--include-archived" => options.includes.archived = true,
        "--include-deleted" => options.includes.deleted = true,
        "--include-redacted" => options.includes.redacted = true,
        "--json" => options.json = true,
        "--root" => options.root = PathBuf::from(flag_value(args, index, arg)?),
        "--session" => options.session = Some(flag_value(args, index, arg)?),
        "--workspace" => options.workspace = Some(flag_value(args, index, arg)?),
        "--tool" => options.tool = Some(flag_value(args, index, arg)?),
        "--status" => options.status = Some(flag_value(args, index, arg)?),
        "--scope" => options.scope = Some(flag_value(args, index, arg)?),
        "--id" => options.id = Some(flag_value(args, index, arg)?),
        "--tags" => {
            options.tags = flag_value(args, index, arg)?
                .split(',')
                .filter(|tag| !tag.trim().is_empty())
                .map(|tag| tag.trim().to_owned())
                .collect();
        }
        "--from-ms" => options.from_ms = Some(flag_number(args, index, arg)?),
        "--to-ms" => options.to_ms = Some(flag_number(args, index, arg)?),
        "--limit" => options.limit = flag_number(args, index, arg)?,
        "--retention-days" => options.retention_days = Some(flag_number(args, index, arg)?),
        "--seq" => options.seq = flag_number(args, index, arg)?,
        "--confidence" => options.confidence = flag_number(args, index, arg)?,
        "--now-ms" => options.now_ms = flag_number(args, index, arg)?,
        _ => return Ok(false),
    }
    Ok(true)
}
fn usage(message: &str, text: &str) -> ExitCode {
    output::err(&format!("{message}\n\n{text}"));
    ExitCode::from(2)
}

fn fail(prefix: &str, message: &str) -> ExitCode {
    output::err(&format!("{prefix}: {message}\n"));
    ExitCode::from(1)
}

fn parse_scope(value: &str) -> Result<MemoryScope, String> {
    match value {
        "session" => Ok(MemoryScope::Session),
        "workspace" => Ok(MemoryScope::Workspace),
        "global" => Ok(MemoryScope::Global),
        other => Err(format!("unknown memory scope '{other}'")),
    }
}

/// Run automata search.
pub fn search(args: &[String]) -> ExitCode {
    let options = match parse(args) {
        Ok(options) => options,
        Err(error) => return usage(&format!("automata search: {error}"), SEARCH_USAGE),
    };
    if options.help {
        output::out(SEARCH_USAGE);
        return ExitCode::SUCCESS;
    }
    if options.positionals.is_empty() {
        return usage("automata search: query is required", SEARCH_USAGE);
    }
    let query = options.positionals.join(" ");
    let service = SearchService::new(&options.root);
    let mut index = if options.rebuild == RebuildIndex::Run || !service.index_path().is_file() {
        match service.backfill() {
            Ok(index) => index,
            Err(error) => return fail("automata search", &error),
        }
    } else {
        match service.load_index() {
            Ok(index) => index,
            Err(error) => return fail("automata search", &error),
        }
    };
    if let Some(days) = options.retention_days {
        let cutoff = options
            .now_ms
            .saturating_sub(u64::from(days).saturating_mul(86_400_000));
        if let Err(error) = service.prune_before(cutoff) {
            return fail("automata search", &error);
        }
        match service.load_index() {
            Ok(pruned) => index = pruned,
            Err(error) => return fail("automata search", &error),
        }
    }
    let mut filter = SearchFilter::for_workspace(service.workspace());
    filter.session_id = options.session;
    filter.tool = options.tool;
    filter.status = options.status;
    filter.date_from_ms = options.from_ms;
    filter.date_to_ms = options.to_ms;
    filter.limit = options.limit;
    filter.include_archived = options.includes.archived;
    filter.include_deleted = options.includes.deleted;
    filter.include_redacted = options.includes.redacted;
    let hits = index.search(&query, &filter);
    if options.json {
        output::out(&serde_json::to_string_pretty(&hits).unwrap_or_default());
    } else if hits.is_empty() {
        output::out("no session matches");
    } else {
        for hit in hits {
            output::out(&format!(
                "{} [{} {}] {}",
                hit.source_link, hit.kind, hit.score, hit.snippet
            ));
        }
    }
    ExitCode::SUCCESS
}

/// A memory verb's failure: wrong command line (exit 2) or service error (exit 1).
enum VerbError {
    /// The command line was wrong; print the usage text and exit 2.
    Usage(String),
    /// The service refused or failed; print the message and exit 1.
    Service(String),
}

/// Run automata memory.
pub fn memory(args: &[String]) -> ExitCode {
    let Some((verb, rest)) = args.split_first() else {
        return usage("automata memory: a verb is required", MEMORY_USAGE);
    };
    let options = match parse(rest) {
        Ok(options) => options,
        Err(error) => return usage(&format!("automata memory {verb}: {error}"), MEMORY_USAGE),
    };
    if options.help || matches!(verb.as_str(), "-h" | "--help") {
        output::out(MEMORY_USAGE);
        return ExitCode::SUCCESS;
    }
    let service = MemoryService::new(&options.root);
    match run_verb(&service, verb, &options) {
        Ok(value) => {
            if options.json {
                output::out(&serde_json::to_string_pretty(&value).unwrap_or_default());
            } else {
                output::out(&format!("{value}"));
            }
            ExitCode::SUCCESS
        }
        Err(VerbError::Usage(message)) => usage(&message, MEMORY_USAGE),
        Err(VerbError::Service(error)) => fail("automata memory", &error),
    }
}

/// Dispatch one memory verb.
fn run_verb(
    service: &MemoryService,
    verb: &str,
    options: &Options,
) -> Result<serde_json::Value, VerbError> {
    match verb {
        "state" => service
            .load()
            .map(|state| json!(state))
            .map_err(VerbError::Service),
        "enable" => enable(service, options),
        "disable" => service
            .configure(MemoryToggle::Disable, None)
            .map(|state| json!(state))
            .map_err(VerbError::Service),
        "remember" => remember(service, options),
        "retrieve" => retrieve(service, options),
        "clear" => clear(service, options),
        "delete" => delete(service, options),
        other => Err(VerbError::Usage(format!("unknown memory verb '{other}'"))),
    }
}

/// Parse a comma-separated scope list, rejecting unknown scopes.
fn parse_scopes(value: &str) -> Result<BTreeSet<MemoryScope>, String> {
    value
        .split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| parse_scope(part.trim()))
        .collect()
}

/// `memory enable`: opt in, optionally limited to the named scopes.
fn enable(service: &MemoryService, options: &Options) -> Result<serde_json::Value, VerbError> {
    let scopes = options
        .scope
        .as_deref()
        .map(parse_scopes)
        .transpose()
        .map_err(|error| VerbError::Usage(format!("automata memory enable: {error}")))?;
    service
        .configure(MemoryToggle::Enable, scopes)
        .map(|state| json!(state))
        .map_err(VerbError::Service)
}

/// `memory remember`: store one redacted entry.
fn remember(service: &MemoryService, options: &Options) -> Result<serde_json::Value, VerbError> {
    let text = options.positionals.join(" ");
    if text.trim().is_empty() {
        return Err(VerbError::Usage(String::from(
            "automata memory remember: text is required",
        )));
    }
    let id = match options.id.clone() {
        Some(id) if !id.trim().is_empty() => id,
        _ => {
            return Err(VerbError::Usage(String::from(
                "automata memory remember: --id is required",
            )));
        }
    };
    let scope = match options.scope.as_deref().unwrap_or("workspace") {
        "session" => MemoryScope::Session,
        "workspace" => MemoryScope::Workspace,
        "global" => MemoryScope::Global,
        other => {
            return Err(VerbError::Usage(format!("unknown memory scope '{other}'")));
        }
    };
    let workspace = options
        .workspace
        .clone()
        .unwrap_or_else(|| options.root.display().to_string());
    let workspace_binding = match scope {
        MemoryScope::Global => None,
        MemoryScope::Session | MemoryScope::Workspace => Some(workspace),
    };
    let session_binding = match scope {
        MemoryScope::Session => Some(
            options
                .session
                .clone()
                .unwrap_or_else(|| String::from("cli")),
        ),
        _ => None,
    };
    let entry = MemoryEntry {
        id,
        scope,
        workspace: workspace_binding,
        session_id: session_binding.clone(),
        text,
        tags: options.tags.clone(),
        provenance: MemoryProvenance {
            session_id: session_binding.unwrap_or_else(|| String::from("cli")),
            seq: options.seq,
            created_at_ms: options.now_ms,
            confidence: options.confidence,
        },
        redacted: false,
    };
    service
        .remember(entry, options.now_ms)
        .map(|changed| json!({"changed": changed}))
        .map_err(VerbError::Service)
}

/// `memory retrieve`: retrieve scoped memories for a query.
fn retrieve(service: &MemoryService, options: &Options) -> Result<serde_json::Value, VerbError> {
    let query = options.positionals.join(" ");
    if query.trim().is_empty() {
        return Err(VerbError::Usage(String::from(
            "automata memory retrieve: query is required",
        )));
    }
    let workspace = options
        .workspace
        .clone()
        .unwrap_or_else(|| options.root.display().to_string());
    let session = options
        .session
        .clone()
        .unwrap_or_else(|| String::from("cli"));
    service
        .retrieve(&query, &workspace, &session, options.now_ms)
        .map(|hits| json!(hits))
        .map_err(VerbError::Service)
}

/// `memory clear`: clear one scope.
fn clear(service: &MemoryService, options: &Options) -> Result<serde_json::Value, VerbError> {
    let Some(scope_value) = options.scope.as_deref() else {
        return Err(VerbError::Usage(String::from(
            "automata memory clear: --scope is required",
        )));
    };
    let scope = parse_scope(scope_value).map_err(VerbError::Service)?;
    let workspace = if scope == MemoryScope::Workspace {
        Some(
            options
                .workspace
                .clone()
                .unwrap_or_else(|| options.root.display().to_string()),
        )
    } else {
        options.workspace.clone()
    };
    service
        .clear(scope, workspace.as_deref(), options.session.as_deref())
        .map(|removed| json!({"removed": removed}))
        .map_err(VerbError::Service)
}

/// `memory delete`: delete one entry by id.
fn delete(service: &MemoryService, options: &Options) -> Result<serde_json::Value, VerbError> {
    let Some(id) = options.positionals.first() else {
        return Err(VerbError::Usage(String::from(
            "automata memory delete: id is required",
        )));
    };
    service
        .delete(id)
        .map(|removed| json!({"removed": removed}))
        .map_err(VerbError::Service)
}
