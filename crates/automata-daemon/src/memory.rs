// SPDX-License-Identifier: MIT OR Apache-2.0
//! Optional resident-memory diagnostic for long daemon runs.
//!
//! Enabled with `AUTOMATA_MEMORY_LOG=1` (any truthy value except `0`/`false`).
//! Logs `automatad: rss_kb=<n>` from `/proc/self/status` at startup and then
//! every `AUTOMATA_MEMORY_LOG_INTERVAL_SECS` seconds (default 30). When the
//! variable is absent no thread is spawned and no memory is read.

use std::thread;
use std::time::Duration;

const DEFAULT_INTERVAL_SECS: u64 = 30;

/// Parse the `VmRSS` line of a `/proc/self/status` document in KiB.
fn parse_rss_kb(status: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        line.strip_prefix("VmRSS:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}

/// Resident set size of the current process in KiB, when the platform exposes
/// `/proc/self/status`.
fn current_rss_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_rss_kb(&status))
}

fn enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Start the diagnostic logger when `AUTOMATA_MEMORY_LOG` asks for it.
pub fn spawn_logger() {
    let Some(value) = std::env::var_os("AUTOMATA_MEMORY_LOG") else {
        return;
    };
    if !enabled(&value.to_string_lossy()) {
        return;
    }
    let interval = std::env::var("AUTOMATA_MEMORY_LOG_INTERVAL_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_INTERVAL_SECS);
    let _ = thread::Builder::new()
        .name(String::from("automata-memory-log"))
        .spawn(move || {
            loop {
                match current_rss_kb() {
                    Some(rss_kb) => eprintln!("automatad: rss_kb={rss_kb}"),
                    None => eprintln!("automatad: rss_kb=unavailable"),
                }
                thread::sleep(Duration::from_secs(interval));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{enabled, parse_rss_kb};

    #[test]
    fn parses_vm_rss_from_proc_status() {
        let status = "Name:\tautomatad\nVmSize:\t100 kB\nVmRSS:\t  41328 kB\nThreads:\t23\n";
        assert_eq!(parse_rss_kb(status), Some(41328));
        assert_eq!(parse_rss_kb("Name:\tautomatad\n"), None);
    }

    #[test]
    fn memory_log_flag_accepts_truthy_values_only() {
        assert!(enabled("1"));
        assert!(enabled("true"));
        assert!(!enabled(""));
        assert!(!enabled("0"));
        assert!(!enabled("false"));
        assert!(!enabled("off"));
    }
}
