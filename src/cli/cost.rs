//! `replen cost`: what a session's model calls and settlements cost.
//!
//! The numbers are the projection's, not this verb's: [`replen_base::replen_telemetry::CostReport`]
//! folds the log and this module only decides where the log comes from and how
//! the fold is printed. That split is the point - a renderer that recomputed a
//! total would be a second answer to the same question, and the crate's review
//! would not see it.
//!
//! # Where a session's log comes from
//!
//! Two sources, in this order, and the report says which one it read:
//!
//! 1. `<root>/<marker>/sessions/<id>/events.sqlite` - the live state directory
//!    `replen replay` reads, opened through the same verified read-only path.
//! 2. The **fixture log in this file**, for the one session name `fixture`.
//!
//! The second exists because the first cannot: `sessions/` under the marker is
//! gitignored, so a clean checkout has no log to fold, and an evidence command
//! that prints an empty session proves nothing. The fixture is a document - one
//! canonical JSON row per line, the same bodies `replen-events` writes - rather
//! than a committed `.sqlite` binary, because a binary fixture is unreviewable
//! and a fixture builder that wrote into the state directory would be a
//! producer pretending to be a report.
//!
//! The order is not a fallback on error. Only a log path that is **not there**
//! hands the name to the fixture; a path that is there and cannot be read is
//! reported as unreadable, because the fixture is a document about a different
//! session and printing it would answer a question nobody asked.
//!
//! # What it never prints
//!
//! The fold reads token counts, model names, run identifiers and elapsed time.
//! A prompt body, a tool argument and a tool summary are in the log and are not
//! in the report: [`replen_base::replen_telemetry::CostReport`] has no field that could hold
//! one, and the fixture deliberately contains a prompt so the test that reads
//! the output can prove the absence.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_events::{Actor, Event, Json, Payload, Seq, Timestamp};
use replen_base::replen_store::{Store, StoreError};
use replen_base::replen_telemetry::{CostReport, NOT_RECORDED, export};

use crate::cli::output;
use crate::cli::session::session_component;

/// The usage text.
pub const USAGE: &str = "\
usage: replen cost --session <id> [options]

Report what a session's model calls and budget settlements cost: tokens and
latency per model, weighted tokens per run, the interventions and failures each
run took, and the facts the log does not record. The fold reads no clock, so
the same log always reports the same numbers.

options:
  --session <id>   the session to report (required); `fixture` reads the
                   fixture log built into this command
  --json           print the versioned JSON document instead of the table
  --root <dir>     the workspace root (default: the current directory)
  -h, --help       this text

exit codes:
  0  the report was printed
  2  the command could not run: no such session, or the log is unreadable
";

/// What the command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    session: String,
    root: PathBuf,
    json: bool,
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let invocation = match parse(args) {
        Ok(Some(invocation)) => invocation,
        Ok(None) => {
            output::out(USAGE);
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            output::err(&format!("replen cost: {error}\n\n{USAGE}"));
            return ExitCode::from(2);
        }
    };

    run(&invocation)
}

/// Parse the arguments after `replen cost`.
///
/// `Ok(None)` is `--help`; a missing `--session` is an error rather than a
/// help screen, because a verb that was named without its required option did
/// nothing and must not exit 0.
fn parse<I, S>(args: I) -> Result<Option<Invocation>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let mut session: Option<String> = None;
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut json = false;

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--session" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--session needs an id".to_owned())?;
                session = Some(value.as_ref().to_owned());
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--root needs a directory".to_owned())?;
                root = PathBuf::from(value.as_ref());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }

    let session = session
        .ok_or_else(|| "cost needs --session <id>; a report of nothing costs nothing".to_owned())?;
    check_session_name(&session)?;

    Ok(Some(Invocation {
        session: session_component(&session),
        root,
        json,
    }))
}

/// Refuse a session name that is not a directory name.
///
/// The id becomes a path component, so the check is about paths and not about
/// the identifier vocabulary: `fixture` is a legitimate fixture name even
/// though it is not a `sess_` identifier, and `../x` is never legitimate. This
/// is `replen replay`'s rule, restated here rather than shared, because the two
/// verbs read the same directory and a second, weaker check would be the one
/// that gets used.
fn check_session_name(session: &str) -> Result<(), String> {
    if session.is_empty() {
        return Err("--session needs a non-empty id".to_owned());
    }
    if session == "." || session == ".." {
        return Err(format!("`{session}` is not a session id"));
    }
    let allowed = session
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character));
    if !allowed {
        return Err(format!(
            "`{session}` is not a session id: use letters, digits, `.`, `_` and `-`"
        ));
    }
    Ok(())
}

/// The log file for a session.
fn log_path(root: &Path, session: &str) -> PathBuf {
    root.join(WORKSPACE_MARKER)
        .join("sessions")
        .join(session)
        .join("events.sqlite")
}

/// The workspace state directory a read's private copy lives under.
fn scratch_root(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("sessions")
}

/// Where the rows came from, so the report can say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// `<root>/<marker>/sessions/<id>/events.sqlite`.
    Log,
    /// The fixture log built into this command.
    Fixture,
}

impl Source {
    /// The phrase the report prints.
    const fn phrase(self) -> &'static str {
        match self {
            Self::Log => "the session log",
            Self::Fixture => "the fixture log in replen-cli",
        }
    }
}

/// Read one session's rows, from the log or from the fixture.
///
/// The log is tried first, by name and **without following it**: a dangling
/// symlink at the log's path is a name that exists, and handing it to the
/// verified open is what gets it refused and named. `Path::exists` follows the
/// link and would report `false`, turning a planted link into "no session".
///
/// Only [`std::io::ErrorKind::NotFound`] means "this workspace has no log for
/// that name", and only that falls through to the fixture. Every other failure
/// to look the name up is a real one and is reported as unreadable: a session
/// directory a caller may not read is not a session that does not exist, and a
/// path component that is not a directory is not one either. Folding those into
/// "absent" would answer a question about a log with the built-in fixture,
/// which is a document about a different session.
fn load(invocation: &Invocation) -> Result<(Vec<Event>, Source), String> {
    let path = log_path(&invocation.root, &invocation.session);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return read_log(&path, &invocation.root).map(|events| (events, Source::Log)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot read {}: {error}", path.display()));
        }
    }
    if invocation.session == FIXTURE_SESSION {
        return read_fixture().map(|events| (events, Source::Fixture));
    }
    Err(format!(
        "no session `{}`: {} does not exist, and `{FIXTURE_SESSION}` is the only \
         name this build reads without one",
        invocation.session,
        path.display()
    ))
}

/// Read a session log through the store's verified read-only path.
///
/// The same open `replen replay` uses: a symlink, a non-regular file and a file
/// with more than one name are refused, and the read is made from a private
/// copy so an un-checkpointed WAL is visible without touching the host log.
fn read_log(path: &Path, root: &Path) -> Result<Vec<Event>, String> {
    let store = Store::open_verified_read_only(path, scratch_root(root)).map_err(|error| {
        if let StoreError::Io { error: cause, .. } = &error
            && cause.kind() == std::io::ErrorKind::NotFound
        {
            return format!("no session log at {}", path.display());
        }
        format!("cannot open {}: {error}", path.display())
    })?;
    let events = store
        .read_all()
        .map_err(|error| format!("cannot read {}: {error}", path.display()));
    // A copy that cannot be removed is named on stderr and does not change the
    // report: the read succeeded, and a full state directory is not a reason to
    // call the log unreadable.
    if let Err(error) = store.close() {
        output::err(&format!(
            "replen cost: the read-only copy was left behind: {error}\n"
        ));
    }
    events
}

/// The session name the fixture log answers to.
const FIXTURE_SESSION: &str = "fixture";

/// Parse the fixture document into rows.
///
/// One row per line, each a canonical JSON object: `seq`, `ts` (milliseconds),
/// `actor` (the wire form `replen_base::replen_events::Actor` already has), `kind` and `body`.
/// The body is handed to [`Payload::decode`], so the fixture cannot carry a
/// body the vocabulary would refuse - the fixture is a log, not a second
/// format.
fn read_fixture() -> Result<Vec<Event>, String> {
    let mut events = Vec::new();
    for (line_number, line) in FIXTURE.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let row = Json::parse(line)
            .map_err(|error| format!("fixture line {}: {error}", line_number + 1))?;
        events.push(
            fixture_row(&row)
                .map_err(|error| format!("fixture line {}: {error}", line_number + 1))?,
        );
    }
    Ok(events)
}

/// One fixture row, as an [`Event`].
fn fixture_row(row: &Json) -> Result<Event, String> {
    let seq = row
        .get("seq")
        .and_then(Json::as_u64)
        .ok_or_else(|| String::from("no `seq`"))?;
    let seq = Seq::new(seq).map_err(|error| error.to_string())?;
    let ts = row
        .get("ts")
        .and_then(Json::as_u64)
        .ok_or_else(|| String::from("no `ts`"))?;
    let actor = row
        .get("actor")
        .and_then(Json::as_text)
        .ok_or_else(|| String::from("no `actor`"))?;
    let actor = Actor::parse(actor).map_err(|error| error.to_string())?;
    let kind = row
        .get("kind")
        .and_then(Json::as_text)
        .ok_or_else(|| String::from("no `kind`"))?;
    let body = row.get("body").ok_or_else(|| String::from("no `body`"))?;
    let payload = Payload::decode(kind, &body.to_text()).map_err(|error| error.to_string())?;

    Ok(Event {
        seq,
        ts: Timestamp::from_millis(i64::try_from(ts).unwrap_or(i64::MAX)),
        actor,
        payload,
        correlation: None,
        causation: None,
        idempotency_key: None,
    })
}

/// Report and return the exit code.
fn run(invocation: &Invocation) -> ExitCode {
    let (events, source) = match load(invocation) {
        Ok(loaded) => loaded,
        Err(error) => {
            output::err(&format!("replen cost: {error}\n"));
            return ExitCode::from(2);
        }
    };

    let report = CostReport::project(&events);
    if invocation.json {
        output::out(&export::render(&invocation.session, &report));
    } else {
        output::out(&render(&invocation.session, &events, &report, source));
    }
    ExitCode::SUCCESS
}

/// The table a person reads.
fn render(session: &str, events: &[Event], report: &CostReport, source: Source) -> String {
    let mut out = format!(
        "session {session}: {} events, read from {}\n",
        events.len(),
        source.phrase()
    );

    out.push_str("\nmodels:\n");
    let _ = writeln!(
        out,
        "  {:<28}{:<12}{:>6}{:>9}{:>10}{:>10}{:>11}{:>9}",
        "model", "provider", "calls", "finished", "input", "output", "latency", "cache"
    );
    for spend in report.models() {
        let _ = writeln!(
            out,
            "  {:<28}{:<12}{:>6}{:>9}{:>10}{:>10}{:>11}{:>9}",
            spend.model,
            spend.provider,
            spend.calls,
            spend.finished,
            spend.input,
            spend.output,
            latency(spend.latency),
            spend
                .cache_hit_rate()
                .map_or_else(|| String::from("unknown"), |rate| format!("{rate}%")),
        );
    }
    if report.models().is_empty() {
        out.push_str("  no model call in this log\n");
    }

    out.push_str("\nruns:\n");
    let _ = writeln!(
        out,
        "  {:<34}{:>12}{:>11}{:>10}{:>14}{:>8}{:>9}",
        "run", "settlements", "reserved", "settled", "interventions", "denied", "failures"
    );
    for spend in report.runs() {
        let _ = writeln!(
            out,
            "  {:<34}{:>12}{:>11}{:>10}{:>14}{:>8}{:>9}",
            spend.run,
            spend.settlements,
            spend.reserved,
            spend.settled,
            spend.interventions,
            spend.denied,
            spend.failures
        );
    }
    if report.runs().is_empty() {
        out.push_str("  no settlement in this log\n");
    }
    if report.failures_without_run() > 0 {
        let _ = writeln!(
            out,
            "  {} failure(s) name no run and are not in a row above",
            report.failures_without_run()
        );
    }

    let _ = writeln!(
        out,
        "\ntotals: {} input, {} output, {} settled, {} reserved, {} latency, \
         {} interventions ({} denied), {} failures",
        report.input(),
        report.output(),
        report.settled(),
        report.reserved(),
        latency(report.latency()),
        report.interventions(),
        report.denied(),
        report
            .failures()
            .saturating_add(report.failures_without_run()),
    );

    out.push_str("\nnot recorded by the log:\n");
    for line in NOT_RECORDED {
        let _ = writeln!(out, "  - {line}");
    }
    out
}

/// A measured span, or the word for one the log did not close.
fn latency(elapsed: replen_base::replen_telemetry::Elapsed) -> String {
    elapsed
        .millis()
        .map_or_else(|| String::from("unknown"), |millis| format!("{millis} ms"))
}

/// The fixture log `replen cost --session fixture` folds.
///
/// Two models over two runs, one prompt body, one tool call and two
/// settlements, one of them an overrun; and, because the Work asks for what a
/// run *took* as well as what it cost, one permission asked and two answered -
/// one granted, one refused - and one recorded failure. The prompt body, the
/// permission reason and the failure message are here on purpose: a test reads
/// this command's output and asserts those sentences do not appear in it, so
/// "telemetry carries no content" is checked rather than claimed.
const FIXTURE: &str = r#"
# One session, two runs, two models. Rows are canonical JSON bodies, the same
# spelling `replen-events` writes, so `Payload::decode` reads them unchanged.
{"seq":1,"ts":500,"actor":"user","kind":"session.created","body":{"session":"sess_0000000000000000000000000a","title":"the telemetry item"}}
{"seq":2,"ts":600,"actor":"user","kind":"prompt.submitted","body":{"session":"sess_0000000000000000000000000a","run":"run_0000000000000000000000000a","text":"a prompt body that must never reach a report"}}
{"seq":3,"ts":900,"actor":"system","kind":"budget.reserved","body":{"amount":4096,"run":"run_0000000000000000000000000a","session":"sess_0000000000000000000000000a"}}
{"seq":4,"ts":1000,"actor":"model:deepseek-v4.1-flash","kind":"model_call.started","body":{"model":"deepseek-v4.1-flash","provider":"synthetic","run":"run_0000000000000000000000000a"}}
{"seq":5,"ts":1250,"actor":"model:deepseek-v4.1-flash","kind":"model_call.finished","body":{"input_tokens":1200,"model":"deepseek-v4.1-flash","output_tokens":40,"provider":"synthetic","run":"run_0000000000000000000000000a","stop_reason":"stop"}}
{"seq":6,"ts":1300,"actor":"tool:repl","kind":"tool_call.started","body":{"arguments":"{\"code\":\"1 + 1\"}","run":"run_0000000000000000000000000a","tool":"repl"}}
{"seq":7,"ts":1500,"actor":"tool:repl","kind":"tool_call.finished","body":{"ok":true,"run":"run_0000000000000000000000000a","summary":"2","tool":"repl"}}
{"seq":8,"ts":1520,"actor":"system","kind":"permission.asked","body":{"reason":"a reason a report must never quote","run":"run_0000000000000000000000000a","session":"sess_0000000000000000000000000a","tool":"shell"}}
{"seq":9,"ts":1540,"actor":"user","kind":"permission.answered","body":{"allowed":true,"run":"run_0000000000000000000000000a","session":"sess_0000000000000000000000000a","tool":"shell"}}
{"seq":10,"ts":1600,"actor":"system","kind":"budget.settled","body":{"actual":4500,"reserved":4096,"run":"run_0000000000000000000000000a","session":"sess_0000000000000000000000000a"}}
{"seq":11,"ts":2000,"actor":"model:opus","kind":"model_call.started","body":{"model":"opus","provider":"refuseless","run":"run_0000000000000000000000000b"}}
{"seq":12,"ts":2200,"actor":"model:opus","kind":"model_call.finished","body":{"input_tokens":500,"model":"opus","output_tokens":20,"provider":"refuseless","run":"run_0000000000000000000000000b","stop_reason":"stop"}}
{"seq":13,"ts":2210,"actor":"user","kind":"permission.answered","body":{"allowed":false,"run":"run_0000000000000000000000000b","session":"sess_0000000000000000000000000a","tool":"edit"}}
{"seq":14,"ts":2220,"actor":"system","kind":"error.recorded","body":{"code":"provider.timeout","message":"a failure message a report must never quote","run":"run_0000000000000000000000000b","session":"sess_0000000000000000000000000a"}}
{"seq":15,"ts":2300,"actor":"system","kind":"budget.settled","body":{"actual":800,"reserved":1000,"run":"run_0000000000000000000000000b","session":"sess_0000000000000000000000000a"}}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_name_that_is_not_a_path_component_is_refused() {
        assert!(check_session_name("fixture").is_ok());
        for bad in ["", ".", "..", "../etc", "a/b"] {
            assert!(
                check_session_name(bad).is_err(),
                "`{bad}` must not become a path"
            );
        }
    }

    #[test]
    fn the_verb_needs_a_session_and_refuses_an_unknown_option() -> Result<(), String> {
        assert!(parse(["--session"]).is_err(), "--session needs a value");
        assert!(parse(["--json"]).is_err(), "a session is required");
        assert!(parse(["--session", "fixture", "--nope"]).is_err());

        let invocation =
            parse(["--session", "fixture", "--json"])?.ok_or_else(|| String::from("not --help"))?;
        assert_eq!(invocation.session, "fixture");
        assert!(invocation.json);
        Ok(())
    }

    #[test]
    fn every_fixture_row_decodes_into_the_vocabulary() -> Result<(), String> {
        let events = read_fixture()?;
        assert_eq!(events.len(), 15, "the fixture is fifteen rows");
        for (position, event) in events.iter().enumerate() {
            assert_eq!(
                event.seq.get(),
                u64::try_from(position).unwrap_or(0) + 1,
                "positions are dense and 1-based"
            );
            assert!(event.is_known(), "{} is not a known kind", event.kind());
            assert_eq!(
                Payload::decode(event.kind(), &event.payload.body()),
                Ok(event.payload.clone()),
                "row {} does not round-trip",
                event.seq.get()
            );
        }
        Ok(())
    }

    #[test]
    fn the_fixture_reports_two_models_and_two_runs() -> Result<(), String> {
        let report = CostReport::project(&read_fixture()?);
        assert_eq!(report.models().len(), 2);
        assert_eq!(report.runs().len(), 2);
        assert_eq!(report.input(), 1_700);
        assert_eq!(report.output(), 60);
        assert_eq!(report.settled(), 5_300);
        assert_eq!(report.reserved(), 5_096);
        assert_eq!(
            report.latency(),
            replen_base::replen_telemetry::Elapsed::Known(450)
        );
        Ok(())
    }

    #[test]
    fn the_report_prints_no_prompt_body_and_no_tool_argument() -> Result<(), String> {
        let events = read_fixture()?;
        let report = CostReport::project(&events);
        let text = render("fixture", &events, &report, Source::Fixture);
        for forbidden in [
            "a prompt body that must never reach a report",
            "1 + 1",
            "a reason a report must never quote",
            "a failure message a report must never quote",
        ] {
            assert!(
                !text.contains(forbidden),
                "`{forbidden}` reached the report: {text}"
            );
        }
        assert!(text.contains("deepseek-v4.1-flash"), "{text}");
        Ok(())
    }

    #[test]
    fn the_fixture_reports_what_each_run_took() -> Result<(), String> {
        let report = CostReport::project(&read_fixture()?);
        assert_eq!(report.interventions(), 2, "two answers, one per run");
        assert_eq!(report.denied(), 1, "the second run's answer refused");
        assert_eq!(report.failures(), 1, "one recorded failure named a run");
        assert_eq!(report.failures_without_run(), 0);

        let first = report
            .runs()
            .iter()
            .find(|spend| spend.run.to_string().ends_with('a'))
            .ok_or_else(|| String::from("the first run settled"))?;
        assert_eq!(
            (first.interventions, first.denied, first.failures),
            (1, 0, 0)
        );

        let text = render("fixture", &read_fixture()?, &report, Source::Fixture);
        assert!(text.contains("interventions"), "{text}");
        assert!(
            text.contains("2 interventions (1 denied), 1 failures"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn the_fixture_answers_the_name_fixture_and_nothing_else() -> Result<(), String> {
        let invocation = Invocation {
            session: String::from(FIXTURE_SESSION),
            // A root with no state directory, which is what a clean checkout
            // has: the fixture is the only thing left to read.
            root: PathBuf::from("/nonexistent-for-this-test"),
            json: false,
        };
        let (events, source) = load(&invocation)?;
        assert_eq!(source, Source::Fixture);
        assert_eq!(events.len(), 15);

        let other = Invocation {
            session: String::from("not-a-fixture"),
            ..invocation
        };
        let error = load(&other).err().unwrap_or_default();
        assert!(error.contains("no session"), "{error}");
        Ok(())
    }
}
