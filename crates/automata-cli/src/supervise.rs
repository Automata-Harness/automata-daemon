// SPDX-License-Identifier: MIT OR Apache-2.0
//! Supervisor for the workspace daemon with restart backoff and health state.
//!
//! The supervisor starts the daemon as a child process, records a bounded
//! health JSON document under the workspace state run directory, restarts
//! unexpected exits with exponential backoff, and stops in an explicit
//! `crash_loop` state after the configured restart budget is exhausted. Clean
//! exits stop without restart; a deterministic exit code 2 refusal is not
//! restarted. Stale sockets are removed by the daemon's own bind path on the
//! next start, so a supervised restart recovers them without unlinking a live
//! socket.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::output;

/// Health report schema version.
pub const HEALTH_SCHEMA_VERSION: u32 = 1;
/// Default health file path relative to the workspace root.
pub const DEFAULT_HEALTH_RELATIVE: &str = ".automata/state/run/supervisor-health.json";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Usage for automata supervise.
pub const USAGE: &str = "\
usage: automata supervise [options] [-- daemon options]

Supervise the workspace daemon with exponential restart backoff and a health
file. Clean exits stop; exit code 2 refusals are not restarted; repeated
failures stop with state crash_loop.

options:
  --root <dir>          workspace root (default: current directory)
  --health-file <path>  health JSON path (default: <root>/.automata/state/run/supervisor-health.json)
  --max-restarts <n>    restarts allowed after the first failure (default: 5)
  --base-delay-ms <ms>  first restart delay (default: 250)
  --max-delay-ms <ms>   restart delay ceiling (default: 30000)
  --socket <path>       forwarded to automatad serve
  --web-port <port>     forwarded to automatad serve
  --trust-record <path> forwarded to automatad serve
  --json                emit one JSON health report
  -h, --help            this text
";

/// Restart backoff policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Restarts allowed after the first failure.
    pub max_restarts: u32,
    /// First restart delay.
    pub base_delay_ms: u64,
    /// Delay ceiling.
    pub max_delay_ms: u64,
    /// Runtime after which a child is considered healthy and consecutive
    /// failures reset.
    pub reset_after_ms: u64,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            base_delay_ms: 250,
            max_delay_ms: 30_000,
            reset_after_ms: 60_000,
        }
    }
}

impl RestartPolicy {
    /// Delay before the next restart after `restart_index` (0-based).
    #[must_use]
    pub fn delay_ms(&self, restart_index: u32) -> u64 {
        let shift = restart_index.min(31);
        let base = self.base_delay_ms.max(1);
        let multiplied = base.saturating_mul(1u64 << shift);
        multiplied.min(self.max_delay_ms.max(base))
    }
}

/// Durable supervisor health state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthRecord {
    /// Schema version.
    pub schema_version: u32,
    /// running, restarting, stopped, refused or `crash_loop`.
    pub state: String,
    /// Current child pid while running.
    pub pid: Option<u32>,
    /// Restarts attempted in the current failure streak.
    pub restarts: u32,
    /// Total child failures observed by this supervisor.
    pub total_failures: u32,
    /// Last exit description.
    pub last_exit: Option<String>,
    /// Next backoff delay when state is restarting.
    pub next_backoff_ms: Option<u64>,
    /// Last update timestamp in nanoseconds.
    pub updated_ns: u64,
}

impl HealthRecord {
    fn new(state: &str) -> Self {
        Self {
            schema_version: HEALTH_SCHEMA_VERSION,
            state: state.to_owned(),
            pid: None,
            restarts: 0,
            total_failures: 0,
            last_exit: None,
            next_backoff_ms: None,
            updated_ns: now_ns(),
        }
    }
}

/// Outcome of one supervised run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorOutcome {
    /// Final health record.
    pub health: HealthRecord,
    /// Process exit code returned to the caller (0 clean, 1 crash/failure, 2 refusal).
    pub exit_code: u8,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        })
}

fn write_health(path: &Path, record: &HealthRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| format!("cannot encode health record: {error}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("health.json");
    let temp = parent.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), String> {
        let mut file = fs::File::create(&temp)
            .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
        file.write_all(&bytes)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", temp.display()))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&temp, path)
            .map_err(|error| format!("cannot move health record into {}: {error}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn describe_exit(status: ExitStatus) -> (bool, Option<i32>, String) {
    match status.code() {
        Some(0) => (true, Some(0), String::from("exit 0")),
        Some(2) => (false, Some(2), String::from("exit 2 refusal")),
        Some(code) => (false, Some(code), format!("exit {code}")),
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(signal) = status.signal() {
                    return (false, None, format!("signal {signal}"));
                }
            }
            (false, None, String::from("terminated"))
        }
    }
}

/// Supervise a spawned child factory with policy, health writes and backoff.
///
/// spawn creates one daemon child; sleep waits for a backoff delay (tests pass
/// a collector so the suite stays fast).
///
/// # Errors
///
/// Returns an error when the child cannot be spawned or the health record
/// cannot be written.
pub fn supervise_with<F, S>(
    mut spawn: F,
    policy: RestartPolicy,
    health_path: &Path,
    mut sleep: S,
) -> Result<SupervisorOutcome, String>
where
    F: FnMut() -> Result<Child, String>,
    S: FnMut(u64),
{
    let mut health = HealthRecord::new("running");
    let mut restarts = 0u32;
    loop {
        let mut child = spawn()?;
        health.pid = Some(child.id());
        health.state = String::from("running");
        health.next_backoff_ms = None;
        health.updated_ns = now_ns();
        write_health(health_path, &health)?;
        let started = Instant::now();
        let status = child
            .wait()
            .map_err(|error| format!("cannot wait for daemon child: {error}"))?;
        let ran_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if ran_ms >= policy.reset_after_ms {
            restarts = 0;
        }
        let (clean, code, description) = describe_exit(status);
        health.pid = None;
        health.last_exit = Some(description.clone());
        health.updated_ns = now_ns();
        if clean {
            health.state = String::from("stopped");
            health.next_backoff_ms = None;
            write_health(health_path, &health)?;
            return Ok(SupervisorOutcome {
                health,
                exit_code: 0,
            });
        }
        if code == Some(2) {
            health.state = String::from("refused");
            health.next_backoff_ms = None;
            health.total_failures += 1;
            write_health(health_path, &health)?;
            return Ok(SupervisorOutcome {
                health,
                exit_code: 2,
            });
        }
        health.total_failures += 1;
        if restarts >= policy.max_restarts {
            health.state = String::from("crash_loop");
            health.restarts = restarts;
            health.next_backoff_ms = None;
            write_health(health_path, &health)?;
            return Ok(SupervisorOutcome {
                health,
                exit_code: 1,
            });
        }
        let delay = policy.delay_ms(restarts);
        health.state = String::from("restarting");
        health.restarts = restarts;
        health.next_backoff_ms = Some(delay);
        write_health(health_path, &health)?;
        restarts += 1;
        sleep(delay);
        eprintln!(
            "automata supervise: daemon {description}; restarting in {delay} ms (attempt {restarts}/{})",
            policy.max_restarts
        );
    }
}

struct Options {
    root: Option<PathBuf>,
    health_file: Option<PathBuf>,
    policy: RestartPolicy,
    daemon_args: Vec<String>,
    json: bool,
    help: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        root: None,
        health_file: None,
        policy: RestartPolicy::default(),
        daemon_args: Vec::new(),
        json: false,
        help: false,
    };
    let mut index = 0;
    while index < args.len() {
        let word = args[index].as_str();
        match word {
            "-h" | "--help" => options.help = true,
            "--json" => options.json = true,
            "--root" => {
                index += 1;
                let value = args.get(index).ok_or("--root needs a value")?;
                options.root = Some(PathBuf::from(value));
            }
            "--health-file" => {
                index += 1;
                let value = args.get(index).ok_or("--health-file needs a value")?;
                options.health_file = Some(PathBuf::from(value));
            }
            "--max-restarts" => {
                index += 1;
                let value = args.get(index).ok_or("--max-restarts needs a value")?;
                options.policy.max_restarts = value
                    .parse()
                    .map_err(|_| format!("{value} is not a restart count"))?;
            }
            "--base-delay-ms" => {
                index += 1;
                let value = args.get(index).ok_or("--base-delay-ms needs a value")?;
                options.policy.base_delay_ms = value
                    .parse()
                    .map_err(|_| format!("{value} is not a delay in ms"))?;
            }
            "--max-delay-ms" => {
                index += 1;
                let value = args.get(index).ok_or("--max-delay-ms needs a value")?;
                options.policy.max_delay_ms = value
                    .parse()
                    .map_err(|_| format!("{value} is not a delay in ms"))?;
            }
            "--socket" | "--web-port" | "--trust-record" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("{word} needs a value"))?;
                options.daemon_args.push(word.to_owned());
                options.daemon_args.push(value.clone());
            }
            "--" => {
                options
                    .daemon_args
                    .extend(args[index + 1..].iter().cloned());
                break;
            }
            other => return Err(format!("unknown option {other}")),
        }
        index += 1;
    }
    Ok(options)
}

/// CLI entry for automata supervise.
pub fn main(args: &[String]) -> ExitCode {
    let options = match parse(args) {
        Ok(options) => options,
        Err(error) => {
            output::err(&format!("automata supervise: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    if options.help {
        output::out(USAGE);
        return ExitCode::SUCCESS;
    }
    let root = options
        .root
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let health_path = options
        .health_file
        .unwrap_or_else(|| root.join(DEFAULT_HEALTH_RELATIVE));
    let program = match automata_client::daemon_program() {
        Ok(program) => program,
        Err(error) => {
            output::err(&format!(
                "automata supervise: cannot find the daemon: {error}\n"
            ));
            return ExitCode::from(2);
        }
    };
    let mut serve_argv = vec![
        String::from("serve"),
        String::from("--root"),
        root.display().to_string(),
    ];
    serve_argv.extend(options.daemon_args);
    let program_for_spawn = program;
    let argv_for_spawn = serve_argv;
    let outcome = supervise_with(
        move || {
            let mut command = Command::new(&program_for_spawn);
            command
                .args(&argv_for_spawn)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                command.process_group(0);
            }
            let child = command.spawn().map_err(|error| {
                format!("cannot start {}: {error}", program_for_spawn.display())
            })?;
            Ok(child)
        },
        options.policy,
        &health_path,
        |delay_ms| std::thread::sleep(Duration::from_millis(delay_ms)),
    );
    match outcome {
        Ok(outcome) => {
            if options.json {
                match serde_json::to_string(&outcome.health) {
                    Ok(text) => output::out(&format!("{text}\n")),
                    Err(error) => {
                        output::err(&format!("automata supervise: {error}\n"));
                        return ExitCode::from(1);
                    }
                }
            } else {
                output::out(&format!(
                    "supervise: state={} restarts={} total_failures={} health={}\n",
                    outcome.health.state,
                    outcome.health.restarts,
                    outcome.health.total_failures,
                    health_path.display()
                ));
            }
            ExitCode::from(outcome.exit_code)
        }
        Err(error) => {
            output::err(&format!("automata supervise: {error}\n"));
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell_child(script: &str) -> Box<dyn FnMut() -> Result<Child, String>> {
        let script = script.to_owned();
        Box::new(move || {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| error.to_string())
        })
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        let policy = RestartPolicy {
            max_restarts: 5,
            base_delay_ms: 100,
            max_delay_ms: 500,
            reset_after_ms: 60_000,
        };
        assert_eq!(policy.delay_ms(0), 100);
        assert_eq!(policy.delay_ms(1), 200);
        assert_eq!(policy.delay_ms(2), 400);
        assert_eq!(policy.delay_ms(3), 500);
        assert_eq!(policy.delay_ms(64), 500);
    }

    #[test]
    fn kill_signal_restarts_with_backoff_then_reports_crash_loop() {
        let fixture = automata_testkit::TempDir::new("supervise-crash").expect("temp");
        let health_path = fixture.join("health.json");
        let policy = RestartPolicy {
            max_restarts: 2,
            base_delay_ms: 1,
            max_delay_ms: 4,
            reset_after_ms: 60_000,
        };
        let mut factory = shell_child("kill -9 $$");
        let mut delays = Vec::new();
        let outcome = supervise_with(factory.as_mut(), policy, &health_path, |delay| {
            delays.push(delay);
        })
        .expect("supervise");
        assert_eq!(delays, vec![1, 2]);
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.health.state, "crash_loop");
        assert_eq!(outcome.health.restarts, 2);
        assert_eq!(outcome.health.total_failures, 3);
        let stored: HealthRecord =
            serde_json::from_slice(&fs::read(&health_path).expect("health")).expect("parse");
        assert_eq!(stored.state, "crash_loop");
        assert_eq!(stored.pid, None);
        assert!(
            stored
                .last_exit
                .as_deref()
                .is_some_and(|text| text.contains("signal"))
        );
    }

    #[test]
    fn clean_exit_stops_and_refusal_code_two_does_not_restart() {
        let fixture = automata_testkit::TempDir::new("supervise-clean").expect("temp");
        let clean_path = fixture.join("clean.json");
        let policy = RestartPolicy {
            max_restarts: 3,
            base_delay_ms: 1,
            max_delay_ms: 2,
            reset_after_ms: 60_000,
        };
        let mut clean = shell_child("exit 0");
        let outcome = supervise_with(clean.as_mut(), policy, &clean_path, |_| {
            panic!("clean exit must not sleep")
        })
        .expect("supervise");
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.health.state, "stopped");
        let refused_path = fixture.join("refused.json");
        let mut refused = shell_child("exit 2");
        let outcome = supervise_with(refused.as_mut(), policy, &refused_path, |_| {
            panic!("refusal must not sleep")
        })
        .expect("supervise");
        assert_eq!(outcome.exit_code, 2);
        assert_eq!(outcome.health.state, "refused");
        assert_eq!(outcome.health.total_failures, 1);
    }

    #[test]
    fn parse_options_forwards_daemon_flags_and_policy() -> Result<(), String> {
        let parsed = parse(&[
            "--root".into(),
            "/tmp/ws".into(),
            "--max-restarts".into(),
            "2".into(),
            "--socket".into(),
            "/tmp/s.sock".into(),
            "--json".into(),
        ])?;
        assert_eq!(parsed.policy.max_restarts, 2);
        assert!(parsed.json);
        assert_eq!(parsed.daemon_args, vec!["--socket", "/tmp/s.sock"]);
        assert!(parse(&["--bogus".into()]).is_err());
        Ok(())
    }
}
