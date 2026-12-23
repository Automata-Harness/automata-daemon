//! `automata serve`: hand the terminal to the workspace daemon.
//!
//! # Which binary owns the socket
//!
//! `automatad` does. It binds `<state_dir>/run/automata.sock`, creates the `0700` run
//! directory, sets the socket to `0600` and speaks the client protocol; the
//! rules are `automata-daemon`'s `serve` module and `docs/protocol.md`. This verb
//! owns nothing: it resolves the daemon program the same way the terminal
//! client does ([`automata_client::launch::daemon_program`], which honours
//! `AUTOMATA_DAEMON`) and **execs** it with the arguments this verb was given.
//!
//! Exec, not spawn, and for three reasons:
//!
//! - there is one process, so there is one exit code, one signal disposition
//!   and one place a `Ctrl-C` lands. A wrapper that waited on a child would
//!   turn the daemon's `SIGTERM` into a shell question;
//! - `automata serve` must not become a second daemon implementation. The socket's
//!   path, its mode, the trust gate and the backend are `automata-daemon`'s, and a
//!   copy of them here would be a copy that drifts;
//! - the census forbids `automata-cli` a `automata-daemon` dependency, and a forwarder
//!   needs none: the daemon is a program, not a library, and this is the same
//!   argv contract `automata_client::launch::command` builds for the TUI.
//!
//! A daemon started by hand keeps the terminal's session, which is why this
//! verb does not set `AUTOMATA_DAEMON_DETACH`: `Ctrl-C` is how the person who started
//! it stops it. The marker is the client's, not the operator's.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use crate::output;

/// The usage text.
pub const USAGE: &str = "\
usage: automata serve [options]

Start the workspace daemon. `automatad serve` owns the socket and the protocol; this
verb execs that binary with the same arguments, so the process you started is
the daemon.

options:
  --root <dir>       the workspace root (default: the current directory)
  --socket <path>    the socket file (default: <workspace.state_dir>/run/automata.sock)
  --web-port <port>  loopback HTTP port for the hosted web UI
  --trust-record <path>  read the trust record from this path
  --protocol <name>  the transport: `jsonrpc` is the one this build speaks
  -h, --help         this text
";

/// The one protocol this build speaks, which `--protocol` may name.
///
/// `SPEC.md` section 9 documents `automata serve --protocol jsonrpc --socket <path>`
/// as the entry point another harness drives, so the option is part of the
/// surface whether or not the daemon has one of its own. There is exactly one
/// protocol in this tree, so this is a check and not a switch: a second value is
/// a usage error, never a silent fallback to this one.
pub const PROTOCOL: &str = "jsonrpc";

/// What the command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Start the daemon.
    Serve {
        /// The workspace root, when the operator named one.
        root: Option<PathBuf>,
        /// The socket file, when the operator named one.
        socket: Option<PathBuf>,
        /// The loopback HTTP port for the hosted web UI, when named.
        web_port: Option<u16>,
        /// Trust record path forwarded to the daemon, when named.
        trust_record: Option<PathBuf>,
    },
    /// Print the usage text.
    Help,
}

/// `automata serve`, as the table calls it.
pub fn main(args: &[String]) -> ExitCode {
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(message) => {
            output::err(&format!("automata serve: {message}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    run(&invocation)
}

/// Parse the words after the verb.
///
/// `--protocol jsonrpc` is accepted because `SPEC.md` section 9 documents
/// `automata serve --protocol jsonrpc --socket <path>` as the only entry point for a
/// harness that drives this one. The value is checked against [`PROTOCOL`] and
/// dropped: [`daemon_argv`] forwards only the options the daemon has.
///
/// # Errors
///
/// A message naming the option that is wrong, which the caller prints with the
/// usage text.
pub fn parse(args: &[String]) -> Result<Invocation, String> {
    let mut root: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut web_port: Option<u16> = None;
    let mut trust_record: Option<PathBuf> = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "--root" => {
                let value = words
                    .next()
                    .ok_or_else(|| "`--root` needs a directory after it".to_owned())?;
                root = Some(PathBuf::from(value));
            }
            "--socket" => {
                let value = words
                    .next()
                    .ok_or_else(|| "`--socket` needs a path after it".to_owned())?;
                socket = Some(PathBuf::from(value));
            }
            "--web-port" => {
                let value = words
                    .next()
                    .ok_or_else(|| "`--web-port` needs a port after it".to_owned())?;
                web_port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("`{value}` is not a port"))?,
                );
            }
            "--trust-record" => {
                let value = words
                    .next()
                    .ok_or_else(|| "`--trust-record` needs a path after it".to_owned())?;
                trust_record = Some(PathBuf::from(value));
            }
            "--protocol" => {
                let value = words
                    .next()
                    .ok_or_else(|| "`--protocol` needs a name after it".to_owned())?;
                if value != PROTOCOL {
                    return Err(format!(
                        "unknown protocol `{value}`; this build speaks `{PROTOCOL}`"
                    ));
                }
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    Ok(Invocation::Serve {
        root,
        socket,
        web_port,
        trust_record,
    })
}

/// The daemon's argv, which is this verb's arguments in the daemon's spelling.
///
/// `automatad serve [--root <dir>] [--socket <path>]`: the two verbs take the same
/// two options, so the forward is a translation of nothing. `--protocol` is the
/// one exception: `automatad serve` has no such option, and the daemon speaks exactly
/// one protocol, so [`parse`] checks the value and none of it reaches the
/// daemon.
pub fn daemon_argv(invocation: &Invocation) -> Vec<String> {
    let mut argv = vec!["serve".to_owned()];
    if let Invocation::Serve {
        root,
        socket,
        web_port,
        trust_record,
    } = invocation
    {
        if let Some(root) = root {
            argv.push("--root".to_owned());
            argv.push(root.display().to_string());
        }
        if let Some(socket) = socket {
            argv.push("--socket".to_owned());
            argv.push(socket.display().to_string());
        }
        if let Some(port) = web_port {
            argv.push("--web-port".to_owned());
            argv.push(port.to_string());
        }
        if let Some(record) = trust_record {
            argv.push("--trust-record".to_owned());
            argv.push(record.display().to_string());
        }
    }
    argv
}

/// Run the invocation: print the usage, or become the daemon.
fn run(invocation: &Invocation) -> ExitCode {
    if matches!(invocation, Invocation::Help) {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    let program = match automata_client::daemon_program() {
        Ok(program) => program,
        Err(error) => {
            output::err(&format!(
                "automata serve: cannot find the daemon: {error}\n"
            ));
            return ExitCode::from(2);
        }
    };
    exec(&program, &daemon_argv(invocation))
}

/// Replace this process with the daemon, and answer only when that fails.
fn exec(program: &std::path::Path, argv: &[String]) -> ExitCode {
    use std::os::unix::process::CommandExt as _;

    let error = Command::new(program).args(argv).exec();
    // `exec` returns only on failure: there is no child to wait for.
    output::err(&format!(
        "automata serve: cannot start {}: {error}\n  build it with `cargo build -p automata-daemon`, \
         or name another with AUTOMATA_DAEMON\n",
        program.display()
    ));
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn help_is_an_invocation_of_its_own() -> Result<(), String> {
        assert_eq!(parse(&words(&["--help"]))?, Invocation::Help);
        assert_eq!(parse(&words(&["-h"]))?, Invocation::Help);
        Ok(())
    }

    /// The usage is read before anything runs, and it must describe the verb
    /// that exists: `automatad` builds `automatad serve`, and this verb execs it. It said
    /// "no daemon exists in this build" for weeks after the daemon was built
    /// and tested, which sent a reader to a stub that was not there.
    #[test]
    fn the_usage_names_the_daemon_and_does_not_deny_it() {
        assert!(
            USAGE.contains("automatad serve"),
            "the usage must name the daemon's own verb: {USAGE}"
        );
        assert!(
            USAGE.contains("exec"),
            "the usage must say this verb execs the daemon, which is what it \
             does: {USAGE}"
        );
        for stale in ["no daemon", "not implemented", "stub"] {
            assert!(
                !USAGE.contains(stale),
                "the usage must not say `{stale}`: `automatad serve` is the binary \
                 that serves: {USAGE}"
            );
        }
    }

    #[test]
    fn the_root_and_the_socket_are_forwarded_in_the_daemons_spelling() -> Result<(), String> {
        let invocation = parse(&words(&[
            "--root",
            "/tmp/ws",
            "--socket",
            "/tmp/ws/automata.sock",
        ]))?;
        assert_eq!(
            daemon_argv(&invocation),
            words(&[
                "serve",
                "--root",
                "/tmp/ws",
                "--socket",
                "/tmp/ws/automata.sock"
            ])
        );

        let socket_only = parse(&words(&["--socket", "/run/automata.sock"]))?;
        assert_eq!(
            daemon_argv(&socket_only),
            words(&["serve", "--socket", "/run/automata.sock"])
        );

        let bare = parse(&[])?;
        assert_eq!(daemon_argv(&bare), words(&["serve"]));
        Ok(())
    }

    #[test]
    fn an_option_without_its_value_is_refused() {
        let error = parse(&words(&["--socket"])).err();
        assert!(
            error
                .as_ref()
                .is_some_and(|message| message.contains("--socket")),
            "a bare --socket must name the option: {error:?}"
        );
    }

    #[test]
    fn an_unknown_option_is_refused_by_name() {
        let error = parse(&words(&["--verbose"])).err();
        assert!(
            error
                .as_ref()
                .is_some_and(|message| message.contains("--verbose")),
            "an unknown option must be named: {error:?}"
        );
    }

    /// `SPEC.md` section 9: `automata serve --protocol jsonrpc --socket <path>` is
    /// the entry point. The value is checked here and not forwarded, because
    /// `automatad serve` has no `--protocol`.
    #[test]
    fn the_entry_point_spec_documents_is_accepted() -> Result<(), String> {
        let invocation = parse(&words(&[
            "--protocol",
            "jsonrpc",
            "--socket",
            "/run/automata.sock",
        ]))?;
        assert_eq!(
            daemon_argv(&invocation),
            words(&["serve", "--socket", "/run/automata.sock"]),
            "the daemon has no --protocol option, so the value stops here"
        );
        Ok(())
    }

    #[test]
    fn a_protocol_this_build_does_not_speak_is_refused_by_name() {
        let error = parse(&words(&["--protocol", "http"])).err();
        assert!(
            error
                .as_ref()
                .is_some_and(|message| message.contains("http") && message.contains(PROTOCOL)),
            "the refusal must name the value and the one this build speaks: {error:?}"
        );

        let missing = parse(&words(&["--protocol"])).err();
        assert!(
            missing
                .as_ref()
                .is_some_and(|message| message.contains("--protocol")),
            "a bare --protocol must name the option: {missing:?}"
        );
    }
}
