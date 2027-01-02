//! `replen records check`: every decision record's frontmatter, asserted.
//!
//! F0.3 named this command and could not wire it, because `replen-cli` was a stub
//! that exited 0 for any argv. The check therefore lives here, and it reads the
//! records directly: no crate is involved, because the record format is a small
//! YAML subset and a dependency for it would be a manifest change.
//!
//! What is asserted, per record:
//!
//! - the file is named `NNNN-<slug>.md` and the frontmatter `id` is `ADR-NNNN`
//!   for the same `NNNN`;
//! - `status` is one of the five lifecycle values;
//! - `date` is an ISO `YYYY-MM-DD` calendar date;
//! - the four sections exist: Context, Decision, Consequences, Alternatives
//!   considered;
//! - every `supersedes` and `superseded_by` entry names a record in the same
//!   directory.
//!
//! Exit codes: 0 clean, 1 a malformed record naming the file and the field, 2
//! the check could not run (no records directory, or a file it cannot read).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use replen_base::replen_core::WORKSPACE_MARKER;

use crate::cli::options;
use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen records <verb> [options]

verbs:
  check                assert every record's frontmatter, its sections and its
                       supersedes links

options:
  --root <dir>         the workspace root (default: the current directory)
  -h, --help           this text

exit codes:
  0  every record is valid
  1  a record is malformed; the line names the file and the field
  2  the check could not run
";

/// The five lifecycle values a record's `status` may take.
const STATUSES: [&str; 5] = [
    "proposed",
    "accepted",
    "rejected",
    "superseded",
    "deprecated",
];

/// The sections every record must carry, by their exact heading text.
const SECTIONS: [&str; 4] = [
    "Context",
    "Decision",
    "Consequences",
    "Alternatives considered",
];

/// A frontmatter value: the two shapes the subset admits.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    /// `key: value`
    Scalar(String),
    /// `key: [a, b]`, `key:` followed by `- item` lines, or `key: []`.
    List(Vec<String>),
}

/// One reason a record is malformed, tagged with the field it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Defect {
    /// The field, as the operator would name it.
    field: &'static str,
    /// What is wrong, in one sentence.
    message: String,
}

impl Defect {
    /// A defect about `field`.
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

/// Run the verb and return the process exit code.
pub fn main<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    let rest: Vec<String> = args.map(|arg| arg.as_ref().to_owned()).collect();

    match verb.as_deref() {
        Some("-h" | "--help") => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        None => {
            output::err(&format!(
                "replen records: a verb is required; `replen records check`\n\n{USAGE}"
            ));
            ExitCode::from(2)
        }
        Some("check") => {
            match options::parse(rest, crate::cli::options::JsonSupport::Unsupported) {
                Ok(options) if options.help => {
                    output::out(USAGE);
                    ExitCode::SUCCESS
                }
                Ok(options) => check(&options),
                Err(error) => {
                    output::err(&format!("replen records check: {error}\n\n{USAGE}"));
                    ExitCode::from(2)
                }
            }
        }
        Some(other) => {
            output::err(&format!(
                "replen records: unknown verb `{other}`\n\n{USAGE}"
            ));
            ExitCode::from(2)
        }
    }
}

/// The ADR directory under a workspace root.
fn adr_dir(root: &Path) -> PathBuf {
    root.join(WORKSPACE_MARKER).join("records").join("adr")
}

/// One record the check read, with the four facts the report prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordEntry {
    /// The file name, such as `0001-a-decision.md`.
    pub name: String,
    /// The frontmatter `id`, or `-` when the field is absent.
    pub id: String,
    /// The frontmatter `status`, or `-` when the field is absent.
    pub status: String,
    /// The frontmatter `date`, or `-` when the field is absent.
    pub date: String,
}

/// One defect the check found, tagged with the file and the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordDefect {
    /// The file name the defect belongs to.
    pub name: String,
    /// The field, as the operator would name it.
    pub field: String,
    /// What is wrong, in one sentence.
    pub message: String,
}

/// The whole `records check` answer.
///
/// Built by [`collect`], and read by the CLI's renderer and the daemon's
/// `diagnostics.records` alike, so a row on the sheet and a line in the terminal
/// cannot disagree. A record with no entry in [`Self::defects`] is valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordsCheck {
    /// The directory the records were read from.
    pub directory: PathBuf,
    /// The records that parsed and passed every assertion, in file order.
    pub entries: Vec<RecordEntry>,
    /// Every defect, sorted by file name, the same order the CLI prints.
    pub defects: Vec<RecordDefect>,
    /// How many `.md` files the directory held.
    pub total: usize,
}

impl RecordsCheck {
    /// How many distinct records carry at least one defect.
    #[must_use]
    pub fn malformed(&self) -> usize {
        self.defects
            .iter()
            .map(|defect| defect.name.as_str())
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Whether every record passed.
    #[must_use]
    pub const fn valid(&self) -> bool {
        self.defects.is_empty()
    }
}

/// Why the check could not run at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordsError {
    /// The records directory could not be read.
    Directory(String),
    /// One directory entry could not be read.
    Entry(String),
    /// One record file could not be read.
    Read(String),
}

impl std::fmt::Display for RecordsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(message) | Self::Entry(message) | Self::Read(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl std::error::Error for RecordsError {}

/// Read every record, assert it, and return the report.
///
/// The one function `replen records check` and the daemon both call. It reads the
/// files and nothing else; rendering is the caller's.
///
/// # Errors
///
/// [`RecordsError`] when the directory or a file cannot be read, which is a
/// command that could not run rather than a malformed record.
pub fn collect(root: &Path) -> Result<RecordsCheck, RecordsError> {
    let directory = adr_dir(root);

    // A workspace with no records directory has zero records, which is a valid
    // state and not a command that could not run. The message already said so
    // and the exit code disagreed: it returned 2, the code for "the command
    // could not run", for the one case the sentence called valid. A path that
    // is not a workspace at all is still exit 2, because there the reader
    // really is in the wrong place.
    if !directory.is_dir() && root.join(WORKSPACE_MARKER).is_dir() {
        return Ok(RecordsCheck {
            directory,
            entries: Vec::new(),
            defects: Vec::new(),
            total: 0,
        });
    }

    let entries = std::fs::read_dir(&directory).map_err(|error| {
        // The old sentence said "run from a workspace root, or pass --root",
        // which was wrong in the commonest case: `replen init` creates the marker
        // and the vault and nothing else, so a fresh workspace has no
        // `records/adr` and a reader standing in the right root was told they
        // were in the wrong one. The two cases are different and only one of
        // them is about the root, so they are said apart.
        let hint = if root.join(WORKSPACE_MARKER).is_dir() {
            format!(
                "this workspace has no {}; a workspace with no decision records is \
                 a valid state with zero records, so create the directory to start \
                 one",
                directory.display()
            )
        } else {
            format!(
                "{} is not a workspace root (no {} directory); run from one, or pass \
                 --root <dir>",
                root.display(),
                WORKSPACE_MARKER
            )
        };
        RecordsError::Directory(format!(
            "cannot read {}: {error}\n  {hint}",
            directory.display()
        ))
    })?;

    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            RecordsError::Entry(format!(
                "cannot read an entry in {}: {error}",
                directory.display()
            ))
        })?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            names.push(name.to_owned());
        }
    }
    names.sort();

    let mut documents: Vec<(String, BTreeMap<String, Value>, String)> = Vec::new();
    let mut defects: Vec<(String, Defect)> = Vec::new();

    for name in &names {
        let path = directory.join(name);
        let text = std::fs::read_to_string(&path).map_err(|error| {
            RecordsError::Read(format!("cannot read {}: {error}", path.display()))
        })?;
        match parse_frontmatter(&text) {
            Ok(fields) => documents.push((name.clone(), fields, text)),
            Err(defect) => defects.push((name.clone(), defect)),
        }
    }

    // Links are checked against every id a file *declares*, collected leniently
    // before the strict parse above: a record whose frontmatter is broken is
    // reported once, for its own defect, and not again through every record
    // that points at it. Without this, one unterminated `---` line turns into
    // one defect plus one dangling link per referrer, and the count is a lie.
    let ids: BTreeSet<String> = documents
        .iter()
        .filter_map(|(_, fields, _)| scalar(fields, "id").map(str::to_owned))
        .chain(declared_ids(&directory, &names))
        .collect();

    for (name, fields, text) in &documents {
        for defect in validate(name, fields, text, &ids) {
            defects.push((name.clone(), defect));
        }
    }

    defects.sort_by(|left, right| left.0.cmp(&right.0));

    let entries = documents
        .iter()
        .map(|(name, fields, _)| RecordEntry {
            name: name.clone(),
            id: scalar(fields, "id").unwrap_or("-").to_owned(),
            status: scalar(fields, "status").unwrap_or("-").to_owned(),
            date: scalar(fields, "date").unwrap_or("-").to_owned(),
        })
        .collect();
    let defects = defects
        .into_iter()
        .map(|(name, defect)| RecordDefect {
            name,
            field: defect.field.to_owned(),
            message: defect.message,
        })
        .collect();

    Ok(RecordsCheck {
        directory,
        entries,
        defects,
        total: names.len(),
    })
}

/// Read every record, assert it, and report.
fn check(options: &options::Options) -> ExitCode {
    let report = match collect(&options.root) {
        Ok(report) => report,
        Err(error) => {
            output::err(&format!("replen records check: {error}\n"));
            return ExitCode::from(2);
        }
    };

    if report.valid() {
        let mut text = format!(
            "records check: {} records in {}\n",
            report.total,
            report.directory.display()
        );
        for entry in &report.entries {
            let _ = writeln!(
                text,
                "  {:<10} {:<40} {:<10} {}",
                entry.id, entry.name, entry.status, entry.date
            );
        }
        let _ = writeln!(text, "{} records valid", report.total);
        output::out(&text);
        return ExitCode::SUCCESS;
    }

    let mut text = String::new();
    for defect in &report.defects {
        let _ = writeln!(
            text,
            "replen records check: {}: {}: {}",
            defect.name, defect.field, defect.message
        );
    }
    let _ = writeln!(
        text,
        "records check: {} records, {} malformed",
        report.total,
        report.malformed()
    );
    output::err(&text);
    ExitCode::from(1)
}

/// Parse the YAML subset a record's frontmatter is written in.
///
/// The subset is deliberately small and the parser refuses what it does not
/// understand instead of guessing: `key: value`, `key: [a, b]`, and `key:`
/// followed by indented `- item` lines. A record that needs more than that is a
/// change to the record format, not a quiet extension here.
fn parse_frontmatter(text: &str) -> Result<BTreeMap<String, Value>, Defect> {
    let mut lines = text.lines();

    let opening = lines
        .next()
        .ok_or_else(|| Defect::new("frontmatter", "the file is empty"))?;
    if opening.trim_end() != "---" {
        return Err(Defect::new(
            "frontmatter",
            "the file does not open with a `---` line",
        ));
    }

    let mut fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut open_key: Option<String> = None;
    let mut closed = false;

    for (offset, line) in lines.enumerate() {
        let number = offset + 2;
        let trimmed = line.trim_end();

        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.trim().is_empty() {
            continue;
        }

        if let Some(item) = trimmed.trim_start().strip_prefix("- ") {
            let Some(key) = open_key.as_ref() else {
                return Err(Defect::new(
                    "frontmatter",
                    format!("line {number}: a list item with no key above it"),
                ));
            };
            let Value::List(items) = fields
                .entry(key.clone())
                .or_insert_with(|| Value::List(Vec::new()))
            else {
                return Err(Defect::new(
                    "frontmatter",
                    format!("line {number}: a list item follows the scalar value of `{key}`"),
                ));
            };
            items.push(unquote(item));
            continue;
        }

        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(Defect::new(
                "frontmatter",
                format!(
                    "line {number}: `{}` is neither `key: value` nor a list item",
                    trimmed.trim()
                ),
            ));
        };
        let key = key.trim().to_owned();
        if key.is_empty() {
            return Err(Defect::new(
                "frontmatter",
                format!("line {number}: a value with no key before it"),
            ));
        }

        let value = value.trim();
        if value.is_empty() {
            open_key = Some(key.clone());
            fields.insert(key, Value::List(Vec::new()));
        } else if let Some(inner) = value
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            open_key = None;
            fields.insert(key, Value::List(split_inline(inner)));
        } else {
            open_key = None;
            fields.insert(key, Value::Scalar(unquote(value)));
        }
    }

    if !closed {
        return Err(Defect::new(
            "frontmatter",
            "no closing `---` line before the end of the file",
        ));
    }

    Ok(fields)
}

/// Split the inside of `[a, b]`.
fn split_inline(inner: &str) -> Vec<String> {
    inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(unquote)
        .collect()
}

/// Strip one pair of matching quotes, if there is one.
fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    let paired = trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')));
    if paired {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// A field's scalar value, when it has one.
fn scalar<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    match fields.get(key) {
        Some(Value::Scalar(value)) => Some(value.as_str()),
        _ => None,
    }
}

/// Every `id:` a file declares, found without requiring the file to parse.
///
/// This is the lenient half of link checking: it looks for one line, in the
/// frontmatter, and never asks whether the rest of the document is well formed.
/// A file with no readable id contributes nothing, and the referrers to it are
/// reported as dangling - which is true, since nothing declares that id.
fn declared_ids(directory: &std::path::Path, names: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for name in names {
        let Ok(text) = std::fs::read_to_string(directory.join(name)) else {
            continue;
        };
        let mut lines = text.lines();
        if lines.next().map(str::trim_end) != Some("---") {
            continue;
        }
        for line in lines {
            let trimmed = line.trim_end();
            if trimmed == "---" {
                break;
            }
            if let Some(value) = trimmed.strip_prefix("id:") {
                let value = unquote(value);
                if !value.is_empty() {
                    ids.push(value);
                }
                break;
            }
        }
    }
    ids
}

/// A field's list value; a single scalar counts as a list of one.
fn list(fields: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    match fields.get(key) {
        Some(Value::List(items)) => items.clone(),
        Some(Value::Scalar(value)) if !value.is_empty() => vec![value.clone()],
        _ => Vec::new(),
    }
}

/// The `## ` headings the body carries, in order.
fn headings(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim_end().strip_prefix("## "))
        .map(str::to_owned)
        .collect()
}

/// The id the file name demands.
fn expected_id(name: &str) -> Result<String, Defect> {
    let stem = name
        .strip_suffix(".md")
        .ok_or_else(|| Defect::new("file name", format!("`{name}` is not a `.md` file")))?;
    let (digits, slug) = stem.split_once('-').ok_or_else(|| {
        Defect::new(
            "file name",
            format!("`{name}` is not `NNNN-<slug>.md`, so no id can be derived from it"),
        )
    })?;
    if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_digit()) || slug.is_empty() {
        return Err(Defect::new(
            "file name",
            format!("`{name}` is not `NNNN-<slug>.md`, so no id can be derived from it"),
        ));
    }
    Ok(format!("ADR-{digits}"))
}

/// Whether a value is an ISO `YYYY-MM-DD` calendar date.
fn is_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    let shaped = bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    if !shaped {
        return false;
    }

    let year: u32 = value[0..4].parse().unwrap_or(0);
    let month: u32 = value[5..7].parse().unwrap_or(0);
    let day: u32 = value[8..10].parse().unwrap_or(0);

    let last_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => return false,
    };

    (1..=last_day).contains(&day)
}

/// Every defect in one record.
fn validate(
    name: &str,
    fields: &BTreeMap<String, Value>,
    text: &str,
    ids: &BTreeSet<String>,
) -> Vec<Defect> {
    let mut defects = Vec::new();

    match expected_id(name) {
        Err(defect) => defects.push(defect),
        Ok(expected) => match scalar(fields, "id") {
            None => defects.push(Defect::new("id", "missing")),
            Some(actual) if actual != expected => defects.push(Defect::new(
                "id",
                format!("`{actual}` does not match the file name, which says `{expected}`"),
            )),
            Some(_) => {}
        },
    }

    match scalar(fields, "status") {
        None => defects.push(Defect::new("status", "missing")),
        Some(status) if !STATUSES.contains(&status) => defects.push(Defect::new(
            "status",
            format!("`{status}` is not one of {}", STATUSES.join(", ")),
        )),
        Some(_) => {}
    }

    match scalar(fields, "date") {
        None => defects.push(Defect::new("date", "missing")),
        Some(date) if !is_iso_date(date) => defects.push(Defect::new(
            "date",
            format!("`{date}` is not an ISO `YYYY-MM-DD` date"),
        )),
        Some(_) => {}
    }

    let present = headings(text);
    for section in SECTIONS {
        if !present.iter().any(|heading| heading == section) {
            defects.push(Defect::new("sections", format!("missing `## {section}`")));
        }
    }

    for key in ["supersedes", "superseded_by"] {
        for target in list(fields, key) {
            if !ids.contains(&target) {
                defects.push(Defect::new(
                    key,
                    format!("`{target}` names no record in this directory"),
                ));
            }
        }
    }

    defects
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: &str = "\
---
id: ADR-0001
title: A record
status: accepted
date: 2026-11-20
supersedes: []
superseded_by: []
---

# ADR-0001: A record

## Context

Because.

## Decision

This.

## Consequences

That.

## Alternatives considered

Nothing.
";

    fn fields(text: &str) -> Result<BTreeMap<String, Value>, Defect> {
        parse_frontmatter(text)
    }

    #[test]
    fn the_subset_parses_a_scalar_and_an_empty_list() -> Result<(), Defect> {
        let fields = fields(RECORD)?;
        assert_eq!(scalar(&fields, "id"), Some("ADR-0001"));
        assert_eq!(scalar(&fields, "status"), Some("accepted"));
        assert_eq!(list(&fields, "supersedes"), Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn an_inline_list_is_split_and_unquoted() -> Result<(), Defect> {
        let fields = fields("---\nsupersedes: [ADR-0002, \"ADR-0003\"]\n---\n")?;
        assert_eq!(
            list(&fields, "supersedes"),
            vec!["ADR-0002".to_owned(), "ADR-0003".to_owned()]
        );
        Ok(())
    }

    #[test]
    fn a_block_list_is_collected_under_its_key() -> Result<(), Defect> {
        let fields =
            fields("---\nsupersedes:\n  - ADR-0002\n  - ADR-0003\nstatus: proposed\n---\n")?;
        assert_eq!(
            list(&fields, "supersedes"),
            vec!["ADR-0002".to_owned(), "ADR-0003".to_owned()]
        );
        assert_eq!(scalar(&fields, "status"), Some("proposed"));
        Ok(())
    }

    #[test]
    fn a_file_without_a_closing_line_is_refused() {
        let Err(defect) = fields("---\nid: ADR-0001\n") else {
            panic!("an unterminated frontmatter must be refused");
        };
        assert_eq!(defect.field, "frontmatter");
        assert!(defect.message.contains("closing"), "{}", defect.message);
    }

    #[test]
    fn the_id_must_match_the_file_name() -> Result<(), Defect> {
        let fields = fields(RECORD)?;
        let ids = BTreeSet::new();
        let defects = validate("0002-other.md", &fields, RECORD, &ids);
        assert!(
            defects
                .iter()
                .any(|defect| defect.field == "id" && defect.message.contains("ADR-0001")),
            "{defects:?}"
        );
        Ok(())
    }

    #[test]
    fn a_status_outside_the_closed_set_is_refused() -> Result<(), Defect> {
        let text = RECORD.replace("status: accepted", "status: draft");
        let fields = fields(&text)?;
        let defects = validate("0001-a-record.md", &fields, &text, &BTreeSet::new());
        assert!(
            defects
                .iter()
                .any(|defect| defect.field == "status" && defect.message.contains("draft")),
            "{defects:?}"
        );
        Ok(())
    }

    #[test]
    fn a_missing_section_is_named() -> Result<(), Defect> {
        let text = RECORD.replace("## Consequences", "## Results");
        let fields = fields(&text)?;
        let defects = validate("0001-a-record.md", &fields, &text, &BTreeSet::new());
        assert!(
            defects.iter().any(|defect| defect.field == "sections"
                && defect.message.contains("Consequences")),
            "{defects:?}"
        );
        Ok(())
    }

    #[test]
    fn a_supersedes_link_must_resolve() -> Result<(), Defect> {
        let text = RECORD.replace("supersedes: []", "supersedes: [ADR-0099]");
        let fields = fields(&text)?;
        let mut ids = BTreeSet::new();
        ids.insert("ADR-0001".to_owned());
        let defects = validate("0001-a-record.md", &fields, &text, &ids);
        assert!(
            defects
                .iter()
                .any(|defect| defect.field == "supersedes" && defect.message.contains("ADR-0099")),
            "{defects:?}"
        );
        Ok(())
    }

    #[test]
    fn a_superseded_by_link_must_resolve() -> Result<(), Defect> {
        let text = RECORD.replace("superseded_by: []", "superseded_by: [ADR-0099]");
        let fields = fields(&text)?;
        let mut ids = BTreeSet::new();
        ids.insert("ADR-0001".to_owned());
        let defects = validate("0001-a-record.md", &fields, &text, &ids);
        assert!(
            defects.iter().any(
                |defect| defect.field == "superseded_by" && defect.message.contains("ADR-0099")
            ),
            "{defects:?}"
        );
        Ok(())
    }

    #[test]
    fn a_valid_record_has_no_defects() -> Result<(), Defect> {
        let fields = fields(RECORD)?;
        let mut ids = BTreeSet::new();
        ids.insert("ADR-0001".to_owned());
        let defects = validate("0001-a-record.md", &fields, RECORD, &ids);
        assert!(defects.is_empty(), "{defects:?}");
        Ok(())
    }

    #[test]
    fn iso_dates_are_shape_and_calendar() {
        assert!(is_iso_date("2026-11-20"));
        assert!(is_iso_date("2024-02-29"));
        assert!(!is_iso_date("2026-02-30"));
        assert!(!is_iso_date("2026-13-01"));
        assert!(!is_iso_date("2026-1-1"));
        assert!(!is_iso_date("20 November 2026"));
    }

    #[test]
    fn a_file_name_outside_the_pattern_has_no_id() {
        let Err(defect) = expected_id("architecture.md") else {
            panic!("a name without the numeric prefix must be refused");
        };
        assert_eq!(defect.field, "file name");
    }
}
