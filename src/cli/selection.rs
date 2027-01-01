//! `replen tests for|since` and `replen symbols of`: the graph's answer, in process.
//!
//! The three forms ask which tests can see a change, and what one test reaches.
//! The semantics are [`replen_base::replen_graph::tests`]': the four classes, the seven
//! always-open blind spots, the named cut and the claim sentence are the
//! graph's own, unchanged. This module resolves the checkout's `HEAD` (the
//! graph records the commit it was built from), turns a revision into the paths
//! `git diff` and `git ls-files` report, and renders the answer in the wire
//! form the helper and the protocol share.
//!
//! # One function, two surfaces
//!
//! [`tests_for_paths_workspace`] and [`symbols_workspace`] are the shared
//! functions this command line runs and the daemon's `tests` and `symbols`
//! methods answer with. The daemon is not a second selection: it calls these
//! functions with its own workspace root, and projects the result into the
//! protocol's shape. A selection rendered by `replen tests` and a reach drawn by
//! the TUI are therefore the same answer from the same function.
//!
//! # The rule the answer states
//!
//! A selection is for the inner loop. The merge gate runs the full suite, and
//! every answer carries that sentence last. A surface that drops it must not
//! claim to answer the question at all.
//!
//! # The head commit
//!
//! The index records the commit it was built from. All three forms read the
//! checkout's `HEAD` and hand it to the graph, so an answer computed from a
//! graph older than the tree is refused rather than answered from another
//! tree's rows. A workspace that is not a git checkout supplies no head, which
//! is unknown freshness rather than a refusal.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use replen_base::replen_graph::tests::{
    BlindSpot, Cut, CutReason, TestReach, TestRef, TestRow, TestSelection, WholeSuite, symbols_of,
    tests_for_paths, tests_of,
};
use replen_base::replen_graph::{GraphError, ProjectKey, SymbolRef, path_in};

use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen tests for [options] <project:key>
       replen tests since [options] <rev>
       replen symbols of [options] <project:key>

The tests a change can reach, from the code graph. A selected subset is for
iteration; the merge gate runs the full suite.

options:
  --root <path>   the workspace root (default: the current directory)
  --depth <n>     how many hops to walk (default: 2, at most: 8); `tests for` and
                  `symbols of`
  --no-limit      raise the row cap; the answer warns when it is most of the
                  suite; `tests for` only
  --head <sha>    the commit the tree is at; a graph built from another one is
                  refused; `tests for` only. `tests since` and `symbols of`
                  compare the checkout's own HEAD
  -h, --help      this text

An option outside its command's list is refused, not dropped.
";

/// One refusal the selection can answer with. The codes are the graph
/// helper's, because a script that matched `COORD_GRAPH_ABSENT` before this
/// verb answered in process is entitled to the same word now.
#[derive(Debug)]
pub enum SelectionError {
    /// A symbol identity or command the caller can fix.
    Usage {
        /// What is wrong with it.
        message: String,
    },
    /// The graph exists but could not answer.
    Graph(GraphError),
    /// The workspace has no graph at all.
    NoIndex {
        /// The path the graph would be at.
        path: PathBuf,
    },
    /// Git refused the revision the caller named.
    Git {
        /// The revision.
        rev: String,
        /// Git's exit status.
        status: i32,
        /// Git's standard error, trimmed.
        stderr: String,
    },
}

impl SelectionError {
    /// The stable code a caller matches on.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Usage { .. } => "COORD_BAD_USAGE",
            Self::Graph(_) => "COORD_GRAPH_UNAVAILABLE",
            Self::NoIndex { .. } => "COORD_GRAPH_ABSENT",
            Self::Git { .. } => "COORD_GIT_FAILED",
        }
    }

    /// The process exit code: 1 for a usage-shaped refusal, 2 when the graph
    /// or git could not answer.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { .. } => 1,
            Self::Graph(_) | Self::NoIndex { .. } | Self::Git { .. } => 2,
        }
    }

    /// The one line a caller needs to fix it.
    #[must_use]
    pub const fn hint(&self) -> &'static str {
        match self {
            Self::Usage { .. } => {
                "name a symbol as `<project>:<key>`, or a revision this checkout has"
            }
            Self::Graph(GraphError::StaleGraph { .. }) => {
                "the index is older than the tree; rebuild it before asking which tests a change reaches"
            }
            Self::Graph(GraphError::NotATest { .. }) => {
                "`symbols of` takes a symbol of kind `test`, as the index records it; \
                 `tests for` answers the other direction, from code to its tests"
            }
            Self::Graph(_) => {
                "an absent graph file is unknown for every pair; a corrupt one must be repaired or removed"
            }
            Self::NoIndex { .. } => {
                "there is no graph file; run the indexer before asking which tests a change reaches"
            }
            Self::Git { .. } => {
                "name a revision this checkout has, or pass the paths instead of a revision"
            }
        }
    }
}

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage { message } => f.write_str(message),
            Self::Graph(error) => write!(f, "the code graph could not be read: {error}"),
            Self::NoIndex { path } => {
                write!(f, "the workspace has no code graph at `{}`", path.display())
            }
            Self::Git {
                rev,
                status,
                stderr,
            } => write!(
                f,
                "`git diff` for revision `{rev}` exited {status}: {stderr}"
            ),
        }
    }
}

impl std::error::Error for SelectionError {}

impl From<GraphError> for SelectionError {
    fn from(error: GraphError) -> Self {
        Self::Graph(error)
    }
}

/// One parsed invocation.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Invocation {
    /// `tests` or `symbols`.
    pub verb: String,
    /// `for`, `since` or `of`.
    pub command: String,
    /// The symbol or the revision.
    pub target: String,
    /// The workspace root handed to the graph.
    pub root: PathBuf,
    /// How many hops to walk.
    pub depth: Option<u32>,
    /// Whether the row cap is raised.
    pub no_limit: bool,
    /// The commit the tree is at.
    pub head: Option<String>,
}

/// What a change-scoped selection answered: the paths it resolved and the
/// graph's selection, unchanged.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReachAnswer {
    /// The changed paths the selection was computed from, in the order asked.
    pub changed: Vec<String>,
    /// The graph's selection, unchanged.
    pub selection: TestSelection,
}

/// The command line this verb answers.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    ExitCode::from(run(args))
}

fn run<I, S>(args: I) -> u8
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let arguments: Vec<String> = args
        .into_iter()
        .map(|argument| argument.as_ref().to_owned())
        .collect();
    if arguments
        .iter()
        .any(|argument| argument == "-h" || argument == "--help")
    {
        output::out(USAGE);
        return 0;
    }
    let invocation = match parse(&arguments) {
        Ok(invocation) => invocation,
        Err(message) => {
            output::err(&format!("replen tests: {message}\n\n{USAGE}"));
            return 2;
        }
    };
    match answer(&invocation) {
        Ok(text) => {
            output::out(&text);
            0
        }
        Err(error) => {
            output::err(&format!(
                "{}: {error}\nhint: {}",
                error.code(),
                error.hint()
            ));
            error.exit_code()
        }
    }
}

/// Run one invocation and render its answer.
fn answer(invocation: &Invocation) -> Result<String, SelectionError> {
    match (invocation.verb.as_str(), invocation.command.as_str()) {
        ("tests", "for") => {
            let symbol = parse_symbol(&invocation.target)?;
            let selection = tests_of_symbol_workspace(
                &invocation.root,
                &symbol,
                invocation.depth,
                if invocation.no_limit {
                    SelectionLimit::Unlimited
                } else {
                    SelectionLimit::Limited
                },
                invocation.head.as_deref(),
            )?;
            Ok(render_selection(&ReachAnswer {
                changed: Vec::new(),
                selection,
            }))
        }
        ("tests", "since") => {
            let answer = tests_for_revision(&invocation.root, &invocation.target)?;
            Ok(render_selection(&answer))
        }
        ("symbols", "of") => {
            let symbol = parse_symbol(&invocation.target)?;
            let reach = symbols_workspace(&invocation.root, &symbol, invocation.depth)?;
            Ok(render_reach(&reach))
        }
        (verb, command) => Err(SelectionError::Usage {
            message: format!("`{verb} {command}` is not a form this verb answers"),
        }),
    }
}

/// Resolve a change and answer which tests can see it.
///
/// This is the shared function `replen tests since` runs and the daemon's `tests`
/// method answers with. A revision is resolved through `git -C <workspace>
/// diff --name-only` and `git -C <workspace> ls-files --others`, so a dirty
/// working tree, an unstaged edit and a file the index has never seen are all
/// included: the inner loop asks about the tree it is in, not only the commits.
///
/// # Errors
///
/// The graph's own refusals, a git refusal naming the revision, or a missing
/// index naming the path that is absent.
pub fn tests_for_revision(root: &Path, rev: &str) -> Result<ReachAnswer, SelectionError> {
    let changed = changed_paths(root, rev)?;
    tests_for_paths_workspace(root, &changed)
}

/// Which tests can see a set of changed paths.
///
/// The daemon's `tests` method answers with this, and `replen tests since` calls
/// it after resolving a revision. The graph must exist, and the checkout's
/// `HEAD` is compared with the commit the index recorded.
///
/// # Errors
///
/// [`String`] naming the missing index, the stale graph or the graph's own
/// refusal.
pub fn tests_for_paths_workspace(
    root: &Path,
    paths: &[String],
) -> Result<ReachAnswer, SelectionError> {
    require_graph(root)?;
    let head = head_commit(root);
    let selection = tests_for_paths(root, paths, head.as_deref()).map_err(SelectionError::Graph)?;
    Ok(ReachAnswer {
        changed: paths.to_vec(),
        selection,
    })
}

/// Which tests the symbol query returns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectionLimit {
    /// Stop at the graph's default limit.
    Limited,
    /// Return every matching test.
    Unlimited,
}

/// Which tests can see one symbol, from the command line's `tests for`.
///
/// The daemon does not answer this form - its `tests` method takes paths - but
/// the command line's `for` and the daemon's path form share the graph's
/// selection, its blind spots and its claim.
///
/// # Errors
///
/// As [`tests_for_paths_workspace`], and the graph's refusal of a symbol that
/// is not a definition.
pub fn tests_of_symbol_workspace(
    root: &Path,
    symbol: &SymbolRef,
    depth: Option<u32>,
    limit: SelectionLimit,
    head: Option<&str>,
) -> Result<TestSelection, SelectionError> {
    require_graph(root)?;
    let mut query = replen_base::replen_graph::tests::TestQuery::new(vec![symbol.clone()]);
    if let Some(depth) = depth {
        query = query.at_depth(depth);
    }
    if limit == SelectionLimit::Unlimited {
        query = query.unlimited();
    }
    if let Some(head) = head.map(str::to_owned).or_else(|| head_commit(root)) {
        query = query.at_head(head);
    }
    let mut selection = tests_of(root, &query).map_err(SelectionError::Graph)?;
    name_suite_share(&mut selection);
    Ok(selection)
}

/// Which symbols one test reaches.
///
/// This is the shared function `replen symbols of` runs and the daemon's
/// `symbols` method answers with.
///
/// # Errors
///
/// [`String`] naming the missing index, the stale graph, a symbol that is not a
/// test, or the graph's own refusal.
pub fn symbols_workspace(
    root: &Path,
    test: &SymbolRef,
    depth: Option<u32>,
) -> Result<TestReach, SelectionError> {
    require_graph(root)?;
    let depth = depth.unwrap_or(replen_base::replen_graph::tests::DEFAULT_DEPTH);
    let head = head_commit(root);
    symbols_of(root, test, depth, head.as_deref()).map_err(SelectionError::Graph)
}

/// The graph file must exist; a missing index is told to be built, never
/// answered as an empty selection.
fn require_graph(root: &Path) -> Result<(), SelectionError> {
    let graph = path_in(root);
    if graph.is_file() {
        return Ok(());
    }
    Err(SelectionError::NoIndex { path: graph })
}

/// Name the half-suite case as the cut the graph defines for it.
///
/// [`CutReason::SuiteShare`] is defined for exactly the condition the graph's
/// `warn` reports - `no_limit` with at least half the suite - and the graph sets
/// no cut for it. The reason is emitted here rather than left dead.
const fn name_suite_share(selection: &mut TestSelection) {
    if selection.no_limit && selection.cut.is_none() && selection.warn.is_some() {
        selection.cut = Some(Cut {
            reason: CutReason::SuiteShare,
            kept: selection.attributed(),
            dropped: 0,
        });
    }
}

/// The paths a revision touched, relative to the workspace root.
///
/// `git diff --name-only` never lists a file the index does not know, so the
/// revision form would silently omit a newly created one. `git ls-files
/// --others --exclude-standard` is read too, and a path both calls report is
/// kept once.
fn changed_paths(root: &Path, rev: &str) -> Result<Vec<String>, SelectionError> {
    let prefix = git_stdout(root, &["rev-parse", "--show-prefix"])
        .map_or_default(|text| text.trim().to_owned());
    let mut paths = git_paths(
        root,
        &["diff", "--name-only", "--no-renames", rev, "--"],
        rev,
    )?;
    for path in git_paths(
        root,
        &["ls-files", "--others", "--exclude-standard", "--full-name"],
        rev,
    )? {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if prefix.is_empty() {
        return Ok(paths);
    }
    Ok(paths
        .into_iter()
        .map(|path| {
            path.strip_prefix(prefix.as_str())
                .unwrap_or(&path)
                .to_owned()
        })
        .collect())
}

/// One git command's path list, relative to the workspace root.
fn git_paths(root: &Path, args: &[&str], rev: &str) -> Result<Vec<String>, SelectionError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| SelectionError::Git {
            rev: rev.to_owned(),
            status: -1,
            stderr: format!("git could not be started: {error}"),
        })?;
    if !output.status.success() {
        return Err(SelectionError::Git {
            rev: rev.to_owned(),
            status: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.is_empty() {
            paths.push(line.to_owned());
        }
    }
    Ok(paths)
}

/// The checkout's `HEAD`, when the workspace is a git checkout.
fn head_commit(root: &Path) -> Option<String> {
    let text = git_stdout(root, &["rev-parse", "HEAD"]).ok()?;
    let head = text.trim().to_owned();
    (!head.is_empty()).then_some(head)
}

/// One git command's standard output, when it succeeded.
fn git_stdout(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Render one selection in the module's wire form.
#[must_use]
pub fn render_selection(answer: &ReachAnswer) -> String {
    let mut out = String::new();
    let selection = &answer.selection;
    graph_line(
        &mut out,
        selection.graph_commit.as_deref(),
        selection.indexed_at_ms,
        selection.age_ms,
    );
    field(&mut out, "depth", &selection.depth.to_string());
    field(
        &mut out,
        "clamped",
        if selection.clamped { "true" } else { "false" },
    );
    field(&mut out, "suite", &selection.suite.to_string());
    out.push('\n');
    for path in &answer.changed {
        out.push_str("changed\t");
        out.push_str(path);
        out.push('\n');
    }
    rows(&mut out, &answer.selection);
    cut(&mut out, answer.selection.cut.as_ref());
    warn(&mut out, answer.selection.warn.as_ref());
    claim(&mut out, answer.selection.claim);
    out
}

/// Render one test's reach in the module's wire form.
#[must_use]
pub fn render_reach(reach: &TestReach) -> String {
    let mut out = String::new();
    graph_line(
        &mut out,
        reach.graph_commit.as_deref(),
        reach.indexed_at_ms,
        reach.age_ms,
    );
    field(&mut out, "depth", &reach.depth.to_string());
    field(
        &mut out,
        "unattributed",
        if reach.unattributed { "true" } else { "false" },
    );
    out.push('\n');
    out.push_str("test\t");
    out.push_str(&reach.test.file);
    out.push('\t');
    out.push_str(&reach.test.name);
    out.push_str("\trunner=");
    out.push_str(reach.test.runner.tag());
    out.push('\n');
    for row in &reach.reached {
        out.push_str("symbol\t");
        out.push_str(&row.file);
        out.push('\t');
        out.push_str(&row.name);
        out.push_str("\tkind=");
        out.push_str(row.kind.tag());
        out.push_str("\tvia=");
        out.push_str(row.via.tag());
        out.push_str("\thops=");
        out.push_str(&row.hops.to_string());
        out.push_str("\tconfidence=");
        out.push_str(row.confidence.tag());
        out.push('\n');
    }
    for spot in &reach.unknown {
        spot_line(&mut out, spot);
    }
    claim(&mut out, reach.claim);
    out
}

/// The leading graph fields: the commit, the build time and the age.
fn graph_line(out: &mut String, commit: Option<&str>, indexed_at: Option<u64>, age: Option<u64>) {
    out.push_str("graph\tcommit=");
    out.push_str(commit.unwrap_or("unrecorded"));
    out.push('\t');
    stamp(out, "indexed_at_ms", indexed_at);
    out.push('\t');
    stamp(out, "age_ms", age);
}

/// One more `name=value` field on the line being built.
fn field(out: &mut String, name: &str, value: &str) {
    out.push('\t');
    out.push_str(name);
    out.push('=');
    out.push_str(value);
}

fn stamp(out: &mut String, name: &str, value: Option<u64>) {
    out.push_str(name);
    out.push('=');
    match value {
        Some(value) => out.push_str(&value.to_string()),
        None => out.push_str("unknown"),
    }
}

/// The test rows, in the graph's order: direct, transitive, unattributed, then
/// the blind spots.
fn rows(out: &mut String, selection: &TestSelection) {
    for row in &selection.direct {
        row_line(out, "direct", row);
    }
    for row in &selection.transitive {
        row_line(out, "transitive", row);
    }
    for test in &selection.unattributed {
        ref_line(out, test);
    }
    for spot in &selection.unknown {
        spot_line(out, spot);
    }
}

fn row_line(out: &mut String, class: &str, row: &TestRow) {
    out.push_str("test\t");
    out.push_str(class);
    out.push('\t');
    out.push_str(&row.test.file);
    out.push('\t');
    out.push_str(&row.test.name);
    out.push_str("\tvia=");
    out.push_str(row.via.tag());
    out.push_str("\thops=");
    out.push_str(&row.hops.to_string());
    out.push_str("\tconfidence=");
    out.push_str(row.confidence.tag());
    out.push_str("\trunner=");
    out.push_str(row.test.runner.tag());
    out.push('\n');
}

fn ref_line(out: &mut String, test: &TestRef) {
    out.push_str("test\tunattributed\t");
    out.push_str(&test.file);
    out.push('\t');
    out.push_str(&test.name);
    out.push_str("\trunner=");
    out.push_str(test.runner.tag());
    out.push('\n');
}

fn spot_line(out: &mut String, spot: &BlindSpot) {
    out.push_str("unknown\t");
    out.push_str(spot.kind.tag());
    out.push_str("\tsubject=");
    out.push_str(spot.subject.as_deref().unwrap_or("selection"));
    out.push('\t');
    out.push_str(&spot.detail);
    out.push('\n');
}

fn cut(out: &mut String, cut: Option<&Cut>) {
    if let Some(cut) = cut {
        out.push_str("cut\t");
        out.push_str(cut.reason.tag());
        out.push_str("\tkept=");
        out.push_str(&cut.kept.to_string());
        out.push_str("\tdropped=");
        out.push_str(&cut.dropped.to_string());
        out.push('\n');
    }
}

fn warn(out: &mut String, warn: Option<&WholeSuite>) {
    if let Some(warn) = warn {
        out.push_str("warn\t");
        let _ = write!(out, "{}/{}", warn.selected, warn.suite);
        out.push('\t');
        out.push_str(&warn.message);
        out.push('\n');
    }
}

fn claim(out: &mut String, claim: &str) {
    out.push_str("claim\t");
    out.push_str(claim);
    out.push('\n');
}

/// Read `<project>:<key>` as a symbol identity.
///
/// The key may contain colons - a Rust qualified name is `Store::open` - so
/// only the first colon separates the project from the key.
///
/// # Errors
///
/// A message naming what the identity needs.
pub fn parse_symbol(text: &str) -> Result<SymbolRef, SelectionError> {
    let Some((project, key)) = text.split_once(':') else {
        return Err(SelectionError::Usage {
            message: format!(
                "`{text}` is not `<project>:<key>`; a symbol is its project slug, a colon, and \
                 its project-local key"
            ),
        });
    };
    if project.is_empty() || key.is_empty() {
        return Err(SelectionError::Usage {
            message: format!(
                "`{text}` has an empty half; both the project and the key are required"
            ),
        });
    }
    let project = ProjectKey::parse(project).map_err(|error| SelectionError::Usage {
        message: format!("`{project}`: {error}"),
    })?;
    SymbolRef::new(&project, key).map_err(|error| SelectionError::Usage {
        message: error.to_string(),
    })
}

/// Parse the command line after the verb.
fn parse(arguments: &[String]) -> Result<Invocation, String> {
    let mut args = arguments.iter();
    let verb = args.next().ok_or("missing `tests` or `symbols`")?;
    let command = match verb.as_str() {
        "tests" => args.next().ok_or("`tests` needs `for` or `since`")?.clone(),
        "symbols" => {
            let word = args.next().ok_or("`symbols` needs `of`")?;
            if word.as_str() != "of" {
                return Err(format!("`symbols` takes `of`, not `{word}`"));
            }
            String::from("of")
        }
        other => return Err(format!("`{other}` is not `tests` or `symbols`")),
    };
    let mut invocation = Invocation {
        verb: verb.clone(),
        command,
        target: String::new(),
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        depth: None,
        no_limit: false,
        head: None,
    };
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--root" => {
                let value = args.next().ok_or("`--root` needs a path")?;
                invocation.root = PathBuf::from(value);
            }
            "--depth" => {
                let value = args.next().ok_or("`--depth` needs a number")?;
                let depth: u32 = value
                    .parse()
                    .map_err(|_| format!("`--depth {value}` is not a number of hops"))?;
                invocation.depth = Some(depth);
            }
            "--no-limit" => invocation.no_limit = true,
            "--head" => {
                let value = args.next().ok_or("`--head` needs a commit")?;
                invocation.head = Some(value.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            other if invocation.target.is_empty() => other.clone_into(&mut invocation.target),
            other => return Err(format!("unexpected second argument `{other}`")),
        }
    }
    if invocation.target.is_empty() {
        return Err(format!(
            "`{}` needs a symbol or a revision",
            invocation.command
        ));
    }
    if let Some(flag) = invocation.unused_option() {
        return Err(format!(
            "`{}` does not take `{flag}`; an option this command ignores is refused \
             rather than dropped",
            invocation.command
        ));
    }
    Ok(invocation)
}

impl Invocation {
    /// The first option the caller passed that this command does not use.
    fn unused_option(&self) -> Option<&'static str> {
        let (depth, no_limit, head) = match self.command.as_str() {
            "since" => (self.depth.is_some(), self.no_limit, self.head.is_some()),
            "of" => (false, self.no_limit, self.head.is_some()),
            _ => (false, false, false),
        };
        if depth {
            Some("--depth")
        } else if no_limit {
            Some("--no-limit")
        } else if head {
            Some("--head")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use replen_base::replen_graph::{
        Edge, EdgeKind, EdgeSource, FileSpec, Graph, ProjectKey, ProjectSpec, Provenance, Range,
        Snapshot, SymbolDraft, SymbolKind, local_key,
    };
    use replen_base::replen_testkit::TempDir;
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    use super::*;

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        parse(&owned)
    }

    /// A checkout with two files and a graph over them, one test per file.
    struct Fixture {
        dir: TempDir,
        test_a: SymbolRef,
    }

    const INDEXED_AT: &str = "1111111111111111111111111111111111111111";

    fn fixture() -> Result<Fixture, Box<dyn Error>> {
        let dir = TempDir::new("cli-selection")?;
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
        let b = batch.symbol(SymbolDraft::new(
            &project,
            local_key("crates/demo/src/b.rs", "b"),
            "b",
            SymbolKind::Function,
            "crates/demo/src/b.rs",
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
        let test_b = batch.symbol(SymbolDraft::new(
            &project,
            local_key("crates/demo/src/b.rs", "b_test"),
            "b_test",
            SymbolKind::Test,
            "crates/demo/src/b.rs",
            Range::new(4, 0, 5, 1)?,
        )?)?;
        for (test, symbol) in [(&test_a, &a), (&test_b, &b)] {
            batch.edge(Edge::new(
                test.clone(),
                symbol.clone(),
                EdgeKind::Calls,
                EdgeSource::resolved(Provenance::Resolver),
            ));
        }
        let mut graph = Graph::open_in(dir.path())?;
        graph.write(&batch)?;
        graph.record_commit(INDEXED_AT, 1_700_000_000_000)?;
        drop(graph);
        Ok(Fixture { dir, test_a })
    }

    fn git(workspace: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
        let status = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .status()?;
        if !status.success() {
            return Err(format!("git {args:?} failed").into());
        }
        Ok(())
    }

    fn git_repo(fixture: &Fixture) -> Result<(), Box<dyn Error>> {
        // The graph is derived state under the marker's index, so the checkout
        // ignores it: a stamp written after the commit must not appear in the
        // diff the test asserts.
        fs::write(
            fixture.dir.path().join(".gitignore"),
            format!("{}/\n", replen_base::replen_core::WORKSPACE_MARKER),
        )?;
        git(fixture.dir.path(), &["init", "-q"])?;
        git(fixture.dir.path(), &["add", "-A"])?;
        git(fixture.dir.path(), &["commit", "-q", "-m", "init"])?;
        Ok(())
    }

    fn stamp_head(fixture: &Fixture) -> Result<String, Box<dyn Error>> {
        let head = head_commit(fixture.dir.path()).ok_or("a checkout has a head")?;
        let mut graph = Graph::open_in(fixture.dir.path())?;
        graph.record_commit(&head, 1_700_000_000_001)?;
        drop(graph);
        Ok(head)
    }

    #[test]
    fn the_three_forms_parse_and_keep_their_target() -> Result<(), String> {
        let for_symbol = parse_args(&["tests", "for", "core:src/a.rs#f"])?;
        assert_eq!(for_symbol.verb, "tests");
        assert_eq!(for_symbol.command, "for");
        assert_eq!(for_symbol.target, "core:src/a.rs#f");
        let since = parse_args(&["tests", "since", "HEAD~1"])?;
        assert_eq!(since.command, "since");
        let of = parse_args(&["symbols", "of", "core:src/a.rs#t"])?;
        assert_eq!(of.verb, "symbols");
        assert_eq!(of.command, "of");
        assert!(parse_args(&["tests", "for"]).is_err());
        assert!(parse_args(&["symbols", "from", "core:x#y"]).is_err());
        assert!(parse_args(&["nope"]).is_err());
        Ok(())
    }

    #[test]
    fn an_option_a_command_does_not_use_is_refused() -> Result<(), String> {
        for (args, flag) in [
            (&["tests", "since", "HEAD", "--depth", "3"][..], "--depth"),
            (&["tests", "since", "HEAD", "--no-limit"][..], "--no-limit"),
            (&["tests", "since", "HEAD", "--head", "abc"][..], "--head"),
            (
                &["symbols", "of", "core:x#y", "--no-limit"][..],
                "--no-limit",
            ),
            (
                &["symbols", "of", "core:x#y", "--head", "abc"][..],
                "--head",
            ),
        ] {
            let refused = parse_args(args);
            let Err(message) = refused else {
                return Err(format!("{args:?} must refuse, got {refused:?}"));
            };
            assert!(message.contains(flag), "{args:?}: {message}");
            assert!(message.contains("refused rather than dropped"), "{message}");
        }
        let since = parse_args(&["tests", "since", "HEAD", "--root", "/tmp/ws"])?;
        assert_eq!(since.root, PathBuf::from("/tmp/ws"));
        let of = parse_args(&["symbols", "of", "core:x#y", "--depth", "3"])?;
        assert_eq!(of.depth, Some(3));
        Ok(())
    }

    #[test]
    fn a_path_selection_names_its_tests_and_the_blind_spot_reason() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let answer =
            tests_for_paths_workspace(fixture.dir.path(), &[String::from("crates/demo/src/a.rs")])?;
        let names: Vec<&str> = answer
            .selection
            .direct
            .iter()
            .map(|row| row.test.name.as_str())
            .collect();
        assert!(names.contains(&"a_test"), "{names:?}");
        let reason = answer
            .selection
            .unknown
            .iter()
            .find(|spot| spot.kind == replen_base::replen_graph::tests::BlindSpotKind::TestOrder)
            .map_or_default(|spot| spot.detail.as_str());
        assert!(
            reason.contains("test order") && reason.contains("fail together"),
            "the blind spot carries why nothing reaches the path: {reason}"
        );
        Ok(())
    }

    #[test]
    fn the_inverse_walk_names_what_the_test_reaches() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let reach = symbols_workspace(fixture.dir.path(), &fixture.test_a, None)?;
        assert_eq!(reach.test.name, "a_test");
        let names: Vec<&str> = reach.reached.iter().map(|row| row.name.as_str()).collect();
        assert!(names.contains(&"a"), "{names:?}");
        assert!(
            !names.contains(&"b"),
            "another file's symbol was reached: {names:?}"
        );
        Ok(())
    }

    #[test]
    fn a_revision_resolves_tracked_edits_and_untracked_files() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        git_repo(&fixture)?;
        let head = stamp_head(&fixture)?;
        fs::write(
            fixture.dir.path().join("crates/demo/src/b.rs"),
            "// changed\n",
        )?;
        // A file the index has never seen is part of the change too. The graph
        // does not index it, so the selection adds an `unindexed` blind spot, but
        // `git ls-files --others` is what puts it in `changed` at all.
        fs::write(
            fixture.dir.path().join("crates/demo/src/new.rs"),
            "// new\n",
        )?;
        let answer = tests_for_revision(fixture.dir.path(), "HEAD")?;
        assert_eq!(
            answer.selection.graph_commit.as_deref(),
            Some(head.as_str())
        );
        assert!(
            answer
                .changed
                .contains(&String::from("crates/demo/src/b.rs")),
            "the tracked edit was not selected: {:?}",
            answer.changed
        );
        assert!(
            answer
                .changed
                .contains(&String::from("crates/demo/src/new.rs")),
            "an untracked file was silently omitted: {:?}",
            answer.changed
        );
        let names: Vec<&str> = answer
            .selection
            .direct
            .iter()
            .map(|row| row.test.name.as_str())
            .collect();
        assert_eq!(names, vec!["b_test"]);
        Ok(())
    }

    #[test]
    fn a_bad_revision_is_a_git_refusal_with_its_stable_code_and_exit() -> Result<(), Box<dyn Error>>
    {
        let fixture = fixture()?;
        git_repo(&fixture)?;
        let refused = tests_for_revision(fixture.dir.path(), "does-not-exist");
        let Err(error) = refused else {
            return Err(format!("a bad revision must refuse, got {refused:?}").into());
        };
        assert!(matches!(error, SelectionError::Git { .. }), "{error:?}");
        assert_eq!(error.code(), "COORD_GIT_FAILED");
        assert_eq!(error.exit_code(), 2);
        assert!(
            !error.to_string().is_empty(),
            "git's own sentence is carried"
        );
        assert_ne!(error.hint(), "");
        Ok(())
    }

    #[test]
    fn a_stale_graph_is_refused_with_the_graph_code_and_exit() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        git_repo(&fixture)?;
        // The graph recorded INDEXED_AT; the checkout's HEAD is the fixture
        // commit, so the two disagree and the answer is refused.
        let refused =
            tests_for_paths_workspace(fixture.dir.path(), &[String::from("crates/demo/src/a.rs")]);
        let Err(error) = refused else {
            return Err(format!("a stale graph must refuse, got {refused:?}").into());
        };
        assert!(matches!(error, SelectionError::Graph(_)), "{error:?}");
        assert_eq!(error.code(), "COORD_GRAPH_UNAVAILABLE");
        assert_eq!(error.exit_code(), 2);
        assert!(error.hint().contains("rebuild"), "{}", error.hint());
        Ok(())
    }
    #[test]
    fn a_bad_identity_is_a_usage_refusal_with_its_stable_code_and_exit() {
        let Err(error) = parse_symbol("not-an-identity") else {
            panic!("the identity has no colon, so it must refuse");
        };
        assert_eq!(error.code(), "COORD_BAD_USAGE");
        assert_eq!(error.exit_code(), 1, "a usage refusal is exit 1, not 2");
        assert!(
            error.hint().contains("<project>:<key>"),
            "the hint names what the identity needs: {}",
            error.hint()
        );
        assert!(error.to_string().contains("<project>:<key>"), "{error}");
    }

    #[test]
    fn a_missing_graph_names_the_build_and_never_answers_empty() -> Result<(), Box<dyn Error>> {
        let directory = TempDir::new("cli-selection-absent")?;
        let refused = tests_for_paths_workspace(directory.path(), &[]);
        let Err(error) = refused else {
            return Err(format!("a missing graph must refuse, got {refused:?}").into());
        };
        assert_eq!(error.code(), "COORD_GRAPH_ABSENT");
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("no code graph"), "{error}");
        Ok(())
    }

    #[test]
    fn help_is_answered_without_a_target() {
        assert_eq!(run(["--help"]), 0);
        assert_eq!(run(["tests", "--help"]), 0);
    }
}
