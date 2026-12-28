#!/usr/bin/env python3
"""Generate an implementer, reviewer or resolver brief for a work item.

Why this exists: the coordinator was writing one long brief by hand for every
lane, so a `low` item and a `max` item received identical instructions and the
`effort` field in the board was decorative. It had no consumer, which is the same
defect as a test that asserts nothing.

`effort` now selects the brief:

    low     the item file, the scope, the evidence, and the house rules. Short.
    medium  adds the design section the item implements, and the failure modes
            that effort class tends to hit.
    high    adds the adversarial framing: what a careless implementation would
            get wrong, and which invariant is load-bearing.
    max     adds the full review protocol the reviewer will apply, so the
            implementer knows what will be checked before it is checked.

The brief never replaces the item file. The item is the contract; the brief is
the surrounding instruction. Both are built from one read of the item: the board
parses the file once into an `Item`, and the scope, the evidence, the skills and
the `## Work` bullets all come from that value. A second read of the same file is
how a brief and the loop end up describing different tasks.

The item's `kind` adds a section of its own, and the section is not a heading:
it names the artifact the reviewer will ask for. An `implement` is proven by a
test that fails without it; a `fix` by a mutation that reddens; a `docs` item by
the document and a check that reads it; an `audit` by a verdict with mutations,
and an audit is told it writes nothing at all. An `audit` gets no implementer
brief: it takes no lane. An `epic` takes no lane either, but it is not sent
away with the audit's refusal: its brief is the contract the children are
dispatched from - the scope, the children read from the board's `parent` graph,
and the slice rule - because "writes nothing" describes the epic and not what
the coordinator does with it.

The section exists in two voices, because the two readers are different people.
The implementer is told what to produce; the reviewer is told what to check. The
reviewer's copy is not the implementer's paragraph appended to a read-only
brief - "the tests passed before you started" is an instruction to write, in a
document that forbids writing.

An `artifact:` line under `target/` is labelled for what it is: a lane-local
capture. `target/` is gitignored and the file dies with the worktree, so the
durable proof is the command, which the reviewer reruns on the merged tree
(ADR-0017). A committed artifact is a document the item delivers, and the brief
does not label it.

A third voice exists for one situation: a landing that conflicted. The resolver
brief is not "resolve the conflict". It carries the two sides' intent (the item's
own why and work list, and the item whose landing touched the conflicted paths on
`automata/dev`), the conflicted paths and region count from the recorded
`merge_attempt`, where the resolver works and why, and the three failure modes -
taking one side wholesale, resolving syntactically, and resolving the text
without the generated artefact. The reviewer's brief then names the resolution as
the subject, because that commit is code no implementer wrote and no test was
written against, which is exactly what a reviewer is for.

Usage
    python3 scripts/coord/brief.py F0.5                    # implementer
    python3 scripts/coord/brief.py F0.5 --role reviewer    # reviewer
    python3 scripts/coord/brief.py F0.5 --role reviewer --commit abc123
    python3 scripts/coord/brief.py F0.5 --role resolver    # a landing conflict

Exit codes
    0  the brief was written
    2  the tool could not run
"""

from __future__ import annotations

import argparse
import importlib.util
import re
import subprocess
import sys
from pathlib import Path

from dispatch import KINDS_WITHOUT_A_LANE, article, dispatch_chain

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

_spec = importlib.util.spec_from_file_location("dispatch", HERE / "dispatch.py")
if _spec is None or _spec.loader is None:  # the file is beside this one
    missing = f"cannot load {HERE / 'dispatch.py'}"
    raise SystemExit(missing)
dispatch = importlib.util.module_from_spec(_spec)
sys.modules["dispatch"] = dispatch
_spec.loader.exec_module(dispatch)


def worktree_dir(name: str) -> Path:
    """Derive a lane worktree from the board's own root rather than a literal.

    The coordinator's board lives in the coordinator worktree, so the lanes are
    siblings of that directory, not children of its own worktree container.
    When the board lives in the checkout itself (a fixture, or before the
    coordinator worktree exists), the lanes are under the workspace directory's
    `worktrees/`. A brief that printed `/home/<user>/...` instead was true on
    one host and wrong in every test.
    """
    # The module is loaded by path, so its attributes answer `Any`; these two are
    # the `Path` it returns, and naming them keeps the rest of this function
    # typed rather than dynamic.
    board = Path(dispatch.board_root())
    if board.name == "coord" and board.parent.name == "worktrees":
        return board.parent / name
    return Path(dispatch.worktrees_dir(board)) / name


# An evidence artifact under `target/` is a capture for the lane, not the
# durable proof: the directory is gitignored and `merge` deletes the worktree.
# ADR-0017 makes the command the proof, and the brief is where a reader learns
# which of the two an `artifact:` line is. The check is textual on purpose: the
# same item must render the same brief on every host, so the renderer does not
# ask git whether a path is ignored.
LANE_LOCAL_ARTIFACT_ROOT = "target/"


def lane_local_artifact(path: str) -> bool:
    """Whether an artifact path names a lane-local capture (ADR-0017)."""
    normalized = path.replace("\\", "/")
    while normalized.startswith("./"):
        normalized = normalized[2:]
    return normalized.startswith(LANE_LOCAL_ARTIFACT_ROOT)


def lane_local_artifacts(item: dispatch.Item) -> list[str]:
    """Return the item's artifact paths that are lane-local captures."""
    return [
        entry["artifact"]
        for entry in item.evidence
        if "artifact" in entry and lane_local_artifact(entry["artifact"])
    ]


def evidence_listing(entry: dict[str, str]) -> str:
    """One evidence line, labelled when its artifact dies with the lane.

    The label is the rule's observation point: a reader who sees it knows the
    file is gone after the merge and the command is what the reviewer reruns.
    """
    if "cmd" in entry:
        return f"- `{entry['cmd']}`"
    path = entry.get("artifact", "")
    if lane_local_artifact(path):
        return (
            f"- artifact `{path}` (lane-local capture: gitignored, deleted "
            "with the worktree, not the proof)"
        )
    return f"- artifact `{path}`"


def testing_section(item: dispatch.Item) -> list[str]:
    """Render the item's `testing:` selectors as a `# Testing` section.

    The selectors are the exact tests this item's own gate runs - what the item
    can move, not the whole workspace. They do not replace the merge gate's
    closure, which still runs the changed crates and their reverse-dependency
    closure after the lane: this list is the lane's scope, and the closure is
    what catches a dependent crate the list cannot see.
    """
    lines = ["# Testing", ""]
    if item.testing:
        lines.extend(f"- `{selector}`" for selector in item.testing)
    else:
        lines.append("- none")
    lines.append("")
    lines.append(
        "These are the selectors this item's gate runs - the exact tests it can "
        "move. The merge gate still runs the changed crates' reverse-dependency "
        "closure after the lane, which catches a dependent crate these selectors "
        "cannot see."
    )
    lines.append("")
    return lines


# Which SPEC sections an item's milestone depends on. A brief that names the
# right section is worth more than one that says "read the design".
DESIGN_BY_MILESTONE = {
    "M0": "section 4 (the determinism boundary) and section 12 (the gates)",
    "M1": "section 6 (token efficiency) and section 3 (architecture)",
    "M2": "section 7 (providers and credentials) and section 3",
    "M3": "section 5 layer 3 (skills) and section 6",
    "M4": "section 2 (the coverage compiler is the differentiator) and section 6 mechanism 11 (coverage status as a trust signal)",
    "M5": "section 5 layer 3 (skills) and section 6",
    "M6": "section 10 (roles and build method) and section 4",
    "M7": "section 8 (MCP integration) and section 5",
    "M8": "section 12 (the gates) and section 13 (open risks)",
}

# What this effort class tends to get wrong. A brief that names the trap is
# cheaper than a review that finds it.
TRAPS_BY_EFFORT = {
    "low": [
        "Editing a file outside the declared scope, because the fix looked small.",
        "Reporting an evidence line that ran zero tests and calling it green.",
        "Claiming a CLI command passed when the binary is a stub that exits 0.",
    ],
    "medium": [
        "A test that runs but asserts nothing, so it passes for the wrong reason.",
        "Depending on the host: real cores, real load, real time, real randomness.",
        "Reading the clock or an id inside a path that must be replayable.",
        "Editing a file outside scope to unblock yourself instead of reporting it.",
        "A green exit code from a filter that matched no test.",
    ],
    "high": [
        (
            "Implementing the happy path and leaving the refusal untested. The refusal "
            "is the feature: a permission that only denies sometimes is not a boundary."
        ),
        (
            "A cache or a stored flag that goes stale the moment its input changes. If "
            "the value can be derived, derive it."
        ),
        "An invariant stated in a doc comment and enforced nowhere.",
        (
            "A dependency added quietly to make the code shorter, when the manifest is "
            "not yours to edit."
        ),
        (
            "Silence where the design demands a typed refusal: a swallowed error, a "
            "default that hides a missing case."
        ),
    ],
    "max": [
        (
            "A claim in the module doc that the code does not hold. If you write "
            '"replay reads nothing but the log", a test must be able to falsify it.'
        ),
        (
            "An ordering that depends on a HashMap, which makes a determinism claim "
            "false while every test passes on one machine."
        ),
        (
            "A boundary that is described as containment but is only a guardrail. Say "
            "which one it is, in the code and in the doc."
        ),
        "A test that would still pass if the feature were deleted.",
        "Widening your own scope, or your own permission, to get unblocked.",
    ],
}

# What a brief says, per kind of work. The `implement` section is what every
# brief said before the field existed, and the others say what to produce
# instead - because the failure this fixes is a `fix` lane being told "here is
# the new module and its tests" when its job was a defect in code that already
# merged. The difference is not a heading: each section names the artifact the
# reviewer will look for.
KIND_BRIEFS = {
    "implement": """\
## What kind of work this is: `implement`

New behaviour that did not exist. You write code, and your evidence is a test
that **fails without the change** - run it before and after, and say what it
said both times. A test that would still pass if the feature were deleted is not
evidence of the feature.
""",
    "fix": """\
## What kind of work this is: `fix`

A defect in code that already merged. The tests passed before you started; that
is exactly what the defect did, so "the suite is green" proves nothing.

Your evidence is a **mutation that reddens**: revert your fix (or delete the
guard, or restore the old branch) and show the test going red, then put it back
and show it green. A repro that stops failing is the same thing stated the other
way. Say which line you mutated and what the output was.

**Clean before you prove it: `cargo clean -p <crate>` for the crate under
mutation.** A cached artifact built before your edit is reused when its mtime
looks newer than the source, so the mutation is never compiled: the command
exits 0, the output looks right, and nothing was tested. `touch` on the mutated
file is not enough - that is exactly the case that fails. **A mutation that
should have red and did not is usually a stale artifact, not a missing guard**;
the inverse is the dangerous one, because a mutation that reds for the wrong
reason is loud and a mutation that greens is silent.

Put the mutation on a line of its own in the evidence list - one entry naming
the line you mutated and the output you saw - because the rule that reads it is
a text match, and a marker buried in prose beside a command is satisfied by
accident.
""",
    "test": """\
## What kind of work this is: `test`

Coverage of a property that already exists. You write tests, not behaviour: if
the only way to make your test pass was to change the code under it, that is a
finding, not a test.

Your evidence is **the mutation the new test catches**. Break the property on
purpose, show the new test red, restore it, show it green. A test that passes
against an empty implementation catches nothing.

**Clean before you prove it: `cargo clean -p <crate>` for the crate under
mutation.** A cached artifact built before the edit is reused when its mtime
looks newer than the source, so the mutation is never compiled: the command
exits 0, the output looks right, and the test was never exercised. `touch` on
the mutated file is not enough - that is exactly the case that fails. **A
mutation that should have red and did not is usually a stale artifact, not a
missing guard.**

Put the mutation on a line of its own in the evidence list - one entry naming
the line you mutated and the output you saw - because the rule that reads it is
a text match, and a marker buried in prose beside a command is satisfied by
accident.
""",
    "docs": """\
## What kind of work this is: `docs`

A document that is wrong. You write prose, and the deliverable is the corrected
document itself.

Your evidence is **the document and a check that reads it**: a command that
fails when the sentence is wrong (a grep for the old wording, a link check, a
script that reads the file). Running the workspace suite is not evidence here -
it passed before your change and says nothing about a sentence.
""",
    # `audit` takes no implementer brief - `KINDS_WITHOUT_A_LANE` holds it, and
    # `render` refuses before this table is read - so this entry is never
    # printed by anything. It is kept because the item that added the mutation
    # rule names three places the rule is stated (`fix`, `test`, `audit`) and
    # this is the third, and because a kind dropped from the table is a kind a
    # later edit could reintroduce without the rule. `dispatch_test.py` pins it
    # directly, since text no brief prints cannot be pinned through a brief.
    "audit": """\
## What kind of work this is: `audit`

Verification of work that already landed. **You write nothing**: no code, no
test, no fix, no scope widening. The product is a verdict, and a change you made
while auditing is a change nobody asked for.

Your evidence is a **verdict with mutations**: for each claim you check, name
the mutation you applied to the landed code to see whether the claim holds, and
what happened. `git log`, the diff and the test names are how you find the
claims; the mutations are how you test them. A verdict with no mutation is an
opinion.

**Clean before each mutation, and keep the cache per copy.** Run
`cargo clean -p <crate>` for the crate under mutation: a cached artifact built
before the edit is reused when its mtime looks newer than the source, so the
mutation is never compiled and the claim looks confirmed. `touch` on the mutated
file is not enough - that is exactly the case that fails. A copy of the tree has
the same hazard when it shares a `CARGO_TARGET_DIR`: give each copy its own, and
do not copy the cache along with the tree. **A mutation that should have red and
did not is usually a stale artifact, not a missing guard.**
""",
    "conflict": """\
## What kind of work this is: `conflict`

A merge that did not apply. The resolution is the work, and the resolution is
not "take one side": a conflicted region usually wants both halves, reordered.

Your evidence is **the resolution and the gate on the merged tree**. Name each
conflicted region and what you kept from each side, then show the gate green on
the tree that contains the merge. A conflict resolved by deleting one side is a
finding for the coordinator, not a resolution.
""",
    "migrate": """\
## What kind of work this is: `migrate`

A schema or format change. Both shapes exist while you work, and both must stay
readable: a document written before the change and a document written after it.

Your evidence is **the old and the new both readable** - a test that parses one
of each, and a refusal that names the value when the shape is wrong. A migration
whose only test writes the new shape has not tested the migration.
""",
}

# The same seven sections, in the reviewer's voice.
#
# The reviewer's brief used to append `KIND_BRIEFS` verbatim, so a reviewer of a
# `fix` item was told "The tests passed before you started" - an instruction to
# the implementer, in a document whose first line says the reader may not write
# anything. The content is the same rule; the person is different. What the
# reviewer needs is the claim to test and the evidence that proves it, in the
# third person, so the checklist it answers is about the item and not itself.
KIND_REVIEWER_BRIEFS = {
    "implement": """\
## What kind of work this is: `implement`

New behaviour that did not exist. The claim to check is that the code is new and
that a test would fail without it. Run the evidence against the parent commit, or
revert the change in a scratch copy, and say what it did both ways. A test that
would still pass with the feature deleted is not evidence of the feature, and
that is a blocking finding.
""",
    "fix": """\
## What kind of work this is: `fix`

A defect in code that already merged. The suite was green before the fix, which
is exactly what the defect did, so a green suite proves nothing here. The
evidence to look for is a **mutation that reddens** - the fix reverted, the test
red, the fix restored, the test green - on a line of its own, naming the mutated
line and the output. A `fix` whose evidence is "the tests pass" is VACUOUS, and
the finding is that nobody demonstrated the defect.

**Clean before mutating: `cargo clean -p <crate>` for the crate under
mutation.** A cached artifact built before the edit is reused when its mtime
looks newer than the source, so the reverted fix is never compiled and the proof
passes falsely; `touch` is not enough. A mutation that should have red and did
not is usually a stale artifact, not a missing guard.
""",
    "test": """\
## What kind of work this is: `test`

Coverage of a property that already exists. The claim is that the new test
catches something, so the check is the mutation it catches: break the property,
watch the new test go red, restore it, watch it green. The evidence line must
name the mutated line and the output. A test that passes against an empty
implementation catches nothing, and a change to the code under test is a finding
rather than a test.

**Clean before mutating: `cargo clean -p <crate>` for the crate under
mutation.** A cached artifact built before the edit is reused when its mtime
looks newer than the source, so the broken property is never compiled and the
proof passes falsely; `touch` is not enough. A mutation that should have red and
did not is usually a stale artifact, not a missing guard.
""",
    "docs": """\
## What kind of work this is: `docs`

A document that was wrong. The deliverable is the corrected prose, and the
evidence is a check that reads it: a grep for the old wording, a link check, a
script that reads the file. The workspace suite is not evidence here - it passed
before the sentence changed and says nothing about a sentence. Run the document
check, and see whether it fails against the old wording.
""",
    "audit": """\
## What kind of work this is: `audit`

Verification of work that already landed. **Nothing is written**: no code, no
test, no fix, no scope widening. The product is the verdict, and a change made
while auditing is a change nobody asked for, which is a blocking finding in
itself.

The evidence to look for is a **verdict with mutations**: for each claim checked,
the mutation applied to the landed code to see whether the claim holds, and what
happened. `git log`, the diff and the test names are how the claims are found;
the mutations are how they are tested. A verdict with no mutation is an opinion,
and it is VACUOUS.

**Clean before mutating, and keep the cache per copy: `cargo clean -p <crate>`
for the crate under mutation.** A cached artifact built before the edit is
reused when its mtime looks newer than the source, so the mutation is never
compiled and the claim looks confirmed; `touch` is not enough. A copy that
shares a `CARGO_TARGET_DIR` has the same hazard - give each copy its own, and do
not copy the cache with the tree. A mutation that should have red and did not is
usually a stale artifact, not a missing guard.
""",
    "conflict": """\
## What kind of work this is: `conflict`

A merge that did not apply. The resolution is the work, and "take one side" is
not a resolution: a conflicted region usually wants both halves, reordered. The
evidence is the resolution and the gate on the merged tree - each conflicted
region named, with what was kept from each side, and the gate green on the tree
that contains the merge. A conflict resolved by deleting one side is a finding
for the coordinator.
""",
    "migrate": """\
## What kind of work this is: `migrate`

A schema or format change. Both shapes exist while the change lands, and both
must stay readable: a document written before the change and one written after
it. The evidence is a test that parses one of each, and a refusal that names the
value when the shape is wrong. A migration whose only test writes the new shape
has not tested the migration.
""",
}

SLICE_RULE = """\
## The slice rule

An implementation is a slice that fits one sitting: one behaviour, one crate's
worth of paths, one evidence command per slice. A child that needs two
behaviours is two children under this epic, not a wider child.

Every slice still pays a full gate at merge. The gain is a smaller diff, a
faster review and more parallel lanes, not less total gate time.
"""

HOUSE_RULES = """\
## House rules

- No `unsafe`. The workspace forbids it, with one documented exception.
- No `unwrap` or `expect` outside tests. Tests use
  `-> Result<(), Box<dyn std::error::Error>>` and `?`, matching the existing
  suites.
- Tests must not depend on host state: inject cores, load, time and randomness,
  or the test measures the machine instead of the code.
- The tree requires Python 3.14 (`pyproject.toml`, and `ty`/`ruff` target it).
  `scripts/gates/offline.sh` asks the `python3` on PATH for its version once,
  prints the interpreter and version in the digest, and pins that binary for
  every step and every test that spawns `python3` by name. A 3.13 `python3` is
  exit 2 naming both versions: the host cannot answer, the tree is not red.
- No `sleep` as synchronisation. Wait on the frame, the file or the artifact,
  with a bounded deadline and a name for what you are waiting for.
- A test that asserts nothing is a defect. Assert the property, not that the
  code ran.
- ASCII only, in code and comments.
- Commit messages: `type(scope): lowercase imperative description`, subject at
  most 72 characters, no trailing period, body lines at most 80. The
  `commit-msg` hook is installed and will refuse a bad message.
- To bring the integration branch into your lane:
  `git merge -m "chore(lane): bring automata/dev into <ID>" automata/dev`. A bare
  `git merge` produces a subject the hook refuses.
- Commit as soon as the tree builds and the tests pass, before polishing. Then
  run the evidence, then commit fixups. Leave the tree clean.
"""

# Every guard an item adds is a rule, and a rule with no failing test is not
# implemented - SPEC section 11 says so. The brief used to ask for one mutation,
# the item's headline change, so the refusal arm, the retry, the state check,
# the cap and the fallback the item added on the way went to review untested:
# nine of the twelve first-round fails on 2026-11-30 were exactly that. The
# section is a rule, not a hint, and the report shape below carries one line per
# guard so the omission is visible before a reviewer spends a gate on it.
GUARD_RULE = """\
## Every guard you add needs a test that reds without it

A guard is a rule the code enforces: a refusal arm, a retry, a state check, a
cap, a fallback, a bound, a default that hides a missing case. Each one is a
rule, and `SPEC.md` section 11 requires every rule an item introduces to have a
test that fails without it. The headline change is only the first of them.

So the mutation proof is not one mutation. For **each** guard:

- remove or disable that one guard, and name the test that goes red;
- restore it, and show the same test green;
- if no test reds, the guard has no test. That is a finding, not a footnote.

An item that adds three guards and proves one has proved a third of its work,
and the reviewer will find the other two in the same round.

**Clean the crate before each mutation proof**, and say that you did: a stale
artifact turns a proof into a green lie. For a `fix`, `test` or `audit` item the
kind section above says why and how; every other kind states no mutation rule,
so there is no clean step to copy from it.
"""

# The reviewer's copy of the guard rule. The content is the same rule; the
# reader is not. The reviewer does not write the missing test, so the section
# states what to check and how to report it - every guard in one verdict,
# because a round per defect is what the class cost before this existed.
GUARD_RULE_REVIEWER = """\
## Every guard the item adds needs a test that reds without it

A guard is a rule the code enforces: a refusal arm, a retry, a state check, a
cap, a fallback, a bound, a default that hides a missing case. Each one is a
rule, and `SPEC.md` section 11 requires every rule an item introduces to have a
test that fails without it. The headline change is only the first of them.

Mutate every guard, not only the headline change: remove it, run the suite, and
name the test that reds. A guard whose removal leaves the suite green has no
test, and that is a blocking finding.

**Name every such guard in this one verdict.** One round per defect class, not
one per defect: a verdict that reports one instance and withholds the other two
buys a second round for a defect already found, and a third for the next one.
Enumerate the class with a file and line for each, and let one round settle it.
"""

REVIEW_PROTOCOL = """\
## What the reviewer will check

The review is adversarial whatever effort the item ran at, and the header above
states which one this is. Before you report, assume the reviewer will:

1. Rerun every evidence line itself, with a tool that classifies a run as
   VACUOUS when it exits 0 but ran zero tests, or when the binary is a stub.
2. Read every assertion and ask whether it would fail if the feature were
   deleted. A test that passes on an empty implementation is a blocking finding.
3. Check the scope: every changed path must be inside the declared globs.
4. Look for the invariant the item adds, and require a test that fails without
   it.
5. Read the module docs and try to falsify every claim in them.
"""


def work_bullets(item: dispatch.Item) -> list[str]:
    """Flatten the `- ` or `N. ` items under the item's `## Work`.

    Both shapes are legal: most items state Work as dashes, and a numbered list
    is the same contract with ordinals. Recognising only dashes printed a brief
    with no Work section at all for A6.16 and H8.9, which is worse than a
    paraphrase: the implementer answered a brief that had lost the item.

    A bullet that wraps over several lines is joined, so the list the brief prints
    is the list the item states. Returns an empty list when the item has no
    `## Work` section, which is legal: an item may state its work as prose, and a
    brief that invented bullets would be worse than one that printed none.

    The lines come from `item.body`, which `load_board` read once. Reading
    `item.path` again made a second reader of the same file: the scope and the
    evidence came from the first read while the Work list came from the second,
    and a file that changed between them produced a brief that quoted a task the
    board never parsed. One read yields both.
    """
    lines = item.body.splitlines()
    start = None
    for index, line in enumerate(lines):
        if line.strip() == "## Work":
            start = index + 1
            break
    if start is None:
        return []
    bullets: list[str] = []
    current: list[str] = []
    for line in lines[start:]:
        if line.startswith("## "):
            break
        bullet = re.match(r"^(?:- |\d+\.\s+)(.*)$", line)
        if bullet:
            if current:
                bullets.append(" ".join(current))
            current = [bullet.group(1).strip()]
        elif current and line.strip():
            current.append(line.strip())
        elif current and not line.strip():
            bullets.append(" ".join(current))
            current = []
    if current:
        bullets.append(" ".join(current))
    return [bullet for bullet in bullets if bullet]


def forced_rows(item: dispatch.Item) -> list[dispatch.ForcedFile]:
    """Find the forced-file rows the item's own scope already touches.

    Printing the whole table says nothing: the implementer needs the rows that
    name a file this item may edit. The match is `glob_overlaps` between the
    item's claims and the row's `applies` patterns - the same conservative test
    the scheduler uses for two lanes, because a row printed for a path the item
    will not touch costs a sentence and a row withheld costs a review round.
    """
    return [
        row
        for row in dispatch.FORCED_FILES
        if any(
            dispatch.glob_overlaps(claim, pattern)
            for claim in (*item.scope, *item.exclusive)
            for pattern in row.applies
        )
    ]


def why_paragraph(item: dispatch.Item) -> str:
    """Read the first paragraph under the item's `## Why`, if it has one.

    The resolver is told what each side was doing, and the side's own "why" is
    the shortest honest statement of it. The first paragraph only: the section
    often continues into the incident report, which is the implementer's context
    and not the resolver's task.
    """
    lines = item.body.splitlines()
    start = None
    for index, line in enumerate(lines):
        if line.startswith("## Why"):
            start = index + 1
            break
    if start is None:
        return ""
    paragraph: list[str] = []
    for line in lines[start:]:
        if line.startswith("## "):
            break
        if line.strip():
            paragraph.append(line.strip())
        elif paragraph:
            break
    return " ".join(paragraph)


def other_side(
    paths: list[str], items: dict[str, dispatch.Item]
) -> tuple[list[tuple[str, dispatch.Item | None]], list[str]]:
    """Find the items whose landings touched the conflicted paths on automata/dev.

    The board records each landing's item in its merge message (`Item: <ID>`), so
    the other side of a conflict can be named rather than guessed: read the
    first-parent history of automata/dev for the conflicted paths and take the item
    trailers. When no trailer is found - a direct commit, or a bootstrap - the
    commit subjects are returned instead, because a brief that invents an owner
    is worse than one that says which commits it could not attribute.
    """
    # The history that matters is `automata/dev`'s, and that branch is checked out in
    # the coordinator worktree. `board_root()` is not it when the live board
    # lives in the main checkout (a fixture, or before the coordinator worktree
    # carries a board): the main checkout is on `main` and would attribute the
    # other side to the wrong commits.
    root = dispatch.repo_root()
    coord = dispatch.coord_worktree(root)
    history = coord if coord.exists() else root
    proc = subprocess.run(
        [
            "git",
            "log",
            "--first-parent",
            "--merges",
            "-n",
            "12",
            "--format=%B%x00",
            "--",
            *paths,
        ],
        cwd=history,
        capture_output=True,
        text=True,
        check=False,
    )
    found: list[tuple[str, object | None]] = []
    seen: set[str] = set()
    if proc.returncode == 0:
        for record in proc.stdout.split("\0"):
            if not record.strip():
                continue
            for item_id in re.findall(r"(?m)^Item:\s+(\S+)\s*$", record):
                if item_id in seen:
                    continue
                seen.add(item_id)
                found.append((item_id, items.get(item_id)))
    if found:
        return found, []
    subjects_proc = subprocess.run(
        [
            "git",
            "log",
            "--first-parent",
            "-n",
            "5",
            "--format=%s%x00",
            "--",
            *paths,
        ],
        cwd=history,
        capture_output=True,
        text=True,
        check=False,
    )
    subjects = (
        [line for line in subjects_proc.stdout.split("\0") if line.strip()]
        if subjects_proc.returncode == 0
        else []
    )
    return [], subjects


def render_resolver(item: dispatch.Item, items: dict[str, dispatch.Item]) -> str:
    """Render the brief for the agent that resolves a recorded landing conflict.

    Not "resolve the conflict": a conflict resolution has three failure modes,
    and a brief that does not name them produces all three. So the brief carries
    the two sides' intent, the conflicted paths and the region count, where the
    resolver runs and why, each failure mode in the terms that catch it, and the
    evidence rule `merge` will apply to the result.
    """
    attempt = item.merge_attempt
    if attempt is None:
        msg = (
            f"{item.id} records no landing conflict. Run `dispatch.py merge "
            f"{item.id}` first: a resolver brief exists only after git reported "
            "the unmerged paths, because a conflict nobody recorded is a merge "
            "that failed, not a piece of work."
        )
        raise SystemExit(msg)
    paths = list(attempt.conflicted_paths)
    # The worktree container is resolved at run time: the re-home moves it
    # under `.automata/worktrees`, so the printed path must name the one this
    # checkout has, not a constant.
    root = dispatch.repo_root()
    worktrees = dispatch.worktrees_dir(root).relative_to(root).as_posix()
    lines: list[str] = []
    lines.append(f"# Resolve the landing conflict on {item.id} - {item.title}")
    lines.append("")
    lines.append(
        f"You are resolving a merge conflict for {item.id} at **{item.effort}** "
        f"effort. This is not a re-implementation: the work is done and reviewed. "
        "What failed is the landing."
    )
    lines.append("")
    chain = dispatch_chain(item.effort)
    lines.append(
        f"**Dispatch at `{chain[0]}`.** That is what `{item.effort}` means here."
    )
    if len(chain) > 1:
        lines.append(
            "If that provider refuses or rate-limits, the next entry is "
            + " then ".join(f"`{entry}`" for entry in chain[1:])
            + ". A fallback is not a different effort."
        )
    lines.append("")
    lines.append("## What happened")
    lines.append("")
    lines.append(
        f"`merge` tried to land the reviewed commit `{attempt.commit}` and git "
        f"left {attempt.regions} conflict region(s) in {len(paths)} path(s):"
    )
    lines.append("")
    lines.extend(f"- `{path}`" for path in paths)
    lines.append("")
    lines.append(
        "The conflict is recorded on the item as `merge_attempt`, and the item is "
        "still `in-review`: the commit is reviewed, the verdict is what was cleared "
        "so the resolution can be reviewed in its place. Do not reopen the item and "
        "do not re-report the lane."
    )
    lines.append("")
    lines.append("## What each side was doing")
    lines.append("")
    lines.append(f"### This side: `{item.id}` - {item.title}")
    lines.append("")
    why = why_paragraph(item)
    if why:
        lines.append(why)
        lines.append("")
    bullets = work_bullets(item)
    if bullets:
        lines.append("Its work list:")
        lines.append("")
        lines.extend(f"- {bullet}" for bullet in bullets)
        lines.append("")
    others, subjects = other_side(paths, items)
    if others:
        for other_id, other in others:
            if other is None:
                lines.append(f"### The other side: `{other_id}` (not on the board)")
                lines.append("")
                continue
            lines.append(f"### The other side: `{other_id}` - {other.title}")
            lines.append("")
            other_why = why_paragraph(other)
            if other_why:
                lines.append(other_why)
                lines.append("")
            other_bullets = work_bullets(other)
            if other_bullets:
                lines.append("Its work list:")
                lines.append("")
                lines.extend(f"- {bullet}" for bullet in other_bullets)
                lines.append("")
    elif subjects:
        lines.append(
            "`automata/dev` could not name an item for the other side; these are the "
            "commits already on it that touched the conflicted paths:"
        )
        lines.append("")
        lines.extend(f"- {subject}" for subject in subjects)
        lines.append("")
    else:
        lines.append(
            "`automata/dev` has no commit history for these paths that this brief can "
            "read. Read the first-parent log of the two sides yourself."
        )
        lines.append("")
    lines.append("## Where you work, and why there")
    lines.append("")
    lines.append("Create your own worktree from the lane, then reproduce the merge:")
    lines.append("")
    lines.append("```sh")
    lines.append(f"git worktree add {worktrees}/resolve-{item.id} \\")
    lines.append(
        f"  -b {dispatch.RESOLVE_BRANCH_PREFIX}-{item.id} "
        f"{dispatch.LANE_BRANCH_PREFIX}-{item.id}"
    )
    lines.append(f"cd {worktrees}/resolve-{item.id}")
    lines.append(f"git merge {dispatch.INTEGRATION_BRANCH}")
    lines.append("```")
    lines.append("")
    lines.append(
        f"**Not the coordinator's worktree.** "
        f"`{worktrees}/coord` is where every landing is "
        "serialized and gated; a resolver writing there would hold the merge "
        "queue and could touch another item's landing while it is being gated."
    )
    lines.append("")
    lines.append(
        f"**Not the lane.** `{worktrees}/{item.id}` is the "
        "reviewed commit, frozen. Amending it would make the reviewer read a "
        "different commit from the one the verdict names."
    )
    lines.append("")
    lines.append(
        f"**Your branch is the resolution.** "
        f"`{dispatch.RESOLVE_BRANCH_PREFIX}-{item.id}` is a new commit "
        f"whose parent is the reviewed lane tip `{attempt.commit}`, so the work that "
        "was reviewed is still in the history `merge` checks, and the resolution is "
        "a commit the reviewer can read before it lands."
    )
    lines.append("")
    lines.append(
        "If the recorded paths no longer conflict, stop and report it: `automata/dev` "
        "moved and the recorded attempt is stale. Do not manufacture a conflict to "
        "match the record."
    )
    lines.append("")
    lines.append("## The three failure modes")
    lines.append("")
    lines.append(
        "1. **Taking one side wholesale, on any path.** `git checkout --ours` or "
        "`--theirs` is not a resolution; it silently deletes the other lane's "
        "work. The rule is per path: `merge` refuses a path whose resolved blob "
        "equals one parent's, whether every path took the same side or the take "
        "is mixed (ours here, theirs there). Keep both halves, reordered, or "
        "name that path as dropped with a reason."
    )
    lines.append("")
    lines.append(
        "2. **Resolving syntactically.** Both sides compile and the meaning is "
        "gone. Two lists that should be one, left as two, is this failure: read "
        "what each side added, not only where the markers are."
    )
    lines.append("")
    lines.append(
        "3. **Resolving the conflict and not the consequence.** A conflict in a "
        "generated file or a census means the artefact must be regenerated and "
        "committed with the resolution. `merge` runs `python3 scripts/scaffold.py "
        "--check` on the merged tree and refuses a drift."
    )
    lines.append("")
    lines.append("## What your resolution must carry")
    lines.append("")
    lines.append(
        "- Every recorded path accounted for. Keep its work, or put "
        "`Dropped: <path>: <why the side was superseded>` in the resolution commit "
        "message; `merge` accepts a missing path only with that reason."
    )
    lines.append(
        f"- A normal commit on `{dispatch.RESOLVE_BRANCH_PREFIX}-{item.id}`, not "
        f"an amendment. Do not rewrite "
        f"`{dispatch.LANE_BRANCH_PREFIX}-{item.id}`."
    )
    lines.append(
        "- The regenerated artefact, in the same commit, when a conflicted path is "
        "generated."
    )
    lines.append("")
    lines.append("## Evidence you must make pass")
    lines.append("")
    lines.append("On your resolved tree, in this order:")
    lines.append("")
    lines.extend(evidence_listing(entry) for entry in item.evidence)
    lines.append(
        "- `bash scripts/gates/offline.sh` (the gate runs again on the merged tree)"
    )
    lines.append("")
    lines.append(
        "A line beginning `mutation -` is a note, not a command: it is the "
        "instruction to reproduce the evidence, not a line to run or make pass. "
        "Run the command that observes the mutation, and report that exit code."
    )
    lines.append("")
    lines.append("Then commit the resolution and hand it to a reviewer:")
    lines.append("")
    lines.append("```sh")
    lines.append(
        f'git add -A && git commit -m "fix(merge): resolve {item.id}\'s landing conflict"'
    )
    lines.append(
        f"python3 scripts/coord/brief.py {item.id} --role reviewer --commit <resolution sha>"
    )
    lines.append("```")
    lines.append("")
    lines.append("## Report")
    lines.append("")
    lines.append(
        "Return the YAML report shape from your agent instructions. `outcome: "
        "in-review` with the resolution commit sha, the conflicted paths each "
        "accounted for (kept from which side, or dropped and why), and the exit "
        "code of every evidence line that ran."
    )
    return "\n".join(lines) + "\n"


def render_epic(item: dispatch.Item, items: dict[str, dispatch.Item]) -> str:
    """Render the brief for an epic: the contract its children are dispatched from.

    `KINDS_WITHOUT_A_LANE` holds `audit` and `epic`, and the implementer branch
    used to refuse both with the audit's sentence - an epic "writes nothing" -
    which is true and useless. An epic is the scope, the child list and the
    slice rule a coordinator dispatches from, so the contract is the brief.

    The children come from `dispatch.children_of`, the board's `parent` graph,
    and not from the item's `## Slices` prose: the prose is a note that can
    name a child which does not exist and miss one that does, while the graph
    is what `validate`, `plan` and `close` enforce. The epic's own effort is
    printed as a recorded fact, never as a dispatch string: nothing is
    dispatched for the epic itself, and each child's brief prints the variant
    that child runs at.
    """
    children = dispatch.children_of(item.id, items)
    board = dispatch.board_rel(dispatch.board_root())
    lines: list[str] = []
    lines.append(f"# {item.id} - {item.title}")
    lines.append("")
    lines.append(
        f"`{item.id}` is an **epic**: a contract, not a lane. It writes no code, "
        "holds no worktree and takes no implementer. Its state is derived from "
        "its children, so `in-progress` on this item means a slice is live, not "
        "that an agent is working on the epic."
    )
    lines.append("")
    lines.append(
        f"**Dispatch its children, never the epic.** `dispatch.py start "
        f"{item.id}` is refused, and `plan` never offers it a wave slot. The "
        f"epic's recorded effort ({item.effort}) selects nothing here; each "
        "child's own brief prints the effort variant that child runs at."
    )
    lines.append("")
    lines.append("## The contract")
    lines.append("")
    lines.append(
        f"`{board}/{item.id}.md`, and the copy that counts is "
        f"`../coord/{board}/{item.id}.md`: every child is reviewed against it, "
        "so it changes only when the coordinator decides the contract changed."
    )
    why = why_paragraph(item)
    if why:
        lines.append("")
        lines.append(why)
    work = work_bullets(item)
    if work:
        lines.append("")
        lines.append("The work the contract covers:")
        lines.append("")
        lines.extend(f"- {bullet}" for bullet in work)
    lines.append("")
    lines.append("## Scope")
    lines.append("")
    lines.append(
        "The epic's declared envelope, not one lane's writable set. Each child "
        "carries the scope its slice may touch; a child that needs a path "
        "outside its own scope reports it rather than widening it."
    )
    lines.append("")
    lines.extend(f"- `{scope}`" for scope in item.scope)
    if item.exclusive:
        lines.append("")
        lines.append(
            "Exclusive keys (the scheduler serializes these): "
            + ", ".join(f"`{key}`" for key in item.exclusive)
        )
    lines.append("")
    lines.append("## Its children, from the board")
    lines.append("")
    lines.append(
        "`parent:` is the board's link and the only child list that decides "
        "anything: the item's `## Slices` prose is a note, and a child that "
        "exists only there is neither dispatched nor closed."
    )
    lines.append("")
    if children:
        for child in children:
            label = f"`{child.id}`"
            lines.append(
                f"- {label:<10} {child.state:<11} {child.size:<3} "
                f"{child.kind:<9} {child.title}"
            )
    else:
        lines.append(
            "- none: `validate` refuses a childless epic, so this board is "
            "broken before it schedules anything."
        )
    lines.append("")
    lines.append(SLICE_RULE)
    lines.append("## Evidence the children must make pass")
    lines.append("")
    lines.append(
        "No single child runs this whole list; the slices collectively must. "
        "It is the contract's evidence, and the reviewer of a landing checks the "
        "part that landing claims:"
    )
    lines.append("")
    lines.extend(evidence_listing(entry) for entry in item.evidence)
    lines.append("")
    lines.append("## How the epic lands")
    lines.append("")
    lines.append(
        "A child is started, reported, reviewed and merged like any item. Once "
        "every child is terminal the coordinator closes the epic "
        f"(`dispatch.py close {item.id} --outcome done`), which is where its "
        "outcome is recorded: the board's derived `closed` carries none until "
        "then, and that absence is not a `None` outcome."
    )
    lines.append("")
    lines.append("## What to do next")
    lines.append("")
    lines.append(
        "Dispatch a child: `python3 scripts/coord/brief.py <child> --role "
        "implementer`, then `dispatch.py start <child>`. A child that is "
        "`in-review` goes to a reviewer; a `closed` child is finished. Do not "
        f"open, start or report `{item.id}` itself."
    )
    lines.append("")
    return "\n".join(lines) + "\n"


def render(
    item: dispatch.Item,
    role: str,
    commit: str | None,
    items: dict[str, dispatch.Item] | None = None,
) -> str:
    """Render the brief for `item` in `role`, at `commit` when one is named."""
    board = dispatch.board_rel(dispatch.board_root())
    lines: list[str] = []

    if role == "implementer":
        # An epic takes no lane and writes no code, but it is not an audit: the
        # contract below is what the coordinator dispatches its children from.
        # The check is first because `KINDS_WITHOUT_A_LANE` holds both kinds,
        # and the audit branch's "writes nothing" sentence is true of an epic
        # and useless to it.
        if item.kind == "epic":
            return render_epic(item, items or {})
        if item.kind in KINDS_WITHOUT_A_LANE:
            msg = (
                f"{item.id} is {article(item.kind)} {item.kind} item, and "
                f"{article(item.kind)} {item.kind} writes nothing: "
                "there is no implementer brief for it. Dispatch a reviewer against "
                f"the landed commit instead: `brief.py {item.id} --role reviewer "
                "--commit <sha>`."
            )
            raise SystemExit(msg)
        lines.append(f"# {item.id} - {item.title}")
        lines.append("")
        lines.append(
            f"You are working item {item.id} at **{item.effort}** effort "
            f"(size {item.size}). Its kind is `{item.kind}`, which decides what "
            "your evidence has to be."
        )
        lines.append("")
        # The effort is a field on the model, not a word in a brief. Printing the
        # exact string is what stops the coordinator dispatching `max` work at the
        # default variant, which is the failure the field exists to prevent.
        chain = dispatch_chain(item.effort)
        lines.append(
            f"**Dispatch at `{chain[0]}`.** That is what `{item.effort}` means "
            "here: the model's reasoning effort, not a description of how hard "
            "the work feels. Do not run it at another variant, and do not ask "
            "for a different one."
        )
        if len(chain) > 1:
            lines.append("")
            lines.append(
                "If that provider refuses or rate-limits, the next entry is "
                + " then ".join(f"`{entry}`" for entry in chain[1:])
                + ". A fallback is not a different effort - the variant stays."
            )
        lines.append("")
        lines.append("## Where you work")
        lines.append("")
        lines.append(
            f"`{worktree_dir(item.id)}`, "
            f"branch `{dispatch.LANE_BRANCH_PREFIX}-{item.id}`. Work only there. "
            "Every command runs in that "
            "directory."
        )
        lines.append("")
        if item.parent is not None:
            # A child's brief named its own lane and nothing about the epic it
            # slices: the implementer could read "your parent is in-progress" as
            # a lane that is running, or try to start the epic. The parent is a
            # contract, and this paragraph is where that is said.
            parent = (items or {}).get(item.parent)
            title = f" - {parent.title}" if parent is not None else ""
            lines.append("## Its parent")
            lines.append("")
            lines.append(
                f"This item is a slice of `{item.parent}`{title}, an epic. The "
                "parent is a **contract, not a lane**: it holds no worktree, "
                "writes no code and takes no implementer, and its state is "
                "derived from its children. Your lane is your own, and your "
                "commit is what the contract waits on; do not open, start or "
                "report the parent."
            )
            lines.append("")
        lines.append("## Read first, in this order")
        lines.append("")
        lines.append(
            f"1. `{board}/{item.id}.md` - your item, and the copy that counts is "
            f"`../coord/{board}/{item.id}.md`, not the one in your lane. Your "
            "lane was cut from a commit, and the board has moved "
            "since: the scope, the work and the evidence in your lane's copy are "
            "as old as that commit. Reading the stale one is how an implementer "
            "measures its work against a scope that was widened after it started, "
            "and reports a deviation that is not one."
        )
        lines.append(
            f"2. `SPEC.md` {DESIGN_BY_MILESTONE.get(item.milestone, 'the whole design')}."
        )
        lines.append("3. `AGENTS.md` - the repository profile and its forbidden list.")
        lines.append("")
        # The item's work list, quoted. A brief that says "the item wins" and then
        # paraphrases it is how a ten-query item becomes a five-query
        # implementation: the implementer answers the brief, and the brief lost
        # half the item. So the bullets are printed, and each must be answered.
        work = work_bullets(item)
        if work:
            lines.append("## Every bullet in the item's `## Work`, and you answer each")
            lines.append("")
            for number, bullet in enumerate(work, start=1):
                lines.append(f"{number}. {bullet}")
            lines.append("")
            lines.append(
                "Your report says, for each of the above, whether it landed. A bullet "
                "you did not implement is a deviation with a reason, not silence - a "
                "partial implementation reported as `in-review` is the defect a "
                "reviewer exists to catch, and it costs a whole round."
            )
            lines.append("")
        # What kind of work this is, which is not a heading: it decides the
        # artifact the reviewer will ask for, and an `audit` lane is told here
        # that it writes nothing at all.
        lines.append(KIND_BRIEFS.get(item.kind, KIND_BRIEFS["implement"]))
        lines.append("## Scope")
        lines.append("")
        lines.extend(f"- `{scope}`" for scope in item.scope)
        if item.exclusive:
            lines.append("")
            lines.append(
                "Exclusive keys (the scheduler serializes these): "
                + ", ".join(f"`{key}`" for key in item.exclusive)
            )
        lines.append("")
        lines.append(
            "Nothing outside that list. If you need to change a file it does not "
            "name, stop and report it as a deviation with the reason. Widening your "
            "own scope is the one failure the board cannot repair."
        )
        lines.append("")
        # A scope that names a module matching no file is a module the item is
        # about to create, and a Rust module does not compile until the crate
        # root declares it. The warning comes from the same function `start`
        # prints, so the implementer and the coordinator read one sentence.
        scope_warnings = dispatch.module_scope_warnings(item)
        if scope_warnings:
            lines.append("## The module this scope creates")
            lines.append("")
            lines.append(
                "A scope entry below names a module the tree does not have yet, "
                "and the crate root that must declare it is not in scope. Fix "
                "the record now, before you write the module: the merge refuses "
                "a root file the scope does not name."
            )
            lines.append("")
            lines.extend(f"- {warning}" for warning in scope_warnings)
            lines.append("")
        # A scope is a claim about files, and some of those files force a second
        # one: the census renders a manifest, a gate step carries a fixture
        # stand-in, a new module appends to a shared list. The table is in
        # `scripts/coord/fields.md`; the rows below are the ones this item's own
        # scope already touches, printed before the lane starts rather than after
        # a reviewer finds the omission.
        rows = forced_rows(item)
        if rows:
            lines.append("## What this scope forces")
            lines.append("")
            lines.append(
                "A path in the list above drags a second file with it. Check each "
                "row before you commit: if the work needs the file it names, it is "
                "already in scope and you may edit it; if it is not, stop and report "
                "the omission as a deviation rather than widening the record."
            )
            lines.append("")
            for row in rows:
                paths = ", ".join(f"`{path}`" for path in row.paths) or "no single path"
                lines.append(f"- **{row.trigger}** -> {paths}: {row.why}")
                if row.code is not None:
                    lines.append(
                        f"  `validate` refuses a record that omits it (`{row.code}`)."
                    )
            lines.append("")
        # The item's `skills:` field is part of the task the loop runs: the
        # implementer may call a skill only when the item names it, and the
        # board requires the field. A brief that printed the scope and the
        # evidence but not the skills left the implementer with one contract and
        # the loop with another.
        lines.append("## Skills you may call")
        lines.append("")
        if item.skills:
            lines.extend(f"- `{skill}`" for skill in item.skills)
        else:
            lines.append("- none; the item names no skill, so call none")
        lines.append("")
        lines.append(
            "The loop refuses a skill the item does not name, and the reviewer reads "
            "the same list from the item. If the work needs one that is missing, "
            "report it as a deviation - do not substitute another skill."
        )
        lines.append("")
        lines.append("## Evidence you must make pass")
        lines.append("")
        lines.extend(evidence_listing(entry) for entry in item.evidence)
        lines.append("")
        lines.append(
            "Run each of these yourself and record the exit code. A line beginning "
            "`mutation -` is a note, not a command: it is the instruction to "
            "reproduce the evidence, not a line to run or make pass, so run the "
            "command that observes the mutation and report that exit code. If a "
            "line cannot run because a crate it needs is not a dependency of "
            "yours, say so and substitute a library-level test that proves the "
            "same property. A vacuous pass from a stub binary is worse than an "
            "honest substitution."
        )
        lines.append("")
        if lane_local_artifacts(item):
            lines.append(
                "An artifact above under `target/` is a lane-local capture, not the "
                "proof: the directory is gitignored and the file is deleted with "
                "this worktree. Write it if it helps your reviewer while the lane "
                "exists, but do not commit it and do not treat it as the evidence. "
                "The durable proof is the command, rerun by the reviewer on the "
                "merged tree (ADR-0017). A committed artifact must be a document "
                "the item delivers."
            )
            lines.append("")

        lines.extend(testing_section(item))
        traps = TRAPS_BY_EFFORT.get(item.effort, TRAPS_BY_EFFORT["medium"])
        lines.append("## What this effort class gets wrong")
        lines.append("")
        lines.extend(f"- {trap}" for trap in traps)
        lines.append("")
        lines.append(HOUSE_RULES)
        lines.append(GUARD_RULE)
        if item.effort == "max":
            lines.append(REVIEW_PROTOCOL)
        lines.append("## Report")
        lines.append("")
        lines.append(
            "Return the YAML report shape from your agent instructions: id, outcome "
            "(`in-review` with a commit sha, or `blocked` with a reason), summary, "
            "files, evidence with exit codes, deviations, suggestions, questions."
        )
        lines.append("")
        lines.append(
            "It also carries **one line per guard you added**, naming the test "
            "that reds when that guard is removed:"
        )
        lines.append("")
        lines.append("```yaml")
        lines.append("guards:")
        lines.append(
            "  - guard: <the refusal arm, retry, state check, cap, fallback or bound>"
        )
        lines.append(
            "    reds_without_it: <the test, and the command that shows it red>"
        )
        lines.append("```")
        lines.append("")
        lines.append(
            "A guard with no such test is reported under `deviations`, with the "
            "reason - not left silent. An omission caught here costs a sentence; "
            "one a reviewer finds costs a round."
        )

    else:
        # `argparse` hands `--commit ''` over as an empty string, and the board
        # has always read that as no commit at all: a reviewer brief with no sha
        # would tell a reviewer to review nothing. The test is the value's
        # presence, not its type.
        if commit is None or commit == "":
            msg = "a reviewer brief needs --commit <sha>"
            raise SystemExit(msg)
        attempt = item.merge_attempt
        lines.append(f"# Review {item.id} - {item.title}")
        lines.append("")
        lines.append(
            "You are read-only. You may not write, fix, merge or amend anything."
        )
        lines.append("")
        lines.append("## The frozen commit")
        lines.append("")
        lines.append(f"- item: `{item.id}` ({item.effort} effort, size {item.size})")
        lines.append(f"- kind: `{item.kind}`")
        lines.append(f"- commit: `{commit}`")
        # A kind that takes no lane has no lane to name. The audit brief used to
        # print `automata/dev-<id>` and a worktree path that `start` refuses to
        # create, so the reviewer was told to run its evidence in a directory
        # that cannot exist.
        takes_a_lane = item.kind not in KINDS_WITHOUT_A_LANE
        if attempt is not None:
            # The resolution, not the lane: the reviewed work is in the
            # resolution's history, and the resolution is what this reviewer
            # reads.
            lines.append(f"- branch: `{dispatch.RESOLVE_BRANCH_PREFIX}-{item.id}`")
            lines.append(f"- worktree: `{worktree_dir(f'resolve-{item.id}')}`")
            lines.append(
                f"- resolution of: `{attempt.commit}` "
                f"({len(attempt.conflicted_paths)} path(s), {attempt.regions} region(s))"
            )
        elif takes_a_lane:
            lines.append(f"- branch: `{dispatch.LANE_BRANCH_PREFIX}-{item.id}`")
            lines.append(f"- worktree: `{worktree_dir(item.id)}`")
        lines.append("")
        lines.append("## Read first")
        lines.append("")
        lines.append(
            f"`{board}/{item.id}.md` from the coordinator worktree "
            f"(`../coord/{board}/`), not from the lane: the lane's copy may be "
            "stale."
        )
        lines.append(f"`SPEC.md` {DESIGN_BY_MILESTONE.get(item.milestone, '')}.")
        lines.append("")
        if attempt is not None:
            # The evidence rule that `merge` will apply, stated before the reader
            # starts so the checklist it answers is the one that decides the
            # landing. This is the whole difference between reviewing a merge
            # that applied and reviewing code nobody wrote against a test.
            lines.append("## The subject is a merge resolution")
            lines.append("")
            lines.append(
                f"The item's first landing conflicted: `merge` recorded "
                f"{attempt.regions} region(s) across {len(attempt.conflicted_paths)} "
                f"path(s) against `{attempt.commit}`."
            )
            lines.append("")
            lines.extend(f"- `{path}`" for path in attempt.conflicted_paths)
            lines.append("")
            lines.append(
                "This commit is the resolver's resolution, not the implementer's "
                "work. Read it as code nobody wrote against a test, and check the "
                "three things the evidence rule will check:"
            )
            lines.append("")
            lines.append(
                "1. **Every conflicted path is accounted for.** Both sides' work "
                "survived, or the resolution commit message carries "
                "`Dropped: <path>: <why the side was superseded>`. A path that "
                "vanished with no reason is a blocking finding."
            )
            lines.append(
                "2. **No side was taken wholesale, on any path.** A path whose "
                "resolved blob equals automata/dev's blob is `--ours` on that path, and "
                "one that equals the lane's is `--theirs`; the rule is per path, "
                "so a mixed take is not a merge either. A taken path is accepted "
                "only when the resolution commit names it in a `Dropped:` line. "
                "`merge` refuses the rest."
            )
            lines.append(
                "3. **A generated artefact was regenerated.** For a conflicted "
                "generated file, `python3 scripts/scaffold.py --check` must be "
                "clean on the resolved tree. A hand-edited generated file that "
                "passes by luck is a blocking finding."
            )
            lines.append("")
            lines.append(
                f"Also verify the resolution contains the reviewed work: "
                f"`git merge-base --is-ancestor {attempt.commit} {commit}` must "
                "succeed. A resolution built beside the reviewed commit instead of "
                "on it is a blocking finding."
            )
            lines.append("")
        lines.append("## Rerun the evidence yourself")
        lines.append("")
        lines.append("```sh")
        # `board_root()` is the coordinator worktree (or the checkout when there
        # is no worktree), and it is where this brief is read. An audit's work
        # is the landed tree, so `--in .` runs the evidence on that tree;
        # `../<id>` is a lane an audit is refused and does not have. A
        # resolution's tree is the resolver's worktree, not the lane's.
        lines.append(f"cd {dispatch.board_root()}")
        if attempt is not None:
            lines.append(
                f"python3 scripts/coord/evidence.py {item.id} --in "
                f"../resolve-{item.id} -v --show-output"
            )
        elif takes_a_lane:
            lines.append(
                f"python3 scripts/coord/evidence.py {item.id} --in ../{item.id} -v --show-output"
            )
        else:
            lines.append(
                f"python3 scripts/coord/evidence.py {item.id} --in . -v --show-output"
            )
        lines.append("```")
        lines.append("")
        lines.append(
            "That tool classifies each line PASS, VACUOUS, FAIL, MISSING, CANNOT "
            "RUN, ARTIFACT, CAPTURE or NOTE. A VACUOUS line exits 0 while proving "
            "nothing: zero tests ran, or the binary is a stub. A FAIL line is a "
            "non-zero exit, CANNOT RUN means the command could not be invoked, "
            "MISSING means the artifact the line names does not exist, and "
            "ARTIFACT means the artifact it names is present."
        )
        lines.append("")
        lines.append(
            "A CAPTURE line means a capture under `target/` is absent. The capture "
            "is optional, and its absence is not a failure. A NOTE line is a "
            "mutation note: the instruction to reproduce the evidence, never a "
            "command that ran. Then run the lines that matter by hand, because "
            "the tool classifies but does not judge."
        )
        lines.append("")
        lines.append("## Evidence lines")
        lines.append("")
        lines.extend(evidence_listing(entry) for entry in item.evidence)
        lines.append("")
        # The lane-local note is emitted only when the item has such a line.
        # `dispatch_test.py` pins the audit reviewer brief byte for byte, and an
        # audit carries no artifact, so its brief must not move (ADR-0017).
        lane_local = lane_local_artifacts(item)
        if lane_local:
            lines.append(
                "An artifact above under `target/` is a lane-local capture: it is "
                "gitignored and it is deleted with the worktree. Opening it while "
                "this lane exists is optional and it is not the proof; do not "
                "wait for it after the merge. Rerun the command on the frozen "
                "tree and again on the merged tree. A committed artifact is a "
                "document the item delivers, and it is reviewed as one "
                "(ADR-0017)."
            )
            lines.append("")
        lines.extend(testing_section(item))
        # The kind decides what the evidence has to be, so the reviewer is told
        # the same rule the implementer was told - in the reviewer's voice, and
        # not the implementer's: the sentence "the tests passed before you
        # started" is addressed to someone who may write, in a brief whose first
        # line says this reader may not. A `fix` item's evidence with no mutation
        # is VACUOUS here for the reason it is VACUOUS in the tool: the suite
        # passing is what the defect already did.
        lines.append(
            KIND_REVIEWER_BRIEFS.get(item.kind, KIND_REVIEWER_BRIEFS["implement"])
        )
        lines.append(GUARD_RULE_REVIEWER)
        lines.append(REVIEW_PROTOCOL.replace("the reviewer will", "you will"))
        lines.append("## Report")
        lines.append("")
        lines.append("```yaml")
        lines.append(f"id: {item.id}")
        lines.append(f"commit: {commit}")
        lines.append("verdict: pass | fail")
        lines.append("evidence:")
        lines.append("  - cmd: <command you ran>")
        lines.append("    exit: <code you saw>")
        lines.append("checklist:")
        lines.append("  - box: <item checklist line>")
        if lane_local:
            lines.append("    proven_by: <the command you ran and its output>")
        else:
            lines.append(
                "    proven_by: <the command you ran and its output; a committed "
                "document the item delivers is named as a document>"
            )
        lines.append("findings:")
        lines.append('  - <finding, or "none">')
        lines.append("```")
        lines.append("")
        lines.append(
            "Do not be agreeable. A reviewer that passes everything is worthless."
        )

    return "\n".join(lines) + "\n"


def main(argv: list[str]) -> int:
    """Render one brief; return 0 when it was printed, 2 when it cannot be."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("item")
    parser.add_argument(
        "--role",
        choices=["implementer", "reviewer", "resolver"],
        default="implementer",
    )
    parser.add_argument("--commit", default=None, help="the frozen sha, for a reviewer")
    parser.add_argument("--out", default=None, help="write to a file instead of stdout")
    args = parser.parse_args(argv)

    try:
        items = dispatch.load_board(dispatch.board_dir(dispatch.board_root()))
    except (dispatch.BoardError, dispatch.CannotRunError) as error:
        print(f"cannot run: {error}", file=sys.stderr)
        return 2

    item = items.get(args.item)
    if item is None:
        print(f"cannot run: no item {args.item}", file=sys.stderr)
        return 2

    try:
        if args.role == "resolver":
            text = render_resolver(item, items)
        else:
            text = render(item, args.role, args.commit, items)
    except SystemExit as error:
        print(f"cannot run: {error}", file=sys.stderr)
        return 2

    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
        print(
            f"wrote {args.out} ({len(text.splitlines())} lines, {item.effort} effort)"
        )
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
