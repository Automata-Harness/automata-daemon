//! The knowledge dossier's facts, read in the same `graph.node` answer.
//!
//! The map's L2 detail already answers "what is this node?"; the dossier
//! answers "what is inside it?". Both are one method and one reader: the
//! daemon opens the graph once, asks [`replen_base::replen_graph::map::node_detail`] for the
//! node and its ego, and enriches that answer with the facts only the dossier
//! draws - the signature, the source window, the claims with their anchors and
//! quoted sentences, the labels by origin, and the containment tree.
//!
//! # Bounds
//!
//! Every added read is bounded, and a cut is a fact the client can draw:
//!
//! - [`MAX_SOURCE_LINES`] source lines around a symbol; a file shows its top,
//!   a note its first section. The document carries `first`, `last` and `total`,
//!   so the client can say how many lines it did not show.
//! - [`MAX_CONTAINMENT`] children; the total and a `capped` flag travel with
//!   them.
//! - The claim and note pages are the detail's own
//!   [`replen_base::replen_graph::map::MAX_NODE_NOTES`] page; the count before the cap is
//!   already in the answer.
//! - A quote is a verbatim line of the note's body or a reason it could not be
//!   quoted. A paraphrase is never sent: `quote_missing` says why.
//!
//! # Why the source is read here
//!
//! The graph stores a range, not the bytes. The daemon owns the workspace and
//! is the only process allowed to read it; the client receives a window and
//! never opens a file. The path is resolved under the project root and refused
//! when it leaves the workspace, so a graph row cannot turn the answer into a
//! read of `/etc/passwd`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use replen_base::replen_graph::api::{NodeId, NodeIdent};
use replen_base::replen_graph::error::GraphError;
use replen_base::replen_graph::map::NodeDetail;
use replen_base::replen_graph::queries::Reader;
use replen_base::replen_proto::serde_json::{Value, json};

/// The most source lines one excerpt carries.
pub const MAX_SOURCE_LINES: usize = 60;

/// The most children one containment list carries.
pub const MAX_CONTAINMENT: usize = 50;

/// The longest file the excerpt reader opens.
///
/// A source excerpt is a window, not a download; a generated file past this
/// size is reported rather than read into the daemon's memory.
pub const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;

/// The longest quoted sentence the answer carries.
pub const MAX_QUOTE_CHARS: usize = 400;

/// The facts the map's basic panel did not carry.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Dossier {
    /// The symbol's signature, when the graph holds one.
    signature: Option<String>,
    /// The first line, one-based, for a reader and an editor.
    line: Option<u32>,
    /// The last line, one-based, for a symbol.
    end_line: Option<u32>,
    /// The labels a rule or a model projected.
    projected: Vec<String>,
    /// The labels a person judged.
    judged: Vec<String>,
    /// The tier that produced the node, from its `origin/` label.
    provenance: Option<String>,
    /// The language the extractor read, from its `language/` label.
    extractor: Option<String>,
    /// When the graph was built, in epoch milliseconds.
    index_built_at_ms: Option<u64>,
    /// How old that build was when this answer was made.
    index_age_ms: Option<u64>,
    /// The commit the graph was built from.
    commit: Option<String>,
    /// The source window, or why there is none.
    source: Source,
    /// The claims that reach the node, with their quotes and hashes.
    claims: Vec<ClaimDetail>,
    /// The notes that document the node, with their statuses.
    notes: Vec<NoteDetail>,
    /// How many notes document the node.
    notes_total: usize,
    /// What the node contains.
    containment: Vec<Containment>,
    /// How many children there were before [`MAX_CONTAINMENT`].
    containment_total: usize,
    /// Whether the containment list was cut.
    containment_capped: bool,
    /// One line saying what the node holds.
    encapsulates: String,
}

impl Dossier {
    /// The document the client parses, as one `dossier` member.
    #[must_use]
    pub fn value(&self) -> Value {
        json!({
            "signature": self.signature,
            "line": self.line,
            "end_line": self.end_line,
            "projected": self.projected,
            "judged": self.judged,
            "provenance": self.provenance,
            "extractor": self.extractor,
            "index": {
                "built_at_ms": self.index_built_at_ms,
                "age_ms": self.index_age_ms,
                "commit": self.commit,
            },
            "source": self.source.value(),
            "claims": self.claims.iter().map(ClaimDetail::value).collect::<Vec<_>>(),
            "notes": self.notes.iter().map(NoteDetail::value).collect::<Vec<_>>(),
            "notes_total": self.notes_total,
            "containment": self
                .containment
                .iter()
                .map(Containment::value)
                .collect::<Vec<_>>(),
            "containment_total": self.containment_total,
            "containment_capped": self.containment_capped,
            "encapsulates": self.encapsulates,
        })
    }
}

/// A source excerpt, its window and what it did not show.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Source {
    kind: String,
    path: Option<String>,
    language: String,
    first: usize,
    last: usize,
    total: usize,
    lines: Vec<String>,
    reason: Option<String>,
}

impl Source {
    fn value(&self) -> Value {
        json!({
            "kind": self.kind,
            "path": self.path,
            "language": self.language,
            "first": self.first,
            "last": self.last,
            "total": self.total,
            "lines": self.lines,
            "reason": self.reason,
        })
    }
}

/// One claim, with the note's own words.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ClaimDetail {
    note: String,
    title: String,
    kind: String,
    target: String,
    anchor: String,
    status: String,
    computed: Option<String>,
    locked: Option<String>,
    quote: Option<String>,
    quote_missing: Option<String>,
}

impl ClaimDetail {
    fn value(&self) -> Value {
        json!({
            "note": self.note,
            "title": self.title,
            "path": self.note,
            "kind": self.kind,
            "target": self.target,
            "anchor": self.anchor,
            "status": self.status,
            "computed": self.computed,
            "locked": self.locked,
            "quote": self.quote,
            "quote_missing": self.quote_missing,
        })
    }
}

/// One note that documents the node.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct NoteDetail {
    path: String,
    title: String,
    relation: String,
    status: String,
}

impl NoteDetail {
    fn value(&self) -> Value {
        json!({
            "path": self.path,
            "title": self.title,
            "relation": self.relation,
            "status": self.status,
        })
    }
}

/// One child in the containment tree.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Containment {
    kind: String,
    id: Option<String>,
    label: String,
    line: Option<u32>,
    end_line: Option<u32>,
    detail: String,
}

impl Containment {
    fn value(&self) -> Value {
        json!({
            "kind": self.kind,
            "id": self.id,
            "label": self.label,
            "line": self.line,
            "end_line": self.end_line,
            "detail": self.detail,
        })
    }
}

/// Build the dossier for one node from the reader the detail already opened.
///
/// # Errors
///
/// A SQLite failure or a row this build cannot read. A missing source file is
/// not an error: it is the `source.reason` the client draws.
pub fn build(
    conn: &Reader,
    root: &Path,
    id: &NodeId,
    detail: &NodeDetail,
) -> Result<Dossier, GraphError> {
    let ident = id.ident()?;
    let site = site_of(conn, &ident)?;
    let (projected, judged, labels) = labels_of(conn, &ident, &site)?;
    let (built_at_ms, commit) = index_facts(conn)?;
    let age = built_at_ms.map(|built| now_ms().saturating_sub(built));
    let provenance = facet_value(&labels, "origin");
    let extractor = facet_value(&labels, "language").or_else(|| site.language.clone());
    let source = source_of(root, &ident, &site);
    let claims = claims_of(conn, &ident)?;
    let (notes, notes_total) = notes_of(conn, &ident, &site, &detail.notes, detail.notes_total)?;
    let note_links = note_link_count(conn, &ident, &site)?;
    let (containment, total) = containment_of(conn, &ident, &site)?;
    let capped = total > containment.len();
    let encapsulates = encapsulates(&ident, id, detail, note_links, total);
    Ok(Dossier {
        signature: site.signature.clone(),
        line: site.line,
        end_line: site.end_line,
        projected,
        judged,
        provenance,
        extractor,
        index_built_at_ms: built_at_ms,
        index_age_ms: age,
        commit,
        source,
        claims,
        notes,
        notes_total,
        containment,
        containment_total: total,
        containment_capped: capped,
        encapsulates,
    })
}

/// The numeric identity and the file facts one node's rows need.
struct Site {
    numeric: i64,
    project_root: Option<String>,
    path: Option<String>,
    language: Option<String>,
    signature: Option<String>,
    line: Option<u32>,
    end_line: Option<u32>,
    note_body: Option<String>,
}

fn site_of(conn: &Reader, ident: &NodeIdent) -> Result<Site, GraphError> {
    match ident {
        NodeIdent::Symbol(symbol) => {
            let mut statement = conn.prepare(
                "SELECT s.id, p.root, f.path, f.language, s.signature, \
                        s.start_line, s.end_line \
                 FROM symbols s JOIN files f ON f.id = s.file_id \
                 JOIN projects p ON p.id = s.project_id \
                 WHERE s.project_id = ?1 AND s.key = ?2",
            )?;
            let mut rows = statement.query((symbol.project().as_str(), symbol.key()))?;
            let Some(row) = rows.next()? else {
                return Err(unknown_for(ident));
            };
            Ok(Site {
                numeric: row.get(0)?,
                project_root: Some(row.get(1)?),
                path: Some(row.get(2)?),
                language: Some(row.get(3)?),
                signature: row.get(4)?,
                line: Some(one_based(row.get(5)?)),
                end_line: Some(as_u32(row.get(6)?)),
                note_body: None,
            })
        }
        NodeIdent::File { project, path } => {
            let mut statement = conn.prepare(
                "SELECT f.id, p.root, f.path, f.language \
                 FROM files f JOIN projects p ON p.id = f.project_id \
                 WHERE f.project_id = ?1 AND f.path = ?2",
            )?;
            let mut rows = statement.query((project.as_str(), path))?;
            let Some(row) = rows.next()? else {
                return Err(unknown_for(ident));
            };
            Ok(Site {
                numeric: row.get(0)?,
                project_root: Some(row.get(1)?),
                path: Some(row.get(2)?),
                language: Some(row.get(3)?),
                signature: None,
                line: Some(1),
                end_line: None,
                note_body: None,
            })
        }
        NodeIdent::Note { path } => {
            let mut statement =
                conn.prepare("SELECT id, path, title, body FROM notes WHERE path = ?1")?;
            let mut rows = statement.query((path,))?;
            let Some(row) = rows.next()? else {
                return Err(unknown_for(ident));
            };
            let _title: String = row.get(2)?;
            Ok(Site {
                numeric: row.get(0)?,
                project_root: None,
                path: Some(row.get(1)?),
                language: Some(String::from("markdown")),
                signature: None,
                line: None,
                end_line: None,
                note_body: Some(row.get(3)?),
            })
        }
    }
}

fn unknown_for(ident: &NodeIdent) -> GraphError {
    match ident {
        NodeIdent::Symbol(symbol) => GraphError::UnknownSymbol {
            project: symbol.project().to_string(),
            key: symbol.key().to_owned(),
        },
        NodeIdent::File { project, path } => GraphError::UnknownFile {
            project: project.to_string(),
            path: path.clone(),
        },
        NodeIdent::Note { path } => GraphError::UnknownNote { path: path.clone() },
    }
}

fn one_based(line: i64) -> u32 {
    u32::try_from(line.saturating_add(1)).unwrap_or(u32::MAX)
}

fn as_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

const fn node_kind(ident: &NodeIdent) -> &'static str {
    match ident {
        NodeIdent::Symbol(_) => "symbol",
        NodeIdent::File { .. } => "file",
        NodeIdent::Note { .. } => "note",
    }
}

/// A node's labels, split by the rung that chose them, and the whole list.
type Labels = (Vec<String>, Vec<String>, Vec<String>);

/// The labels split by the rung that chose them.
fn labels_of(conn: &Reader, ident: &NodeIdent, site: &Site) -> Result<Labels, GraphError> {
    let mut statement = conn.prepare(
        "SELECT l.name, nl.origin FROM node_labels nl \
         JOIN labels l ON l.id = nl.label_id \
         WHERE nl.node_kind = ?1 AND nl.node_id = ?2 \
         ORDER BY l.name",
    )?;
    let mut rows = statement.query((node_kind(ident), site.numeric))?;
    let mut projected = Vec::new();
    let mut judged = Vec::new();
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let origin: String = row.get(1)?;
        if origin == "human" {
            judged.push(name.clone());
        } else {
            projected.push(name.clone());
        }
        all.push(name);
    }
    Ok((projected, judged, all))
}

fn facet_value(labels: &[String], facet: &str) -> Option<String> {
    let prefix = format!("{facet}/");
    labels
        .iter()
        .find_map(|label| label.strip_prefix(&prefix).map(str::to_owned))
}

/// The index stamp: when it was built and the commit it saw.
fn index_facts(conn: &Reader) -> Result<(Option<u64>, Option<String>), GraphError> {
    let mut statement = conn.prepare("SELECT key, value FROM meta WHERE key IN (?1, ?2)")?;
    let mut rows = statement.query((
        replen_base::replen_graph::BUILT_AT_KEY,
        replen_base::replen_graph::COMMIT_KEY,
    ))?;
    let mut built = None;
    let mut commit = None;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        if key == replen_base::replen_graph::BUILT_AT_KEY {
            built = value.parse::<u64>().ok();
        } else if key == replen_base::replen_graph::COMMIT_KEY {
            commit = Some(value);
        }
    }
    Ok((built, commit))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The source window: around a symbol, the top of a file, a note's first
/// section.
fn source_of(root: &Path, ident: &NodeIdent, site: &Site) -> Source {
    match ident {
        NodeIdent::Note { .. } => {
            let body = site.note_body.as_deref().unwrap_or_default();
            let total = body.lines().count();
            let last = first_section_end(body)
                .min(total)
                .max(usize::from(total > 0));
            let lines: Vec<String> = body.lines().take(last).map(str::to_owned).collect();
            Source {
                kind: String::from("note"),
                path: site.path.as_deref().map(note_workspace_path),
                language: String::from("markdown"),
                first: 1,
                last,
                total,
                lines,
                reason: None,
            }
        }
        NodeIdent::File { .. } => {
            let path = site.path.as_deref().unwrap_or_default();
            match read_lines(root, site.project_root.as_deref(), path) {
                Ok(lines) => {
                    let total = lines.len();
                    let last = total.min(MAX_SOURCE_LINES);
                    Source {
                        kind: String::from("file"),
                        path: Some(display_path(site.project_root.as_deref(), path)),
                        language: site.language.clone().unwrap_or_default(),
                        first: 1,
                        last,
                        total,
                        lines: lines.into_iter().take(last).collect(),
                        reason: None,
                    }
                }
                Err(reason) => Source {
                    kind: String::from("file"),
                    path: Some(display_path(site.project_root.as_deref(), path)),
                    language: site.language.clone().unwrap_or_default(),
                    first: 0,
                    last: 0,
                    total: 0,
                    lines: Vec::new(),
                    reason: Some(reason),
                },
            }
        }
        NodeIdent::Symbol(_) => {
            let path = site.path.as_deref().unwrap_or_default();
            match read_lines(root, site.project_root.as_deref(), path) {
                Ok(lines) => {
                    let total = lines.len();
                    let start = site.line.unwrap_or(1).max(1);
                    let end = site.end_line.unwrap_or(start);
                    let first = doc_start(&lines, start);
                    let end = usize::try_from(end).unwrap_or(usize::MAX);
                    let last = total
                        .min(end.saturating_add(2).max(start as usize))
                        .min(first.saturating_add(MAX_SOURCE_LINES).saturating_sub(1))
                        .max(first.min(total));
                    Source {
                        kind: String::from("symbol"),
                        path: Some(display_path(site.project_root.as_deref(), path)),
                        language: site.language.clone().unwrap_or_default(),
                        first,
                        last,
                        total,
                        lines: lines
                            .into_iter()
                            .skip(first.saturating_sub(1))
                            .take(last.saturating_sub(first).saturating_add(1))
                            .collect(),
                        reason: None,
                    }
                }
                Err(reason) => Source {
                    kind: String::from("symbol"),
                    path: Some(display_path(site.project_root.as_deref(), path)),
                    language: site.language.clone().unwrap_or_default(),
                    first: 0,
                    last: 0,
                    total: 0,
                    lines: Vec::new(),
                    reason: Some(reason),
                },
            }
        }
    }
}

/// Read one source file under the workspace, refusing a path that leaves it.
fn read_lines(root: &Path, project_root: Option<&str>, path: &str) -> Result<Vec<String>, String> {
    let workspace = root
        .canonicalize()
        .map_err(|error| format!("the workspace root cannot be read: {error}"))?;
    let mut base = workspace.clone();
    if let Some(project_root) = project_root.filter(|value| !value.is_empty() && *value != ".") {
        base.push(project_root);
    }
    let candidate = base.join(path);
    let canonical = candidate.canonicalize().map_err(|_| {
        format!(
            "the source file `{}` is not on disk",
            display_path(project_root, path)
        )
    })?;
    if !canonical.starts_with(&workspace) {
        return Err(format!(
            "the source path `{}` leaves the workspace",
            display_path(project_root, path)
        ));
    }
    let metadata = fs::metadata(&canonical).map_err(|error| {
        format!(
            "the source file `{}` cannot be read: {error}",
            display_path(project_root, path)
        )
    })?;
    if metadata.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "the source file `{}` is {} bytes, past the {MAX_SOURCE_BYTES} byte excerpt bound",
            display_path(project_root, path),
            metadata.len()
        ));
    }
    let text = fs::read_to_string(&canonical).map_err(|error| {
        format!(
            "the source file `{}` is not text: {error}",
            display_path(project_root, path)
        )
    })?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn display_path(project_root: Option<&str>, path: &str) -> String {
    project_root
        .filter(|value| !value.is_empty() && *value != ".")
        .map_or_else(|| path.to_owned(), |root| format!("{root}/{path}"))
}

/// A note's path is vault-relative; the editor opens the workspace-relative
/// file under the marker's vault.
fn note_workspace_path(path: &str) -> String {
    format!(
        "{}/{}/{}",
        replen_base::replen_vault::layout::AI_DIR,
        replen_base::replen_vault::layout::VAULT_DIR,
        path
    )
}

/// Walk up from a symbol's declaration through its doc comment and attributes.
fn doc_start(lines: &[String], line: u32) -> usize {
    let mut index = usize::try_from(line.saturating_sub(1))
        .unwrap_or(0)
        .min(lines.len());
    while index > 0 {
        let previous = lines.get(index - 1).map_or_default(|text| text.trim());
        if !is_doc_line(previous) {
            break;
        }
        index -= 1;
    }
    index.saturating_add(1)
}

fn is_doc_line(line: &str) -> bool {
    line.starts_with("///")
        || line.starts_with("//!")
        || line.starts_with("//")
        || line.starts_with("/*")
        || line.starts_with('*')
        || line.starts_with("*/")
        || line.starts_with("#[")
        || line.starts_with("# ")
        || line.starts_with("--")
}

/// The line the note's first section ends on: the next second-level heading.
fn first_section_end(body: &str) -> usize {
    let mut seen = 0;
    for (index, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("# ") {
            seen = index + 1;
        }
        if seen > 0 && trimmed.starts_with("## ") {
            return index;
        }
    }
    MAX_SOURCE_LINES
}

/// The claims that reach one node, with the note's own words.
fn claims_of(conn: &Reader, ident: &NodeIdent) -> Result<Vec<ClaimDetail>, GraphError> {
    let mut claims = Vec::new();
    macro_rules! collect {
        ($sql:expr, $params:expr) => {{
            let mut statement = conn.prepare($sql)?;
            let mut rows = statement.query($params)?;
            while let Some(row) = rows.next()? {
                let body: String = row.get(2)?;
                let target: String = row.get(4)?;
                let (quote, missing) = quote_sentence(&body, &target);
                claims.push(ClaimDetail {
                    note: row.get(0)?,
                    title: row.get(1)?,
                    kind: row.get(3)?,
                    target,
                    anchor: row.get(5)?,
                    status: row.get(6)?,
                    computed: row.get(7)?,
                    locked: row.get(8)?,
                    quote,
                    quote_missing: missing,
                });
            }
        }};
    }
    match ident {
        NodeIdent::Symbol(symbol) => {
            collect!(
                "SELECT n.path, n.title, n.body, c.kind, c.target, c.anchor, \
                        COALESCE(st.status, 'unknown'), st.computed_hash, st.locked_hash \
                 FROM coverage_claims c JOIN notes n ON n.id = c.note_id \
                 LEFT JOIN coverage_state st ON st.claim_id = c.id \
                 WHERE c.symbol_id = (SELECT id FROM symbols WHERE project_id = ?1 AND key = ?2) \
                 ORDER BY n.path, c.kind, c.target LIMIT 24",
                (symbol.project().as_str(), symbol.key())
            );
        }
        NodeIdent::File { project, path } => {
            collect!(
                "SELECT n.path, n.title, n.body, c.kind, c.target, c.anchor, \
                        COALESCE(st.status, 'unknown'), st.computed_hash, st.locked_hash \
                 FROM coverage_claims c JOIN notes n ON n.id = c.note_id \
                 LEFT JOIN coverage_state st ON st.claim_id = c.id \
                 WHERE (c.kind = 'path' AND c.target = ?1) OR c.symbol_id IN \
                   (SELECT id FROM symbols WHERE file_id = \
                     (SELECT id FROM files WHERE project_id = ?2 AND path = ?3)) \
                 ORDER BY n.path, c.kind, c.target LIMIT 24",
                (path.as_str(), project.as_str(), path.as_str())
            );
        }
        NodeIdent::Note { path } => {
            collect!(
                "SELECT n.path, n.title, n.body, c.kind, c.target, c.anchor, \
                        COALESCE(st.status, 'unknown'), st.computed_hash, st.locked_hash \
                 FROM coverage_claims c JOIN notes n ON n.id = c.note_id \
                 LEFT JOIN coverage_state st ON st.claim_id = c.id \
                 WHERE c.note_id = (SELECT id FROM notes WHERE path = ?1) \
                 ORDER BY n.path, c.kind, c.target LIMIT 24",
                (path.as_str(),)
            );
        }
    }
    Ok(claims)
}

/// A verbatim sentence from the note's body, or why there is none.
fn quote_sentence(body: &str, target: &str) -> (Option<String>, Option<String>) {
    let candidates = quote_needles(target);
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !candidates.iter().any(|needle| trimmed.contains(needle)) {
            continue;
        }
        if trimmed.chars().count() > MAX_QUOTE_CHARS {
            return (
                None,
                Some(format!(
                    "the sentence naming `{target}` is longer than the {MAX_QUOTE_CHARS} \
                     character quote bound"
                )),
            );
        }
        return (Some(trimmed.to_owned()), None);
    }
    (
        None,
        Some(format!(
            "the note body does not name `{target}`; the anchor `{target}` is not in its text"
        )),
    )
}

fn quote_needles(target: &str) -> Vec<&str> {
    let mut needles = vec![target];
    if let Some((_, tail)) = target.rsplit_once('#') {
        needles.push(tail);
    }
    if let Some((_, tail)) = target.rsplit_once("::") {
        needles.push(tail);
    }
    if let Some((_, tail)) = target.rsplit_once('/') {
        needles.push(tail);
    }
    needles.retain(|needle| needle.chars().count() >= 3);
    needles.sort_unstable();
    needles.dedup();
    needles
}

/// The notes that document the node, with their statuses.
///
/// A symbol or a file gets the detail's attached-note page. A note gets the
/// notes that link to it, not itself: `notes_for` on a note returns the note's
/// own link row, which is a note listing itself as its own document and the
/// defect this function exists to remove.
fn notes_of(
    conn: &Reader,
    ident: &NodeIdent,
    site: &Site,
    notes: &[replen_base::replen_graph::map::NoteFact],
    notes_total: usize,
) -> Result<(Vec<NoteDetail>, usize), GraphError> {
    if matches!(ident, NodeIdent::Note { .. }) {
        return note_backlinks(conn, site.path.as_deref().unwrap_or_default());
    }
    let mut found = Vec::with_capacity(notes.len());
    for note in notes {
        found.push(NoteDetail {
            path: note.path.clone(),
            title: note.title.clone(),
            relation: note.relation.clone(),
            status: note_status(conn, &note.path)?,
        });
    }
    Ok((found, notes_total))
}

/// The notes that link to one note, and how many there are.
fn note_backlinks(conn: &Reader, path: &str) -> Result<(Vec<NoteDetail>, usize), GraphError> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM note_links WHERE kind = 'note' AND target = ?1",
        (path,),
        |row| row.get(0),
    )?;
    let total = usize::try_from(total).map_err(|_| GraphError::Number {
        field: "note links",
    })?;
    let mut statement = conn.prepare(
        "SELECT n.path, n.title FROM note_links nl JOIN notes n ON n.id = nl.note_id \
         WHERE nl.kind = 'note' AND nl.target = ?1 ORDER BY n.path LIMIT 24",
    )?;
    let mut rows = statement.query((path,))?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        found.push(NoteDetail {
            status: note_status(conn, &path)?,
            path,
            title: row.get(1)?,
            relation: String::from("links"),
        });
    }
    Ok((found, total))
}

/// One note's own worst claim status.
fn note_status(conn: &Reader, path: &str) -> Result<String, GraphError> {
    let rank: i64 = conn.query_row(
        "SELECT COALESCE(MAX(CASE st.status WHEN 'orphaned' THEN 4 WHEN 'stale' THEN 3 \
                 WHEN 'unknown' THEN 2 WHEN 'fresh' THEN 1 ELSE 2 END), 2) \
         FROM notes n LEFT JOIN coverage_claims c ON c.note_id = n.id \
         LEFT JOIN coverage_state st ON st.claim_id = c.id \
         WHERE n.path = ?1",
        (path,),
        |row| row.get(0),
    )?;
    Ok(match rank {
        4 => String::from("orphaned"),
        3 => String::from("stale"),
        1 => String::from("fresh"),
        _ => String::from("unknown"),
    })
}

/// How many note rows one note owns: its own links, not the notes attached to
/// it. A note's link is a fact about that note; the attached-note page is a
/// fact about the nodes it documents.
fn note_link_count(conn: &Reader, ident: &NodeIdent, site: &Site) -> Result<usize, GraphError> {
    if !matches!(ident, NodeIdent::Note { .. }) {
        return Ok(0);
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM note_links WHERE note_id = ?1",
        (site.numeric,),
        |row| row.get(0),
    )?;
    usize::try_from(count).map_err(|_| GraphError::Number {
        field: "note links",
    })
}

/// The containment tree: a file's symbols, a symbol's nested definitions, a
/// note's headings, links and claims.
fn containment_of(
    conn: &Reader,
    ident: &NodeIdent,
    site: &Site,
) -> Result<(Vec<Containment>, usize), GraphError> {
    match ident {
        NodeIdent::File { .. } => {
            let sql = "SELECT s.project_id, s.key, s.human_key, s.kind, s.start_line, \
                              s.end_line \
                       FROM symbols s WHERE s.file_id = ?1 ORDER BY s.start_line, s.key";
            symbols_in(conn, sql, site.numeric)
        }
        NodeIdent::Symbol(_) => {
            let sql = "SELECT s.project_id, s.key, s.human_key, s.kind, s.start_line, \
                              s.end_line \
                       FROM symbols s WHERE s.container = ?1 ORDER BY s.start_line, s.key";
            symbols_in(conn, sql, site.numeric)
        }
        NodeIdent::Note { .. } => note_containment(conn, site),
    }
}

fn symbols_in(
    conn: &Reader,
    sql: &str,
    file_or_symbol: i64,
) -> Result<(Vec<Containment>, usize), GraphError> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query((file_or_symbol,))?;
    let mut children = Vec::new();
    let mut total = 0;
    while let Some(row) = rows.next()? {
        total += 1;
        if children.len() >= MAX_CONTAINMENT {
            continue;
        }
        let project: String = row.get(0)?;
        let key: String = row.get(1)?;
        let id = replen_base::replen_graph::ProjectKey::parse(&project)
            .ok()
            .and_then(|project| replen_base::replen_graph::SymbolRef::new(&project, key).ok())
            .map(|symbol| NodeId::symbol(&symbol).to_string());
        children.push(Containment {
            kind: String::from("symbol"),
            id,
            label: row.get(2)?,
            line: Some(one_based(row.get(4)?)),
            end_line: Some(as_u32(row.get(5)?)),
            detail: row.get(3)?,
        });
    }
    Ok((children, total))
}

fn note_containment(conn: &Reader, site: &Site) -> Result<(Vec<Containment>, usize), GraphError> {
    let mut children = Vec::new();
    let mut total = 0;
    let body = site.note_body.as_deref().unwrap_or_default();
    for (index, line) in body.lines().enumerate() {
        let trimmed = line.trim_start();
        let Some((level, text)) = heading(trimmed) else {
            continue;
        };
        total += 1;
        if children.len() < MAX_CONTAINMENT {
            children.push(Containment {
                kind: String::from("heading"),
                id: None,
                label: text.to_owned(),
                line: Some(as_u32(i64::try_from(index).unwrap_or(0)) + 1),
                end_line: None,
                detail: format!("h{level}"),
            });
        }
    }
    let mut statement = conn.prepare(
        "SELECT nl.kind, nl.target, s.project_id, s.key, s.human_key, s.start_line \
         FROM note_links nl LEFT JOIN symbols s ON s.id = nl.symbol_id \
         WHERE nl.note_id = ?1 ORDER BY nl.kind, nl.target",
    )?;
    let mut rows = statement.query((site.numeric,))?;
    while let Some(row) = rows.next()? {
        total += 1;
        if children.len() >= MAX_CONTAINMENT {
            continue;
        }
        let relation: String = row.get(0)?;
        let target: String = row.get(1)?;
        let project: Option<String> = row.get(2)?;
        let key: Option<String> = row.get(3)?;
        let label: Option<String> = row.get(4)?;
        let line: Option<i64> = row.get(5)?;
        let id = project
            .zip(key)
            .and_then(|(project, key)| {
                replen_base::replen_graph::ProjectKey::parse(&project)
                    .ok()
                    .and_then(|project| {
                        replen_base::replen_graph::SymbolRef::new(&project, key).ok()
                    })
            })
            .map(|symbol| NodeId::symbol(&symbol).to_string());
        children.push(Containment {
            kind: String::from("link"),
            id,
            label: label.unwrap_or_else(|| target.clone()),
            line: line.map(one_based),
            end_line: None,
            detail: format!("{relation}:{target}"),
        });
    }
    let mut statement = conn.prepare(
        "SELECT c.kind, c.target, COALESCE(st.status, 'unknown') \
         FROM coverage_claims c LEFT JOIN coverage_state st ON st.claim_id = c.id \
         WHERE c.note_id = ?1 ORDER BY c.kind, c.target",
    )?;
    let mut rows = statement.query((site.numeric,))?;
    while let Some(row) = rows.next()? {
        total += 1;
        if children.len() >= MAX_CONTAINMENT {
            continue;
        }
        let kind: String = row.get(0)?;
        let target: String = row.get(1)?;
        let status: String = row.get(2)?;
        children.push(Containment {
            kind: String::from("claim"),
            id: None,
            label: target,
            line: None,
            end_line: None,
            detail: format!("{kind}:{status}"),
        });
    }
    Ok((children, total))
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|glyph| *glyph == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = line.get(hashes..)?;
    let text = rest.trim_start();
    if text.is_empty() || !rest.starts_with(' ') {
        return None;
    }
    Some((hashes, text))
}

fn encapsulates(
    ident: &NodeIdent,
    id: &NodeId,
    detail: &NodeDetail,
    note_links: usize,
    total: usize,
) -> String {
    let mut out = String::new();
    match ident {
        NodeIdent::File { .. } => {
            let _ = write!(
                out,
                "encapsulates {total} symbol{}",
                if total == 1 { "" } else { "s" }
            );
        }
        NodeIdent::Symbol(_) => {
            let calls = detail
                .edges
                .iter()
                .filter(|edge| &edge.from == id && edge.kind == "calls")
                .count();
            let callers = detail
                .edges
                .iter()
                .filter(|edge| &edge.to == id && edge.kind == "calls")
                .count();
            let _ = write!(out, "encapsulates calls {calls}  callers {callers}");
            if detail.edges_total > detail.edges.len() {
                let _ = write!(
                    out,
                    "  (+{} edges not shown)",
                    detail.edges_total - detail.edges.len()
                );
            }
        }
        NodeIdent::Note { .. } => {
            let _ = write!(
                out,
                "encapsulates links {note_links}  claims {}",
                detail.claims_total
            );
        }
    }
    out
}
