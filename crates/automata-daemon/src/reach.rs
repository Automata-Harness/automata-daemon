//! The test selection as the protocol sees it: `tests` and `symbols`.
//!
//! Both methods are answered by `automata_cli::selection`, the same functions
//! `automata tests` and `automata symbols` run. There is no second selection here: the
//! daemon hands its workspace root to the shared function and projects the
//! graph's answer - its four classes, its seven always-open blind spots, its
//! named cut and its claim sentence - into the protocol's shape. A row a client
//! draws and the line `automata tests` prints are the same row.
//!
//! # The line a client opens
//!
//! The graph stores a zero-based declaration line, and the selection types do
//! not carry it. A client that offers "open this test" needs one, so the daemon
//! reads the definition for each test and symbol row and adds the zero-based
//! line the graph holds. A client adds one before opening an editor, exactly as
//! the knowledge map does. A row whose definition cannot be read keeps line
//! zero rather than inventing a position.
//!
//! # A refusal is the shared function's sentence
//!
//! A missing index, a stale graph and a symbol that is not a test are all the
//! shared function's refusals. The daemon maps a usage-shaped refusal to
//! `protocol.invalid_params` and a graph or index refusal to `tool.failed`,
//! because the second is a tool that could not answer rather than a request
//! that was malformed.

use std::path::Path;

use automata_graph::queries::Reader;
use automata_graph::tests::{BlindSpot, Cut, SymbolRow, TestRef, TestRow, WholeSuite};
use automata_graph::{GraphError, SymbolRef};
use automata_proto::error::{Code, Refusal};
use automata_proto::method::{
    BlindSpotView, CutView, SymbolRowView, Symbols, SymbolsResult, TestRefView, TestRowView, Tests,
    TestsResult, WholeSuiteView,
};

/// The longest message a refusal may carry, from `docs/errors.md`.
const MAX_MESSAGE: usize = 240;

/// The tests a set of changed paths can reach.
///
/// # Errors
///
/// Returns `tool.failed` when the graph is absent or cannot answer, keeping the
/// shared function's sentence.
pub fn tests(root: &Path, params: &Tests) -> Result<TestsResult, Refusal> {
    let answer = automata_cli::selection::tests_for_paths_workspace(root, &params.paths)
        .map_err(|error| refused("tests", &error.to_string()))?;
    let selection = answer.selection;
    let conn = connection(root)?;
    Ok(TestsResult {
        changed: answer.changed,
        direct: selection
            .direct
            .iter()
            .map(|row| row_view(&conn, row))
            .collect(),
        transitive: selection
            .transitive
            .iter()
            .map(|row| row_view(&conn, row))
            .collect(),
        unattributed: selection
            .unattributed
            .iter()
            .map(|test| test_view(&conn, test))
            .collect(),
        unknown: selection.unknown.iter().map(spot_view).collect(),
        graph_commit: selection.graph_commit,
        indexed_at_ms: selection.indexed_at_ms,
        age_ms: selection.age_ms,
        depth: selection.depth,
        clamped: selection.clamped,
        suite: selection.suite,
        cut: selection.cut.as_ref().map(cut_view),
        warn: selection.warn.as_ref().map(warn_view),
        claim: selection.claim.to_owned(),
    })
}

/// The symbols one test reaches.
///
/// # Errors
///
/// Returns `protocol.invalid_params` when `test` is not a symbol identity, and
/// `tool.failed` when the graph is absent, stale or refuses the walk.
pub fn symbols(root: &Path, params: &Symbols) -> Result<SymbolsResult, Refusal> {
    let test = automata_cli::selection::parse_symbol(&params.test)
        .map_err(|error| Refusal::invalid_params(bounded(&error.to_string())))?;
    let reach = automata_cli::selection::symbols_workspace(root, &test, params.depth)
        .map_err(|error| refused("symbols", &error.to_string()))?;
    let conn = connection(root)?;
    Ok(SymbolsResult {
        test: test_view(&conn, &reach.test),
        reached: reach
            .reached
            .iter()
            .map(|row| symbol_view(&conn, row))
            .collect(),
        unattributed: reach.unattributed,
        unknown: reach.unknown.iter().map(spot_view).collect(),
        graph_commit: reach.graph_commit,
        indexed_at_ms: reach.indexed_at_ms,
        age_ms: reach.age_ms,
        depth: reach.depth,
        claim: reach.claim.to_owned(),
    })
}

/// Open the graph's read-only reader.
fn connection(root: &Path) -> Result<Reader, Refusal> {
    automata_graph::queries::reader(root).map_err(|error| refused("tests", &error.to_string()))
}

/// One attributed test row, with its declaration line.
fn row_view(conn: &Reader, row: &TestRow) -> TestRowView {
    TestRowView {
        test: test_view(conn, &row.test),
        via: row.via.tag().to_owned(),
        hops: row.hops,
        confidence: row.confidence.tag().to_owned(),
    }
}

/// One test's identity, with its zero-based line.
fn test_view(conn: &Reader, test: &TestRef) -> TestRefView {
    TestRefView {
        symbol: test.symbol.to_string(),
        file: test.file.clone(),
        name: test.name.clone(),
        runner: test.runner.tag().to_owned(),
        line: line_of(conn, &test.symbol),
    }
}

/// One symbol a test reaches, with its zero-based line.
fn symbol_view(conn: &Reader, row: &SymbolRow) -> SymbolRowView {
    SymbolRowView {
        symbol: row.symbol.to_string(),
        file: row.file.clone(),
        name: row.name.clone(),
        kind: row.kind.tag().to_owned(),
        via: row.via.tag().to_owned(),
        hops: row.hops,
        confidence: row.confidence.tag().to_owned(),
        line: line_of(conn, &row.symbol),
    }
}

/// One blind spot, with the reason nothing reaches the path.
fn spot_view(spot: &BlindSpot) -> BlindSpotView {
    BlindSpotView {
        kind: spot.kind.tag().to_owned(),
        subject: spot.subject.clone(),
        detail: spot.detail.clone(),
    }
}

fn cut_view(cut: &Cut) -> CutView {
    CutView {
        reason: cut.reason.tag().to_owned(),
        kept: cut.kept,
        dropped: cut.dropped,
    }
}

fn warn_view(warn: &WholeSuite) -> WholeSuiteView {
    WholeSuiteView {
        selected: warn.selected,
        suite: warn.suite,
        message: warn.message.clone(),
    }
}

/// The declaration line the graph holds, zero-based, or zero when it cannot be
/// read. The knowledge map adds one before opening an editor; so does this
/// client, which is why zero is "unknown" here rather than a line to open.
fn line_of(conn: &Reader, symbol: &SymbolRef) -> u32 {
    automata_graph::queries::definition(conn, symbol)
        .ok()
        .and_then(|answer| answer.rows.first().map(|row| row.record.site.line))
        .unwrap_or(0)
}

/// Map a shared function's error to the protocol's code.
fn refused(verb: &str, error: &str) -> Refusal {
    Refusal::new(
        Code::ToolFailed,
        bounded(&format!("automata {verb}: {error}")),
    )
}

/// Bound a message to the protocol's maximum, on an ASCII boundary.
fn bounded(message: &str) -> String {
    if message.len() <= MAX_MESSAGE {
        return message.to_owned();
    }
    let cut = MAX_MESSAGE.saturating_sub(3);
    let mut end = cut;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &message[..end])
}

/// The graph refusal's display, kept for a caller that matches the variant.
#[allow(dead_code)]
fn graph_text(error: &GraphError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    use automata_graph::{
        Edge, EdgeKind, EdgeSource, FileSpec, Graph, ProjectKey, ProjectSpec, Provenance, Range,
        Snapshot, SymbolDraft, SymbolKind, local_key,
    };
    use automata_testkit::TempDir;

    use super::*;

    const INDEXED_AT: &str = "1111111111111111111111111111111111111111";

    struct Fixture {
        dir: TempDir,
        test_a: SymbolRef,
    }

    fn fixture() -> Result<Fixture, Box<dyn Error>> {
        let dir = TempDir::new("daemon-reach")?;
        let project = ProjectKey::parse("demo")?;
        let mut batch = Snapshot::new();
        batch.project(ProjectSpec::new(project.clone(), "Demo", "crates/demo")?);
        for path in ["crates/demo/src/a.rs", "crates/demo/src/b.rs"] {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().ok_or("a parent")?)?;
            fs::write(&full, format!("// {path}\n"))?;
            batch.file(FileSpec::new(
                &project,
                path,
                "rust",
                format!("hash-{path}"),
            )?);
        }
        let a = batch.symbol(SymbolDraft::new(
            &project,
            local_key("crates/demo/src/a.rs", "a"),
            "a",
            SymbolKind::Function,
            "crates/demo/src/a.rs",
            Range::new(1, 0, 2, 1)?,
        )?)?;
        let test_a = batch.symbol(SymbolDraft::new(
            &project,
            local_key("crates/demo/src/a.rs", "a_test"),
            "a_test",
            SymbolKind::Test,
            "crates/demo/src/a.rs",
            Range::new(4, 0, 5, 1)?,
        )?)?;
        batch.edge(Edge::new(
            test_a.clone(),
            a,
            EdgeKind::Calls,
            EdgeSource::resolved(Provenance::Resolver),
        ));
        let mut graph = Graph::open_in(dir.path())?;
        graph.write(&batch)?;
        graph.record_commit(INDEXED_AT, 1_700_000_000_000)?;
        drop(graph);
        Ok(Fixture { dir, test_a })
    }

    #[test]
    fn the_tests_answer_carries_the_rows_the_line_and_the_blind_spot_reason()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let answer = tests(
            fixture.dir.path(),
            &Tests {
                paths: vec![String::from("crates/demo/src/a.rs")],
            },
        )?;
        let row = answer
            .direct
            .iter()
            .find(|row| row.test.name == "a_test")
            .ok_or("a_test is a direct row")?;
        assert_eq!(row.test.file, "crates/demo/src/a.rs");
        assert_eq!(row.test.line, 4, "the row carries the graph's line");
        let spot = answer
            .unknown
            .iter()
            .find(|spot| spot.kind == "test_order")
            .ok_or("the always-open blind spot is named")?;
        assert!(
            spot.detail.contains("test order") && spot.detail.contains("fail together"),
            "the blind spot says why nothing reaches the path: {}",
            spot.detail
        );
        assert_eq!(answer.claim, automata_graph::tests::CLAIM);
        Ok(())
    }

    #[test]
    fn the_symbols_answer_carries_what_the_test_reaches_with_its_line() -> Result<(), Box<dyn Error>>
    {
        let fixture = fixture()?;
        let answer = symbols(
            fixture.dir.path(),
            &Symbols {
                test: fixture.test_a.to_string(),
                depth: None,
            },
        )?;
        assert_eq!(answer.test.name, "a_test");
        let reached = answer
            .reached
            .iter()
            .find(|row| row.name == "a")
            .ok_or("the test reaches `a`")?;
        assert_eq!(reached.line, 1, "the symbol carries the graph's line");
        assert!(!answer.reached.iter().any(|row| row.name == "b"));
        Ok(())
    }

    #[test]
    fn the_cli_render_and_the_protocol_rows_carry_the_same_tests() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let shared = automata_cli::selection::tests_for_paths_workspace(
            fixture.dir.path(),
            &[String::from("crates/demo/src/a.rs")],
        )?;
        let rendered = automata_cli::selection::render_selection(&shared);
        let answer = tests(
            fixture.dir.path(),
            &Tests {
                paths: vec![String::from("crates/demo/src/a.rs")],
            },
        )?;
        for row in &answer.direct {
            assert!(
                rendered.contains(&row.test.name) && rendered.contains(&row.test.file),
                "the CLI render dropped the TUI's row `{}`: {rendered}",
                row.test.name
            );
        }
        assert!(
            rendered.contains(answer.claim.as_str()),
            "the CLI and the protocol carry one claim: {rendered}"
        );
        Ok(())
    }

    #[test]
    fn a_missing_graph_is_a_tool_failure_and_a_bad_identity_is_invalid_params()
    -> Result<(), Box<dyn Error>> {
        let directory = TempDir::new("daemon-reach-absent")?;
        let missing = tests(directory.path(), &Tests { paths: Vec::new() });
        assert!(
            matches!(missing, Err(ref refusal) if refusal.code == Code::ToolFailed),
            "{missing:?}"
        );
        let bad = symbols(
            directory.path(),
            &Symbols {
                test: String::from("not-an-identity"),
                depth: None,
            },
        );
        assert!(
            matches!(bad, Err(ref refusal) if refusal.code == Code::InvalidParams),
            "{bad:?}"
        );
        let _ = Path::new(".");
        Ok(())
    }
}
