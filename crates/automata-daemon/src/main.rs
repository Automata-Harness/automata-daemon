//! The workspace daemon: one writer, one event log.
//!
//! A thin dispatcher. Every verb is one module; this file parses the top-level
//! command and hands off, so that a verb can grow without this file growing
//! with it. `serve` is the daemon's whole job today: it binds the workspace
//! socket and speaks the client protocol.
// Recovered daemon modules carry pre-existing pedantic/nursery findings;
// keep the strict gate on the rest of the crate.
#![allow(
    clippy::collapsible_str_replace,
    dead_code,
    clippy::map_entry,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::needless_borrows_for_generic_args,
    clippy::redundant_clone,
    clippy::significant_drop_tightening,
    clippy::single_match_else,
    clippy::too_many_lines
)]

mod addons;
mod apps;
mod ask;
mod attachments;
mod credentials;
mod dossier;
mod event_log;
mod finish;
mod generation;
mod graph;
mod groups;
mod key_presence;
mod memory;
mod permissions;
mod plan;
mod prompt_queue;
mod reach;
mod remote;
mod replay;
mod rewind;
mod serve;
mod skills;
mod turn;
mod vault;
mod workflow;
mod workflow_host;
mod workspaces;

#[cfg(test)]
mod test_support;

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("serve") => match serve::parse(args) {
            Ok(invocation) => serve::run(&invocation),
            Err(error) => {
                eprintln!("automatad serve: {error}\n\n{}", serve::USAGE);
                ExitCode::FAILURE
            }
        },
        Some("finish") => {
            let args: Vec<String> = args.collect();
            finish::main(&args)
        }
        Some("-h" | "--help") | None => {
            println!(
                "usage: automatad <verb> [options]\n\nverbs:\n  serve    serve the client protocol on the workspace socket\n  finish   derive a report's observations and write the proposed diff"
            );
            ExitCode::SUCCESS
        }
        Some(verb) => {
            eprintln!("automatad: unknown verb `{verb}`");
            ExitCode::FAILURE
        }
    }
}
