//! The `automata` command: a thin binary over the `automata-cli` library.
//!
//! Every verb lives in the library, so the daemon reaches the same function a
//! terminal does. This file parses nothing and decides nothing; it calls
//! [`automata_cli::run`] and exits with its code.

use std::process::ExitCode;

fn main() -> ExitCode {
    automata_cli::run()
}
