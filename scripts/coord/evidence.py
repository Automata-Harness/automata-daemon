#!/usr/bin/env python3
"""Run an item's evidence and refuse a vacuous pass.

The reviewer's job is to rerun the evidence, not to read the implementer's log.
This is the tool that does it, and it exists because a command can exit 0 while
proving nothing:

- `cargo test -p X -- <filter>` exits 0 when the filter matches no test. It
  printed "running 0 tests" and reported success. Two items in this tree were
  reported with exactly that, by an implementer and by the coordinator.
- `cargo run -p automata-cli -- <verb>` exited 0 for any argv while `automata-cli` was a
  stub, so three evidence lines in three items were vacuous at once.
- A suite of `#[ignore]`d tests is skipped by `cargo test`, which then reports
  the run as ok.

Every one of those is a green light with nothing behind it. This script runs the
command, reads what it actually said, and classifies it.

    PASS        exit 0 and the output shows work happened
    VACUOUS     exit 0 but nothing ran (0 tests, a stub, all ignored)
    FAIL        non-zero exit
    MISSING     the artifact the line names does not exist
    ARTIFACT    the artifact the line names is present, and that is a pass
    CAPTURE     a lane-local capture under target/ is absent; it is optional
    NOTE        a mutation note, printed and never executed
    CANNOT RUN  the command could not be invoked

A lane-local capture is the one artifact whose absence is not a failure. ADR-0017
point 2 makes `target/evidence/<ID>/` a file written for the lane's reader: it is
gitignored, it is deleted with the worktree, and the durable proof is the
command. The line still says which capture is missing, and the run stays green.

A `cmd:` whose body begins `mutation -` is a note, not a command. The corpus
records a mutation that way - `- cmd: mutation - <what was broken>; <what
reddens>` - and running it as shell proves only that `mutation` is not a
program. The command that observes the mutation is the item's real evidence; the
note is the instruction to reproduce it. It is printed for the reviewer and
never decides the exit. A list whose only lines are a note and an absent
capture is still vacuous, so classifying a note cannot turn its 127 into a
green.

The item's `kind` adds a rule about the evidence as a whole, because a list of
green commands can still be evidence of the wrong thing:

    fix, test   a mutation must be named: the suite passing is what the defect
                already did, and a test nobody saw red catches nothing
    docs        a line must read a document: a test that passed before the
                sentence changed proves nothing about the sentence
    audit       a verdict must be named, not a commit
    conflict    a gate must be named, because a resolution is only as good as
                the gate on the merged tree

An `audit` is the one kind whose evidence is not an exit code at all. Its product
is a verdict, so the rule asks the list to name one, and it does not ask for a
green run: a verdict that the landed work is wrong is a complete audit. What the
rule can check is that the list names a verdict; whether the verdict is right is
the reviewer's question, and the brief makes the reviewer ask it by requiring the
mutations each claim was tested with. The alternative - a machine-checkable
verdict - would mean inventing a verdict format the board does not have, and a
marker an auditor writes instead of auditing.

Usage
    python3 scripts/coord/evidence.py F0.5
    python3 scripts/coord/evidence.py F0.5 --in ../F0.5
    python3 scripts/coord/evidence.py F0.5 --json
    python3 scripts/coord/evidence.py --all --vacuous

Exit codes
    0  every line is PASS, a present artifact, an absent lane-local capture,
       or a mutation note, which is printed and accepted but not executed
    1  at least one line is VACUOUS, FAIL, MISSING or CANNOT RUN
    2  the tool could not run
"""

from __future__ import annotations

import argparse
import json
import re
import shlex
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

# The board's parser is reused rather than reimplemented: two parsers of one
# format drift, and the board's is already tested. The import sits here because
# the loader reads the file directly, and `importlib.util` is stdlib: it needs
# no `sys.path` entry, so it is written beside its use rather than at the top.
import importlib.util  # noqa: E402 (kept beside the loader it serves)

_spec = importlib.util.spec_from_file_location("dispatch", HERE / "dispatch.py")
if _spec is None or _spec.loader is None:  # the file is beside this one
    missing = f"cannot load {HERE / 'dispatch.py'}"
    raise SystemExit(missing)
dispatch = importlib.util.module_from_spec(_spec)
sys.modules["dispatch"] = dispatch
_spec.loader.exec_module(dispatch)

PASS = "PASS"  # noqa: S105 (a verdict word, not a credential)
VACUOUS = "VACUOUS"
FAIL = "FAIL"
MISSING = "MISSING"
CANNOT_RUN = "CANNOT RUN"
ARTIFACT = "ARTIFACT"
CAPTURE = "CAPTURE"
NOTE = "NOTE"

# Verdicts that do not fail the run. CAPTURE is informational: a lane-local
# capture that was never written is not the evidence (ADR-0017 point 2). NOTE
# never decides the exit by itself either: it is a reproduction instruction, and
# `main` refuses a list where no runnable line remains.
ACCEPTED = (PASS, ARTIFACT, CAPTURE, NOTE)

# A `cmd:` whose body begins with this is a mutation note. The corpus writes a
# mutation as `- cmd: mutation - <what was broken>; <what reddens>`; the real
# evidence is the command that observes it, and the note says how to reproduce
# the observation.
MUTATION_NOTE_PREFIX = "mutation -"

# An evidence artifact under `target/` is a capture for the lane, not the
# durable proof: the directory is gitignored and `merge` deletes the worktree.
# `brief.py` labels such a line for the reader; evidence.py runs in the tree and
# decides whether its absence is a failure, so this is the second, textual copy
# of the same rule - the same item must classify the same way on every host, and
# the renderer does not ask git whether a path is ignored.
LANE_LOCAL_ARTIFACT_ROOT = "target/"


def lane_local_artifact(path: str) -> bool:
    """Whether an artifact path names a lane-local capture (ADR-0017)."""
    normalized = path.replace("\\", "/")
    while normalized.startswith("./"):
        normalized = normalized[2:]
    return normalized.startswith(LANE_LOCAL_ARTIFACT_ROOT)


# Output that means a test run did nothing, whatever its exit code said.
VACUOUS_PATTERNS = (
    re.compile(r"^running 0 tests?$", re.MULTILINE),
    re.compile(r"test result: ok\. 0 passed; 0 failed; 0 ignored"),
    re.compile(r"^test result: ok\. 0 passed", re.MULTILINE),
    re.compile(r"0 passed; 0 failed; [1-9]\d* ignored"),
)

# Output that means the binary is a stub rather than the command asked for.
STUB_PATTERNS = (
    re.compile(r"^automata-cli: not implemented yet$", re.MULTILINE),
    re.compile(r"^automata: unknown verb", re.MULTILINE),
    re.compile(r"^automatad: not implemented yet$", re.MULTILINE),
)

# --------------------------------------------------------------- kind rules
# The item's kind decides what its evidence has to *be*, and these are the rules
# that make "the stated evidence does not match the work" mechanical instead of a
# reviewer's hunch.
#
#   fix, test   no line names a mutation -> VACUOUS. The suite passing is exactly
#               what the defect already did, and a new test nobody saw red has
#               not been shown to catch anything.
#   docs        no line reads a document -> VACUOUS. A document change is not
#               proven by a test that passed before it.
#   audit       no line names a verdict -> VACUOUS. An audit's product is a
#               verdict with mutations, not a commit.
#   conflict    no line names a gate -> VACUOUS. The resolution is only as good
#               as the gate on the merged tree.
#
# `implement` and `migrate` add nothing: an implementer's evidence is a test that
# fails without the change, which the classifier already measures, and a
# migration's is the old and the new both readable, which is a property of the
# test rather than of its command line. Inventing a marker for those would teach
# an implementer to write the marker instead of the test.
#
# **Every marker below is a substring match, and that is a known weakness, not a
# measurement.** `echo "reverted the guard, the test went red"` satisfies
# `names_mutation` without a mutation ever having been applied, and
# `git show --stat` beside the word "verdict" satisfies `names_verdict` without
# a claim ever having been tested. The same objection is why `implement` and
# `migrate` get no marker at all. What keeps the three that do have markers
# honest is the brief: it requires the mutation or the verdict on a line of its
# own, naming the mutated line and the output, so a line that satisfies the
# marker is a line a reviewer can check against the repository. The classifier's
# job is to refuse evidence that does not even claim the shape; judging the claim
# is the reviewer's.
MUTATION_MARKERS = (
    "mutation",
    "mutate",
    "revert",
    "reddens",
    "goes red",
    "went red",
    "fails without",
    "fails before",
    "red before",
    "breaks without",
    "repro",
)

# An audit's product is a verdict, so its evidence must name one. The markers are
# the vocabulary a verdict is written in: what was checked, what was found, and
# who says so. Substring matching applies here too - see the note above - and an
# audit's evidence is the weakest of the four rules for that reason: there is no
# mechanical shape to a judgement, so the rule refuses the evidence that names no
# verdict at all and the reviewer reads the rest.
VERDICT_MARKERS = ("verdict", "attest", "audit", "finding", "review")

# What a gate step looks like on a command line. A `conflict` item's evidence is
# the resolution *and* the gate on the merged tree, because a resolution that
# only compiles is a resolution nobody checked.
GATE_MARKERS = ("scripts/gates/", "offline.sh", "integration.sh", "live.sh")

# A document, as an evidence line names one: a markdown path, or a word that can
# only mean a document. This is a heuristic and it is named as one: an item that
# satisfies it with a command that reads nothing is an item whose evidence lies,
# which no classifier catches.
DOCUMENT_PATH = re.compile(r"\S+\.(md|markdown|rst|txt)\b")
# Matched as whole words, and `doc` is deliberately absent. `cargo doc` and
# `cargo test --doc` are Rust commands that read no project document, and a bare
# substring match let a `docs` item pass on `cargo doc` alone - H8.8 did. `docs`
# stays, because the directory is `docs/`, and a path to a file in it is also
# caught by `DOCUMENT_PATH` when it has an extension.
DOCUMENT_WORDS = frozenset(
    (
        "docs",
        "document",
        "documents",
        "readme",
        "markdown",
        "records",
        "wiki",
        "vault",
        "prose",
    )
)
WORD = re.compile(r"[a-z0-9]+")

# A source file can be the document. H8.90 delivered a docstring inside
# `scripts/coord/evidence.py`, and the anchored grep of the line is the check
# that reads it. The acceptance is narrow on purpose: the command must run a
# grep and name an existing source file as its operand, the operand must stay
# under the run root, and the file must be the item's business - inside a path
# its `scope` names, or one its lane changed. A command that only names a
# source file reads no document - `cargo test` names hundreds of `.rs` files
# and reads none of them - and a grep of a file that is not there, or is not
# the item's, proves nothing about the document the item delivered.
SOURCE_PATH = re.compile(r"[\w./-]+\.(?:py|rs)\b")
# `grep -n PATTERN FILE` is the smallest run that reads a file.
GREP_OPERANDS = 2
GREP_PROGRAMS = frozenset(("grep", "egrep", "fgrep", "rg"))

# The tree the commands run in, set by `main` before the kind rule is asked:
# the docstring branch below checks that the source file it accepts exists
# there and stays inside it, and that is a property of the run rather than of
# the item. It is a module attribute rather than a parameter because the rule
# is asked from `kind_lines`, which `evidence_test.py` drives directly; a
# `finally` clears it, and `dispatch_test.py` pins that a raise restores it.
RUN_ROOT: Path | None = None


def line_text(entry: dict[str, str]) -> str:
    """Return the text of one evidence entry, whichever shape it has."""
    return (entry.get("cmd") or entry.get("artifact") or "").strip()


def names_mutation(entry: dict[str, str]) -> bool:
    """Say whether the entry names a mutation rather than a command."""
    low = line_text(entry).lower()
    return any(marker in low for marker in MUTATION_MARKERS)


def names_verdict(entry: dict[str, str]) -> bool:
    """Say whether the entry names a verdict rather than a command."""
    low = line_text(entry).lower()
    return any(marker in low for marker in VERDICT_MARKERS)


def names_gate(entry: dict[str, str]) -> bool:
    """Say whether the entry names a gate rather than a command."""
    low = line_text(entry).lower()
    return any(marker in low for marker in GATE_MARKERS)


def _git_output(root: Path, *argv: str) -> str | None:
    """One git listing, or None when git cannot answer.

    A run root may not be a repository at all: the routing tests drive the tool
    in a bare directory, and a missing `git` is not a failure of the evidence.
    The set of changed paths is then empty, never a crash.
    """
    try:
        result = subprocess.run(
            ["git", *argv],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
    except OSError, subprocess.SubprocessError:
        return None
    if result.returncode != 0:
        return None
    return result.stdout


def lane_changed_paths(root: Path) -> frozenset[str]:
    """List the repo-relative paths this checkout changed against `automata/dev`.

    An accepted source grep is tied to the item: the file has to be inside the
    item's `scope`, or be a path its lane changed. The second half is the diff
    from the merge base to the working tree, so a lane that brought `automata/dev` up
    to date does not claim every file `automata/dev` changed - the same rule
    `merge_paths` follows, for the same reason. The working tree is included
    because evidence is also run before the last commit; untracked files are
    included because a file created by the lane and not yet added is still the
    lane's work.

    A root that is not a repository, or a repository with no `automata/dev`, has no
    lane to compare against. The empty set keeps the scope check as the only
    claim, which is the narrow answer.
    """
    base = _git_output(root, "merge-base", dispatch.INTEGRATION_BRANCH, "HEAD")
    if base is None:
        return frozenset()
    changed = _git_output(root, "diff", "--name-only", base.strip())
    untracked = _git_output(root, "ls-files", "--others", "--exclude-standard")
    paths: set[str] = set()
    for listing in (changed, untracked):
        if listing is None:
            continue
        paths.update(line.strip() for line in listing.splitlines() if line.strip())
    return frozenset(paths)


def the_item_owns(
    relative: str,
    scope: list[str] | tuple[str, ...],
    root: Path,
) -> bool:
    """Whether one repo-relative path is the item's to read.

    Two claims count: the item wrote the path in its `scope`, or its lane
    changed the path. Everything else is a file the item never touches, and a
    grep of it proves nothing about the document the item delivered - H8.93's
    G3 case accepted exactly that. The scope language is the board's, not a
    second one: `glob_matches` is the function `scope_problems` uses.
    """
    if any(dispatch.glob_matches(pattern, relative) for pattern in scope):
        return True
    return relative in lane_changed_paths(root)


def greps_a_source_file(
    entry: dict[str, str],
    root: Path | None,
    scope: list[str] | tuple[str, ...] = (),
) -> bool:
    """Whether a line greps an existing source file the item may claim.

    The command must do both halves - run a grep and name the file - because
    either alone proves nothing about the file. `grep`'s first non-option
    operand is its pattern and the remaining operands are the files it reads,
    so only the last operand can be the document; a pattern that happens to
    spell a source path is not a read of it.

    The file is resolved against the run root and has to stay inside it:
    `root / "/abs/x.py"` is `/abs/x.py`, so an absolute operand used to escape
    the tree and satisfy `is_file()` from anywhere on the host. A `..` that
    climbs out is refused for the same reason.

    Existence is not enough either. The file has to be the item's business -
    inside a path its `scope` names, or a path its lane changed - because
    H8.93 accepted any existing source file: a docs item scoped to `docs/**`
    passed on a grep of `scripts/coord/evidence.py`, a file outside its scope,
    unchanged by its lane, and not the document it delivered.
    """
    if root is None:
        return False
    try:
        argv = shlex.split(line_text(entry))
    except ValueError:
        return False
    if not argv or Path(argv[0]).name not in GREP_PROGRAMS:
        return False
    operands = [argument for argument in argv[1:] if not argument.startswith("-")]
    if len(operands) < GREP_OPERANDS:
        return False
    inside = root.resolve()
    for path_text in SOURCE_PATH.findall(operands[-1]):
        candidate = (inside / path_text).resolve()
        try:
            relative = candidate.relative_to(inside)
        except ValueError:
            # An absolute operand outside the run root, or one that climbs out
            # with `..`: nothing outside the tree is evidence about this tree.
            continue
        if not candidate.is_file():
            continue
        if the_item_owns(relative.as_posix(), scope, inside):
            return True
    return False


def reads_a_document(
    entry: dict[str, str],
    root: Path | None = None,
    scope: list[str] | tuple[str, ...] = (),
) -> bool:
    """Whether a line names something that is read as a document.

    Whole words only: `cargo doc` and `cargo test --doc` are commands that build
    or run documentation tests, and neither reads a project document. A
    substring match on `doc` let a `docs` item pass on `cargo doc` alone, which
    is a document change proven by nothing - the exact failure the kind rule
    exists to catch, reproduced inside the rule.

    A source file is accepted when the line greps a line of it: a docstring is
    the document, and H8.90's deliverable lived in one. That branch needs the
    file to exist under the run root, to stay inside it, and to be in the
    item's scope or its lane's diff, so it cannot be satisfied by naming a
    source file, by grepping something else, or by grepping a file the item
    does not own.
    """
    text = line_text(entry)
    if DOCUMENT_PATH.search(text):
        return True
    if greps_a_source_file(entry, root, scope):
        return True
    return any(word in DOCUMENT_WORDS for word in WORD.findall(text.lower()))


def runs_whole_suite(command: str) -> bool:
    """Whether a command runs the whole workspace suite.

    Used to say *why* a `docs` item's evidence is vacuous, not to decide it: the
    rule is "no line reads a document", because a suite line beside a document
    check is the house gate every item carries and it is not the evidence for
    the sentence.
    """
    try:
        argv = shlex.split(command)
    except ValueError:
        return False
    if argv[:2] == ["cargo", "test"]:
        rest = argv[2:]
    elif argv[:3] == ["cargo", "nextest", "run"]:
        rest = argv[3:]
    else:
        return False
    if any(
        argument in ("--workspace", "--all") or argument.startswith("--workspace=")
        for argument in rest
    ):
        return True
    selected = any(
        argument
        in ("-p", "--package", "--test", "--bench", "--bin", "--example", "--doc")
        or argument.startswith(("-p", "--package="))
        for argument in rest
    )
    return not selected


def kind_lines(item: dispatch.Item) -> list[Line]:
    """Return the lines a kind's evidence rule adds, or refuses.

    One line per broken rule, attributed to the item rather than to a command,
    because the defect is the shape of the evidence and not the run: every
    command may have exited 0 and the item still proved nothing.
    """
    entries = item.evidence
    why: str | None = None
    if item.kind in ("fix", "test") and not any(
        names_mutation(entry) for entry in entries
    ):
        why = (
            f"a `{item.kind}` item with no mutation in its evidence: the tests "
            "passing is exactly what the defect already did, so name the mutation "
            "that reddens (revert the fix, show the test red, put it back)"
        )
    elif item.kind == "docs" and not any(
        reads_a_document(entry, RUN_ROOT, getattr(item, "scope", ()))
        for entry in entries
    ):
        suite = any(
            "cmd" in entry and runs_whole_suite(entry["cmd"]) for entry in entries
        )
        because = (
            "the workspace suite passed before the change and says nothing about "
            "a sentence"
            if suite
            else "nothing in the list reads the document"
        )
        why = (
            f"a `docs` item whose evidence reads no document: {because}. Name the "
            "document and a check that reads it"
        )
    elif item.kind == "audit" and not any(names_verdict(entry) for entry in entries):
        why = (
            "an `audit` item whose evidence names no verdict: an audit produces a "
            "verdict with mutations, not a commit"
        )
    elif item.kind == "conflict" and not any(names_gate(entry) for entry in entries):
        why = (
            "a `conflict` item whose evidence runs no gate: the resolution is only "
            "as good as the gate on the merged tree"
        )
    if why is None:
        return []
    return [Line(item.id, "rule", f"({item.kind} evidence as a whole)", VACUOUS, why)]


@dataclass
class Line:
    """One evidence entry, run and classified."""

    item: str
    kind: str  # "cmd" | "note" | "artifact" | "rule"
    value: str
    verdict: str
    detail: str
    exit_code: int | None = None
    output: str = ""


def is_cargo_test(command: str) -> bool:
    """Say whether the command is a cargo test run."""
    try:
        argv = shlex.split(command)
    except ValueError:
        return False
    return argv[:2] == ["cargo", "test"] or argv[:3] == ["cargo", "nextest", "run"]


def has_filter(command: str) -> bool:
    """Narrow a cargo test run to the subset a `-- <filter>` names.

    This is the shape that manufactures false evidence, because a filter that
    matches nothing is a passing run.
    """
    try:
        argv = shlex.split(command)
    except ValueError:
        return False
    return "--" in argv and bool(argv[argv.index("--") + 1 :])


def classify(command: str, output: str, exit_code: int) -> tuple[str, str]:
    """Classify one command's outcome as a verdict and a detail sentence."""
    if exit_code != 0:
        return FAIL, f"exit {exit_code}"

    for pattern in STUB_PATTERNS:
        if pattern.search(output):
            return VACUOUS, "the command is a stub, not an implementation"

    if is_cargo_test(command):
        ran = sum(
            int(match.group(1))
            for match in re.finditer(r"^running (\d+) tests?$", output, re.MULTILINE)
        )
        passed = sum(
            int(match.group(1)) for match in re.finditer(r"(\d+) passed", output)
        )
        ignored = sum(
            int(match.group(1)) for match in re.finditer(r"(\d+) ignored", output)
        )
        if ran == 0:
            return VACUOUS, "no test ran"
        if passed == 0:
            return VACUOUS, f"{ran} test(s) ran, none passed"
        if ignored >= passed:
            return VACUOUS, f"{ignored} ignored against {passed} passed: mostly skipped"
        detail = f"{passed} passed"
        if ignored:
            detail += f", {ignored} ignored"
        if has_filter(command):
            detail += " (filtered run)"
        return PASS, detail

    for pattern in VACUOUS_PATTERNS:
        if pattern.search(output):
            return VACUOUS, "the output reports nothing ran"

    if not output.strip():
        return VACUOUS, "the command printed nothing"
    return PASS, "exit 0"


def run_line(item_id: str, entry: dict[str, str], root: Path) -> Line:
    """Run one evidence entry in `root`, and return the line it produced."""
    if "artifact" in entry:
        path = root / entry["artifact"]
        if path.exists():
            size = path.stat().st_size if path.is_file() else 0
            return Line(
                item_id,
                "artifact",
                entry["artifact"],
                ARTIFACT,
                f"exists, {size} bytes",
            )
        if lane_local_artifact(entry["artifact"]):
            return Line(
                item_id,
                "artifact",
                entry["artifact"],
                CAPTURE,
                "lane-local capture under target/, optional: its absence is not "
                "a failure, the command is the proof",
            )
        return Line(
            item_id,
            "artifact",
            entry["artifact"],
            MISSING,
            "the named artifact does not exist",
        )

    command = entry.get("cmd", "").strip()
    if not command:
        return Line(item_id, "cmd", "", CANNOT_RUN, "empty command")
    if command.lower().startswith(MUTATION_NOTE_PREFIX):
        return Line(
            item_id,
            "note",
            command,
            NOTE,
            "a mutation note, not a command: it was not executed",
        )

    try:
        # An evidence line is a shell command (ADR-0017), so `shell=True`
        # is the contract rather than a convenience.
        proc = subprocess.run(  # noqa: S602 (an evidence line is a shell line)
            command,
            shell=True,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=3600,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return Line(item_id, "cmd", command, CANNOT_RUN, "timed out after 3600s")
    except OSError as error:
        return Line(item_id, "cmd", command, CANNOT_RUN, str(error))

    combined = proc.stdout + proc.stderr
    verdict, detail = classify(command, combined, proc.returncode)
    return Line(
        item_id,
        "cmd",
        command,
        verdict,
        detail,
        exit_code=proc.returncode,
        output=combined,
    )


def report(lines: list[Line], *, show_output: bool, verbose: bool) -> None:
    """Print the report, one line per entry the reader needs to see."""
    width = max((len(line.item) for line in lines), default=4)
    for line in lines:
        if not verbose and line.verdict in (PASS, ARTIFACT):
            continue
        print(f"{line.item:<{width}}  {line.verdict:<10} {line.detail}")
        print(f"{'':<{width}}  {'':<10} {line.value}")
        if show_output and line.output:
            for text in line.output.strip().splitlines()[-15:]:
                print(f"{'':<{width}}  {'':<10} | {text}")
        print()


def main(argv: list[str]) -> int:
    """Run an item's evidence; return 0 when every line passed."""
    parser = argparse.ArgumentParser(
        description="Run an item's evidence and refuse a vacuous pass."
    )
    parser.add_argument("item", nargs="?", help="an item id, for example F0.5")
    parser.add_argument(
        "--in",
        dest="directory",
        default=None,
        help="the tree to run in (default: the integration worktree)",
    )
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--all", action="store_true", help="every item not closed")
    parser.add_argument(
        "--vacuous",
        action="store_true",
        help="report only the lines that prove nothing",
    )
    parser.add_argument("--show-output", action="store_true")
    parser.add_argument("-v", "--verbose", action="store_true", help="also show passes")
    args = parser.parse_args(argv)

    if not args.item and not args.all:
        print("cannot run: give an item id or --all", file=sys.stderr)
        return 2

    try:
        items = dispatch.load_board(dispatch.board_dir(dispatch.board_root()))
    except (dispatch.BoardError, dispatch.CannotRunError) as error:
        print(f"cannot run: {error}", file=sys.stderr)
        return 2

    if args.item:
        if args.item not in items:
            print(f"cannot run: no item {args.item}", file=sys.stderr)
            return 2
        selected = [items[args.item]]
    else:
        selected = [
            item for item in items.values() if item.state != dispatch.STATE_CLOSED
        ]
        selected.sort(key=lambda item: item.id)

    # Where to run depends on what is being reviewed, and getting it
    # wrong is silent: an item in review has its code in its lane and
    # not yet on automata/dev, so running its evidence on automata/dev reports
    # VACUOUS for work that is fine. That is a false negative in the
    # tool whose whole job is to find false positives.
    #
    # A kind that takes no lane is the exception: an audit lands no code,
    # so its in-review state is exactly when a reviewer needs the tool,
    # and it has no lane directory to run in. Routing it by state alone
    # exited 2 on the one item the tool was asked about.
    if args.directory:
        root = Path(args.directory).resolve()
    elif (
        args.item
        and items[args.item].state == dispatch.STATE_IN_REVIEW
        and items[args.item].kind not in dispatch.KINDS_WITHOUT_A_LANE
    ):
        lane = Path(dispatch.worktrees_dir(Path(dispatch.repo_root()))) / args.item
        if not lane.is_dir():
            print(
                f"cannot run: {args.item} is in review but {lane} does not exist",
                file=sys.stderr,
            )
            return 2
        root = lane
    else:
        root = Path(dispatch.board_root())
    if not root.is_dir():
        print(f"cannot run: {root} is not a directory", file=sys.stderr)
        return 2

    # The docstring branch of the docs rule checks that the source file it
    # accepts exists in the tree the commands run in. `kind_lines` takes the
    # item alone, so the run's tree is set here for the one rule that needs it.
    global RUN_ROOT
    RUN_ROOT = root
    lines: list[Line] = []
    try:
        for item in selected:
            ran: list[Line] = []
            for entry in item.evidence:
                line = run_line(item.id, entry, root)
                ran.append(line)
                lines.append(line)
            # The kind's rule is about the item, not about a command, so it is
            # asked once the item's lines have run: a `fix` whose commands all
            # exited 0 and which never showed a mutation is exactly the case
            # this exists for.
            lines.extend(kind_lines(item))
            # A note is the instruction that reproduces the evidence, not the
            # evidence. When nothing else remains - a note, or a lane-local
            # capture that only a real command could justify - the list proves
            # nothing, and refusing it here is what keeps a classified note from
            # turning its 127 into a green with no command behind it.
            if any(line.verdict == NOTE for line in ran) and all(
                line.verdict in (NOTE, CAPTURE) for line in ran
            ):
                lines.append(
                    Line(
                        item.id,
                        "rule",
                        "(no runnable command)",
                        VACUOUS,
                        "no evidence line runs a command: a mutation note is the "
                        "instruction to reproduce the evidence, not the evidence",
                    )
                )
    finally:
        # The run is over, normally or not; a direct `kind_lines` call in the
        # same process must not inherit this tree. `finally` is the point: an
        # exception between the set and the reset used to leave a stale root,
        # and the next in-process call would judge another item against it.
        RUN_ROOT = None

    if args.vacuous:
        lines = [line for line in lines if line.verdict not in ACCEPTED]

    if args.json:
        print(
            json.dumps(
                [
                    {
                        "item": line.item,
                        "kind": line.kind,
                        "value": line.value,
                        "verdict": line.verdict,
                        "detail": line.detail,
                        "exit_code": line.exit_code,
                    }
                    for line in lines
                ],
                indent=2,
            )
        )
    else:
        report(lines, show_output=args.show_output, verbose=args.verbose)

    bad = [line for line in lines if line.verdict not in ACCEPTED]
    if bad:
        print(
            f"{len(bad)} line(s) do not prove what they claim",
            file=sys.stderr,
        )
        return 1
    if not lines:
        print("no evidence lines ran", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
