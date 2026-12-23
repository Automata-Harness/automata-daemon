#!/usr/bin/env python3
"""Tests for the evidence classifier.

The classifier decides whether a command proved anything. A classifier that
says PASS to everything is the defect it exists to catch, so the cases below are
the ones that have actually fooled this repository:

- a cargo test filter that matches no test (exit 0, "running 0 tests")
- a stub binary that prints a line and exits 0
- a suite that is entirely `#[ignore]`d
- a command that printed nothing at all

and, per kind of work, the evidence that is green and about the wrong thing:

- a `fix` whose evidence is the suite that already passed before the fix
- a `docs` item whose evidence is the whole workspace suite

Usage
    python3 scripts/coord/evidence_test.py [-v]

Exit codes
    0  all cases pass
    1  a case failed
    2  the tests could not run
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import os
import shutil
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent

_spec = importlib.util.spec_from_file_location("evidence", HERE / "evidence.py")
if _spec is None or _spec.loader is None:  # the file is beside this one
    raise SystemExit(f"cannot load {HERE / 'evidence.py'}")
evidence = importlib.util.module_from_spec(_spec)
sys.modules["evidence"] = evidence
_spec.loader.exec_module(evidence)

VERBOSE = False

# (command, output, exit code, expected verdict, why)
CASES: list[tuple[str, str, int, str, str]] = [
    # --- a real pass
    (
        "cargo test -p automata-tools --locked",
        "running 31 tests\ntest result: ok. 31 passed; 0 failed; 0 ignored\n",
        0,
        evidence.PASS,
        "a suite that ran and passed",
    ),
    (
        "cargo test -p automata-store --locked --test replay",
        "running 7 tests\ntest result: ok. 7 passed; 0 failed; 1 ignored\n",
        0,
        evidence.PASS,
        "one ignored test beside seven that ran is fine",
    ),
    # --- the three ways a green light proves nothing
    (
        "cargo test -p automata-tools --locked -- no_such_test",
        "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\n",
        0,
        evidence.VACUOUS,
        "a filter that matches nothing",
    ),
    (
        "cargo run -q -p automata-cli -- records check",
        "automata-cli: not implemented yet\n",
        0,
        evidence.VACUOUS,
        "a stub that ignores its arguments",
    ),
    (
        "cargo test -p automata-store --locked -- live_suite",
        "running 4 tests\ntest result: ok. 0 passed; 0 failed; 4 ignored\n",
        0,
        evidence.VACUOUS,
        "a suite that is entirely ignored",
    ),
    (
        "cargo run -q -p automata-cli -- doctor",
        "",
        0,
        evidence.VACUOUS,
        "a command that printed nothing",
    ),
    (
        "cargo test -p automata-tools --locked",
        "warning: unused\n",
        0,
        evidence.VACUOUS,
        "no test binary reported a count",
    ),
    # --- honest failures
    (
        "cargo test -p automata-store --locked",
        "running 3 tests\ntest result: FAILED. 2 passed; 1 failed\n",
        101,
        evidence.FAIL,
        "a failing test",
    ),
    (
        "bash scripts/gates/offline.sh",
        "FAIL  lint\n",
        1,
        evidence.FAIL,
        "a red gate",
    ),
    # --- non-cargo commands
    (
        "bash scripts/gates/offline.sh",
        "OK  offline gate clean\n",
        0,
        evidence.PASS,
        "a script that exits 0 with output",
    ),
    (
        "bash scripts/gates/live.sh",
        "CANNOT RUN  AUTOMATA_LIVE is not 1\n",
        2,
        evidence.FAIL,
        "a gate that could not run is not a pass",
    ),
]


def kind_cases() -> tuple[int, int]:
    """Return the kind's evidence rule, which is the property the item is judged on.

    Two of these are the whole point of the field, and each one goes red the
    moment its rule is deleted from `evidence.kind_lines`:

    - a `fix` item with no mutation in its evidence is VACUOUS, because "the
      tests pass" is exactly what the defect already did;
    - a `docs` item whose evidence runs the whole workspace suite is VACUOUS,
      because a document change is not proven by a test that passed before it.

    The item is built rather than read off the real board: a test that depended
    on some item's current evidence would stop testing the rule the day that
    item was re-briefed.

    Returns `(failures, assertions)` rather than `failures` alone, because the
    total in the summary is otherwise a number declared by hand beside a list
    that grows: it said 13 while 12 ran.
    """
    failures = 0
    assertions = 0

    def check(
        why: str, expected: list[str], item_kind: str, commands: list[str]
    ) -> None:
        nonlocal failures, assertions
        assertions += 1
        item = SimpleNamespace(
            id="T1", kind=item_kind, evidence=[{"cmd": c} for c in commands]
        )
        got = [line.verdict for line in evidence.kind_lines(item)]
        if got == expected:
            if VERBOSE:
                print(f"ok    kind: {why}")
            return
        failures += 1
        print(f"FAIL  kind: {why}")
        print(f"      expected {expected}, got {got}")

    vacuous = [evidence.VACUOUS]
    fine: list[str] = []

    # The two the item names.
    check(
        "a fix with no mutation is vacuous",
        vacuous,
        "fix",
        ["cargo test -p automata-plan --locked", "bash scripts/gates/offline.sh"],
    )
    check(
        "a docs item whose evidence is the workspace suite is vacuous",
        vacuous,
        "docs",
        ["cargo test --workspace --locked"],
    )
    check(
        "a docs item whose evidence is the offline gate is vacuous too",
        vacuous,
        "docs",
        ["bash scripts/gates/offline.sh"],
    )
    # `cargo doc` builds documentation; it reads no project document. The rule
    # used to match "doc" as a substring, so this passed - H8.8 was a `docs`
    # item whose evidence read nothing.
    check(
        "a docs item whose only check is cargo doc is vacuous",
        vacuous,
        "docs",
        ["cargo doc --no-deps -p automata-cli"],
    )
    check(
        "a docs item whose only check is the doc-test runner is vacuous",
        vacuous,
        "docs",
        ["cargo test -p automata-cli --doc"],
    )

    # And the shapes that must not be condemned, because a rule that fails every
    # item is a rule people work around.
    #
    # The `docs` shapes are not here: a line that only *names* a document is
    # accepted by a text match, and a case that asserts only the text match is
    # green while the named command does nothing. `document_cases` drives those
    # through `main` on a command that really reads the file.
    check(
        "a fix naming its mutation passes the kind rule",
        fine,
        "fix",
        [
            "revert the guard, show test_guard red, restore it: cargo test -p automata-plan"
        ],
    )
    check(
        "a test with the mutation its new test catches passes",
        fine,
        "test",
        ["mutation: break the ordering, new test goes red, restore"],
    )
    check(
        "an implement item needs no extra marker",
        fine,
        "implement",
        ["cargo test -p automata-plan --locked"],
    )
    check(
        "a migrate item needs no extra marker",
        fine,
        "migrate",
        ["cargo test -p automata-plan --locked -- migration"],
    )
    check(
        "an audit naming a verdict passes",
        fine,
        "audit",
        ["artifact: target/audit/A6.7-verdict.md"],
    )
    check(
        "an audit naming only a commit is vacuous",
        vacuous,
        "audit",
        ["git show --stat abc1234"],
    )
    check(
        "a conflict with the gate on the merged tree passes",
        fine,
        "conflict",
        ["bash scripts/gates/offline.sh"],
    )

    # The rule is wired, not merely defined, and `document_cases` proves it by
    # driving `main`: a `docs` item whose command reads nothing must come back
    # refused. This function used to grep `main`'s source for `kind_lines(item)`,
    # and a call whose result is thrown away satisfied that grep.
    return failures, assertions


def remove_fixture(root: Path, name: str) -> None:
    """Remove a fixture, and say so if it cannot.

    `shutil.rmtree(..., ignore_errors=True)` is how this harness leaked 2.4 GiB
    into /tmp over a hundred runs: a directory it could not remove was a
    directory nobody heard about. A cleanup that cannot remove its fixture is
    the same defect as a test that asserts nothing, so this raises with the
    path, and `routing_cases` reports that as a failed check rather than a note.
    """
    if not root.exists():
        return
    try:
        shutil.rmtree(root)
    except OSError as error:
        raise AssertionError(
            f"{name}: the fixture at {root} could not be removed: {error}"
        ) from error


def drive(*argv: str) -> tuple[int, str]:
    """Run `evidence.main` over one item and return its exit code and output.

    The routing and document cases drive `main` rather than grep its source: a
    grep passes on a branch that sends a run to a directory that cannot exist,
    and on a call whose result is thrown away.
    """
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
        code = evidence.main(list(argv))
    return int(code), out.getvalue()


def routing_cases() -> tuple[int, int]:
    """Where the tool decides to run, which is a correctness question.

    An item in review has its code in its lane and not yet on automata/dev. Running its
    evidence on automata/dev reports VACUOUS for work that is fine, which is a false
    negative in the tool whose whole job is finding false positives.

    A kind that takes no lane is the exception: an audit lands no code, so its
    in-review state is exactly when a reviewer needs the tool and there is no
    lane to run in. The rule used to be `state == in-review -> lane`, with no
    exception, so the tool exited 2 on the one item it was asked about.

    These cases drive `main`, not its source. The checks this function used to
    make grepped `main` for the strings `STATE_IN_REVIEW` and `worktrees`, so
    they passed on the branch that sent an in-review audit to a directory that
    cannot exist.

    Counted, for the same reason `kind_cases` counts: the summary used to add a
    literal 4 for these and the literal drifted away from the list.
    """
    failures = 0
    checks = 0
    root = Path(tempfile.mkdtemp(prefix="routing-", dir=scratch_root()))
    lane = root / ".automata" / "worktrees" / "LANE"
    explicit = root / "elsewhere"
    try:
        write_routing_item(
            root,
            "AUD",
            "audit",
            "in-review",
            "pwd > audit-cwd.txt; echo verdict: pass",
        )
        write_routing_item(
            root,
            "LANE",
            "implement",
            "in-review",
            "pwd > lane-cwd.txt; echo implement ran",
        )
        lane.mkdir(parents=True)
        explicit.mkdir(parents=True)

        real_board_root = evidence.dispatch.board_root
        real_repo_root = evidence.dispatch.repo_root
        evidence.dispatch.board_root = lambda: root
        evidence.dispatch.repo_root = lambda: root
        try:
            # 1-2. An in-review audit has no lane: it runs on the board root.
            checks += 1
            code, text = drive("AUD")
            if code != 0:
                failures += 1
                print("FAIL  routing: an in-review audit exits 0")
                print(f"      exit {code}: {text.strip()}")
            elif VERBOSE:
                print("ok    routing: an in-review audit exits 0")

            checks += 1
            marker = root / "audit-cwd.txt"
            where = (
                marker.read_text(encoding="utf-8").strip() if marker.is_file() else ""
            )
            if not marker.is_file() or Path(where).resolve() != root.resolve():
                failures += 1
                print("FAIL  routing: an in-review audit runs on the board root")
                print(f"      the command ran in {where!r}, not {str(root)!r}")
            elif VERBOSE:
                print("ok    routing: an in-review audit runs on the board root")

            # 3. A lane item in review still runs in its lane.
            checks += 1
            code, text = drive("LANE")
            marker = lane / "lane-cwd.txt"
            if code != 0 or not marker.is_file():
                failures += 1
                print("FAIL  routing: an in-review lane item runs in its lane")
                print(f"      exit {code}: {text.strip()}")
            elif VERBOSE:
                print("ok    routing: an in-review lane item runs in its lane")

            # 4. An explicit --in wins over both.
            checks += 1
            code, text = drive("LANE", "--in", str(explicit))
            marker = explicit / "lane-cwd.txt"
            if code != 0 or not marker.is_file():
                failures += 1
                print("FAIL  routing: an explicit --in wins")
                print(f"      exit {code}: {text.strip()}")
            elif VERBOSE:
                print("ok    routing: an explicit --in wins")
        finally:
            evidence.dispatch.board_root = real_board_root
            evidence.dispatch.repo_root = real_repo_root
    finally:
        checks += 1
        try:
            remove_fixture(root, "routing")
        except AssertionError as error:
            failures += 1
            print("FAIL  routing: the fixture is removed")
            print(f"      {error}")
    return failures, checks


def document_cases() -> tuple[int, int]:
    """Return the `docs` rule, driven by commands that really read a document.

    Two cases here used to name `python3 scripts/gates/records.sh
    docs/skills.md` and `python3 scripts/gates/records.sh --check-readme`, and
    assert the rule accepted the line. `records.sh` is `#!/bin/sh` and reads no
    argv: under `python3` it is a SyntaxError, and it runs `records check`,
    which reads the ADRs and never `docs/skills.md`. Neither case could fail,
    and both stayed green with the script deleted - H8.52's reviewer showed it.
    A case that cannot fail is not a case.

    What a case can honestly assert is the run. Each item below names a
    document in the fixture root and greps it, and the marker the command
    leaves holds that document's non-empty line count: a command that printed
    the document's name without reading it writes nothing, and a command that
    fails turns its line FAIL and the run red.

    The third case is the other half - a `docs` item whose command reads
    nothing must be refused - and it is also what proves `main` uses the rule.
    The check it replaces grepped `main`'s source for `kind_lines(item)`, and a
    call whose result is thrown away satisfied that grep.
    """
    failures = 0
    checks = 0
    root = Path(tempfile.mkdtemp(prefix="document-", dir=scratch_root()))
    real_board_root = evidence.dispatch.board_root
    real_repo_root = evidence.dispatch.repo_root

    def wrote(name: str) -> str:
        """Return what the command wrote to its marker, or "" when it wrote nothing."""
        marker = root / name
        return marker.read_text(encoding="utf-8").strip() if marker.is_file() else ""

    try:
        # Three non-empty lines in one document, two in the other: the count is
        # what a reader of the file gets, and nothing else in the fixture makes
        # it. The markers are named without a document path or word, so each
        # line is accepted for the document it names and for nothing else.
        (root / "docs").mkdir(parents=True)
        (root / "docs" / "skills.md").write_text(
            "# skills\n\nalpha\nbeta\n", encoding="utf-8"
        )
        (root / "README").write_text("automata\n\nharness\n", encoding="utf-8")
        write_routing_item(
            root,
            "DOCPATH",
            "docs",
            "open",
            "grep -c . docs/skills.md | tee out1.marker",
        )
        write_routing_item(
            root,
            "DOCWORD",
            "docs",
            "open",
            "grep -c . README | tee out2.marker",
        )
        write_routing_item(root, "DOCNONE", "docs", "open", "echo nothing to see here")

        evidence.dispatch.board_root = lambda: root
        evidence.dispatch.repo_root = lambda: root
        try:
            # 1. A path to the document, and a command that reads it.
            checks += 1
            code, text = drive("DOCPATH")
            count = wrote("out1.marker")
            if code == 0 and count == "3":
                if VERBOSE:
                    print(
                        "ok    document: a docs item whose command reads "
                        "docs/skills.md passes"
                    )
            else:
                failures += 1
                print(
                    "FAIL  document: a docs item whose command reads "
                    "docs/skills.md passes"
                )
                print(f"      exit {code}, out1.marker held {count!r}, expected '3'")
                print(f"      {text.strip()}")

            # 2. The whole word, with no extension to match: the line is
            # accepted for `README`, and the command reads that file.
            checks += 1
            code, text = drive("DOCWORD")
            count = wrote("out2.marker")
            if code == 0 and count == "2":
                if VERBOSE:
                    print(
                        "ok    document: a docs item naming the readme as a "
                        "whole word passes"
                    )
            else:
                failures += 1
                print(
                    "FAIL  document: a docs item naming the readme as a whole "
                    "word passes"
                )
                print(f"      exit {code}, out2.marker held {count!r}, expected '2'")
                print(f"      {text.strip()}")

            # 3. A command that reads no document is refused, and refused by
            # the rule rather than by the command: `echo` exits 0.
            checks += 1
            code, text = drive("DOCNONE")
            if code == 1 and "reads no document" in text:
                if VERBOSE:
                    print(
                        "ok    document: a docs item whose command reads "
                        "nothing is refused"
                    )
            else:
                failures += 1
                print(
                    "FAIL  document: a docs item whose command reads nothing is refused"
                )
                print(f"      exit {code}, output {text.strip()!r}")
        finally:
            evidence.dispatch.board_root = real_board_root
            evidence.dispatch.repo_root = real_repo_root
    finally:
        checks += 1
        try:
            remove_fixture(root, "document")
        except AssertionError as error:
            failures += 1
            print("FAIL  document: the fixture is removed")
            print(f"      {error}")
    return failures, checks


class CannotRunError(Exception):
    """The fixture root could not be acquired, which is the gate's exit 2."""


def scratch_root() -> Path:
    """Where a driven routing fixture lives.

    `AUTOMATA_TEST_TMPDIR` when it is set, `/tmp/opencode` otherwise: the same rule
    `dispatch_test.py` and `skills_test.py` follow, so one variable moves every
    suite and two gates cannot share a fixed child name. A configured root must
    already exist: the variable names a directory the caller vouched for, and a
    missing one is exit 2 rather than a new tree in a place nobody named. The
    default root is created when missing, and any root that cannot be created is
    exit 2 because nothing was tested.

    Not under the checkout: a fixture inside a repository would resolve the real
    board through it. The default is the fixed `/tmp/opencode`, never the
    process temporary directory, because that honours `TMPDIR` and a lane or
    reviewer points `TMPDIR` at its checkout to prove a guard.
    """
    configured = os.environ.get("AUTOMATA_TEST_TMPDIR") or ""
    if configured:
        base = Path(configured)
        if not base.is_dir():
            raise CannotRunError(
                f"AUTOMATA_TEST_TMPDIR names {base}, which is not an existing directory"
            )
    else:
        base = Path("/tmp/opencode")
    root = base / "automata-evidence-test"
    try:
        root.mkdir(parents=True, exist_ok=True)
    except OSError as error:
        raise CannotRunError(
            f"the fixture root {root} could not be created: {error}"
        ) from error
    return root


def root_cases() -> tuple[int, int]:
    """Prove the fixture root follows `AUTOMATA_TEST_TMPDIR`, not a fixed path.

    A hardcoded root and the configured one are the same string on an ordinary
    host, which is why this defect survived until two gates ran with different
    roots. The check reds when the variable is set and `scratch_root` ignores
    it; that is also the mutation the item asks for. A root that cannot be
    created is not a case failure: `main` returns 2 before this runs.
    """
    base = Path(os.environ.get("AUTOMATA_TEST_TMPDIR") or "/tmp/opencode")
    expected = base / "automata-evidence-test"
    actual = scratch_root()
    if actual == expected:
        if VERBOSE:
            print(
                f"ok    root: the fixture root follows AUTOMATA_TEST_TMPDIR ({actual})"
            )
        return 0, 1
    print("FAIL  root: the fixture root ignores AUTOMATA_TEST_TMPDIR")
    print(f"      expected {expected}, got {actual}")
    return 1, 1


def write_routing_item(
    root: Path, item_id: str, kind: str, state: str, command: str
) -> None:
    """Write the smallest item the board parser accepts."""
    todo = root / ".automata" / "todo"
    todo.mkdir(parents=True, exist_ok=True)
    (todo / f"{item_id}.md").write_text(
        "---\n"
        f"id: {item_id}\n"
        f"title: Item {item_id}\n"
        "milestone: M0\n"
        "size: S\n"
        "effort: low\n"
        f"kind: {kind}\n"
        f"state: {state}\n"
        "deps: []\n"
        "scope: []\n"
        "exclusive: []\n"
        "skills: [test-skill]\n"
        "evidence:\n"
        f'  - cmd: "{command}"\n'
        "---\n"
        f"# {item_id}\n",
        encoding="utf-8",
    )


def main(argv: list[str]) -> int:
    global VERBOSE
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args(argv)
    VERBOSE = args.verbose

    try:
        scratch_root()
    except CannotRunError as error:
        print(f"cannot run: {error}", file=sys.stderr)
        return 2

    failures = 0
    for cmd, output, code, expected, why in CASES:
        verdict, detail = evidence.classify(cmd, output, code)
        if verdict == expected:
            if VERBOSE:
                print(f"ok    {expected:<10} {why} ({detail})")
        else:
            failures += 1
            print(f"FAIL  {why}")
            print(f"      expected {expected}, got {verdict} ({detail})")
            print(f"      command: {cmd}")
            print(f"      output:  {output!r}")

    root_failures, root_assertions = root_cases()
    routing_failures, routing_assertions = routing_cases()
    kind_failures, kind_assertions = kind_cases()
    document_failures, document_assertions = document_cases()
    failures += root_failures + routing_failures + kind_failures + document_failures

    total = (
        len(CASES)
        + root_assertions
        + routing_assertions
        + kind_assertions
        + document_assertions
    )
    if failures:
        print(f"\n{failures} of {total} failed")
        return 1
    print(f"\n{total} cases pass")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
