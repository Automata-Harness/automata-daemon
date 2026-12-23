#!/usr/bin/env python3
"""Export the skill trace set and keep the coverage report current.

`automata_skills::coverage` answers "do we have skills for almost all use cases"
from four inputs: a trace set of recorded sessions, the class rules, the
installed catalog and the clean-room material. Three of those are files this
tree already keeps. The trace set is the one that has to be exported, and this
script is the exporter, because the board is the harness's own record of what
work ran: an item's title and prose are the task, its `skills:` field is the
skill the session named, and its `scope` is the paths the work touched.

The split is deliberate. The board is read here, by the board's own parser, so
`automata-skills` never depends on `.automata/todo/`; the decision is in Rust, so the
matrix has one implementation and the gate runs it.

`--write` refreshes the snapshot and the report, and the diff is the review.
`--check` is the gate's question: is the committed report what the committed
trace set, the catalog and the rules render? It runs the Rust test that
regenerates the report in memory and compares it byte for byte.

A snapshot, not a live query. Closing a work item changes the board but not
the trace set, so a merge does not redden the gate; refreshing the snapshot is
a coordinator act, and the report names the snapshot's hash so two runs are
comparable.

Usage
    python3 scripts/coord/skill_coverage.py --write
    python3 scripts/coord/skill_coverage.py --check

Exit codes follow the gate convention: 0 clean, 1 a violation, 2 could not run
(no cargo, or a board with no recorded session to export).
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from dispatch import BoardError, parse_front_matter  # noqa: E402
from workspace import workspace_dir  # noqa: E402

# The trace set the Rust matrix reads. Kept beside the report it feeds.
TRACES = Path("docs/_meta/skill-traces.jsonl")

# The header line's format marker, mirrored from `coverage::TRACES_FORMAT`.
FORMAT = "automata-skill-coverage-traces 1"

# How much of a session's prose the matrix carries. The task text is read by the
# class words and by the trigger check, and both are content-word matches: 300
# characters is several paragraphs of titles and lead sentences, and a bound
# keeps the committed snapshot reviewable.
TASK_LIMIT = 300

# The crate and the test file that own the decision.
CRATE = "automata-skills"
TEST = "coverage_report"
CHECK_TEST = "the_committed_report_is_current"
WRITE_TEST = "write_the_report"

# The two files under the workspace's `todo/` that are not items.
NOT_ITEMS = ("INDEX.md", "SPEC.md")


class ExportError(Exception):
    """The board cannot answer, so there is nothing to write."""


def task_text(front: dict[str, object], body: str) -> str:
    """Build the prose a session was given: its title and the lead of its body.

    A work item's body starts with its own heading, then a `Task level:` line
    the board writes, then the prose. The heading and the boilerplate are
    dropped rather than carried into every trace, and the rest is taken in
    order until `TASK_LIMIT`: the first section alone is often a title line
    ("## Task" then one sentence), and a trigger needs words to match.
    """
    lines: list[str] = []
    length = 0
    for raw in body.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith(("#", "Task level:")):
            continue
        lines.append(stripped)
        length += len(stripped) + 1
        if length >= TASK_LIMIT:
            break
    title = str(front.get("title") or "").strip()
    text = " ".join([title, *lines]).strip()
    if len(text) <= TASK_LIMIT:
        return text
    cut = text[:TASK_LIMIT]
    space = cut.rfind(" ")
    return (cut[:space] if space > 0 else cut).rstrip()


def item_trace(path: Path) -> dict[str, object] | None:
    """One trace, or None for an item that never ran.

    An item with no `commit` and no `closed` state did not run: it is a plan,
    not a session, and counting it would let a queue inflate the coverage
    target it has not yet tested.
    """
    front, body = parse_front_matter(path)
    if "commit" not in front and front.get("state") != "closed":
        return None
    item = str(front.get("id") or path.stem)
    skills = front.get("skills") or []
    if isinstance(skills, str):
        skills = [skills]
    scope = front.get("scope") or []
    if isinstance(scope, str):
        scope = [scope]
    labels: list[str] = []
    for key in ("kind", "milestone"):
        value = front.get(key)
        if isinstance(value, str) and value.strip():
            labels.append(f"{key}/{value.strip()}")
    return {
        "id": item,
        "task": task_text(front, body),
        "skills": sorted({str(skill) for skill in skills}),
        "paths": sorted({str(entry) for entry in scope}),
        "labels": sorted(labels),
    }


def traces(todo: Path) -> list[dict[str, object]]:
    """Every recorded session on the board, in id order."""
    rows: list[dict[str, object]] = []
    for path in sorted(todo.glob("*.md")):
        if path.name in NOT_ITEMS:
            continue
        trace = item_trace(path)
        if trace is not None:
            rows.append(trace)
    rows.sort(key=lambda row: str(row["id"]))
    return rows


def render(rows: list[dict[str, object]]) -> str:
    """Render the canonical trace file: a header line and one line per session."""
    header = {"format": FORMAT, "sessions": len(rows)}
    lines = [json.dumps(header, sort_keys=True, separators=(",", ":"))]
    lines.extend(json.dumps(row, sort_keys=True, separators=(",", ":")) for row in rows)
    return "\n".join(lines) + "\n"


def export(root: Path) -> tuple[Path, str]:
    """Return the trace file's path and bytes for the board under `root`.

    Raises `ExportError` when the board cannot answer: no workspace directory,
    a malformed item, or no recorded session at all. An empty trace set is
    refused rather than written, because a report computed from nothing would
    read as "nothing is missing".
    """
    workspace = workspace_dir(root)
    if workspace is None:
        missing = f"no workspace directory under {root}"
        raise ExportError(missing)
    try:
        rows = traces(workspace / "todo")
    except BoardError as error:
        raise ExportError(str(error)) from error
    if not rows:
        empty = "the board records no session with a commit, so the trace set would be empty"
        raise ExportError(empty)
    return root / TRACES, render(rows)


def cargo(args: list[str]) -> int:
    """Run a cargo test target from the repository root, mapping its exit code."""
    program = shutil.which("cargo")
    if program is None:
        print(
            "skill coverage: cargo is not on PATH, so the report cannot be regenerated",
            file=sys.stderr,
        )
        return 2
    completed = subprocess.run([program, *args], cwd=ROOT, check=False)
    if completed.returncode == 0:
        return 0
    return 1


def run_test(test: str, *, ignored: bool) -> int:
    """Run one test of the report suite by exact name."""
    args = ["test", "-p", CRATE, "--locked", "--test", TEST, "--", "--exact"]
    if ignored:
        args.append("--ignored")
    args.append(test)
    return cargo(args)


def write(root: Path) -> int:
    """Refresh the trace snapshot, then the report."""
    try:
        path, text = export(root)
    except ExportError as error:
        print(f"skill coverage: {error}", file=sys.stderr)
        return 2
    current = path.read_text(encoding="utf-8") if path.exists() else None
    if current != text:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        print(f"skill coverage: wrote {TRACES} ({text.count(chr(10)) - 1} sessions)")
    code = run_test(WRITE_TEST, ignored=True)
    if code == 0:
        print("skill coverage: report regenerated; review the diff")
    return code


def check(root: Path) -> int:
    """Answer whether the committed report is what the committed inputs render."""
    path = root / TRACES
    if not path.exists():
        print(f"skill coverage: {TRACES} is missing; run --write", file=sys.stderr)
        return 1
    code = run_test(CHECK_TEST, ignored=False)
    if code == 0:
        print(f"skill coverage: {TRACES} and the report agree")
    return code


def main(argv: list[str]) -> int:
    """Parse the arguments and run one of the two modes."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    group = parser.add_mutually_exclusive_group()
    group.add_argument(
        "--write", action="store_true", help="refresh the traces and the report"
    )
    group.add_argument(
        "--check", action="store_true", help="fail when the report has drifted"
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="the checkout to read and write (default: this one)",
    )
    options = parser.parse_args(argv[1:])
    root = options.root.resolve()
    if options.write:
        return write(root)
    return check(root)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
