//! `replen plan`: the plan store's exported plans, read and edited.
//!
//! # What this verb reads, and what it writes
//!
//! The plan crate keeps the plan in memory and the **export** is its face in
//! git: `plans/<name>.toml` under the marker, written by
//! [`replen_base::replen_plan::Plan::write_export`].
//! That file is what this verb loads, what `list` and `show` answer from, and
//! what `edit` writes back. Nothing here invents a store: there is no second
//! database, no side file and no cache.
//!
//! # Which operations exist
//!
//! The surface is [`replen_base::replen_plan::Tools`]'s: `list`, `show` and `update`. Those are
//! the operations the library has, and a verb the library has no operation for
//! is not here. `create`, `supersede`, `cancel` and `estimate` exist on the tool
//! surface but belong to the Plan agent's turn, not to an operator's command
//! line: `create` would mint an item nobody asked for, and `cancel` is an
//! *intent* the Orchestrator drives, so a CLI that drove it would be a second
//! authority over the state machine.
//!
//! # Why an edit validates against the real skills catalog
//!
//! [`replen_base::replen_plan::Plan::apply`] validates the whole plan as it would be, and one of
//! the checks is that every skill an item names resolves. So `edit` builds the
//! catalog from the workspace's layers - the same [`replen_base::replen_skills::Catalog`] `replen
//! skills list` reads - and hands it to the tools. A catalog that resolved
//! nothing would make every plan with a skill in it unwritable, which is a
//! refusal about this binary rather than about the plan.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use replen_base::replen_core::ItemId;
use replen_base::replen_plan::{
    Board, Filter, Glob, ItemChange, ItemState, KnownSkills, Plan, PlanName, Revision, SkillRef,
    Tools,
};

use crate::cli::options::Options;
use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen plan list [options] [--plan <name>] [--state <state>]
       replen plan show <item> [options]
       replen plan edit <item> [options] [--title <t>] [--description <d>]
                              [--acceptance <command>]... [--add-dep <item>]...
                              [--scope <glob>]... [--reserve <credits>]
                              [--max-attempts <n>]

The plan store's exported plans, from `plans/<name>.toml` under the marker.

verbs:
  list                 one line per item, with its state and readiness
  show <item>          the whole item, as the plan holds it
  edit <item>          change an item's content and write the plan back

options:
  --root <dir>         the workspace root (default: the current directory)
  --json               one JSON object per line
  --plan <name>        list: only items of this plan
  --state <state>      list: only items in this state (open, in-progress,
                       in-review, closed)
  -h, --help           this text

An edit writes the plan's export; the event log is not this verb's.
";

/// The words after the verb.
pub fn main(args: &[String]) -> std::process::ExitCode {
    std::process::ExitCode::from(run(args))
}

/// The exit code, so a unit test can call it.
fn run(args: &[String]) -> u8 {
    let Some(verb) = args.first() else {
        output::err(&format!("replen plan: a verb is needed\n\n{USAGE}"));
        return 2;
    };
    let rest = &args[1..];
    match verb.as_str() {
        "-h" | "--help" => {
            output::out(USAGE);
            0
        }
        "list" => list(rest),
        "show" => show(rest),
        "edit" => edit(rest),
        other => {
            output::err(&format!("replen plan: unknown verb `{other}`\n\n{USAGE}"));
            2
        }
    }
}

/// The shared options, and everything else in the order it was given.
///
/// [`crate::cli::options::parse`] refuses a positional word, which is right for the
/// verbs that take none; this one takes an item id, so the shared options are
/// lifted out here and the rest is handed to the verb's own parser.
fn split(args: &[String]) -> Result<(Options, Vec<String>), String> {
    let mut options = Options::default();
    let mut rest = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-h" | "--help" => options.help = true,
            "--json" => options.json = true,
            "--root" => {
                let value = words.next().ok_or("`--root` needs a directory")?;
                options.root = PathBuf::from(value);
            }
            other => rest.push(other.to_owned()),
        }
    }
    Ok((options, rest))
}

/// The plans under a workspace root, keyed by identity.
///
/// An absent or empty `plans` directory under the marker is zero plans, not a
/// refusal: a workspace that has never exported one has nothing to read, and
/// `doctor` is where a missing directory is a finding.
fn board(root: &Path) -> Result<Board, String> {
    let directory = root.join(replen_base::replen_plan::export_dir());
    let mut board = Board::new();
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(board),
        Err(error) => return Err(format!("cannot read {}: {error}", directory.display())),
    };
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let plan =
            Plan::from_toml_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        board.insert(plan.id(), plan);
    }
    Ok(board)
}

/// The skills catalog of the workspace, which is the one validation source.
fn catalog(root: &Path) -> Result<KnownSkills, String> {
    let loaded = replen_base::replen_skills::Catalog::load(
        &replen_base::replen_skills::Layers::for_workspace(root),
    )
    .map_err(|error| format!("cannot read the skills catalog: {error}"))?;
    Ok(KnownSkills::new(loaded.list().iter().filter_map(|skill| {
        SkillRef::parse(skill.name().as_str()).ok()
    })))
}

/// The item id a word names, with the verb in the message.
fn item_id(word: &str) -> Result<ItemId, String> {
    ItemId::parse(word).map_err(|error| format!("`{word}` is not an item id: {error}"))
}

/// `replen plan list`.
fn list(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen plan list: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    let mut filter = Filter::default();
    let mut wanted_plan: Option<String> = None;
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--plan" => match words.next() {
                Some(name) => wanted_plan = Some(name.clone()),
                None => return usage("replen plan list: `--plan` needs a name"),
            },
            "--state" => match words.next() {
                Some(state) => match ItemState::parse(state) {
                    Ok(state) => filter.state = Some(state),
                    Err(error) => return usage(&format!("replen plan list: {error}")),
                },
                None => return usage("replen plan list: `--state` needs a state"),
            },
            other => return usage(&format!("replen plan list: unknown argument `{other}`")),
        }
    }

    let mut board = match board(&options.root) {
        Ok(board) => board,
        Err(message) => return usage(&format!("replen plan list: {message}")),
    };
    if let Some(name) = &wanted_plan {
        let parsed = match PlanName::parse(name.clone()) {
            Ok(parsed) => parsed,
            Err(error) => return usage(&format!("replen plan list: {error}")),
        };
        filter.plan = board
            .iter()
            .find(|(_, plan)| plan.name() == &parsed)
            .map(|(id, _)| *id);
        if filter.plan.is_none() {
            output::err(&format!("replen plan list: no plan named `{name}`\n"));
            return 2;
        }
    }

    let listing = Tools::new(&mut board, &KnownSkills::empty()).list(&filter);
    if options.json {
        for row in &listing.rows {
            output::out(&format!(
                "{}\n",
                serde_json::json!({
                    "id": row.item.id.to_string(),
                    "title": row.item.title,
                    "state": row.item.state.as_str(),
                    "plan": row.item.plan.to_string(),
                    "size": row.item.size.as_str(),
                    "effort": row.item.effort.as_str(),
                    "ready": row.readiness.is_ready(),
                })
            ));
        }
    } else if listing.is_empty() {
        output::out("0 items\n");
    } else {
        let mut text = String::new();
        for row in &listing.rows {
            let _ = writeln!(
                text,
                "{:<12} {:<12} {:<6} {}",
                row.item.state.as_str(),
                row.item.id,
                if row.readiness.is_ready() {
                    "ready"
                } else {
                    "-"
                },
                row.item.title,
            );
        }
        output::out(&text);
    }
    0
}

/// `replen plan show <item>`.
fn show(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen plan show: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    let [word] = rest.as_slice() else {
        return usage("replen plan show: one item id is needed");
    };
    let id = match item_id(word) {
        Ok(id) => id,
        Err(message) => return usage(&format!("replen plan show: {message}")),
    };
    let mut board = match board(&options.root) {
        Ok(board) => board,
        Err(message) => return usage(&format!("replen plan show: {message}")),
    };
    let shown = match Tools::new(&mut board, &KnownSkills::empty()).show(id) {
        Ok(shown) => shown,
        Err(error) => {
            output::err(&format!("replen plan show: {error}\n"));
            return 2;
        }
    };
    let item = &shown.item;
    if options.json {
        output::out(&format!(
            "{}\n",
            serde_json::json!({
                "id": item.id.to_string(),
                "title": item.title,
                "description": item.description,
                "state": item.state.as_str(),
                "kind": item.kind.as_str(),
                "size": item.size.as_str(),
                "effort": item.effort.as_str(),
                "acceptance": item.acceptance,
                "deps": item.deps.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "scope": item.scope.iter().map(Glob::as_str).collect::<Vec<_>>(),
                "skills": item.skills.iter().map(SkillRef::as_str).collect::<Vec<_>>(),
                "ready": shown.readiness.is_ready(),
                "why": shown.why(),
            })
        ));
        return 0;
    }
    let mut text = format!(
        "{}\n{}\n\nstate: {}\nkind: {}\nsize: {}\neffort: {}\nplan: {}\n\n{}\n",
        item.id,
        item.title,
        item.state.as_str(),
        item.kind.as_str(),
        item.size.as_str(),
        item.effort.as_str(),
        item.plan,
        shown.why(),
    );
    render_body(&mut text, item);
    output::out(&text);
    0
}

/// The item's lists, one heading each, when the list is not empty.
fn render_body(text: &mut String, item: &replen_base::replen_plan::WorkItem) {
    if !item.description.is_empty() {
        let _ = write!(text, "\n{}\n", item.description);
    }
    if !item.acceptance.is_empty() {
        text.push_str("\nacceptance:\n");
        for command in &item.acceptance {
            let _ = writeln!(text, "  {command}");
        }
    }
    if !item.deps.is_empty() {
        text.push_str("\ndeps:\n");
        for dep in &item.deps {
            let _ = writeln!(text, "  {dep}");
        }
    }
    if !item.scope.is_empty() {
        text.push_str("\nscope:\n");
        for glob in &item.scope {
            let _ = writeln!(text, "  {}", glob.as_str());
        }
    }
}

/// The content changes one `edit` names.
#[derive(Default)]
struct Changes {
    title: Option<String>,
    description: Option<String>,
    acceptance: Option<Vec<String>>,
    deps: Vec<ItemId>,
    scope: Option<Vec<String>>,
    reserve: Option<i64>,
    max_attempts: Option<u32>,
}

impl Changes {
    /// Whether any change was named.
    const fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.description.is_none()
            && self.acceptance.is_none()
            && self.deps.is_empty()
            && self.scope.is_none()
            && self.reserve.is_none()
            && self.max_attempts.is_none()
    }
}

/// Read the content options of one `edit`.
fn changes(rest: &[String]) -> Result<Changes, String> {
    let mut changes = Changes::default();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let mut value = |option: &str| {
            words
                .next()
                .cloned()
                .ok_or_else(|| format!("`{option}` needs a value"))
        };
        match word.as_str() {
            "--title" => changes.title = Some(value("--title")?),
            "--description" => changes.description = Some(value("--description")?),
            "--acceptance" => changes
                .acceptance
                .get_or_insert_with(Vec::new)
                .push(value("--acceptance")?),
            "--add-dep" => changes.deps.push(item_id(&value("--add-dep")?)?),
            "--scope" => changes
                .scope
                .get_or_insert_with(Vec::new)
                .push(value("--scope")?),
            "--reserve" => {
                let word = value("--reserve")?;
                changes.reserve = Some(
                    word.parse()
                        .map_err(|_| format!("`{word}` is not a credit count"))?,
                );
            }
            "--max-attempts" => {
                let word = value("--max-attempts")?;
                changes.max_attempts = Some(
                    word.parse()
                        .map_err(|_| format!("`{word}` is not an attempt count"))?,
                );
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(changes)
}

/// `replen plan edit <item>`: the content operations, and the export write.
fn edit(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen plan edit: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    let Some((word, options_words)) = rest.split_first() else {
        return usage("replen plan edit: an item id is needed");
    };
    let id = match item_id(word) {
        Ok(id) => id,
        Err(message) => return usage(&format!("replen plan edit: {message}")),
    };
    let changes = match changes(options_words) {
        Ok(changes) => changes,
        Err(message) => return usage(&format!("replen plan edit: {message}")),
    };
    // A caller that names no change is refused rather than writing the item
    // back unchanged: a no-op write would rewrite the file's bytes for nothing.
    if changes.is_empty() {
        return usage("replen plan edit: no change named; give at least one content option");
    }

    let skills = match catalog(&options.root) {
        Ok(skills) => skills,
        Err(message) => return usage(&format!("replen plan edit: {message}")),
    };
    let mut board = match board(&options.root) {
        Ok(board) => board,
        Err(message) => return usage(&format!("replen plan edit: {message}")),
    };
    let change = {
        let mut tools = Tools::new(&mut board, &skills);
        match revise(&mut tools, id, changes) {
            Ok(change) => change,
            Err(message) => {
                output::err(&format!("replen plan edit: {message}\n"));
                return 2;
            }
        }
    };

    let path = match write_back(&board, &options.root, &change) {
        Ok(path) => path,
        Err(message) => {
            output::err(&format!("replen plan edit: {message}\n"));
            return 2;
        }
    };
    if options.json {
        output::out(&format!(
            "{}\n",
            serde_json::json!({
                "id": change.item.to_string(),
                "plan": change.plan.to_string(),
                "trigger": change.trigger.as_str(),
                "title": change.after.title,
                "written": path.display().to_string(),
            })
        ));
    } else {
        output::out(&format!(
            "{}: {}\nwritten to {}\n",
            change.item,
            change.after.title,
            path.display(),
        ));
    }
    0
}

/// Turn the named changes into a revision and write it through the tools.
///
/// The revision starts from the item as it is, so a caller changes the one field
/// it means to change. `--add-dep` appends to the dependencies the item already
/// has; every other option replaces the field it names, because "the acceptance
/// list is these commands" is what an operator means by writing them out.
fn revise(tools: &mut Tools<'_>, id: ItemId, changes: Changes) -> Result<ItemChange, String> {
    let item = tools.show(id).map_err(|error| error.to_string())?.item;
    let mut revision = Revision::of(&item);
    if let Some(title) = changes.title {
        revision = revision.with_title(title);
    }
    if let Some(description) = changes.description {
        revision = revision.with_description(description);
    }
    if let Some(acceptance) = changes.acceptance {
        revision = revision.with_acceptance(acceptance);
    }
    if !changes.deps.is_empty() {
        revision = revision.with_deps(item.deps.iter().copied().chain(changes.deps));
    }
    if let Some(scope) = changes.scope {
        let parsed = scope
            .iter()
            .map(|glob| Glob::parse(glob.as_str()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        revision = revision.with_scope(parsed);
    }
    if let Some(reserve) = changes.reserve {
        revision = revision.with_reserve(reserve);
    }
    if let Some(ceiling) = changes.max_attempts {
        revision = revision.with_max_attempts(ceiling);
    }
    tools
        .update(id, revision)
        .map_err(|error| error.to_string())
}

/// Write the changed item's plan back to its export.
fn write_back(board: &Board, root: &Path, change: &ItemChange) -> Result<PathBuf, String> {
    let plan = board
        .get(&change.plan)
        .ok_or_else(|| format!("the board no longer holds plan {}", change.plan))?;
    plan.write_export(root)
        .map_err(|error| format!("cannot write the plan export: {error}"))
}

/// Print a usage refusal and answer exit 2.
fn usage(message: &str) -> u8 {
    output::err(&format!("{message}\n\n{USAGE}"));
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_plan_names_the_verb_it_needs() {
        assert_eq!(run(&[]), 2);
    }

    #[test]
    fn an_unknown_verb_is_refused() {
        assert_eq!(run(&["frobnicate".to_owned()]), 2);
    }

    #[test]
    fn an_edit_with_no_content_option_is_refused() {
        let id = ItemId::generate().to_string();
        assert_eq!(
            run(&["edit".to_owned(), id]),
            2,
            "an edit that names no change must not write the item back unchanged"
        );
    }

    #[test]
    fn a_show_without_an_item_is_refused() {
        assert_eq!(run(&["show".to_owned()]), 2);
    }

    #[test]
    fn the_content_options_are_read_in_the_order_they_are_given() -> Result<(), String> {
        let dep = ItemId::generate().to_string();
        let words: Vec<String> = [
            "--title".to_owned(),
            "new".to_owned(),
            "--add-dep".to_owned(),
            dep,
        ]
        .into_iter()
        .collect();
        let changes = changes(&words)?;
        assert_eq!(changes.title.as_deref(), Some("new"));
        assert_eq!(changes.deps.len(), 1);
        assert!(!changes.is_empty());
        Ok(())
    }
}
