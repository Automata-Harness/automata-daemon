// SPDX-License-Identifier: MIT OR Apache-2.0
//! `automata service`: shared background daemon lifecycle, OpenCode-style.
//!
//! status/start/stop/restart manage one detached `automatad serve` process per
//! workspace socket. The pid file lives beside the socket so every operator and
//! the TUI supervisor converge on the same process.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::output;

/// The usage text.
pub const USAGE: &str = "\
usage: automata service <status|start|stop|restart> [options]

Manage the workspace background daemon. A healthy daemon is left alone; start
spawns a detached `automatad serve` and waits for its socket.

options:
  --root <dir>      workspace root (default: current directory)
  --socket <path>   socket override
  -h, --help        this text
";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Command {
    Help,
    Status,
    Start,
    Stop,
    Restart,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Invocation {
    command: Command,
    root: PathBuf,
    socket: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Invocation, String> {
    let mut words = args.iter();
    let first = words.next().ok_or_else(|| String::from("name a command"))?;
    let command = match first.as_str() {
        "-h" | "--help" => Command::Help,
        "status" => Command::Status,
        "start" => Command::Start,
        "stop" => Command::Stop,
        "restart" => Command::Restart,
        other => return Err(format!("unknown command `{other}`")),
    };
    let mut root = None;
    let mut socket = None;
    while let Some(word) = words.next() {
        match word.as_str() {
            "-h" | "--help" => {
                return Ok(Invocation {
                    command: Command::Help,
                    root: PathBuf::from("."),
                    socket: None,
                });
            }
            "--root" => {
                let value = words
                    .next()
                    .ok_or_else(|| String::from("`--root` needs a directory"))?;
                root = Some(PathBuf::from(value));
            }
            "--socket" => {
                let value = words
                    .next()
                    .ok_or_else(|| String::from("`--socket` needs a path"))?;
                socket = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    let root =
        root.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    Ok(Invocation {
        command,
        root,
        socket,
    })
}

fn socket_path(invocation: &Invocation) -> Result<PathBuf, String> {
    if let Some(socket) = &invocation.socket {
        return Ok(socket.clone());
    }
    automata_config::socket::workspace_socket(&invocation.root, None)
        .map_err(|error| error.to_string())
}

fn pid_path(socket: &Path) -> PathBuf {
    socket.with_file_name("daemon.pid")
}

fn read_pid(socket: &Path) -> Option<u32> {
    fs::read_to_string(pid_path(socket))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

fn alive(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(|pid| kill(Pid::from_raw(pid), None).is_ok())
}

fn running(socket: &Path) -> Option<u32> {
    let pid = read_pid(socket)?;
    alive(pid).then_some(pid)
}

fn status(socket: &Path) -> ExitCode {
    running(socket).map_or_else(
        || {
            output::out(&format!("stopped socket {}\n", socket.display()));
            ExitCode::from(1)
        },
        |pid| {
            output::out(&format!("running pid {pid} socket {}\n", socket.display()));
            ExitCode::SUCCESS
        },
    )
}

fn start(invocation: &Invocation, socket: &Path) -> ExitCode {
    if let Some(pid) = running(socket) {
        output::out(&format!(
            "already running pid {pid} socket {}\n",
            socket.display()
        ));
        return ExitCode::SUCCESS;
    }
    let program = match automata_client::daemon_program() {
        Ok(program) => program,
        Err(error) => {
            output::err(&format!(
                "automata service: cannot find the daemon: {error}\n"
            ));
            return ExitCode::from(2);
        }
    };
    let log = automata_config::socket::log_path(socket);
    if let Err(error) = std::env::set_current_dir(&invocation.root) {
        output::err(&format!(
            "automata service: cannot enter {}: {error}\n",
            invocation.root.display()
        ));
        return ExitCode::from(2);
    }
    let child = match automata_client::launch::spawn(&program, socket, &log) {
        Ok(child) => child,
        Err(error) => {
            output::err(&format!("automata service: cannot start daemon: {error}\n"));
            return ExitCode::from(2);
        }
    };
    let pid = child.id();
    if let Some(parent) = pid_path(socket).parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(error) = fs::write(pid_path(socket), format!("{pid}\n")) {
        output::err(&format!(
            "automata service: cannot write pid file: {error}\n"
        ));
        return ExitCode::from(2);
    }
    // The child is intentionally not waited on: it is the shared detached daemon.
    drop(child);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            output::out(&format!("started pid {pid} socket {}\n", socket.display()));
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    output::err(&format!(
        "automata service: daemon did not open {} within 10s; log {}\n",
        socket.display(),
        log.display()
    ));
    ExitCode::from(2)
}

fn stop(socket: &Path) -> ExitCode {
    let Some(pid) = read_pid(socket) else {
        output::out("not running\n");
        return ExitCode::SUCCESS;
    };
    if !alive(pid) {
        let _ = fs::remove_file(pid_path(socket));
        output::out("not running\n");
        return ExitCode::SUCCESS;
    }
    let Ok(raw) = i32::try_from(pid) else {
        output::err("automata service: invalid pid\n");
        return ExitCode::from(2);
    };
    if let Err(error) = kill(Pid::from_raw(raw), Signal::SIGTERM) {
        output::err(&format!(
            "automata service: cannot stop pid {pid}: {error}\n"
        ));
        return ExitCode::from(2);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !alive(pid) {
            let _ = fs::remove_file(pid_path(socket));
            output::out(&format!("stopped pid {pid}\n"));
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = fs::remove_file(pid_path(socket));
    output::out(&format!("sent stop to pid {pid}\n"));
    ExitCode::SUCCESS
}

/// CLI entry for automata service.
pub fn main(args: &[String]) -> ExitCode {
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            output::err(&format!("automata service: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    if invocation.command == Command::Help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    let socket = match socket_path(&invocation) {
        Ok(socket) => socket,
        Err(error) => {
            output::err(&format!("automata service: {error}\n"));
            return ExitCode::from(2);
        }
    };
    match invocation.command {
        Command::Status => status(&socket),
        Command::Start => start(&invocation, &socket),
        Command::Stop => stop(&socket),
        Command::Restart => {
            let code = stop(&socket);
            if code != ExitCode::SUCCESS {
                return code;
            }
            start(&invocation, &socket)
        }
        Command::Help => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, parse};

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn parses_the_four_lifecycle_commands() -> Result<(), String> {
        for (word, expected) in [
            ("status", Command::Status),
            ("start", Command::Start),
            ("stop", Command::Stop),
            ("restart", Command::Restart),
        ] {
            assert_eq!(parse(&words(&[word]))?.command, expected);
        }
        Ok(())
    }

    #[test]
    fn unknown_command_is_refused() {
        assert!(parse(&words(&["reload"])).is_err());
    }
}
