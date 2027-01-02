//! The workspace daemon: one writer, one event log.
//!
//! A thin dispatcher. Every verb is one module; this file parses the top-level
//! command and hands off, so that a verb can grow without this file growing
//! with it. `serve` is the daemon's whole job today: it binds the workspace
//! socket and speaks the client protocol.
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

/// Run the default daemon CLI with process arguments.
pub fn run() -> ExitCode {
    run_with_args(std::env::args().skip(1))
}

/// Run the default daemon CLI with explicit arguments (without argv\[0\]).
pub fn run_with_args<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let _ = replen_base::replen_sandbox::launcher::ensure_checkout_launcher();
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("serve") => match serve::parse(args) {
            Ok(invocation) => serve::run(&invocation),
            Err(error) => {
                eprintln!("replend serve: {error}\n\n{}", serve::USAGE);
                ExitCode::FAILURE
            }
        },
        Some("finish") => {
            let args: Vec<String> = args.collect();
            finish::main(&args)
        }
        Some("-h" | "--help") | None => {
            println!(
                "usage: replend <verb> [options]\n\nverbs:\n  serve    serve the client protocol on the workspace socket\n  finish   derive a report's observations and write the proposed diff"
            );
            ExitCode::SUCCESS
        }
        Some(verb) => {
            eprintln!("replend: unknown verb `{verb}`");
            ExitCode::FAILURE
        }
    }
}
