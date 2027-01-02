//! `replen graph`: rebuild the code graph and read the three map answers.
//!
//! # Why the command line links the indexer
//!
//! `rebuild` is a local operation: it walks the checkout, parses it and writes
//! the marker's `index/graph.db`, and it must work with nothing else running.
//! Asking a daemon for it would make the verb unavailable exactly when the
//! index is missing, which is the situation a rebuild exists for. So the binary
//! links `replen-index` (the pass), `replen-graph` (the writer and the reads),
//! `replen-workspace` (the project registry the pass walks) and `replen-labels` (the
//! vocabulary the pass projects), rather than inventing a second indexer here.
//! The census row in `scripts/scaffold.py` records the same list.
//!
//! # What `rebuild` means, and why it is two steps
//!
//! The graph is derived (ADR-0006), and a stale row is worse than a missing
//! one: it makes the graph answer for a definition nobody can find. So the verb
//! runs the graph crate's own rebuild first - [`Graph::rebuild`] empties every
//! table, which an upsert cannot express - and then one full pass over the
//! workspace's projects, which writes every file again through the same insert
//! path an incremental pass uses. A pass alone cannot rebuild: with no prior
//! state it cannot know which files disappeared, so the rows of a deleted file
//! would survive and the graph would keep answering for it.
//!
//! A file the extractor refuses is reported and does not fail the verb: the
//! pass indexed everything else, and the crate's contract is to record the
//! refusal rather than lose the file's neighbours. A workspace whose project
//! registry cannot be read, whose graph cannot be opened or whose pass fails is
//! exit 2, because none of those answers "what did the rebuild index".
//!
//! # The reads are the map's
//!
//! `overview`, `view` and `node` are `replen_base::replen_graph::map`'s three bounded reads -
//! the same functions the daemon's `graph.overview`, `graph.view` and
//! `graph.node` answer with - so the command line cannot grow a second query
//! model beside the one the TUI draws. They read through the crate's
//! non-migrating reader: a read must not repair the index it is about to
//! describe, and a workspace with no index is told to run `rebuild` rather than
//! handed an empty drawing that looks like an answer.
//!
//! # The commit stamp
//!
//! A full pass stamps the commit the walk started from, which is what
//! `replen-graph` compares a reader's tree against. The verb takes that commit
//! from `git rev-parse HEAD`; when git cannot name one the pass stamps nothing,
//! and the graph keeps whatever stamp it had - the indexer's documented rule,
//! not a guess made here.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;
use replen_base::replen_graph::map::{
    self, ClusterView, MAX_CLUSTER_NODES, MAX_CLUSTERS, NodeDetail, Overview,
};
use replen_base::replen_graph::{Graph, GraphQuery, NodeId, Snapshot};
use replen_base::replen_index::{
    Cancel, FullReason, IndexSettings, Indexer, OutlineExtractor, PassReport, Silent,
};
use replen_base::replen_labels::Registry as Labels;
use replen_base::replen_workspace::Registry as Projects;

use crate::cli::options::Options;
use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen graph rebuild [options]
       replen graph overview [options]
       replen graph view <cluster> [options]
       replen graph node <id> [options]

The code graph in the workspace's index directory: rebuild it, and read its
three answers.

verbs:
  rebuild           empty the graph and index the workspace's projects again,
                    reporting what the pass found, parsed and refused
  overview          the cluster summary: node and edge counts, the coverage
                    distribution and the cluster keys `view` takes
  view <cluster>    one cluster's bounded nodes and subclusters, one line per
                    node so `node` has an identity to take
  node <id>         one node's facts, its degree and the edges that touch it

options:
  --root <dir>      the workspace root (default: the current directory)
  --json            one JSON object per line (all four verbs)
  -h, --help        this text
";

/// The words after the verb.
pub fn main(args: &[String]) -> ExitCode {
    ExitCode::from(run(args))
}

/// The exit code, so a unit test can call it.
fn run(args: &[String]) -> u8 {
    let Some(verb) = args.first() else {
        output::err(&format!("replen graph: a verb is needed\n\n{USAGE}"));
        return 2;
    };
    let rest = &args[1..];
    match verb.as_str() {
        "-h" | "--help" => {
            output::out(USAGE);
            0
        }
        "rebuild" => rebuild(rest),
        "overview" => overview(rest),
        "view" => view(rest),
        "node" => node(rest),
        other => {
            output::err(&format!("replen graph: unknown verb `{other}`\n\n{USAGE}"));
            2
        }
    }
}

/// The shared options, and everything else in the order it was given.
fn split(args: &[String]) -> Result<(Options, Vec<String>), String> {
    let mut options = Options::default();
    let mut rest = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-h" | "--help" => options.help = true,
            "--json" => options.json = true,
            "--root" => {
                let value = words.next().ok_or("`--root` needs a directory")?;
                options.root = PathBuf::from(value);
            }
            other => rest.push(other.to_owned()),
        }
    }
    Ok((options, rest))
}

/// Print a usage refusal and answer exit 2.
fn usage(message: &str) -> u8 {
    output::err(&format!("{message}\n\n{USAGE}"));
    2
}

/// Print a refusal the verb could not turn into an answer, and answer exit 2.
fn refuse(verb: &str, message: &str) -> u8 {
    output::err(&format!("replen graph {verb}: {message}\n"));
    2
}

/// `replen graph rebuild`: empty the graph and index every project again.
fn rebuild(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen graph rebuild: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    if let Some(word) = rest.first() {
        return usage(&format!(
            "replen graph rebuild: unexpected argument `{word}`"
        ));
    }
    match rebuild_workspace(&options.root) {
        Ok(report) => {
            if options.json {
                output::out(&format!("{}\n", rebuild_json(&report)));
            } else {
                output::out(&render_rebuild(&options.root, &report));
            }
            0
        }
        Err(message) => refuse("rebuild", &message),
    }
}

/// One file the pass refused, in the report's own vocabulary.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RebuildFailure {
    /// The file the extractor refused.
    pub file: String,
    /// What the extractor said.
    pub reason: String,
}

/// What one rebuild did, in the form the protocol and the TUI report.
///
/// The pass's own `PassReport` is wider than any caller needs: a file key is an
/// internal identity, and a report a client draws names the file and the
/// refusal. This is that projection, and it is the one shape both
/// `replen graph rebuild` and `graph.rebuild` print.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RebuildReport {
    /// How many files discovery found.
    pub discovered: usize,
    /// How many files the pass parsed.
    pub parsed: usize,
    /// How many files the pass skipped because their hash matched.
    pub skipped: usize,
    /// The files the extractor refused, with the reason it gave.
    pub failed: Vec<RebuildFailure>,
    /// Symbols written.
    pub symbols: usize,
    /// Edges written.
    pub edges: usize,
    /// Node-label rows written.
    pub labels: usize,
    /// References the pass could not resolve.
    pub unresolved: usize,
    /// Nodes whose columns this pass could not name, one line each.
    pub unlabelled: Vec<String>,
    /// The commit the pass stamped, when it stamped one.
    pub commit: Option<String>,
    /// When the stamp was written, in epoch milliseconds.
    pub built_at_ms: Option<u64>,
}

/// Empty the graph and run one full pass over the workspace.
///
/// The order is the point: the empty write is [`Graph::rebuild`]'s, so a row
/// from a file that no longer exists cannot outlive the rebuild, and the pass
/// then writes the current tree through the ordinary insert path.
///
/// This is the shared function `replen graph rebuild` runs and the daemon's
/// `graph.rebuild` answers with, so a TUI rebuild and a command-line rebuild
/// are the same pass.
///
/// # Errors
///
/// Returns the pass's own refusal when the project registry cannot be read,
/// the graph cannot be opened, or the pass fails. A file the extractor refuses
/// is a row in the report, not an error.
pub fn rebuild_workspace(root: &Path) -> Result<RebuildReport, String> {
    let report = write_graph(root)?;
    Ok(RebuildReport {
        discovered: report.discovered,
        parsed: report.parsed.len(),
        skipped: report.skipped.len(),
        failed: report
            .failed
            .into_iter()
            .map(|failure| RebuildFailure {
                file: failure.key.to_string(),
                reason: failure.reason,
            })
            .collect(),
        symbols: report.cost.symbols,
        edges: report.cost.edges,
        labels: report.labels,
        unresolved: report.unresolved,
        unlabelled: report.unlabelled,
        commit: report.commit,
        built_at_ms: report.built_at_ms,
    })
}

/// The pass itself, kept private so every caller goes through the shared
/// report above.
fn write_graph(root: &Path) -> Result<PassReport, String> {
    let projects = Projects::load(root).map_err(|error| error.to_string())?;
    let labels = labels(root)?;
    let mut graph = Graph::open_in(root).map_err(|error| error.to_string())?;
    graph
        .rebuild(&Snapshot::new())
        .map_err(|error| error.to_string())?;
    let settings = IndexSettings {
        head: head(root),
        ..IndexSettings::default()
    };
    let mut indexer = Indexer::new(
        &projects,
        graph,
        Box::new(OutlineExtractor),
        Box::new(labels),
        settings,
    );
    indexer
        .full_pass(FullReason::Requested, &Cancel::new(), &mut Silent)
        .map_err(|error| error.to_string())
}

/// The workspace's label registry, or an empty one when it declares none.
///
/// An empty registry is a legitimate value - it says nothing is registered and
/// the nodes are written unlabelled rather than guessed at - which is why a
/// missing `labels.toml` under the marker is not a refusal. A file that exists
/// and does not parse is: the vocabulary is the workspace's, and a silently
/// dropped one would make every label query answer as if nobody had declared
/// anything.
fn labels(root: &Path) -> Result<Labels, String> {
    let path = root.join(WORKSPACE_MARKER).join("labels.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => replen_base::replen_labels::format::load(&text)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Labels::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The workspace's HEAD, when git can answer for it.
fn head(root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let commit = text.trim();
    (!commit.is_empty()).then(|| commit.to_owned())
}

/// `replen graph overview`: the cluster summary.
fn overview(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen graph overview: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    if let Some(word) = rest.first() {
        return usage(&format!(
            "replen graph overview: unexpected argument `{word}`"
        ));
    }
    if let Err(message) = present(&options.root) {
        return refuse("overview", &message);
    }
    let query = GraphQuery::workspace(MAX_CLUSTER_NODES);
    match map::overview_at(&options.root, &query, MAX_CLUSTERS) {
        Ok(answer) => {
            if options.json {
                output::out(&format!("{}\n", overview_json(&answer)));
            } else {
                output::out(&render_overview(&options.root, &answer));
            }
            0
        }
        Err(error) => refuse("overview", &error.to_string()),
    }
}

/// `replen graph view <cluster>`: one cluster's bounded nodes and subclusters.
fn view(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen graph view: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    let [cluster] = rest.as_slice() else {
        return usage("replen graph view: one cluster key is needed");
    };
    if let Err(message) = present(&options.root) {
        return refuse("view", &message);
    }
    let query = GraphQuery::cluster(cluster, MAX_CLUSTER_NODES);
    match map::cluster_view_at(&options.root, &query, cluster) {
        Ok(answer) if answer.subgraph.nodes.is_empty() => refuse(
            "view",
            &format!("no cluster `{cluster}` in the graph; `replen graph overview` lists the keys"),
        ),
        Ok(answer) => {
            if options.json {
                output::out(&format!("{}\n", view_json(&answer)));
            } else {
                output::out(&render_view(&options.root, &answer));
            }
            0
        }
        Err(error) => refuse("view", &error.to_string()),
    }
}

/// `replen graph node <id>`: one node's facts and its ego.
fn node(args: &[String]) -> u8 {
    let (options, rest) = match split(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage(&format!("replen graph node: {message}")),
    };
    if options.help {
        output::out(USAGE);
        return 0;
    }
    let [id] = rest.as_slice() else {
        return usage("replen graph node: one node identity is needed");
    };
    let node = match NodeId::parse(id) {
        Ok(node) => node,
        Err(error) => return refuse("node", &error.to_string()),
    };
    if let Err(message) = present(&options.root) {
        return refuse("node", &message);
    }
    let query = GraphQuery::workspace(map::MAX_EGO);
    match map::node_detail_at(&options.root, &node, &query) {
        Ok(answer) => {
            if options.json {
                output::out(&format!("{}\n", node_json(&answer)));
            } else {
                output::out(&render_node(&options.root, &answer));
            }
            0
        }
        Err(error) => refuse("node", &error.to_string()),
    }
}

/// The graph file, as the verbs name it.
fn index_path(root: &Path) -> PathBuf {
    replen_base::replen_graph::path_in(root)
}

/// Refuse a read when the workspace has no index to read.
///
/// The rebuild path creates the file; the reads must not, so `Graph::open_in`
/// (which creates and migrates) is not used here. The reader the map functions
/// use refuses a missing file too, but with a SQLite message; this one names
/// the verb that would produce it.
fn present(root: &Path) -> Result<(), String> {
    let path = index_path(root);
    if path.exists() {
        Ok(())
    } else {
        Err(format!(
            "no graph index at {}; run `replen graph rebuild`",
            path.display()
        ))
    }
}

/// The plain-text rebuild report.
fn render_rebuild(root: &Path, report: &RebuildReport) -> String {
    let mut text = format!("graph: {}\n", index_path(root).display());
    let _ = writeln!(text, "discovered: {}", report.discovered);
    let _ = writeln!(text, "parsed: {}", report.parsed);
    let _ = writeln!(text, "skipped: {}", report.skipped);
    let _ = writeln!(text, "failed: {}", report.failed.len());
    let _ = writeln!(text, "symbols: {}", report.symbols);
    let _ = writeln!(text, "edges: {}", report.edges);
    let _ = writeln!(text, "labels: {}", report.labels);
    let _ = writeln!(text, "unresolved: {}", report.unresolved);
    let _ = writeln!(text, "unlabelled: {}", report.unlabelled.len());
    let commit = report.commit.as_deref().unwrap_or("none");
    let _ = writeln!(text, "commit: {commit}");
    for failure in &report.failed {
        let _ = writeln!(text, "  refused: {}: {}", failure.file, failure.reason);
    }
    for line in &report.unlabelled {
        let _ = writeln!(text, "  unlabelled: {line}");
    }
    text
}

/// The plain-text overview.
fn render_overview(root: &Path, answer: &Overview) -> String {
    let mut text = format!("graph: {}\n", index_path(root).display());
    let _ = writeln!(text, "nodes: {}", answer.nodes);
    let _ = writeln!(text, "edges: {}", answer.edges);
    let _ = writeln!(text, "matched: {}", answer.matched);
    let _ = writeln!(text, "clusters: {}", answer.clusters.len());
    let _ = writeln!(text, "coverage: {}", coverage_line(&answer.coverage));
    let _ = writeln!(text, "truncated: {}", answer.cuts.truncated);
    let _ = writeln!(text, "clamped: {}", answer.cuts.clamped);
    if let Some(aggregated) = &answer.aggregated {
        let _ = writeln!(
            text,
            "aggregated: {} clusters, {} nodes",
            aggregated.clusters, aggregated.nodes
        );
    }
    text.push_str("cluster keys:\n");
    for cluster in &answer.clusters {
        let _ = writeln!(
            text,
            "  {:<40} {} nodes, {} edges",
            cluster.key, cluster.nodes, cluster.edges
        );
    }
    text
}

/// The plain-text cluster view.
fn render_view(root: &Path, answer: &ClusterView) -> String {
    let mut text = format!("graph: {}\n", index_path(root).display());
    let _ = writeln!(text, "cluster: {}", answer.cluster);
    let _ = writeln!(
        text,
        "nodes: {} of {}",
        answer.subgraph.summary.returned, answer.subgraph.summary.matched
    );
    let _ = writeln!(text, "edges: {}", answer.subgraph.summary.edges);
    let _ = writeln!(
        text,
        "subclusters: {} of {}",
        answer.subclusters.len(),
        answer.subclusters_total
    );
    let _ = writeln!(text, "coverage: {}", coverage_line(&answer.coverage));
    text.push_str("nodes:\n");
    for node in &answer.subgraph.nodes {
        let _ = writeln!(text, "  {}  {}", node.id.as_str(), node_line(node));
    }
    text.push_str("subclusters:\n");
    for sub in &answer.subclusters {
        let _ = writeln!(text, "  {:<40} {} nodes", sub.key, sub.nodes);
    }
    text
}

/// The plain-text node panel.
fn render_node(root: &Path, answer: &NodeDetail) -> String {
    let mut text = format!("graph: {}\n", index_path(root).display());
    let node = &answer.node;
    let _ = writeln!(text, "node: {}", node.id.as_str());
    let _ = writeln!(text, "label: {}", node.label);
    let _ = writeln!(text, "kind: {}", node.kind);
    if let Some(path) = &node.path {
        let _ = writeln!(text, "path: {}", with_line(path, node.line));
    }
    let _ = writeln!(
        text,
        "degree: {} (in {}, out {})",
        answer.degree, answer.incoming, answer.outgoing
    );
    let _ = writeln!(
        text,
        "edges: {} of {}",
        answer.edges.len(),
        answer.edges_total
    );
    let _ = writeln!(
        text,
        "claims: {} of {}",
        answer.claims.len(),
        answer.claims_total
    );
    let _ = writeln!(
        text,
        "notes: {} of {}",
        answer.notes.len(),
        answer.notes_total
    );
    for edge in &answer.edges {
        let _ = writeln!(
            text,
            "  {}: {} -> {} ({})",
            edge.kind,
            edge.from.as_str(),
            edge.to.as_str(),
            edge.confidence
        );
    }
    text
}

/// One node's row as a line: its label and, when it has one, its path.
fn node_line(node: &replen_base::replen_graph::NodeRow) -> String {
    node.path.as_ref().map_or_else(
        || node.label.clone(),
        |path| format!("{} ({})", node.label, with_line(path, node.line)),
    )
}

/// A path and its first line, when the node names one.
fn with_line(path: &str, line: Option<u32>) -> String {
    line.map_or_else(|| path.to_owned(), |line| format!("{path}:{line}"))
}

/// One coverage distribution, as `fresh=… stale=… orphaned=… unknown=…`.
fn coverage_line(counts: &map::CoverageCounts) -> String {
    format!(
        "fresh={} stale={} orphaned={} unknown={}",
        counts.fresh, counts.stale, counts.orphaned, counts.unknown
    )
}

/// The rebuild report as one JSON object.
fn rebuild_json(report: &RebuildReport) -> serde_json::Value {
    let failed: Vec<serde_json::Value> = report
        .failed
        .iter()
        .map(|failure| {
            serde_json::json!({
                "file": failure.file,
                "reason": failure.reason,
            })
        })
        .collect();
    serde_json::json!({
        "discovered": report.discovered,
        "parsed": report.parsed,
        "skipped": report.skipped,
        "failed": failed,
        "symbols": report.symbols,
        "edges": report.edges,
        "labels": report.labels,
        "unresolved": report.unresolved,
        "unlabelled": report.unlabelled,
        "commit": report.commit,
        "built_at_ms": report.built_at_ms,
    })
}

/// The overview as one JSON object.
fn overview_json(answer: &Overview) -> serde_json::Value {
    let clusters: Vec<serde_json::Value> = answer
        .clusters
        .iter()
        .map(|cluster| {
            serde_json::json!({
                "key": cluster.key,
                "nodes": cluster.nodes,
                "edges": cluster.edges,
                "top": cluster.top.iter().map(|node| node.id.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::json!({
        "nodes": answer.nodes,
        "edges": answer.edges,
        "matched": answer.matched,
        "depth": answer.depth,
        "truncated": answer.cuts.truncated,
        "clamped": answer.cuts.clamped,
        "coverage": coverage_json(&answer.coverage),
        "clusters": clusters,
    })
}

/// The cluster view as one JSON object.
fn view_json(answer: &ClusterView) -> serde_json::Value {
    let nodes: Vec<serde_json::Value> = answer
        .subgraph
        .nodes
        .iter()
        .map(|node| {
            serde_json::json!({
                "id": node.id.as_str(),
                "label": node.label,
                "kind": node.kind.tag(),
                "path": node.path,
                "line": node.line,
            })
        })
        .collect();
    serde_json::json!({
        "cluster": answer.cluster,
        "matched": answer.subgraph.summary.matched,
        "returned": answer.subgraph.summary.returned,
        "edges": answer.subgraph.summary.edges,
        "coverage": coverage_json(&answer.coverage),
        "nodes": nodes,
        "subclusters": answer.subclusters.iter().map(|sub| sub.key.clone()).collect::<Vec<_>>(),
        "subclusters_total": answer.subclusters_total,
    })
}

/// The node panel as one JSON object.
fn node_json(answer: &NodeDetail) -> serde_json::Value {
    let node = &answer.node;
    let edges: Vec<serde_json::Value> = answer
        .edges
        .iter()
        .map(|edge| {
            serde_json::json!({
                "kind": edge.kind,
                "from": edge.from.as_str(),
                "to": edge.to.as_str(),
                "confidence": edge.confidence,
            })
        })
        .collect();
    serde_json::json!({
        "id": node.id.as_str(),
        "label": node.label,
        "kind": node.kind.tag(),
        "path": node.path,
        "line": node.line,
        "degree": answer.degree,
        "incoming": answer.incoming,
        "outgoing": answer.outgoing,
        "edges": edges,
        "edges_total": answer.edges_total,
        "claims": answer.claims.len(),
        "claims_total": answer.claims_total,
        "notes": answer.notes.len(),
        "notes_total": answer.notes_total,
        "ego": answer.ego.nodes.len(),
    })
}

/// One coverage distribution as JSON.
fn coverage_json(counts: &map::CoverageCounts) -> serde_json::Value {
    serde_json::json!({
        "fresh": counts.fresh,
        "stale": counts.stale,
        "orphaned": counts.orphaned,
        "unknown": counts.unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_graph_names_the_verb_it_needs() {
        assert_eq!(run(&[]), 2);
    }

    #[test]
    fn an_unknown_subverb_is_refused() {
        assert_eq!(run(&["frobnicate".to_owned()]), 2);
    }

    #[test]
    fn a_view_without_a_cluster_is_refused() {
        assert_eq!(run(&["view".to_owned()]), 2);
    }

    #[test]
    fn a_node_without_an_identity_is_refused() {
        assert_eq!(run(&["node".to_owned()]), 2);
    }

    #[test]
    fn the_rebuild_report_keeps_every_field_the_verb_printed_before() {
        // These two fields were narrowed out once and the suite stayed green:
        // `unlabelled` and `built_at_ms` were in the CLI's plain and JSON
        // output and nothing asserted them. Pin both here, on the report the
        // verb renders, so the drop cannot recur.
        let report = RebuildReport {
            discovered: 3,
            parsed: 2,
            skipped: 1,
            failed: vec![RebuildFailure {
                file: String::from("src/broken.rs"),
                reason: String::from("unterminated"),
            }],
            symbols: 7,
            edges: 4,
            labels: 5,
            unresolved: 1,
            unlabelled: vec![String::from("kind: mystery")],
            commit: Some("0".repeat(40)),
            built_at_ms: Some(1_700_000_000_000),
        };
        let text = render_rebuild(Path::new("/workspace"), &report);
        assert!(text.contains("unlabelled: 1"), "{text}");
        assert!(text.contains("  unlabelled: kind: mystery"), "{text}");

        let json = rebuild_json(&report);
        assert_eq!(json["built_at_ms"], 1_700_000_000_000u64);
        assert_eq!(json["unlabelled"][0], "kind: mystery");
        assert_eq!(json["failed"][0]["file"], "src/broken.rs");
    }
}
