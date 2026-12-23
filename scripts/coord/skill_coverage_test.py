#!/usr/bin/env python3
"""Tests for the skill coverage exporter.

The exporter is the half of the matrix that reads the board, so the cases here
are the ones that would make the trace set lie:

- an item that never ran is not a session (a queue must not inflate coverage);
- the `Task level:` boilerplate is not prose, and the title is;
- the file is the same bytes twice, and its header counts its own lines;
- a board with nothing recorded is refused rather than written as empty.

No network, no model, no cargo: the exporter is a pure function of the board.

Usage
    python3 scripts/coord/skill_coverage_test.py [-v]

Exit codes
    0  every case passed
    1  a case failed
    2  the tests could not run
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import shutil
import sys
import tempfile
import traceback
from pathlib import Path

HERE = Path(__file__).resolve().parent

_spec = importlib.util.spec_from_file_location(
    "skill_coverage", HERE / "skill_coverage.py"
)
if _spec is None or _spec.loader is None:  # the file is beside this one
    missing = f"cannot load {HERE / 'skill_coverage.py'}"
    raise SystemExit(missing)
skill_coverage = importlib.util.module_from_spec(_spec)
sys.modules["skill_coverage"] = skill_coverage
_spec.loader.exec_module(skill_coverage)

VERBOSE = False

ITEM = """---
id: X1.1
title: A recorded session
milestone: M1
kind: implement
state: closed
skills: [graph-modeling, technical-writing]
scope: ["crates/automata-graph/src/**", "docs/**"]
commit: 0123456789abcdef0123456789abcdef01234567
---

# X1.1 - A recorded session

Task level: M (weight 2). Work level: high.

The first paragraph of the task, which is the prose the session was given.

## Work

More prose that the trace may carry.
"""

OPEN_ITEM = """---
id: X1.2
title: A planned session
milestone: M1
kind: implement
state: open
skills: [graph-modeling]
scope: ["crates/automata-graph/src/**"]
---

# X1.2 - A planned session

Task level: M (weight 2). Work level: high.

This item has not run, so it is not a session.
"""


def board(root: Path, *items: str) -> Path:
    """Build a workspace root holding the given item files."""
    todo = root / ".automata" / "todo"
    todo.mkdir(parents=True, exist_ok=True)
    for index, body in enumerate(items):
        (todo / f"X1.{index + 1}.md").write_text(body, encoding="utf-8")
    return root


def case_one_session_per_recorded_item() -> None:
    root = Path(tempfile.mkdtemp(prefix="skill-coverage-"))
    try:
        board(root, ITEM, OPEN_ITEM)
        path, text = skill_coverage.export(root)
        assert path == root / skill_coverage.TRACES, path
        lines = text.splitlines()
        header = json.loads(lines[0])
        assert header["sessions"] == 1, header
        assert header["format"] == skill_coverage.FORMAT, header
        assert len(lines) == 2, lines
        trace = json.loads(lines[1])
        assert trace["id"] == "X1.1", trace
        assert trace["skills"] == ["graph-modeling", "technical-writing"], trace
        assert trace["paths"] == ["crates/automata-graph/src/**", "docs/**"], trace
        assert trace["labels"] == ["kind/implement", "milestone/M1"], trace
        assert trace["task"].startswith("A recorded session"), trace
        assert "Task level:" not in trace["task"], trace
        assert "The first paragraph" in trace["task"], trace
    finally:
        shutil.rmtree(root)


def case_the_export_is_the_same_bytes_twice() -> None:
    root = Path(tempfile.mkdtemp(prefix="skill-coverage-"))
    try:
        board(root, ITEM)
        _, first = skill_coverage.export(root)
        _, second = skill_coverage.export(root)
        assert first == second, "the exporter is not deterministic"
        assert first.endswith("\n"), first
    finally:
        shutil.rmtree(root)


def case_an_empty_board_is_refused() -> None:
    root = Path(tempfile.mkdtemp(prefix="skill-coverage-"))
    try:
        board(root, OPEN_ITEM)
        try:
            skill_coverage.export(root)
        except skill_coverage.ExportError:
            return
        raise AssertionError("a board with no recorded session must be refused")
    finally:
        shutil.rmtree(root)


def case_a_missing_workspace_is_refused() -> None:
    root = Path(tempfile.mkdtemp(prefix="skill-coverage-"))
    try:
        try:
            skill_coverage.export(root)
        except skill_coverage.ExportError:
            return
        raise AssertionError("a root with no workspace must be refused")
    finally:
        shutil.rmtree(root)


def case_the_task_text_is_bounded() -> None:
    front = {"title": "A title"}
    body = "\n# X - heading\n\nTask level: M.\n\n" + ("word " * 400)
    text = skill_coverage.task_text(front, body)
    assert len(text) <= skill_coverage.TASK_LIMIT, len(text)
    assert text.startswith("A title word word"), text
    assert "Task level" not in text, text
    assert "# X" not in text, text


CASES = [
    ("one session per recorded item", case_one_session_per_recorded_item),
    ("the export is the same bytes twice", case_the_export_is_the_same_bytes_twice),
    ("an empty board is refused", case_an_empty_board_is_refused),
    ("a missing workspace is refused", case_a_missing_workspace_is_refused),
    ("the task text is bounded", case_the_task_text_is_bounded),
]


def main(argv: list[str]) -> int:
    global VERBOSE
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("-v", "--verbose", action="store_true")
    options = parser.parse_args(argv[1:])
    VERBOSE = options.verbose
    failures = 0
    for name, case in CASES:
        try:
            case()
        except Exception:  # noqa: BLE001 (a case's crash is a failure)
            failures += 1
            print(f"FAIL  {name}")
            traceback.print_exc()
        else:
            if VERBOSE:
                print(f"ok    {name}")
    if failures:
        print(f"\n{failures} of {len(CASES)} case(s) failed")
        return 1
    print(f"OK  {len(CASES)} cases")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
