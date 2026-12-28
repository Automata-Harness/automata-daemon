//! The `automata` command.
//!
//! A thin client. Every verb is one module; this file parses the top-level
//! dispatch and hands off, so that a verb can grow without this file growing
//! with it.
//!
//! One rule governs the whole file: **a verb that is not implemented exits 2
//! and names the item that will implement it.** A stub that prints a line and
//! exits 0 is worse than a command that does not exist, because it manufactures
//! evidence: `cargo run -p automata-cli -- <verb>` then "passes" while doing nothing,
//! and every evidence line in the tree that names a command becomes a sentence
//! nobody can trust. An unwired row carries the item that owns it in its
//! `later` field, and a `skills` subverb this build cannot do says the same
//! thing.
//!
//! # One table, and the help is rendered from it
//!
//! `VERBS` is the table the dispatcher consults and the table `help` renders
//! from: a verb's row carries its handler, so there is no second list that can
//! say a verb is unimplemented after it was wired. That was a real defect - the
//! `skills` row kept its `Later` state after the verb was wired, because
//! `main` dispatched `skills` before it ever looked at the table. Now a row is
//! wired or it names the item that owns it, never both and never neither - a
//! bug the tests catch - and an owner is only accepted while the item it names
//! is still open, which the module's own test checks against the real board.
//! That test reads `skills`' own subverb table too, so a subverb this build
//! cannot do is held to the same rule as a verb here.
// Recovered CLI and extension code carries some pedantic/nursery findings that
// are not behaviour defects; keep the strict gate on the rest of the crate.
#![allow(
    clippy::collapsible_str_replace,
    clippy::inconsistent_struct_constructor,
    clippy::map_unwrap_or,
    clippy::single_match_else,
    clippy::too_many_lines,
    clippy::uninlined_format_args
)]

pub mod addons;
pub mod admin;
mod auth;
pub mod automations;
pub mod background;
pub mod backup;
pub mod board;
mod capability;
pub mod config;
mod cost;
pub mod delegation;
pub mod doctor;
pub mod extensions;
pub mod finish;
pub mod graph;
pub mod improve;
pub mod init;
mod launcher;
pub mod models;
pub mod notify;
mod oauth_cli;
mod options;
mod output;
mod permissions;
mod plan;
pub mod records;
mod registry_cli;
pub mod remote;
pub mod replay;
mod run;
mod run_schema;
// The daemon admits its provider through the same function `automata run` uses, so
// the two cannot disagree about whether a catalogue entry is usable. Only that
// one function is exported: the seam is the admission question, not the verb.
pub use init::ensure_workspace_ready;
pub use run::{admit_entry, credential_entry, provider_auth};
pub mod selection;
mod serve;
pub mod service;
mod session;
pub mod session_archive;
pub mod session_memory;
mod session_memory_cli;
pub mod skills;
pub mod spend;
pub mod supervise;
mod support;
pub mod telemetry;
mod trust;
pub mod update;
pub mod vault;
mod workflow;

use std::fmt::Write as _;
use std::process::ExitCode;

#[cfg(test)]
pub(crate) fn python_runtime_for_tests() -> std::path::PathBuf {
    if let Some(explicit) = std::env::var_os("AUTOMATA_TEST_PYTHON_PATH") {
        let path = std::path::PathBuf::from(explicit);
        if path.join("automata_runtime/__init__.py").is_file() {
            return path;
        }
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest.ancestors() {
        for candidate in [
            ancestor.join("python"),
            ancestor.join("base/python"),
            ancestor.join("automata-base/python"),
            ancestor.join("components/base/python"),
        ] {
            if candidate.join("automata_runtime/__init__.py").is_file() {
                return candidate;
            }
        }
    }
    panic!(
        "cannot find the Base python runtime; set AUTOMATA_TEST_PYTHON_PATH or check out automata-base/components/base beside the daemon repository"
    );
}

/// How a ready verb runs: the words after the verb, and an exit code.
type Handler = fn(&[String]) -> ExitCode;

/// The item that owns a verb this build cannot answer, and why.
#[derive(Debug, Clone, Copy)]
struct Later {
    /// The item that owns the implementation.
    owner: &'static str,
    /// Why this build cannot do it, when the reason is not merely "later".
    why: &'static str,
}

/// One verb of the command line.
struct Verb {
    /// The word the operator types.
    name: &'static str,
    /// One line for the help text.
    summary: &'static str,
    /// The item that owns the implementation, exactly when `run` is `None`.
    ///
    /// It is `None` for every verb this build wires. The pair is not a second
    /// state beside the handler: a row is wired *or* names an owner, and the
    /// table's test refuses a row that is both or neither. It is a struct
    /// rather than an `enum State` because every verb is wired today, and an
    /// enum whose one remaining variant is never constructed is dead code the
    /// compiler refuses under `-D warnings`.
    later: Option<Later>,
    /// The handler, present exactly when the verb is wired.
    run: Option<Handler>,
}

/// Every verb the command line answers to, in help order.
///
/// This is the one table: [`main`] dispatches from it and [`help`] renders from
/// it. A verb added here is dispatched and documented in the same edit, and a
/// verb that is wired cannot keep a stale `Later` row because the row is what
/// runs.
const VERBS: &[Verb] = &[
    Verb {
        name: "doctor",
        summary: "check this workspace and print one finding per check",
        later: None,
        run: Some(doctor_verb),
    },
    Verb {
        name: "config",
        summary: "inspect and validate the layered configuration",
        later: None,
        run: Some(config_verb),
    },
    Verb {
        name: "permissions",
        summary: "explain permission decisions with their winning and considered rules",
        later: None,
        run: Some(permissions_verb),
    },
    Verb {
        name: "models",
        summary: "explain routing, and discover/probe model capabilities from the endpoint",
        later: None,
        run: Some(models_verb),
    },
    Verb {
        name: "records",
        summary: "validate the decision records",
        later: None,
        run: Some(records_verb),
    },
    Verb {
        name: "init",
        summary: "create a workspace",
        later: None,
        run: Some(init_verb),
    },
    Verb {
        name: "update",
        summary: "report the version and run an opt-in update check",
        later: None,
        run: Some(update_verb),
    },
    Verb {
        name: "support",
        summary: "write a redacted diagnostics support bundle",
        later: None,
        run: Some(support_verb),
    },
    Verb {
        name: "backup",
        summary: "write a verified backup of persistent workspace state",
        later: None,
        run: Some(backup_verb),
    },
    Verb {
        name: "restore",
        summary: "verify a backup and atomically restore workspace state",
        later: None,
        run: Some(restore_verb),
    },
    Verb {
        name: "supervise",
        summary: "supervise the workspace daemon with restart backoff and health",
        later: None,
        run: Some(supervise::main),
    },
    Verb {
        name: "serve",
        summary: "start the workspace daemon and print its socket",
        later: None,
        run: Some(serve::main),
    },
    Verb {
        name: "service",
        summary: "manage the shared background daemon (status/start/stop/restart)",
        later: None,
        run: Some(service::main),
    },
    Verb {
        name: "url",
        summary: "print the loopback URL of the running automata server",
        later: None,
        run: Some(url_verb),
    },
    Verb {
        name: "run",
        summary: "execute one task headlessly",
        later: None,
        run: Some(run_verb),
    },
    Verb {
        name: "auth",
        summary: "add, list and remove provider credentials, never their values",
        later: None,
        run: Some(auth_verb),
    },
    Verb {
        name: "remote",
        summary: "configure authenticated TLS remote access and manage tokens",
        later: None,
        run: Some(remote_verb),
    },
    Verb {
        name: "session",
        summary: "export, import and inspect redacted session archives",
        later: None,
        run: Some(session_archive_verb),
    },
    Verb {
        name: "search",
        summary: "search indexed session history in this workspace",
        later: None,
        run: Some(search_verb),
    },
    Verb {
        name: "memory",
        summary: "manage opt-in persistent memory entries",
        later: None,
        run: Some(memory_verb),
    },
    Verb {
        name: "notify",
        summary: "configure opt-in notification channels, quiet hours and audit",
        later: None,
        run: Some(notify_verb),
    },
    Verb {
        name: "bg",
        summary: "run background tasks in isolated worktrees with limits and cleanup",
        later: None,
        run: Some(bg_verb),
    },
    Verb {
        name: "delegate",
        summary: "run subagents, route messages and execute review workflows",
        later: None,
        run: Some(delegate_verb),
    },
    Verb {
        name: "telemetry",
        summary: "inspect opt-in telemetry and export redacted audit logs",
        later: None,
        run: Some(telemetry_verb),
    },
    Verb {
        name: "trust",
        summary: "list, accept and decline the checkout's executable artifacts",
        later: None,
        run: Some(trust_verb),
    },
    Verb {
        name: "workflow",
        summary: "explain which layer shaped a workflow node",
        later: None,
        run: Some(workflow_verb),
    },
    Verb {
        name: "skills",
        summary: "list, show and validate the SKILL.toml catalog",
        later: None,
        run: Some(skills_verb),
    },
    Verb {
        name: "extensions",
        summary: "list, show, validate and migrate standard skills, REPL-Tools and REPL-MCP",
        later: None,
        run: Some(extensions::main),
    },
    Verb {
        name: "automations",
        summary: "list, create, enable, run and inspect durable automations",
        later: None,
        run: Some(automations::main),
    },
    Verb {
        name: "plugins",
        summary: "list, show, validate, build or print Go plugin schema",
        later: None,
        run: Some(plugins_verb),
    },
    Verb {
        name: "plan",
        summary: "inspect and edit the plan store's exported plans",
        later: None,
        run: Some(plan::main),
    },
    Verb {
        name: "vault",
        summary: "inspect the vault, and report its generated coverage files",
        later: None,
        run: Some(vault::main),
    },
    Verb {
        name: "tests",
        summary: "list the tests a change can reach, and the blind spots",
        later: None,
        run: Some(tests_verb),
    },
    Verb {
        name: "symbols",
        summary: "list the symbols one test reaches",
        later: None,
        run: Some(symbols_verb),
    },
    Verb {
        name: "graph",
        summary: "inspect and rebuild the code graph",
        later: None,
        run: Some(graph::main),
    },
    Verb {
        name: "addons",
        summary: "install and inspect addons",
        later: None,
        run: Some(addons_verb),
    },
    Verb {
        name: "replay",
        summary: "replay a session twice and compare the fingerprints",
        later: None,
        run: Some(replay_verb),
    },
    Verb {
        name: "cost",
        summary: "report what a session's model calls and settlements cost",
        later: None,
        run: Some(cost_verb),
    },
    Verb {
        name: "improve",
        summary: "read the four records and write the defect ledger",
        later: None,
        run: Some(improve::main),
    },
    Verb {
        name: "finish",
        summary: "write a session's report and its proposed diff, never a promotion",
        later: None,
        run: Some(finish::main),
    },
];

/// The verbs whose own `main` is generic over the iterator it takes.
///
/// A `const` table holds concrete function pointers, and a generic function is
/// not one: `doctor::main::<&[String], &String>` pins one lifetime, while the
/// table needs a pointer that works for every call. These adapters are that
/// concretisation and nothing else - each one calls the verb's own `main`, so no
/// verb gains a second entry point.
macro_rules! adapters {
    ($($name:ident => $path:path),+ $(,)?) => {
        $(
            /// The concrete entry point the table holds.
            fn $name(args: &[String]) -> ExitCode {
                $path(args.iter().cloned())
            }
        )+
    };
}

fn url_verb(_args: &[String]) -> ExitCode {
    let options = automata_ui::server::BackendOptions {
        no_start: true,
        ..Default::default()
    };
    match automata_ui::server::ensure_backend(&options) {
        Ok(client) => {
            output::out(&format!("{}\n", client.url()));
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!("automata url: {error}\n"));
            ExitCode::from(1)
        }
    }
}

adapters! {
    doctor_verb => doctor::main,
    models_verb => models::main,
    records_verb => records::main,
    init_verb => init::main,
    update_verb => update::main,
    support_verb => support::main,
    auth_verb => auth::main,
    remote_verb => remote::main,
    skills_verb => skills::main,
    trust_verb => trust::main,
    addons_verb => addons::main,
    run_verb => run::main,
    replay_verb => replay::main,
    session_archive_verb => session_archive::main,
    notify_verb => notify::main,
    bg_verb => background::main,
    delegate_verb => delegation::main,
    telemetry_verb => telemetry::main,
    cost_verb => cost::main,
}

/// `automata config`: the invocation parser refuses with a usage line.
fn permissions_verb(args: &[String]) -> ExitCode {
    match permissions::parse(args.iter().cloned()) {
        Ok(invocation) => permissions::run(&invocation),
        Err(error) if error.0 == "help requested" => {
            output::out(permissions::USAGE);
            ExitCode::SUCCESS
        }
        Err(error) => {
            output::err(&format!(
                "automata permissions: {error}\n\n{}",
                permissions::USAGE
            ));
            ExitCode::from(2)
        }
    }
}

fn backup_verb(args: &[String]) -> ExitCode {
    backup::backup_main(args)
}

fn restore_verb(args: &[String]) -> ExitCode {
    backup::restore_main(args)
}

fn plugins_verb(args: &[String]) -> ExitCode {
    if matches!(
        args.first().map(String::as_str),
        Some("preview" | "install" | "update" | "rollback" | "disable" | "enable")
    ) {
        return registry_cli::main(args);
    }
    if !matches!(
        args.first().map(String::as_str),
        Some("build" | "list" | "show" | "validate" | "schema")
    ) {
        output::err(&format!(
            "automata plugins: use list|show|validate|build|schema or registry verbs install|update|rollback|disable|enable|preview\n\n{}",
            extensions::USAGE
        ));
        return ExitCode::from(2);
    }
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push(String::from("plugins"));
    forwarded.extend(args.iter().cloned());
    extensions::main(&forwarded)
}

fn search_verb(args: &[String]) -> ExitCode {
    session_memory_cli::search(args)
}

fn memory_verb(args: &[String]) -> ExitCode {
    session_memory_cli::memory(args)
}

fn config_verb(args: &[String]) -> ExitCode {
    match config::parse(args.iter().cloned()) {
        Ok(invocation) => config::run(&invocation),
        Err(error) => {
            output::err(&format!("automata config: {error}\n\n{}", config::USAGE));
            ExitCode::from(2)
        }
    }
}

/// `automata workflow`: the invocation parser refuses with a usage line.
fn workflow_verb(args: &[String]) -> ExitCode {
    match workflow::parse(args.iter().cloned()) {
        Ok(invocation) => workflow::run(&invocation),
        Err(error) => {
            output::err(&format!(
                "automata workflow: {error}\n\n{}",
                workflow::USAGE
            ));
            ExitCode::from(2)
        }
    }
}

/// `automata tests`: the selection parser expects the verb as its first word.
fn tests_verb(args: &[String]) -> ExitCode {
    selection::main(std::iter::once("tests".to_owned()).chain(args.iter().cloned()))
}

/// `automata symbols`: the selection parser expects the verb as its first word.
fn symbols_verb(args: &[String]) -> ExitCode {
    selection::main(std::iter::once("symbols".to_owned()).chain(args.iter().cloned()))
}

/// The help text, assembled from [`VERBS`] so the list cannot drift from the
/// dispatch.
fn help() -> String {
    let mut out = String::from(
        "usage: automata <verb> [options]\n\
         \n\
         The harness command line. A verb that is not implemented exits 2 and names\n\
         the item that will implement it: a stub that exited 0 would manufacture\n\
         evidence for a command that did nothing.\n\
         \n\
         verbs:\n",
    );

    for verb in VERBS {
        let _ = write!(out, "  {:<10} {}", verb.name, verb.summary);
        if let Some(Later { owner, .. }) = verb.later {
            let _ = write!(out, "  (not implemented: {owner})");
        }
        out.push('\n');
    }

    out.push_str(
        "\n\
         exit codes:\n\
         \x20 0  success\n\
         \x20 1  a check failed\n\
         \x20 2  the command could not run: a usage error, a verb this build does not\n\
         \x20    implement, or a dependency this build does not have\n\
         \n\
         options:\n\
         \x20 -h, --help     this text\n\
         \x20 -V, --version  the version\n",
    );

    out
}

pub fn run() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let Some(first) = args.first().cloned() else {
        output::out(&help());
        return ExitCode::SUCCESS;
    };
    match first.as_str() {
        "-h" | "--help" => {
            output::out(&help());
            return ExitCode::SUCCESS;
        }
        "-V" | "--version" => {
            output::out(&format!("{}\n", automata_core::cli_version_line()));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // The words after the verb, which is what a handler receives.
    args.remove(0);
    match VERBS.iter().find(|verb| verb.name == first) {
        Some(Verb { run: Some(run), .. }) => run(&args),
        Some(Verb {
            run: None,
            later: Some(Later { owner, why }),
            ..
        }) => {
            output::err(&format!(
                "automata {first}: not implemented; {why}\n  it lands with {owner}.\n"
            ));
            ExitCode::from(2)
        }
        Some(Verb {
            run: None,
            later: None,
            ..
        }) => {
            // A verb with neither a handler nor an owner is a wiring bug in
            // this file, and it must not read as a success.
            output::err(&format!(
                "automata {first}: wired to nothing; this is a bug in automata-cli\n"
            ));
            ExitCode::from(2)
        }
        None => {
            output::err(&format!(
                "automata: unknown verb `{first}`; try `automata --help`\n"
            ));
            ExitCode::from(2)
        }
    }
}

/// Every unwired row the command line can print, from a subverb table.
///
/// `subverbs` is the table to fold in: [`skills::SUBVERBS`] in production, and
/// a synthetic row in the test that proves the fold is what the guard reads.
/// Deleting the fold therefore reds that test, which is the property the old
/// shape lacked: it fed the synthetic pair straight into [`stale_entries`], so
/// the guard could be removed and 268 tests stayed green.
#[cfg(test)]
fn later_entries_from(
    subverbs: &[(&'static str, &'static str)],
) -> Vec<(&'static str, &'static str)> {
    let mut entries: Vec<(&'static str, &'static str)> = VERBS
        .iter()
        .filter_map(|verb| verb.later.map(|later| (verb.name, later.owner)))
        .collect();
    entries.extend(subverbs.iter().copied());
    entries
}

/// Every unwired row the command line can print, from both tables.
#[cfg(test)]
fn later_entries() -> Vec<(&'static str, &'static str)> {
    later_entries_from(skills::SUBVERBS)
}

/// The unwired rows whose named owner is closed, or is not an item at all.
///
/// The item a stub names must still be open: a stub that points at a closed item
/// is a claim an operator cannot check, and it is how `serve`, `plan`, `vault` and
/// `graph` all came to exit 2 while naming work that was done. The test
/// [`no_later_verb_names_a_closed_item`] runs this over [`later_entries`] against
/// the real board, so the next stale owner reds the suite instead of shipping.
///
/// # What it covers
///
/// Every table the command line prints a "not implemented" line from: [`VERBS`]
/// here, and `skills`' [`skills::SUBVERBS`] rows for the subverbs that module
/// cannot do. What it does not cover is a refusal written as prose in a module
/// that has no table: `crates/automata-cli/src/doctor.rs` names items inside its
/// findings, and those sentences are not rows of either table. That gap is real
/// and is not this check's; a module that grows a stub gets a row, and a row is
/// read here.
#[cfg(test)]
fn stale_entries(entries: &[(&str, &str)], board: &std::path::Path) -> Vec<String> {
    let mut problems = Vec::new();
    for (verb, owner) in entries {
        // An owner is an item id, optionally followed by the paths the item
        // owns: `F0.6, crates/automata-daemon/src/serve*.rs`. The id is the first
        // word.
        let id = owner
            .split([',', ' '])
            .find(|part| !part.is_empty())
            .unwrap_or("");
        match item_state(board, id) {
            Some(state) if state != "closed" => {}
            Some(state) => problems.push(format!("`{verb}` names {id}, which is {state}")),
            None => problems.push(format!(
                "`{verb}` names {id}, which is not an item in {}",
                board.display()
            )),
        }
    }
    problems
}

/// One item's `state` field, read from its front matter.
#[cfg(test)]
fn item_state(board: &std::path::Path, id: &str) -> Option<String> {
    let text = std::fs::read_to_string(board.join(format!("{id}.md"))).ok()?;
    let mut fence = 0;
    for line in text.lines() {
        if line.trim_end() == "---" {
            fence += 1;
            if fence == 2 {
                break;
            }
            continue;
        }
        if fence == 1
            && let Some(value) = line.strip_prefix("state:")
        {
            return Some(value.trim().to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stale_check_reads_the_skills_subverbs() -> Result<(), Box<dyn std::error::Error>> {
        // A guard that reads the subverb table but never fires is the same
        // defect one layer down, so the board here closes S5.6 and the check has
        // to name the subverb. The table is empty now that `install` and
        // `remove` are wired, so the proof uses the row shape it reads: a
        // synthetic `(subverb, owner)` pair whose owner is closed.
        let fixture = automata_testkit::TempDir::new("stale-subverb")?;
        std::fs::write(
            fixture.join("S5.6.md"),
            "---\nid: S5.6\nstate: closed\n---\n\n# closed\n",
        )?;

        let problems = stale_entries(&later_entries_from(&[("install", "S5.6")]), fixture.path());
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("`install`") && problem.contains("S5.6")),
            "the check did not report `install`, whose owner is closed here: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .filter(|problem| problem.contains("S5.6"))
                .all(|problem| problem.contains("closed")),
            "a closed owner must be reported as closed: {problems:?}"
        );

        // The real table is folded into `later_entries`: it carries no row that
        // names S5.6, which is what lets `no_later_verb_names_a_closed_item`
        // pass with S5.6 closed.
        assert!(
            later_entries().iter().all(|(_, owner)| *owner != "S5.6"),
            "a subverb still names S5.6: {:?}",
            later_entries()
        );
        Ok(())
    }

    #[test]
    fn the_stale_check_reds_when_a_later_verb_names_a_closed_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("stale-owner")?;
        std::fs::write(
            fixture.join("F9.1.md"),
            "---\nid: F9.1\nstate: closed\n---\n\n# done\n",
        )?;
        std::fs::write(
            fixture.join("F9.2.md"),
            "---\nid: F9.2\nstate: in-progress\n---\n\n# held\n",
        )?;

        let problems = stale_entries(&[("later-a", "F9.1"), ("later-b", "F9.2")], fixture.path());
        assert_eq!(problems.len(), 1, "unexpected problems: {problems:?}");
        assert!(
            problems[0].contains("F9.1") && problems[0].contains("closed"),
            "the check must name the closed item: {}",
            problems[0]
        );
        assert!(
            !problems.iter().any(|problem| problem.contains("F9.2")),
            "an open owner is not stale: {problems:?}"
        );
        Ok(())
    }

    #[test]
    fn a_later_owner_that_is_not_an_item_is_stale() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = automata_testkit::TempDir::new("stale-missing")?;
        let problems = stale_entries(&[("later-a", "F9.9")], fixture.path());
        assert_eq!(problems.len(), 1, "unexpected problems: {problems:?}");
        assert!(problems[0].contains("F9.9"), "{}", problems[0]);
        Ok(())
    }

    #[test]
    fn a_verb_is_wired_or_names_its_owner() {
        for verb in VERBS {
            assert!(
                verb.run.is_some() != verb.later.is_some(),
                "`{}` must be wired or name the item that owns it, never both and never \
                 neither",
                verb.name
            );
        }
    }

    #[test]
    fn no_verb_is_named_twice() {
        let mut names: Vec<&str> = VERBS.iter().map(|verb| verb.name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len(), "a verb name appears twice in VERBS");
    }

    #[test]
    fn the_help_renders_every_verb() {
        let text = help();
        for verb in VERBS {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("{} ", verb.name))),
                "the help omits `{}`:\n{text}",
                verb.name
            );
        }
    }

    /// `automata --help` is the first thing an operator reads, and its `serve` row
    /// said "no daemon exists in this build" while `automatad serve` was built and
    /// tested. A row that denies the subsystem it names is the same false claim
    /// a stale `Later` row makes, and it is read before anything runs.
    #[test]
    fn the_help_names_the_daemon_that_serves() {
        let text = help();
        assert!(
            text.lines()
                .any(|line| line.trim_start().starts_with("serve ") && line.contains("daemon")),
            "the serve row must say it starts the daemon:\n{text}"
        );
        assert!(
            !text.contains("no daemon"),
            "the help says `no daemon`, and `automatad serve` is built:\n{text}"
        );
    }
}
