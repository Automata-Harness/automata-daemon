//! `automata graph` against a fixture workspace.
//!
//! Every test runs `env!("CARGO_BIN_EXE_automata")`, so what is asserted is the
//! answer an operator sees and not a library call that might disagree with it.
//! The fixture is a real workspace: a `projects.toml` under the marker
//! declaring one Rust project, and a `src/lib.rs` the real extractor parses. A rebuild that
//! indexed the directory but wrote no symbol would pass an exit-code test; the
//! assertions here name the symbol the graph holds.
//!
//! The chain is the one an operator walks: `rebuild` reports what it wrote,
//! `overview` gives the counts and the cluster key, `view` gives the node
//! identities, and `node` answers for one of them. Each step reads the previous
//! answer rather than a key written down here, so a fixture whose category or
//! key spelling changes does not need this file edited - and a verb that
//! answered with a fabricated identity would fail at the next step.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use automata_core::WORKSPACE_MARKER;
use common::TempDir;

/// The binary cargo built for this test run.
const BIN: &str = env!("CARGO_BIN_EXE_automata");

/// The project registry one fixture workspace declares.
const PROJECTS: &str = "\
version = \"1.0\"

[[project]]
id = \"fixture\"
name = \"Fixture\"
root = \".\"
languages = [\"rust\"]
";

/// A source file the real extractor turns into two symbols.
const SOURCE: &str = "\
/// A function the graph should hold.
pub fn greet() -> u32 {
    1
}

/// A caller, so the file is not one definition.
pub fn welcome() -> u32 {
    greet() + 1
}
";

/// A workspace with one Rust project and one source file.
fn workspace(name: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let root = TempDir::new(name)?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("config-home"))?;
    std::fs::write(root.join(WORKSPACE_MARKER).join("projects.toml"), PROJECTS)?;
    std::fs::write(root.join("src/lib.rs"), SOURCE)?;
    Ok(root)
}

/// Run one `automata graph` invocation against `root`.
fn graph(root: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let config_home = root.join("config-home");
    let output = Command::new(BIN)
        .arg("graph")
        .args(args)
        .arg("--root")
        .arg(root)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("HOME", &config_home)
        .output()?;
    Ok(output)
}

/// Run one invocation, requiring the exit code and answering its stdout.
fn succeeded(root: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = graph(root, args)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "`automata graph {args:?}` failed: {stderr}"
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run one invocation, requiring exit 2, and answering its stderr.
fn refused(root: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = graph(root, args)?;
    let text = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "`automata graph {args:?}` should have refused: {text}"
    );
    Ok(text.into_owned())
}

/// One stdout as the JSON object a `--json` verb prints.
fn json(text: &str) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_str(text)?)
}

/// The clause a rebuild report prints for `key`.
fn field<'a>(report: &'a str, key: &str) -> Option<&'a str> {
    report.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name == key).then(|| value.trim())
    })
}

#[test]
fn a_rebuild_reports_what_it_indexed() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-rebuild")?;
    let report = succeeded(&root, &["rebuild"])?;

    assert_eq!(field(&report, "discovered"), Some("1"), "{report}");
    assert_eq!(field(&report, "parsed"), Some("1"), "{report}");
    assert_eq!(field(&report, "skipped"), Some("0"), "{report}");
    assert_eq!(field(&report, "failed"), Some("0"), "{report}");
    assert_eq!(field(&report, "symbols"), Some("2"), "{report}");
    assert!(
        root.join(WORKSPACE_MARKER).join("index/graph.db").exists(),
        "a rebuild must write the graph the reads open"
    );
    Ok(())
}

#[test]
fn an_overview_reports_the_counts_the_graph_holds() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-overview")?;
    succeeded(&root, &["rebuild"])?;
    let answer = json(&succeeded(&root, &["overview", "--json"])?)?;

    // The file and the two definitions it holds: a file is a node too.
    assert_eq!(answer["nodes"], 3, "{answer}");
    assert_eq!(answer["matched"], 3, "{answer}");
    assert_eq!(
        answer["clusters"].as_array().map(Vec::len),
        Some(1),
        "{answer}"
    );
    Ok(())
}

#[test]
fn a_view_names_a_node_and_that_node_names_the_symbol() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-view")?;
    succeeded(&root, &["rebuild"])?;

    let overview = json(&succeeded(&root, &["overview", "--json"])?)?;
    let cluster = overview["clusters"][0]["key"]
        .as_str()
        .ok_or("the overview named no cluster")?;
    let view = json(&succeeded(&root, &["view", cluster, "--json"])?)?;
    let nodes = view["nodes"].as_array().ok_or("the view has no nodes")?;
    let symbol = nodes
        .iter()
        .find(|node| node["kind"] == "symbol")
        .ok_or("the view named no symbol")?;
    let id = symbol["id"].as_str().ok_or("a node has no identity")?;

    let node = json(&succeeded(&root, &["node", id, "--json"])?)?;
    assert_eq!(node["id"], id, "{node}");
    assert_eq!(node["kind"], "symbol", "{node}");
    assert_eq!(node["label"], "greet", "{node}");
    assert_eq!(node["path"], "src/lib.rs", "{node}");
    assert_eq!(node["line"], 1, "{node}");
    Ok(())
}

#[test]
fn a_node_that_is_not_in_the_graph_is_refused_by_name() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-node-missing")?;
    succeeded(&root, &["rebuild"])?;
    let text = refused(&root, &["node", "symbol:fixture:src/lib.rs#absent"])?;

    assert!(text.contains("absent"), "{text}");
    assert!(
        text.contains("fixture"),
        "the refusal names no project: {text}"
    );
    Ok(())
}

#[test]
fn a_view_of_a_cluster_that_is_not_in_the_graph_is_refused_by_name()
-> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-view-missing")?;
    succeeded(&root, &["rebuild"])?;
    let text = refused(&root, &["view", "nowhere"])?;

    assert!(text.contains("nowhere"), "{text}");
    Ok(())
}

#[test]
fn a_read_without_an_index_names_the_rebuild() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-no-index")?;
    for verb in [
        vec!["overview"],
        vec!["view", "src"],
        vec!["node", "symbol:fixture:src/lib.rs#greet"],
    ] {
        let text = refused(&root, &verb)?;
        assert!(text.contains("automata graph rebuild"), "{verb:?}: {text}");
    }
    Ok(())
}

#[test]
fn a_rebuild_drops_the_rows_of_a_file_that_is_gone() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace("graph-stale")?;
    succeeded(&root, &["rebuild"])?;
    succeeded(&root, &["node", "symbol:fixture:src/lib.rs#greet"])?;

    // The first definition is gone; a rebuild that only upserted would leave
    // its rows behind and the graph would keep answering for it.
    std::fs::write(
        root.join("src/lib.rs"),
        "/// A different function after the first was deleted.\npub fn farewell() -> u32 {\n    2\n}\n",
    )?;
    succeeded(&root, &["rebuild"])?;

    let text = refused(&root, &["node", "symbol:fixture:src/lib.rs#greet"])?;
    assert!(text.contains("greet"), "{text}");
    succeeded(&root, &["node", "symbol:fixture:src/lib.rs#farewell"])?;
    Ok(())
}

#[test]
fn a_rebuild_without_a_project_registry_is_refused_by_name()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TempDir::new("graph-no-projects")?;
    std::fs::create_dir_all(root.join(WORKSPACE_MARKER))?;
    let text = refused(&root, &["rebuild"])?;

    assert!(text.contains("projects.toml"), "{text}");
    Ok(())
}
