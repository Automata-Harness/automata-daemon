#!/usr/bin/env python3
"""Deterministic board tool for the automata work graph.

This script is the coordinator. It reads the board (`todo/*.md` under the
workspace directory), computes what can run, records reports and verdicts,
merges in dependency order, and cleans up.
It never calls a model, never guesses, and never reaches the network.

An ambiguous or unsafe situation is a typed error with the exact command a
human should run instead.

The state model is four states and nothing else
    open          not being worked on; may or may not be ready
    in-progress   an implementer holds the worktree
    in-review     a reviewer holds a frozen commit, verdict pending or passed
    closed        finished; the outcome says how

Everything else is a field, not a state:
    blocked_by    why an open item cannot be dispatched (a dependency, a decision)
    verdict       pass on an in-review item; absent means the reviewer has not answered
    outcome       done, cancelled or superseded on a closed item
    commit        the frozen sha an in-review item is reviewed at
    worktree      the lane an in-progress item holds
    merge_attempt the conflict a landing hit: the reviewed commit it was
                  detected on, the conflicted paths and the region count. It is
                  a fact about the merge, not a fifth state: the item stays
                  in-review, because the work is done and reviewed and what
                  failed is the landing. `merge` records it before the resolver
                  exists, `brief.py --role resolver` dispatches the resolver,
                  and the review that accepts the resolution freezes a new
                  commit; a wholesale `--ours`/`--theirs` resolution is refused
                  because the other side is unaccounted for
    kind          what kind of work it is, which selects the brief and the
                  evidence: implement, fix, test, docs, audit, conflict, migrate.
                  Orthogonal to the four states, and no transition reads it -
                  but one kind takes no lane, and that is the one place the
                  board has to route around it

Readiness is derived from dependencies, never stored. A stored "ready" is a
cache that goes stale the moment a dependency changes.

Three transitions are sealed: `merge`, `close` and `reopen`. No command may add
a fourth path through them, because those are the three that decide whether the
board can be trusted: a merge needs a passing verdict from a recorded reviewer,
an item becomes done only through a merge commit that is an ancestor of
`automata/dev` - or, for the one kind that lands no code, through the verdict on the
commit it audited - and a reopen needs a finding and a reviewer.
`SEALED_CONDITIONS` names every condition each one requires, and the refusal that
carries it; the same three are types in
`crates/automata-orchestrator/src/transition.rs`, and a test there holds the two
implementations to the same conditions.

One kind takes no lane: an `audit` writes nothing, so `start` refuses it. That
is why its route is `open --report--> in-review --review--> verdict --close-->`,
with no `start` and no `merge` in it. A board where every route to `in-review`
ran through a lane would have a kind that could never produce its stated product.

Graph-impact conflicts are the one question the item files cannot answer: two
disjoint scopes can still reach one shared node. `plan` asks `automata-coord`, the
Rust bridge in `crates/automata-coord`, over stdin - one graph read, one scheduler
answer. The graph has four states and they are not interchangeable: absent or
empty means the workspace was never indexed, so the question is not asked and
the wave proceeds from the conflicts the board can compute itself - scope
against chosen candidates and against running lanes, exclusive, lane and
budget; cut means a closure was incomplete, so only the pairs it reports
serialize - an unknown pair because a closure was incomplete, an `at:<node>`
pair because the scopes meet - and a pair it omits is proven disjoint; its
reason names the closure that was cut, not the workspace page. complete is
the graph's. A declared `exclusive` key is not an impact pair: it is checked
against a running lane in every state, because the claim is in the record and
the graph cannot see it. A missing helper is a typed refusal, never a silent
scope-only wave. The bridge is not a second board and not a second scheduler.

Commands
    validate                 check the item graph
    kinds [--json]           count the board by kind
    status                   print the board
    plan [--json] [--lanes N] [--lanes-read]
                             compute the next wave, or read the lane count
    start ID [--unblock]     create the worktree, or adopt the one a block left;
                             state in-progress
    report ID --commit SHA [--evidence TEXT]
                             implementer report: state in-review. An `audit`
                             reports from `open` without a lane, and the commit
                             it names must already be on automata/dev
    report ID --blocked TEXT implementer is stuck: state open, blocked_by set
    review ID --verdict pass|fail [--findings TEXT] [--commit SHA]
                             a reviewer's verdict. --commit names the commit
                             reviewed when it is not the one already frozen:
                             the resolution of a recorded landing conflict

    `report`, `review` and `close` write their row, generate the commit
    message from the transition and the item, check it with
    `scripts/check-commit-msg --file`, stage only that item's file and commit
    it. One transition is one command and one commit: the four steps the
    coordinator used to retype - message file, checker, `git add`, `git
    commit` - are the command's, and a message is never hand-written. A tree
    that carries no checker writes the row and names the skipped commit: no
    message is committed unless a gate judged it.
    merge ID [--gate CMD] [--detected-commit SHA --detected-path PATH ...]
                             merge in dependency order, gate, close, clean up;
                             a conflicted landing is recorded on the item, the
                             item stays in-review, and the resolver is dispatched
                             with `brief.py ID --role resolver`. A lander that
                             already detected the conflict hands it here: the
                             board reproduces it, refuses a mismatch or a
                             coordinator left mid-merge, and records the same
                             attempt
    close ID --outcome done  close an audit on its passing verdict; every other
                             item becomes done by merging
    close ID --outcome cancelled|superseded [--reason TEXT]
    reconcile ID [--merge-commit SHA] [--gate CMD]
                             close an item whose reviewed work already landed;
                             proves the commit is on automata/dev and the tree is green
    bootstrap ID --commit SHA
                             close the one item that created the repository;
                             refuses once automata/dev exists
    waves                    print remaining waves
    index --check|--write    compare INDEX.md's item rows to the item files, or
                             regenerate them in place; every other section is
                             left byte for byte
    doctor                   report drift, including a dead lane's unworked
                             commits and an empty abandoned lane
    clean [--dry-run]        remove merged lane worktrees and branches, stale
                             scratch under TMPDIR, and the build cache of every
                             closed item; a dirty lane is exit 2 and is left
                             untouched, and `--dry-run` names what it would
                             remove and removes nothing
    finish [--suspend]        end a run: refuse while a gate, a merge or a lane
                             is live, commit the board's outstanding rows,
                             print the digest, and suspend only on request

Exit codes
    0  clean
    1  a violation (the board is inconsistent, or a command refused)
    2  the command could not run (missing repo, missing tool, bad usage), or
       `clean` found something it would not or could not remove
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import fnmatch
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any

from workspace import workspace_dir

if TYPE_CHECKING:
    from collections.abc import Callable

# ---------------------------------------------------------------- vocabulary

SIZE_WEIGHT = {"S": 1, "M": 2, "L": 4, "XL": 6}
# The owner ruled on 2026-12-07 that every work item is one sitting: size S and
# effort low. A behaviour that needs more is split into slices under an epic,
# each with one behaviour and one evidence command. validate enforces it on
# live items; a closed item keeps the size it was worked at, because history is
# not rewritten.
REQUIRED_SIZE = "S"
# An item file is `<root>/<workspace>/todo/<ID>.md`, so the checkout root is
# three parents up from it.
ROOT_PARENT = 3
# The `automata-coord impact` line shapes: `graph<TAB>state`,
# `cut<TAB>scope<TAB>budget<TAB>matched<TAB>path...`, and
# `<verb><TAB>item<TAB>reason`.
GRAPH_FIELDS = 2
CUT_FIELDS = 5
REASON_FIELDS = 3
# Two items are the smallest set that can collide.
PAIR = 2
# How many ids a `doctor` line names before it says there are more. The line is
# a digest and the command it points at, `clean`, names every path.
DOCTOR_NAMES = 5
# The wave planner's stop, so a graph the reader got wrong cannot loop.
WAVE_GUARD = 128
# `git status --porcelain` writes two status letters and a space.
STATUS_PREFIX = 3
# `git ls-tree` writes mode, type and sha, then the tab and the path.
LS_TREE_FIELDS = 3
EFFORTS = {"low", "medium", "high", "max"}
# The one effort a live item may carry. See REQUIRED_SIZE.
REQUIRED_EFFORT = "low"

# The one exemption to the size rule: an atomic migration. A migrate item may be
# bigger than S when its Work states why it cannot be split, because a migration
# whose halves each leave the tree unbuildable has no S-sized slice - the
# workspace rename was the shape, where a constant that says one name over a
# tree that says the other fails the gate the commit must run.
#
# The statement is recognised by one of these phrases, matched case-insensitively
# against the item's body. A closed set rather than a judgement call: a rule that
# asked a reader "does this sound atomic?" is a rule two readers answer
# differently, and the exemption is the one place a lane can still declare a
# bigger sitting. "atomic" is the plain form; "run its own gate" is the migration
# form, where the reason the halves cannot be separate is the gate itself.
ATOMICITY_MARKERS = ("atomic", "run its own gate")


def states_atomicity(item: Item) -> bool:
    """Say whether a migrate item's body states why it must be one commit."""
    body = item.body.lower()
    return any(marker in body for marker in ATOMICITY_MARKERS)


# A live item may not name the whole workspace suite: the release gate runs it,
# not a lane. The exceptions are stated by the item's own shape, the same way
# the size exemption is: an epic tests the board and no code, and a migrate item
# whose body says why it reaches every crate may name the workspace. The marker
# is the phrase both migration slices state; an ordinary migrate item that
# names the workspace without it is refused.
WORKSPACE_SUITE_MARKER = "workspace suite"
# The one selector an epic's `testing:` names: it tests the board its children
# move, not the crates they build.
EPIC_TESTING_SELECTOR = "python3 scripts/coord/dispatch.py validate"


def names_workspace_suite(selector: str) -> bool:
    """Whether one testing selector runs the whole-workspace cargo test."""
    tokens = selector.split()
    return "cargo" in tokens and "test" in tokens and "--workspace" in tokens


def states_workspace_exemption(item: Item) -> bool:
    """Say whether the item's shape earns the whole-workspace suite.

    An epic tests no code, so its list is the board validate
    (`EPIC_TESTING_SELECTOR`) and nothing else; an epic that names the workspace
    suite is refused like an ordinary item, because the item's text says an epic
    tests the board. A migrate item may name the workspace when its body states
    why, because a marker flip reaches every crate and no narrow filter can name
    the set it moves.
    """
    if item.kind == "epic":
        return item.testing == [EPIC_TESTING_SELECTOR]
    return item.kind == "migrate" and WORKSPACE_SUITE_MARKER in item.body.lower()


# An item's effort is not a description of how hard it is. It is the reasoning
# effort the delegated subagent must run at, and it is a field on the model.
#
# `refuseless/deepseek-v4.1-flash-fast` ships the variants `low`, `high` and
# `max`; the default (no variant) is the medium level. So the mapping is direct,
# and `off` is deliberately absent: an item is never dispatched with reasoning
# disabled, because every item on this board exists because something was got
# wrong by reasoning less.
#
# Why it matters: `low` on a one-line doc fix is cheap and correct. `low` on a
# sandbox ruleset is a boundary nobody checked. The board already refused an
# unknown effort; this is what that value is *for*.
# The providers to try, in order, when an item is dispatched. Owner direction:
# opencode-go first, refuseless second. A provider that refuses or rate-limits
# means move to the next entry, not to an unapproved model, and a redispatch
# names the model actually used.
#
# It is a chain rather than one name because the fallback is real: opencode has
# stalled on a subscription limit before, and refuseless answered HTTP 429 once
# its free tier was reached. The board records the effort; this records the order;
# together they decide the dispatch string.
PROVIDER_CHAIN = (
    "opencode-go/deepseek-v4.1-flash",
    "refuseless/deepseek-v4.1-flash-fast",
)

# Every entry in the chain ships `low`, `high` and `max`; the default variant is
# the medium level. So the mapping is effort -> suffix, and the chain supplies
# the model. `off` is deliberately absent: an item is never dispatched with
# reasoning disabled.
EFFORT_VARIANT = {
    "low": "#low",
    "medium": "",
    "high": "#high",
    "max": "#max",
}


def dispatch_chain(effort: str) -> tuple[str, ...]:
    """Return the dispatch strings to try for one effort, in order.

    Returns `provider/model#variant` for every provider in the chain, so a
    coordinator that hits a refusal has the next entry without deciding it.
    """
    variant = EFFORT_VARIANT[effort]
    return tuple(f"{model}{variant}" for model in PROVIDER_CHAIN)


STATE_OPEN = "open"
STATE_IN_PROGRESS = "in-progress"
STATE_IN_REVIEW = "in-review"
STATE_CLOSED = "closed"
STATES = (STATE_OPEN, STATE_IN_PROGRESS, STATE_IN_REVIEW, STATE_CLOSED)

# What kind of work an item is, as a closed set.
#
# The kind is orthogonal to the four states: a `fix` and an `implement` move
# through the same transitions, and no transition reads this field. What it
# decides is what the item must *prove* and who may hold its lane:
#
#   implement  new behaviour           tests that fail without it
#   fix        a defect in merged code a mutation that reddens, or a repro that
#                                      stops failing
#   test       coverage of a property  the mutation the new test catches
#   docs       a document that is wrong the document, and a check that reads it
#   audit      verify landed work      a verdict with mutations; writes nothing
#   conflict   a merge that did not apply  the resolution and the gate
#   migrate    a schema or format change   the old and the new both readable
#   epic       a contract, not a slice scope, Work and a checklist, with its
#                                      children doing the work
#
# It exists because every item was an implementation and that was a lie for
# about a third of them: a defect fix, a document correction, a coverage round,
# a scope widening, an audit and a nine-region merge resolution all carried the
# implementer's brief, and reviewers kept finding that an item's stated evidence
# did not match what the work was.
KINDS = ("implement", "fix", "test", "docs", "audit", "conflict", "migrate", "epic")

# The branch namespace every branch the board makes lives under. The workspace
# is `automata`, so its branches are `automata/*`; a future rename is this one value.
BRANCH_NAMESPACE = "automata"

# The integration branch: the tree a lane is based on, and the tree an `audit`
# verifies. Named once because two commands now ask "did this land?", and a
# second spelling of it is how a check ends up asking about the wrong branch.
INTEGRATION_BRANCH = f"{BRANCH_NAMESPACE}/dev"

# The two prefixes a lane is named with. A lane is cut as `<integration>-<ID>`,
# so the lane prefix *is* the integration branch; a conflict resolution is cut
# as `<namespace>/resolve-<ID>` beside it. Both are derived, never spelled, so
# that the namespace above is the only place the name appears.
LANE_BRANCH_PREFIX = INTEGRATION_BRANCH
RESOLVE_BRANCH_PREFIX = f"{BRANCH_NAMESPACE}/resolve"

# The workspace directory's name. H8.115e renamed the tree to `.automata` and
# H8.115g removed the old-name fallback; every path the coordinator generates
# is built from this one name.
WORKSPACE_DIR = ".automata"

# The board paths a lane may change, and only when the item's scope names them:
# every file under the board tree that is not one item's row. The design of
# record is the document this began with - an item whose Work is a change to the
# design delivers a document like any other, its diff is in the item and the
# reviewer reads it - and the schedule `INDEX.md` is the same shape, an item's
# deliverable whose check cannot land without the table it reads. Every item row
# stays the coordinator's, whichever scope names it. The paths are not constants:
# they are resolved under whichever workspace name the checkout carries.

# The kind an item is when its file does not say. `implement`, because that is
# what every item was before the field existed: the default is the board's own
# history, not a guess about the item. It also keeps the board readable while
# the migration lands, which a required field could not.
DEFAULT_KIND = "implement"

# The kinds that may not be worked by an implementer. An `audit` writes nothing:
# its product is a verdict about work that already landed, so a lane for it would
# have nothing to change and every change it made would be out of scope. An
# `epic` also takes no lane: it is the contract its children hang from, and the
# scheduler dispatches the children, never the contract.
#
# The board still has to route an audit: `start` refuses it a lane, so `report`
# accepts it from `open` with no lane branch, and `close` closes it on its
# verdict instead of on a merge commit. Without both, the kind whose stated
# product is a verdict could never produce one. An epic is routed by its
# children: `start` refuses it a lane and `close` closes it once every child is
# terminal.
KINDS_WITHOUT_A_LANE = ("audit", "epic")

# Which subagent a kind is delegated to, and which brief role it is given.
#
# The board cannot dispatch: no script here may spawn an agent, so `start` prints
# these and the coordinator makes the call. Naming them here is what stops the
# coordinator inventing a mapping - an `audit` is a reviewer against a landed
# commit, and a `conflict` is an implementer that resolves rather than builds.
DELEGATED_AGENT = {
    "implement": "implementer",
    "fix": "implementer",
    "test": "implementer",
    "docs": "implementer",
    "migrate": "implementer",
    "conflict": "implementer",
    "audit": "reviewer",
    "epic": "implementer",
}

ROLE_FOR_KIND = {
    "implement": "implementer",
    "fix": "implementer",
    "test": "implementer",
    "docs": "implementer",
    "migrate": "implementer",
    "conflict": "resolver",
    "audit": "reviewer",
    # An epic takes no lane and its brief is the contract its children are
    # dispatched from; `brief.py`'s epic renderer is reached through the
    # implementer role, which is the only role that names work to be done.
    "epic": "implementer",
}


def article(kind: str) -> str:
    """Pick `a` or `an` for a kind's name.

    A refusal is read by a person, and "a audit item" is the kind of sentence
    that makes a tool look like it was written in a hurry. The kinds are a closed
    set, so this is a closed question: `audit` is the only one that starts with a
    vowel.
    """
    return "an" if kind[:1].lower() in "aeiou" else "a"


OUTCOMES = ("done", "cancelled", "superseded")
VERDICTS = ("pass", "fail")

# ------------------------------------------------------------- sealed rules
# Three transitions make this board trustworthy, and nobody may add a fourth path
# through them:
#
#   merge    in-review -> closed    a merge needs a passing verdict from a
#                                   recorded reviewer
#   close    any live -> closed     an item becomes done only through a merge
#                                   commit that is an ancestor of automata/dev
#   reopen   closed -> in-progress  a reopen needs a finding and a reviewer,
#                                   never a bare state edit
#
# `crates/automata-orchestrator/src/transition.rs` carries the same three as types an
# extension surface cannot express, and it names these conditions in this
# vocabulary. Two implementations of one rule drift apart in silence unless
# something reads both, so a test in that crate reads this table: renaming a
# condition here, or a refusal below, fails that test rather than leaving one
# side of the board enforcing a rule the other has forgotten.
SEALED_CONDITIONS = {
    "merge": {
        "verdict-passed": "BOARD_NOT_APPROVED",
        "reviewer-recorded": "BOARD_UNREVIEWED",
        "gate-green": "BOARD_GATE_RED",
        "reviewed-commit-is-a-parent": "BOARD_REVIEWED_NOT_MERGED",
        # A landing that conflicted is recorded on the item, and the merge that
        # eventually lands it must name a reviewed resolution rather than the
        # commit that conflicted. The conflicting merge is not a failure to
        # retry; it is a piece of work with its own brief and reviewer.
        "resolution-reviewed": "BOARD_CONFLICT_UNRESOLVED",
    },
    "close": {
        "outcome-done-needs-a-merge": "BOARD_OUTCOME_DONE_NEEDS_MERGE",
        "merged-commit-is-an-ancestor": "BOARD_NOT_MERGED",
        "item-not-already-closed": "BOARD_ALREADY_CLOSED",
    },
    "reopen": {
        "item-is-closed": "BOARD_NOT_CLOSED",
        "outcome-is-done": "BOARD_REOPEN_NOT_DONE",
        "finding-given": "BOARD_FINDING_REQUIRED",
        "reviewer-named": "BOARD_REVIEWER_REQUIRED",
    },
}

# Wave weight cap per lane, from INDEX.md.
LANE_WEIGHT_CAP = 8

# The edit budget a slice fits, from the owner's rule: a slice is one sitting.
# `report` warns rather than refuses past it, because the gate's build and test
# time sits outside the edit budget and a slice cannot pay it twice.
SLICE_MINUTES = 15

# The commands that can write a front-matter key. A child's transition is
# reflected in the contract that contains it: `commit_transition` syncs and
# stages the epics before its commit, and `main` syncs after every other
# successful mutating command. Read-only commands are absent on purpose:
# `status` and `validate` must not repair a board they were asked to report.
MUTATING_COMMANDS = frozenset(
    {
        "start",
        "abandon",
        "report",
        "review",
        "merge",
        "bootstrap",
        "reconcile",
        "attest",
        "reopen",
        "close",
    }
)

# Sentinel used by rewrite_front_matter to delete a key.
REMOVE = object()

# The closed shape of `merge_attempt`. A conflict is recorded on the item as one
# field, not as three loose keys: `commit` is the reviewed commit whose landing
# conflicted, `conflicted_paths` is what git reported unmerged, and `regions` is
# how many conflict hunks those paths held. The field is written as one JSON
# object on one front-matter line, which the reader parses as a mapping, so the
# shape is closed at the parser and `validate` only has to check the state it
# sits on. A field with a closed shape preserves ADR-0005's four states; a fifth
# state would break every consumer that matches on four.
MERGE_ATTEMPT_KEYS = ("commit", "conflicted_paths", "regions")

# Paths whose content is generated rather than authored. A conflict here means
# resolving the text is only half the job: the artefact behind it must be
# regenerated and its `--check` must be clean. `scripts/scaffold.py --check` is
# the census's own drift test; `crates/*/Cargo.toml` and the first source file of
# a crate are what it generates.
GENERATED_ARTEFACT_PATTERNS = (
    "Cargo.toml",
    "Cargo.lock",
    "scripts/scaffold.py",
    "crates/*/Cargo.toml",
    "crates/*/src/lib.rs",
    "crates/*/src/main.rs",
)


class BoardError(Exception):
    """A typed refusal: exit 1 with a message the caller can act on."""

    def __init__(self, code: str, message: str, hint: str = "") -> None:
        """Record one board refusal: its code, its sentence and its hint."""
        super().__init__(message)
        self.code = code
        self.message = message
        self.hint = hint


class CannotRunError(Exception):
    """The command could not run: exit 2."""


# ------------------------------------------------------------- front matter


def _strip_comment(value: str) -> str:
    """Remove a trailing `  # comment` that is not inside a quoted string."""
    out = []
    quote = None
    escaped = False
    for index, char in enumerate(value):
        if quote:
            out.append(char)
            if escaped:
                escaped = False
            elif char == "\\" and quote == '"':
                escaped = True
            elif char == quote:
                quote = None
            continue
        if char in ("'", '"'):
            quote = char
            out.append(char)
            continue
        if char == "#" and index > 0 and value[index - 1] in " \t":
            break
        out.append(char)
    return "".join(out).rstrip()


def _scalar(text: str) -> Any:  # noqa: ANN401 (the parsed YAML subset)
    text = _strip_comment(text).strip()
    if text == "":
        return None
    if text.startswith("[") and text.endswith("]"):
        inner = text[1:-1].strip()
        if not inner:
            return []
        return [_scalar(part) for part in _split_inline_list(inner)]
    if text.startswith("{") and text.endswith("}"):
        # A closed-shape field such as `merge_attempt` is one JSON object on one
        # line. JSON is the reader and the writer for the same reason a finding
        # is JSON-quoted: the value carries paths, and a hand-rolled syntax would
        # be a second format with its own bugs. A brace that is not JSON stays a
        # string, so an old hand-written value is visible to `validate` rather
        # than silently dropped.
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            return text
        return parsed if isinstance(parsed, dict) else text
    if text.startswith('"') and text.endswith('"'):
        # JSON is the double-quote rule: a finding contains quotes, colons and
        # backslashes, and stripping the outer pair alone cannot carry them.
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return text[1:-1]
    if text.startswith("'") and text.endswith("'"):
        return text[1:-1]
    if text in ("true", "True"):
        return True
    if text in ("false", "False"):
        return False
    if re.fullmatch(r"-?\d+", text):
        return int(text)
    return text


def _split_inline_list(text: str) -> list[str]:
    parts, depth, current, quote = [], 0, [], None
    for char in text:
        if quote:
            current.append(char)
            if char == quote:
                quote = None
            continue
        if char in ("'", '"'):
            quote = char
            current.append(char)
        elif char == "[":
            depth += 1
            current.append(char)
        elif char == "]":
            depth -= 1
            current.append(char)
        elif char == "," and depth == 0:
            parts.append("".join(current))
            current = []
        else:
            current.append(char)
    if current:
        parts.append("".join(current))
    return [part.strip() for part in parts if part.strip()]


_MAPPING_ENTRY = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*:[ \t]")


def _is_mapping_entry(entry: str) -> bool:
    """Whether `- key: value` names a mapping rather than a sentence.

    The key is an identifier (`cmd`, `exit`, `artifact`), so a prose finding
    that happens to contain a colon is not read as one.
    """
    return bool(_MAPPING_ENTRY.match(entry))


def parse_front_matter(path: Path) -> tuple[dict[str, Any], str]:
    """Parse the YAML subset this board uses.

    Supported: `key: scalar`, `key: [a, b]`, and `key:` followed by `- item`
    lines. Nothing else. A construct outside the subset is an error rather than
    a silent misparse, because a misparsed dependency is a mis-scheduled wave.
    """
    text = path.read_text(encoding="utf-8")
    if not text.startswith("---\n"):
        msg = "BOARD_NO_FRONT_MATTER"
        raise BoardError(
            msg,
            f"{path.name} has no front matter",
            "every item file starts with --- then the fields then ---",
        )
    end = text.find("\n---\n", 3)
    if end == -1:
        msg = "BOARD_UNCLOSED_FRONT_MATTER"
        raise BoardError(
            msg,
            f"{path.name} has an unclosed front matter block",
        )
    block = text[4:end]
    body = text[end + 5 :]

    data: dict[str, Any] = {}
    key: str | None = None
    mode: str | None = None  # "list" | "maps"

    for raw in block.splitlines():
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        if raw.startswith("  "):
            if key is None or mode is None:
                msg = "BOARD_BAD_INDENT"
                raise BoardError(
                    msg,
                    f"{path.name}: indented line without a parent key: {raw!r}",
                )
            item = raw.strip()
            if not item.startswith("- "):
                msg = "BOARD_BAD_LIST"
                raise BoardError(msg, f"{path.name}: expected '- item': {item!r}")
            # Named `entry`, not `body`: `body` is the document body parsed
            # above, and reusing the name made `Item.body` the last list item
            # rather than the prose. Nothing read it until the manifests check
            # did, which is exactly how a latent bug stays latent.
            entry = item[2:]

            # A block list is either scalars (`- foo`) or mappings
            # (`- cmd: foo`). The mode is inferred from the first item rather
            # than declared, because the board's own format never declares it.
            # Inferring it matters: this used to leave `evidence` in list mode,
            # so `- cmd: cargo test` was stored as the scalar "cmd: cargo test"
            # and every evidence command in the tree carried a `cmd: ` prefix
            # that no shell can run.
            #
            # A colon alone does not make a mapping. A finding is prose and says
            # "the guard is one level too low: it guards values"; inferring from
            # `":" in entry` turned that sentence into a mapping, and the next
            # write re-encoded the mapping, so every review added a layer of
            # escapes to the one before it. A mapping entry has an identifier
            # key, which is what the writer emits and what evidence uses.
            if mode == "list" and _is_mapping_entry(entry):
                mode = "maps"
                data[key] = []

            if mode == "list":
                data[key].append(_scalar(entry))
            else:
                sub_key, _, sub_value = entry.partition(":")
                data[key].append({sub_key.strip(): _scalar(sub_value)})
            continue

        name, sep, rest = raw.partition(":")
        if not sep:
            msg = "BOARD_BAD_LINE"
            raise BoardError(msg, f"{path.name}: not a key/value line: {raw!r}")
        key = name.strip()
        if key in data:
            # A duplicate key is last-one-wins in the assignment below, which is
            # the one failure mode nobody sees: a merge resolution once left two
            # `kind:` lines in an item, `validate` stayed green, and the item was
            # silently read with the value from the wrong side of the merge. A
            # parser that picks a winner cannot be audited, so it refuses.
            msg = "BOARD_DUPLICATE_KEY"
            raise BoardError(
                msg,
                f"{path.name}: key `{key}` is declared twice in the front matter",
                "the second value would silently replace the first; delete one "
                "of the two lines",
            )
        value = _scalar(rest)
        if value is None:
            data[key] = []
            mode = "list"
        else:
            data[key] = value
            mode = None

    return data, body


# -------------------------------------------------------------------- model


@dataclass(frozen=True)
class MergeAttempt:
    """The conflict a landing hit, and the commit that hit it.

    This is the field half of "MergeConflict is a state": the four states are
    untouched, and the conflict is a closed-shape fact beside them. `write`
    renders the shape, `read` refuses anything outside it, and `validate` only
    has to check which state it sits on.
    """

    commit: str
    conflicted_paths: tuple[str, ...]
    regions: int

    def field(self) -> dict[str, Any]:
        """Return the value `rewrite_front_matter` writes, and the reader reads back."""
        return {
            "commit": self.commit,
            "conflicted_paths": list(self.conflicted_paths),
            "regions": self.regions,
        }

    @classmethod
    def read(cls, path: Path, value: Any) -> MergeAttempt:  # noqa: ANN401 (parsed)
        """Parse the field, refusing a shape the writer never emits.

        The same rule the evidence list follows: a construct outside the shape is
        an error, not a silent misparse. A conflict whose region count was
        dropped on the floor would let a resolver's brief say "1 region" about a
        nine-region landing, which is worse than a refusal.
        """
        where = f"{path.name}: merge_attempt"
        if not isinstance(value, dict):
            msg = "BOARD_BAD_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{where} is not a mapping",
                'write it as {"commit": "<sha>", "conflicted_paths": ["<path>"], '
                '"regions": <n>}',
            )
        keys = set(value)
        if keys != set(MERGE_ATTEMPT_KEYS):
            missing = sorted(set(MERGE_ATTEMPT_KEYS) - keys)
            extra = sorted(keys - set(MERGE_ATTEMPT_KEYS))
            detail = []
            if missing:
                detail.append(f"missing {', '.join(missing)}")
            if extra:
                detail.append(f"unknown {', '.join(extra)}")
            msg = "BOARD_BAD_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{where} has the wrong keys ({'; '.join(detail)})",
                "the shape is exactly commit, conflicted_paths and regions",
            )
        commit = value["commit"]
        if not isinstance(commit, str) or not commit.strip():
            msg = "BOARD_BAD_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{where}.commit is not a sha",
            )
        paths = value["conflicted_paths"]
        if (
            not isinstance(paths, list)
            or not paths
            or not all(isinstance(entry, str) and entry.strip() for entry in paths)
        ):
            msg = "BOARD_BAD_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{where}.conflicted_paths is not a non-empty list of paths",
            )
        regions = value["regions"]
        if not isinstance(regions, int) or isinstance(regions, bool) or regions < 1:
            msg = "BOARD_BAD_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{where}.regions is not a positive integer",
            )
        return cls(
            commit=commit.strip(),
            conflicted_paths=tuple(entry.strip() for entry in paths),
            regions=regions,
        )


@dataclass
class Item:
    """One work item, as the front matter and the body describe it."""

    id: str
    title: str
    milestone: str
    size: str
    effort: str
    # What kind of work this is, and whether the file said so. `kind_explicit`
    # is false for an item that predates the field or was written without it:
    # the loader defaults it to `implement`, and `kinds` reports how many are
    # still defaulted so the migration is a count rather than a claim.
    kind: str
    kind_explicit: bool
    # The epic this item is a slice of, if any. One level only: an epic is a
    # contract (scope, Work, checklist), its children are the slices, and an
    # epic may not itself be a child. `validate` refuses a missing parent, a
    # parent that is not an epic, a parent cycle, a nested epic and a childless
    # epic.
    parent: str | None
    state: str
    deps: list[str]
    scope: list[str]
    exclusive: list[str]
    # Whether the item expects to change a census-owned manifest. `required`
    # means it does or might, and then `exclusive` must name the keys; `none` is
    # an explicit statement that it does not, which is what lets `doctor` hold
    # the rule without guessing from prose. It exists because three items in one
    # wave (K3.5, K3.6, P1.12) discovered mid-flight that they needed a manifest
    # key they had not claimed - one edited it anyway, one merged on luck, and
    # one routed around the census with a seam type.
    manifests: str
    skills: list[str]
    evidence: list[dict[str, str]]
    # The exact test selectors this item's gate runs, a list of strings read
    # like `evidence`. A live item must name at least one (BOARD_NO_TESTING);
    # a closed item keeps whatever it had, because history is not rewritten.
    # The merge gate still runs the changed crates' closure; this list is what
    # the lane runs, not what the closure proves.
    testing: list[str]
    path: Path
    body: str
    blocked_by: str | None = None
    verdict: str | None = None
    outcome: str | None = None
    commit: str | None = None
    # Who reviewed this item, and when. Recorded so `merge` can refuse a verdict
    # nobody issued: the coordinator wrote the brief, so the coordinator grading
    # its own brief is not a review, and before this field existed it happened
    # 48 times without a single reviewer session.
    reviewer: str | None = None
    merge_commit: str | None = None
    worktree: str | None = None
    branch: str | None = None
    # When a slice took its lane. `report` measures the edit budget from here;
    # the timestamp is written by `start` so the elapsed time is the board's
    # record, not a number a person remembers.
    started_at: str | None = None
    # The over-budget warning `report` writes, so the reviewer reads it in the
    # item rather than in a terminal line that has scrolled away.
    elapsed: str | None = None
    # The conflict a landing hit, if it hit one. Legal only on an in-review
    # item: the work is done and reviewed, and the landing is what failed.
    merge_attempt: MergeAttempt | None = None
    findings: list[str] = field(default_factory=list)
    # The external scratch paths this lane created or used: build caches,
    # mutation copies, test roots. Absolute paths under /tmp/opencode or
    # /var/tmp, named for the item. `report` writes them, every command that
    # tears down the lane removes them from disk, and the list stays on the
    # closed item as the record of what was cleaned. The validator refuses a
    # path outside the two roots, a path not named for the item, a symlink, and
    # a path that names another live item, because a cleanup that deletes the
    # wrong tree is worse than a cache that waits.
    resources: list[str] = field(default_factory=list)
    # Why a cancelled or superseded item was withdrawn. The printed line is
    # gone with the terminal; the item is not, so the reason is written here by
    # `close --reason` and read back by `status`/`plan`. A done item never
    # carries one: done work was not withdrawn.
    reason: str | None = None

    @property
    def weight(self) -> int:
        """Return the size's weight, and 0 for a size the board does not know."""
        return SIZE_WEIGHT.get(self.size, 0)

    @property
    def is_done(self) -> bool:
        """Say whether the item closed as done, which is the landed state."""
        return self.state == STATE_CLOSED and self.outcome == "done"

    @property
    def is_terminal(self) -> bool:
        """Say whether the item is closed, whichever outcome it closed with."""
        return self.state == STATE_CLOSED


REQUIRED_FIELDS = (
    "id",
    "title",
    "milestone",
    "size",
    "effort",
    "state",
    "deps",
    "scope",
    "skills",
    "evidence",
)


def finding_text(entry: Any) -> str:  # noqa: ANN401 (a parsed finding)
    """Read a finding as a sentence, never as a mapping.

    Items written before the writer quoted prose do exist: a line like
    `- the guard: one level low` parses as `{key: value}`. Rejoining the pair
    restores the sentence; `str()` kept a Python repr instead, which is how a
    round's finding grew another layer of escapes every time it was read and
    written again.
    """
    if isinstance(entry, dict):
        return ": ".join(f"{key}: {value}" for key, value in entry.items())
    return str(entry)


def load_board(todo_dir: Path) -> dict[str, Item]:
    """Load every item file in `todo_dir`, and refuse a malformed one."""
    if not todo_dir.is_dir():
        msg = f"{todo_dir} does not exist"
        raise CannotRunError(msg)
    items: dict[str, Item] = {}
    for path in sorted(todo_dir.glob("*.md")):
        if path.name in ("INDEX.md", "SPEC.md"):
            continue
        data, body = parse_front_matter(path)
        missing = [name for name in REQUIRED_FIELDS if name not in data]
        if missing:
            msg = "BOARD_MISSING_FIELD"
            raise BoardError(
                msg,
                f"{path.name} is missing {', '.join(missing)}",
            )
        item_id = str(data["id"])
        if item_id != path.stem:
            msg = "BOARD_ID_MISMATCH"
            raise BoardError(
                msg,
                f"{path.name} declares id {item_id}",
                "the file name and the id field must agree",
            )
        evidence = data.get("evidence") or []
        if not isinstance(evidence, list):
            msg = "BOARD_BAD_EVIDENCE"
            raise BoardError(msg, f"{path.name}: evidence must be a list")
        normalised: list[dict[str, str]] = []
        for entry in evidence:
            if isinstance(entry, str):
                normalised.append({"cmd": entry})
            elif isinstance(entry, dict):
                normalised.append({str(k): str(v) for k, v in entry.items()})
            else:
                msg = "BOARD_BAD_EVIDENCE"
                raise BoardError(msg, f"{path.name}: unsupported evidence entry")
        testing = data.get("testing") or []
        if not isinstance(testing, list):
            msg = "BOARD_BAD_TESTING"
            raise BoardError(msg, f"{path.name}: testing must be a list")
        if any(not isinstance(entry, str) for entry in testing):
            msg = "BOARD_BAD_TESTING"
            raise BoardError(msg, f"{path.name}: testing entries must be strings")
        findings = data.get("findings") or []
        if not isinstance(findings, list):
            findings = [str(findings)]
        resources = data.get("resources") or []
        if not isinstance(resources, list):
            msg = "BOARD_BAD_RESOURCE"
            raise BoardError(msg, f"{path.name}: resources must be a list")
        attempt_value = data.get("merge_attempt")
        merge_attempt = (
            MergeAttempt.read(path, attempt_value)
            if attempt_value is not None
            else None
        )
        items[item_id] = Item(
            id=item_id,
            title=str(data["title"]),
            milestone=str(data["milestone"]),
            size=str(data["size"]),
            effort=str(data["effort"]),
            kind=str(data.get("kind") or DEFAULT_KIND),
            kind_explicit=data.get("kind") is not None,
            parent=str(data["parent"]) if data.get("parent") else None,
            state=str(data["state"]),
            deps=[str(dep) for dep in (data["deps"] or [])],
            scope=[str(scope) for scope in (data["scope"] or [])],
            exclusive=[str(key) for key in (data.get("exclusive") or [])],
            manifests=str(data.get("manifests") or "required"),
            skills=[str(skill) for skill in (data["skills"] or [])],
            evidence=normalised,
            testing=[str(entry) for entry in testing],
            resources=[str(resource) for resource in resources],
            path=path,
            body=body,
            blocked_by=data.get("blocked_by") or None,
            verdict=data.get("verdict") or None,
            outcome=data.get("outcome") or None,
            commit=data.get("commit") or None,
            reviewer=data.get("reviewer") or None,
            merge_commit=data.get("merge_commit") or None,
            worktree=data.get("worktree") or None,
            branch=data.get("branch") or None,
            started_at=data.get("started_at") or None,
            elapsed=data.get("elapsed") or None,
            merge_attempt=merge_attempt,
            findings=[finding_text(finding) for finding in findings],
            reason=data.get("reason") or None,
        )
    if not items:
        msg = "BOARD_EMPTY"
        raise BoardError(msg, f"no item files in {todo_dir}")
    return items


# ------------------------------------------------------------- graph checks


def stray_keys(path: Path) -> list[str]:
    """Keys written after the closing fence.

    The parser stops at the closing `---`, so a key that lands in the body is
    invisible to the loader: the item silently keeps its old value. That is the
    one failure mode a state machine cannot tolerate, so it is detected here.
    """
    text = path.read_text(encoding="utf-8")
    if not text.startswith("---\n"):
        return []
    end = text.find("\n---\n", 3)
    if end == -1:
        return []
    body = text[end + 5 :]
    stray = []
    # A fenced block is an example, not front matter. An item that documents a
    # `evidence:` shape has to be able to show one, and a checker that forbids
    # it is a checker that gets worked around - which is worse than no checker,
    # because the workaround looks like compliance.
    fenced = False
    for line in body.splitlines():
        if line.lstrip().startswith("```"):
            fenced = not fenced
            continue
        if fenced:
            continue
        match = re.match(
            r"^(id|title|milestone|size|effort|kind|parent|state|deps|scope|"
            r"exclusive|skills|evidence|testing|blocked_by|verdict|outcome|"
            r"commit|worktree|branch|started_at|elapsed|findings):",
            line,
        )
        if match is not None:
            stray.append(str(match.group(1)))
    return stray


def children_of(epic_id: str, items: dict[str, Item]) -> list[Item]:
    """Return the slices that name `epic_id` as their parent, in id order."""
    return sorted(
        (item for item in items.values() if item.parent == epic_id),
        key=lambda item: item.id,
    )


def derive_epic_state(epic: Item, items: dict[str, Item]) -> str:
    """Compute the epic's state from its children.

    `in-progress` when any slice is in-progress or in-review; `closed` when every
    slice is closed or cancelled; `open` otherwise. The order matters: a slice
    being worked on is live work even if its siblings have already closed, so
    the in-progress test comes before the all-closed one.

    An epic with no children derives `open`; `validate` refuses that shape
    separately, because a contract with nothing under it is not a schedule.
    """
    children = children_of(epic.id, items)
    if any(child.state in (STATE_IN_PROGRESS, STATE_IN_REVIEW) for child in children):
        return STATE_IN_PROGRESS
    if children and all(child.state == STATE_CLOSED for child in children):
        return STATE_CLOSED
    return STATE_OPEN


def derive_epic_outcome(epic: Item, items: dict[str, Item]) -> str:
    """Compute the outcome a closed epic earned from its slices.

    `done` only when every slice landed: a withdrawn slice means the contract
    was not met, and `cancelled` is what the board records for it. A
    `superseded` slice is withdrawn too, so the epic is `cancelled` rather than
    claiming the contract was replaced: nothing on the board names its
    successor. The caller asks this only for an epic whose derived state is
    `closed`, so every child is terminal and a non-done child is a withdrawal.
    """
    children = children_of(epic.id, items)
    if children and all(child.is_done for child in children):
        return "done"
    return "cancelled"


def check_graph(items: dict[str, Item]) -> list[str]:
    """Check every graph rule over `items`, and return the problems found."""
    problems: list[str] = []
    children = {item_id: children_of(item_id, items) for item_id in items}
    problems.extend(
        f"{item.id}: key {key!r} sits after the front matter fence and is not read"
        for item in items.values()
        for key in stray_keys(item.path)
    )
    for item in items.values():
        # An item whose body talks about the census-owned manifests but claims no
        # exclusive key will discover it needs one mid-flight, which is exactly
        # what happened to K3.5, K3.6 and P1.12: each either edited a manifest it
        # had not claimed or routed around the census with a seam type. The
        # dependency set is data, so the need is visible before the lane starts.
        if item.manifests not in ("required", "none"):
            problems.append(
                f"{item.id}: manifests {item.manifests!r} is not required|none"
            )
        mentions_manifests = any(
            name in item.body for name in ("Cargo.toml", "Cargo.lock", "scaffold.py")
        )
        if item.manifests == "required" and mentions_manifests and not item.exclusive:
            problems.append(
                f"{item.id}: the body names a census-owned manifest and "
                f"`manifests` is required, but `exclusive` is empty; add "
                f"[Cargo.toml, Cargo.lock, scripts/scaffold.py], or set "
                f"`manifests: none` if the item genuinely adds no dependency"
            )
        if item.size not in SIZE_WEIGHT:
            problems.append(
                f"{item.id}: BOARD_BAD_SIZE: size {item.size!r} is not one of S,M,L,XL"
            )
        elif (
            item.state in LIVE_STATES
            and item.size != REQUIRED_SIZE
            # The exemption is by kind and by statement, never by wording alone:
            # an implement item that says "atomic" is still split, because every
            # other kind has an S-sized slice and a sentence claiming otherwise
            # is the defect the rule exists to stop.
            and not (item.kind == "migrate" and states_atomicity(item))
        ):
            if item.kind == "migrate":
                problems.append(
                    f"{item.id}: BOARD_MIGRATE_NOT_ATOMIC: size {item.size!r} is "
                    f"bigger than S, and a migrate item may only be bigger when "
                    f"its Work states why it must be atomic; say in the body that "
                    f"the change is atomic, or that a half of it cannot run its "
                    f"own gate"
                )
            else:
                problems.append(
                    f"{item.id}: BOARD_SIZE_ABOVE_S: size {item.size!r} is bigger "
                    f"than S and a work item is one sitting; split it into slices "
                    f"under an epic and give each slice one behaviour and one "
                    f"evidence command"
                )
        if item.effort not in EFFORTS:
            problems.append(
                f"{item.id}: BOARD_BAD_EFFORT: effort {item.effort!r} is not "
                f"low|medium|high|max"
            )
        elif item.state in LIVE_STATES and item.effort != REQUIRED_EFFORT:
            problems.append(
                f"{item.id}: BOARD_EFFORT_ABOVE_LOW: effort {item.effort!r} is "
                f"not low, and effort is the reasoning level the subagent runs "
                f"at; split it into slices under an epic and give each slice "
                f"one behaviour and one evidence command"
            )
        # A live item names the exact tests its gate runs, so a lane runs what
        # the item can move instead of the whole workspace. The list is derived
        # from the item's own evidence filters; a closed item keeps whatever it
        # had, because history is not rewritten. The merge gate still runs the
        # changed crates' closure after the lane, which is the trade this rule
        # does not replace.
        if item.state in LIVE_STATES and not item.testing:
            evidence_cmds = "; ".join(
                f"`{entry['cmd']}`" for entry in item.evidence if "cmd" in entry
            )
            problems.append(
                f"{item.id}: BOARD_NO_TESTING: a live item must name the tests "
                f"it runs in a `testing:` list; derive the selectors from the "
                f"item's own evidence ({evidence_cmds or 'it names none'}) - e.g. "
                f"`cargo test -p <crate> --locked -- <filter>`, a test file path, "
                f"or a crate's suite"
            )
        # The full suite is the release gate's job. A live item names the tests
        # it can move; naming `cargo test --workspace` is refused unless the
        # item's own shape earns it (an epic, or a stated migration).
        if (
            item.state in LIVE_STATES
            and any(names_workspace_suite(selector) for selector in item.testing)
            and not states_workspace_exemption(item)
        ):
            problems.append(
                f"{item.id}: BOARD_TESTING_WORKSPACE: a live item may not "
                f"name the whole workspace suite in `testing:`, because the "
                f"full suite is the release gate's job; name the tests this "
                f"item can move. Only an epic (which tests the board) or a "
                f"migrate item whose body states why it reaches every crate "
                f"may name it"
            )
        # A closed set, refused by name: an item whose kind the board does not
        # know is an item whose brief nobody can generate and whose evidence
        # nobody can judge, which is the whole point of the field.
        if item.kind not in KINDS:
            problems.append(
                f"{item.id}: kind {item.kind!r} is not one of {', '.join(KINDS)}"
            )
        if item.state not in STATES:
            problems.append(
                f"{item.id}: state {item.state!r} is not one of {', '.join(STATES)}"
            )
        # The epic relation is one level: a child names an epic, and an epic
        # names no parent. Every shape the scheduler cannot read is refused here
        # rather than left for `plan` to trip over: a missing parent, a parent
        # that is not an epic, a nested epic, a parent cycle and a childless
        # epic.
        if item.parent is not None:
            parent = items.get(item.parent)
            if parent is None:
                problems.append(f"{item.id}: parent {item.parent} is not on the board")
            elif item.kind == "epic":
                problems.append(
                    f"{item.id}: epic {item.id} may not have a parent; an epic "
                    "is one level"
                )
            elif parent.kind != "epic":
                problems.append(
                    f"{item.id}: parent {item.parent} is {article(parent.kind)} "
                    f"{parent.kind}, not an epic"
                )
        if item.kind == "epic":
            if not children[item.id]:
                problems.append(
                    f"{item.id}: epic has no children; a contract with no "
                    "slices schedules nothing"
                )
            else:
                derived = derive_epic_state(item, items)
                open_children = [
                    child.id
                    for child in children[item.id]
                    if child.state != STATE_CLOSED
                ]
                if item.state == STATE_CLOSED and open_children:
                    problems.append(
                        f"{item.id}: epic marked closed with an open child: "
                        + ", ".join(open_children)
                    )
                elif item.state != derived:
                    problems.append(
                        f"{item.id}: epic is {item.state}, but its children "
                        f"derive {derived}"
                    )
        if not item.evidence:
            problems.append(f"{item.id}: evidence is empty")
        if not item.scope:
            problems.append(f"{item.id}: scope is empty")
        # A scope that does not name a file the item's own evidence creates is a
        # record defect: the lane discovers it mid-flight, widens its own scope
        # or declares a deviation, and the merge refuses it either way. The rule
        # and its deliberate limits are `forced_path_problems`'s docstring.
        problems.extend(forced_path_problems(item, items))
        # A scope that installs a skill without the two files its registration
        # touches is the same defect with a different input. The rule and its
        # bounds are `skill_registration_problems`'s docstring.
        problems.extend(skill_registration_problems(item, items))
        # An empty `skills:` list is legal. An item whose work has no authored
        # skill yet must be able to say so; the defect S5.1b fixed was a pass
        # that emptied 86 items to make this check green. Existence is
        # `scripts/gates/skills.py`'s rule, and it applies to every name the
        # field does carry. Do not re-add this check.
        for dep in item.deps:
            if dep not in items:
                problems.append(f"{item.id}: depends on unknown item {dep}")
            elif dep == item.id:
                problems.append(f"{item.id}: depends on itself")

        # Field/state coherence: a field that cannot apply is a defect, because
        # it means a transition wrote the wrong thing.
        if item.state == STATE_CLOSED:
            # An item that lands no code has no merge commit to wait for, and a
            # merge commit on it would claim a landing that never happened. What
            # it must record instead is the commit it audited, which is what the
            # verdict is about.
            lands_nothing = item.kind in KINDS_WITHOUT_A_LANE
            if (
                item.outcome == "done"
                and item.merge_commit is None
                and not lands_nothing
            ):
                problems.append(f"{item.id}: closed as done without a merge_commit")
            if (
                item.outcome == "done"
                and item.merge_commit is not None
                and lands_nothing
            ):
                problems.append(
                    f"{item.id}: {article(item.kind)} {item.kind} item records a "
                    "merge_commit, but it lands no code"
                )
            if item.outcome == "done" and item.commit is None and item.kind != "epic":
                problems.append(
                    f"{item.id}: closed as done without the reviewed commit"
                )
            if item.outcome != "done" and item.merge_commit is not None:
                problems.append(
                    f"{item.id}: merge_commit set on an item closed as {item.outcome}"
                )
            # An epic's state and outcome are derived. `sync_epics` writes the
            # outcome the slices earned on the transition that closes them, but
            # a board can still hold a row committed before that sync ran (H8.57
            # waited that way until the next transition repaired it), so an
            # absent outcome on a closed epic is accepted. Every non-epic closed
            # item must say why it closed.
            if item.outcome not in OUTCOMES and not (
                item.kind == "epic" and item.outcome is None
            ):
                problems.append(
                    f"{item.id}: closed without an outcome ({', '.join(OUTCOMES)})"
                )
        elif item.outcome is not None:
            problems.append(f"{item.id}: outcome set on a {item.state} item")
        if item.state == STATE_IN_REVIEW:
            if item.commit is None:
                problems.append(f"{item.id}: in-review without a commit")
            if item.verdict is not None and item.verdict not in VERDICTS:
                problems.append(f"{item.id}: verdict {item.verdict!r} is not pass|fail")
        elif item.verdict is not None:
            problems.append(f"{item.id}: verdict set on a {item.state} item")
        if (
            item.state == STATE_IN_PROGRESS
            and item.worktree is None
            and item.kind != "epic"
        ):
            problems.append(f"{item.id}: in-progress without a worktree")
        # A conflict is a fact about an in-review item's landing. Allowing it on
        # another state would say an item that is being worked on has a frozen
        # commit whose merge failed, which is not a shape any command can build.
        if item.merge_attempt is not None and item.state != STATE_IN_REVIEW:
            problems.append(
                f"{item.id}: merge_attempt set on a {item.state} item; a recorded "
                "landing conflict belongs to the in-review item it was detected on"
            )
        if item.state == STATE_OPEN and item.worktree is not None:
            problems.append(f"{item.id}: open item still names a worktree")
        if (
            item.state in (STATE_OPEN, STATE_IN_PROGRESS, STATE_IN_REVIEW)
            and item.outcome is not None
        ):
            problems.append(f"{item.id}: open work with an outcome")
        # `blocked_by` answers "why can this open item not be dispatched". On
        # any other state it is a stale claim: an in-progress lane is working,
        # not blocked, and a closed item was resolved one way or the other.
        # V0.1e carried a block naming a missing key and a missing dependency
        # for an hour after both were resolved, and nothing said so.
        if item.blocked_by is not None and item.state != STATE_OPEN:
            problems.append(
                f"{item.id}: blocked_by set on a {item.state} item; a block is "
                "why an open item cannot be dispatched, and this one is not open"
            )
        # A reason is why work was *not* merged. It sits on a cancelled or
        # superseded item and nowhere else: on a live item it is a stale
        # withdrawal, and on a done item it contradicts the landing.
        if item.reason is not None:
            if item.state != STATE_CLOSED:
                problems.append(f"{item.id}: reason set on a {item.state} item")
            elif item.outcome == "done":
                problems.append(f"{item.id}: reason set on an item closed as done")

    # Cycle detection over the whole graph, not only the open part.
    white, grey, black = 0, 1, 2
    colour = dict.fromkeys(items, white)
    stack: list[str] = []

    def visit(node: str) -> None:
        colour[node] = grey
        stack.append(node)
        for dep in items[node].deps:
            if dep not in items:
                continue
            if colour[dep] == grey:
                cycle = [*stack[stack.index(dep) :], dep]
                problems.append("dependency cycle: " + " -> ".join(cycle))
            elif colour[dep] == white:
                visit(dep)
        stack.pop()
        colour[node] = black

    for item_id in items:
        if colour[item_id] == white:
            visit(item_id)

    # The parent relation is a second graph, and it must be acyclic even though
    # an epic with a parent is already refused above. A cycle of two non-epics
    # (C -> D -> C) is a board no later command can repair by closing anything,
    # so it is named as its own refusal rather than left to the non-epic parent
    # message.
    parent_colour = dict.fromkeys(items, white)
    parent_stack: list[str] = []

    def visit_parent(node: str) -> None:
        parent_colour[node] = grey
        parent_stack.append(node)
        parent_id = items[node].parent
        if parent_id in items:
            if parent_colour[parent_id] == grey:
                cycle = [*parent_stack[parent_stack.index(parent_id) :], parent_id]
                problems.append("parent cycle: " + " -> ".join(cycle))
            elif parent_colour[parent_id] == white:
                visit_parent(parent_id)
        parent_stack.pop()
        parent_colour[node] = black

    for item_id in items:
        if parent_colour[item_id] == white:
            visit_parent(item_id)
    return problems


def readiness(item: Item, items: dict[str, Item]) -> tuple[bool, str | None]:
    """Whether an item can be dispatched now, and why not.

    Derived every time, never stored. A dependency counts as satisfied only
    when it is closed with outcome `done`: a cancelled or superseded dependency
    means the plan is wrong and a human must fix the graph, so it blocks.
    """
    if item.state != STATE_OPEN:
        return False, f"state is {item.state}"
    if item.kind == "epic":
        # An epic is a contract, not a dispatchable unit. Readiness is about a
        # lane, and the epic has none; its children carry the schedule.
        return False, "epic: dispatch its children"
    if item.blocked_by is not None:
        return False, item.blocked_by
    for dep_id in item.deps:
        dep = items.get(dep_id)
        if dep is None:
            return False, f"unknown dependency {dep_id}"
        if dep.is_done:
            continue
        if dep.state == STATE_CLOSED:
            return False, (
                f"dependency {dep_id} is closed as {dep.outcome}; "
                "the plan must be amended"
            )
        return False, f"dependency {dep_id} is {dep.state}"
    return True, None


def is_dispatchable(item: Item, items: dict[str, Item]) -> bool:
    """Say whether the item may be dispatched now, ignoring the wave cap."""
    ready, _ = readiness(item, items)
    return ready


# ------------------------------------------------------------- conflict rules


def glob_overlaps(left: str, right: str) -> bool:
    """Conservative overlap test for two scope patterns.

    Exact prefixes and shared literal segments count as an overlap. The test
    errs toward "conflict": a false conflict costs a wave, a false negative
    costs a merge conflict.

    # Why the two matchers are asked first

    The segment walk below is a syntactic guess: it compares the two patterns
    segment by segment and calls a wildcard an overlap. That guess is right
    often enough to have hidden a real disagreement, because it does not ask
    whether the *matcher* would put the two patterns on one path. So the
    matcher is asked first, in both directions: `crates/*/src/**` against the
    path another item names, `crates/automata-budget/src/x.rs`, is a conflict
    precisely because the first pattern reaches the second's path. A scheduler
    whose conflict rule and whose scope rule are two different languages lets a
    wave be dispatched onto files only one lane named, which is the defect this
    pair of functions exists to prevent.
    """
    if left == right:
        return True
    if glob_matches(left, right) or glob_matches(right, left):
        return True
    left_parts = left.rstrip("/").split("/")
    right_parts = right.rstrip("/").split("/")
    for a, b in zip(left_parts, right_parts, strict=False):
        if a in ("*", "**") or b in ("*", "**"):
            return True
        if a != b:
            return False
    return True


def _ancestors(path: str) -> list[str]:
    """Every directory prefix of a repo-relative path, the path itself last.

    `crates/a/src/x.rs` yields `crates`, `crates/a`, `crates/a/src` and
    `crates/a/src/x.rs`. The whole path is in the list so a scope that names a
    directory (`crates/x/**`) matches the directory path itself, which the old
    prefix form did.
    """
    parts = path.split("/")
    return ["/".join(parts[:index]) for index in range(1, len(parts) + 1)]


def glob_matches(pattern: str, path: str) -> bool:
    """Whether a repo-relative path is inside one scope pattern.

    The scope language is a directory tree (`crates/x/**`), a wildcard in the
    last segment (`crates/automata-tools/src/fs*.rs`), a bare name that matches at
    any depth (`Cargo.toml`), or an exact path.

    # Why the part before `/**` is a glob and not a prefix

    This function used to cut the trailing `/**` off and compare the rest with
    `startswith`, so a wildcard before the `/**` was never interpreted:
    `crates/*/src/**`, a scope that reads as "every crate's src", matched no
    path at all. The failure was silent and in the safe-looking direction -
    `scope_problems` reported every changed file as out of scope and `merge`
    refused with BOARD_OUT_OF_SCOPE - so a lane could not tell a mis-scoped
    record from a genuine violation. H8.127 was refused that way on all five of
    its paths, four of them the files the item exists to change.

    So the head is matched with `fnmatch` against every ancestor directory of
    the path, the path itself included. `**` crosses separators because
    `fnmatch`'s `*` already does, which is what makes `crates/**/src/**` reach
    any depth. The same choice lets `*` cross separators, so
    `crates/*/src/**` also accepts `crates/a/b/src/x.rs`; the suffix form below
    has always behaved that way, and erring toward accepting is the direction
    `glob_overlaps` errs in as well.

    A pattern of `/**` alone has an empty head, which no ancestor equals, so it
    matches nothing.
    """
    pattern = pattern.rstrip("/")
    if pattern.endswith("/**"):
        head = pattern[:-3]
        return any(fnmatch.fnmatchcase(ancestor, head) for ancestor in _ancestors(path))
    if "/" not in pattern and not any(ch in pattern for ch in "*?["):
        # A bare name matches at any depth, which is how `Cargo.toml` in an
        # exclusive list means every manifest.
        return path.rsplit("/", 1)[-1] == pattern
    return fnmatch.fnmatchcase(path, pattern)


def scope_problems(item: Item, paths: list[str]) -> list[str]:
    """Find the changed paths neither a scope glob nor an exclusive key covers.

    This is the reviewer's rule, made mechanical. Five items in one wave changed
    files their scope did not name - one of them because the scope glob named a
    file that does not exist (`artifacts*.rs`, where the module is
    `artifact.rs`), which no reviewer should have to discover by hand.

    # Why `exclusive` counts as a claim

    An item declares two kinds of path claim, and this check used to honour only
    one. `scope` names the files the item's *work* touches; `exclusive` names the
    census-owned keys it may take, and the board's own validation demands the
    second for a manifest change:

        "the body names a census-owned manifest and `manifests` is required, but
         `exclusive` is empty; add [Cargo.toml, Cargo.lock, scripts/scaffold.py]"

    So the board required an item to write `exclusive: [Cargo.lock,
    scripts/scaffold.py]` and then refused the merge for exactly those two paths,
    because this function read `scope` alone. K3.4b hit it with a clean review, a
    green gate and a passing verdict: the board asked for a claim it would not
    honour.

    A bare name in `exclusive` already matches at any depth - that is how
    `Cargo.toml` there means every manifest - so the union needs no special case.
    """
    out: list[str] = []
    for path in paths:
        if any(glob_matches(pattern, path) for pattern in item.scope):
            continue
        if any(glob_matches(pattern, path) for pattern in item.exclusive):
            continue
        out.append(path)
    return out


def _reviewed_and_passed(item: Item) -> bool:
    """Say whether an item carries a passing verdict the board can name.

    Two shapes qualify, and they are the two the board itself writes: an item in
    review whose verdict is `pass`, and an item closed as `done` on that
    verdict. A closed item's verdict is cleared by the close, so its `commit`
    is what stands in for it - and `merge` is the only thing that writes either,
    after `review` refused a pass with no reviewer. Anything else - open,
    in-progress, in-review with no verdict - is work nobody has vouched for.
    """
    if item.state == STATE_IN_REVIEW:
        return item.verdict == "pass" and item.commit is not None
    if item.state == STATE_CLOSED:
        return item.outcome == "done" and item.commit is not None
    return False


def carried_paths(
    item: Item,
    outside: list[str],
    items: dict[str, Item],
    root: Path,
    branch: str,
) -> tuple[list[str], list[str]]:
    """Split an item's out-of-scope paths into the ones another item carried.

    A lane that merges another item's reviewed branch - because it needed a
    symbol that branch adds - lands that item's files too, and `merge` measured
    the staged tree change and refused every one of them. V0.1f and V0.1g did
    exactly that to each other: each needed the other's half, so each merged the
    other, and then neither could land at all. The work was reviewed on both
    sides; what the check was reporting was bookkeeping.

    So a path is *carried* when all four hold:

    - another item's `scope` or `exclusive` claims it, so the board says whose
      work it is;
    - that item carries a passing verdict, so the work was reviewed;
    - that item's reviewed commit is an ancestor of the branch being merged, so
      the path arrives *because of* that commit and not from anywhere else;
    - the claiming item is not this one, which `outside` already guarantees.

    Returns (carried, problems). A path nothing claims, or that only an
    unvouched-for item claims, stays a problem: this widens the check to accept
    another item's reviewed work, never to accept an unclaimed path.
    """
    carried: list[str] = []
    problems: list[str] = []
    for path in outside:
        claimants = [
            other
            for other in items.values()
            if other.id != item.id
            and (
                any(glob_matches(pattern, path) for pattern in other.scope)
                or any(glob_matches(pattern, path) for pattern in other.exclusive)
            )
        ]
        if not claimants:
            problems.append(f"{path}: no item on the board claims it")
            continue
        proven: list[str] = []
        unproven: list[str] = []
        for other in claimants:
            if not _reviewed_and_passed(other):
                unproven.append(f"{other.id} ({other.state})")
                continue
            if other.commit is None:  # _reviewed_and_passed guarantees it
                unproven.append(f"{other.id} (no reviewed commit)")
                continue
            reached = run(
                ["git", "merge-base", "--is-ancestor", other.commit, branch],
                root,
                check=False,
            )
            if reached.returncode == 0:
                proven.append(other.id)
            else:
                unproven.append(f"{other.id} (its reviewed commit is not on {branch})")
        if proven:
            carried.append(path)
            continue
        problems.append(
            f"{path}: only {', '.join(unproven)} claims it, and none of "
            "those is reviewed work on this branch"
        )
    return carried, problems


# ------------------------------------------------------------- forced files
#
# A scope that does not name the files its own Work forces is a record defect,
# not a code defect. Eleven items were widened by hand in one wave because the
# record was short of what the Work required - A6.19 needed the permissions
# action and the shipped-skill list, H8.140 needed the fields table its own test
# parses, H9.2b needed the conformance suite and two dispatchers, X7.5b needed
# `automata-sandbox` and `automata-tools`, S5.4c needed the gate script and the documented
# test - and every one of them was discoverable before dispatch. Each cost a
# merge-gate refusal or a review round.
#
# The table below is the one machine-readable copy. Three documents carry the
# same rows in their own voice - `scripts/coord/fields.md` (the table of
# record, beside the code), `docs/runbook-coordinator.md` and the item template
# in `.automata/todo/SPEC.md` - and a test compares all four, so a row that is
# corrected in one place and not the others reddens rather than drifting.
#
# The mechanical half is deliberately narrow, and the narrowness is the design.
# The failure mode a scope check has is refusing a legitimate record, so:
#
#   - It reads two lists the record already carries, `evidence` and `scope`, and
#     never the diff, so it cannot disagree with what the lane did.
#   - It fires on a path the evidence names that the tree does not have, which
#     is a path the item creates: an evidence command cannot run a script that
#     is not there. A path a Work bullet merely *mentions* is not a claim -
#     H8.120's own Work names `scripts/gates/offline.sh` as table content, and
#     its scope correctly omits it. A rule that read the Work would refuse the
#     item that wrote the rule.
#   - It exempts `audit` and `epic`, which write nothing: no scope could satisfy
#     it, so refusing them would be unsatisfiable rather than corrective.
#   - It accepts a record that names the path and the item that owns it (H8.2's
#     sentence). A scope that excludes a forced path is a defect only while the
#     record still claims the work.
#
# Two rows are judgement and stay that way: which files render a new display
# kind, and which append point a new module takes. Deciding those from the
# item's text is guesswork, `brief.py` prints them for the implementer, and
# `validate` does not pretend to check them.


@dataclass(frozen=True)
class ForcedFile:
    """One row of the forced-file table.

    `trigger` is the phrase every copy of the table carries, so the agreement
    test compares a sentence a reader recognises rather than a key only the
    test knows. `paths` are the files the trigger drags with it; an empty tuple
    is a row the board does not check. `code` is the refusal the row produces,
    or `None` for a row that is judgement. `applies` is the scope patterns that
    make the row relevant to one item, which is what a brief prints.
    """

    trigger: str
    paths: tuple[str, ...]
    code: str | None
    applies: tuple[str, ...]
    why: str


FORCED_FILES = (
    ForcedFile(
        trigger="a new crate, or a new dependency in a generated manifest",
        paths=("scripts/scaffold.py", "Cargo.lock"),
        code="BOARD_SCOPE_MISSING_CENSUS_MANIFEST",
        applies=(
            "Cargo.toml",
            "crates/*/Cargo.toml",
            "scripts/scaffold.py",
            "Cargo.lock",
        ),
        why=(
            "the census renders every manifest byte for byte, and the lock "
            "follows the dependency the manifest declares"
        ),
    ),
    ForcedFile(
        trigger="a new gate step",
        paths=("scripts/gates/offline.sh", "scripts/gates/exit_codes_test.sh"),
        code="BOARD_SCOPE_MISSING_GATE_STEP",
        applies=("scripts/gates/**",),
        why=(
            "the exit-codes fixture carries one stand-in per step, and its "
            "clean control reds without the new one"
        ),
    ),
    ForcedFile(
        trigger="a new gate script",
        paths=("scripts/gates/<x>.sh",),
        code="BOARD_SCOPE_MISSING_GATE_SCRIPT",
        applies=("scripts/gates/**",),
        why=(
            "the item's own evidence runs it, so the scope must already carry "
            "the file the evidence names"
        ),
    ),
    ForcedFile(
        trigger="a display or wire kind",
        paths=(),
        code=None,
        applies=("crates/automata-tui/src/**", "crates/automata-proto/src/**"),
        why=(
            "every file that renders it, or the item says which one it is not "
            "changing and why"
        ),
    ),
    ForcedFile(
        trigger="a shared append point",
        paths=(),
        code=None,
        applies=(
            "crates/*/src/lib.rs",
            "crates/*/src/mod.rs",
            "python/**/__init__.py",
        ),
        why="say so in `exclusive`, so two lanes do not collide on it",
    ),
)

# A path-shaped token in an evidence command: at least one separator and an
# extension, so `bash scripts/gates/x.sh` and `python3 scripts/coord/y.py` are
# paths while `cargo` and `true` are not.
EVIDENCE_PATH = re.compile(r"(?<![\w./-])((?:[\w.@+-]+/)+[\w.@+-]+\.[A-Za-z0-9]+)")

# An item id: `H8.120`, `X7.9f`, `A6.11h`, `F0.1`. Used only to recognise the
# sentence that says whose work a path is, never to resolve that item.
ITEM_ID = re.compile(r"\b[A-Z][A-Z0-9]*\d+\.[0-9]+[a-z]?\b")

GATE_STEP_PATHS = ("scripts/gates/offline.sh", "scripts/gates/exit_codes_test.sh")

# A scope claim that names one installed skill: `.automata/skills/<name>/**` or
# `.automata/skills/<name>/SKILL.toml`. The name segment is literal, so the wildcard
# claim `.automata/skills/**` names no skill and the rule does not guess at one, the
# same way a wildcard crate segment names no crate.
SKILL_CLAIM = re.compile(
    rf"^{re.escape(WORKSPACE_DIR)}/skills/([^/*?\[\]]+)/(?:\*\*|SKILL\.toml)$"
)

# The two files a new skill forces, in the order the refusal names them. The
# first is the pinned list the catalog count is asserted against; the second is
# the index the same test's crate doc requires in that commit. Both are read
# from the workspace marker, so the flip that renames the directory moves them.
SKILL_REGISTRATION_PATHS = (
    "crates/automata-skills/tests/shipped.rs",
    f"{WORKSPACE_DIR}/skills/README.md",
)

# A scope claim that names one crate: `crates/automata-x/src/**`. The segment is a
# literal, so a wildcard claim (`crates/*/Cargo.toml`) names no crate and the
# rule that asks whether that crate exists does not guess at one.
CRATE_SCOPE = re.compile(r"^crates/([A-Za-z0-9_.-]+)(?:/|$)")

# A claim that names a manifest: the workspace manifest, or one crate's. A
# wildcard crate segment (`crates/*/Cargo.toml`) counts - it claims every
# manifest - because the trigger is the manifest, not the crate it belongs to.
MANIFEST_CLAIM = re.compile(r"^(?:Cargo\.toml|crates/[^/]+/Cargo\.toml)$")

# The states in which a record can still be widened. A closed record's paths are
# the ones its lane landed: nobody can widen it without claiming work the lane
# did not do, so a rule that refused it would be unsatisfiable rather than
# corrective - the same reason an audit and an epic are exempt.
LIVE_STATES = (STATE_OPEN, STATE_IN_PROGRESS, STATE_IN_REVIEW)

# Every code `forced_path_problems` can emit, in the order the table names them.
# It exists so the documentation test can prove each code is written down in all
# three copies of the table: a refusal nobody can look up is a refusal the
# coordinator works around.
FORCED_PATH_CODES = (
    "BOARD_SCOPE_MISSING_CENSUS_MANIFEST",
    "BOARD_SCOPE_MISSING_GATE_STEP",
    "BOARD_SCOPE_MISSING_GATE_SCRIPT",
    "BOARD_SCOPE_MISSING_FORCED_PATH",
    "BOARD_MANIFESTS_NONE_BUT_A_CRATE",
)

# Every code `skill_registration_problems` can emit. It is a second set rather
# than an entry in `FORCED_PATH_CODES` because that tuple is pinned by a loop
# over three documents - `fields.md`, `docs/runbook-coordinator.md` and the item
# template in `.automata/todo/SPEC.md` - and the other two are outside a skill lane's
# scope. The row this code documents lives in `fields.md` alone, in the
# subsection that says why it has not been promoted into the compared table.
# The agreement test compares that row with this tuple and with the code the
# function's own source emits, so the row and the rule cannot drift apart.
SKILL_REGISTRATION_CODES = ("BOARD_SCOPE_MISSING_SKILL_REGISTRATION",)


def evidence_paths(item: Item) -> list[str]:
    """Collect the path-shaped tokens the evidence commands name, deduplicated.

    Commands only: an `artifact:` line names a document the item delivers, and
    the merge already refuses one outside scope (`scope_problems`). This rule
    reads the commands, where a path the tree does not have is a file the
    command cannot run - which is the creation claim it judges.
    """
    seen: dict[str, None] = {}
    for entry in item.evidence:
        for match in EVIDENCE_PATH.finditer(entry.get("cmd", "")):
            path = match.group(1)
            # A capture under `target/` is lane-local and gitignored (ADR-0017):
            # it is written, never created as a deliverable.
            if path.startswith("target/"):
                continue
            seen[path] = None
    return list(seen)


def scope_covers(item: Item, path: str) -> bool:
    """Whether `scope` or an `exclusive` key claims the path.

    The union `scope_problems` uses at merge time, so the record-time rule and
    the merge-time rule cannot disagree about what a scope already carries.
    """
    return any(
        glob_matches(pattern, path) for pattern in (*item.scope, *item.exclusive)
    )


def claims_another_item(item: Item, path: str, items: dict[str, Item]) -> bool:
    """Whether the body hands `path` to another item that actually claims it.

    H8.2's amended Work is the model sentence: "The **rank** half of that
    sentence is H8.2b's: `first_difference` lives in
    `crates/automata-knowledge/tests/golden.rs`, which this item's scope excludes, so
    this item cannot complete it and the record names where it went." A record
    that names the path and the item that owns it has said where the work went;
    a record that names neither has lost the path, which is the defect.

    Naming an id is not enough. The id has to be on the board, and that item's
    own claim has to carry the path, or the sentence places the work nowhere: a
    record could otherwise shed any path by naming a neighbour that does not
    want it. "This item creates the script and H8.2 does not" is the shape that
    must not pass, and it is the shape the old reading accepted.
    """
    flat = re.sub(r"\s*\n\s*", " ", item.body)
    for sentence in re.split(r"(?<=[.!?])\s+", flat):
        if path not in sentence:
            continue
        for match in ITEM_ID.finditer(sentence):
            if match.group(0) == item.id:
                continue
            owner = items.get(match.group(0))
            if owner is not None and scope_covers(owner, path):
                return True
    return False


def item_tree(item: Item) -> Path | None:
    """Resolve the checkout the item's paths are relative to.

    `item.path` is `<root>/<workspace>/todo/<id>.md`, so two levels up is the
    tree the board was read from - the coordinator worktree on `automata/dev` when the
    coordinator validates, which is the tree the lane is cut from. A board
    directory handed to `--todo-dir` outside that shape yields None, and the
    rule then judges nothing: a check that cannot see the tree must not invent
    an answer.
    """
    parents = item.path.parents
    if len(parents) < ROOT_PARENT:
        return None
    return parents[ROOT_PARENT - 1]


def forced_path_problems(item: Item, items: dict[str, Item]) -> list[str]:
    """Refusals for a scope that does not carry the paths its own work forces.

    Each row's contradiction, as a typed code and a hint:

    - a gate script the evidence names and the tree does not have
      (`BOARD_SCOPE_MISSING_GATE_SCRIPT`);
    - that script is also a gate step, so the gate and the exit-codes fixture
      travel with it (`BOARD_SCOPE_MISSING_GATE_STEP`);
    - a path inside a crate the tree does not have is a new crate, so the census
      script and the lock travel with it
      (`BOARD_SCOPE_MISSING_CENSUS_MANIFEST`);
    - a claim on a manifest is a dependency in a generated file - the census
      renders every manifest byte for byte and the lock follows the dependency -
      so the census script and the lock travel with it, whether the manifest
      belongs to a crate the tree has or one it does not
      (`BOARD_SCOPE_MISSING_CENSUS_MANIFEST`);
    - any other path the evidence names and the tree does not have
      (`BOARD_SCOPE_MISSING_FORCED_PATH`).

    # What this rule does not cover

    It reads `evidence`, and it reads a path the tree does not have. Both are
    deliberate, and both bound what it can refuse. A path that already exists is
    a file the evidence runs, never one the item creates, so a gate script that
    gains a step (`scripts/gates/offline.sh`, the H8.57c and H8.119 class) and a
    crate that gains a module are not refused here: the row still names them and
    `brief.py` still prints it, but the board cannot tell an edit from a run. A
    path a Work bullet merely mentions is not a claim either - H8.120's own Work
    quotes the table and its scope correctly omits both gate paths. Those classes
    stay the reviewer's finding and the coordinator's widening, which is what the
    three copies of the table are for; this check removes the ones that are
    mechanical.

    One refusal is a contradiction rather than a missing path: `manifests: none`
    on a record whose scope names a crate the tree does not have
    (`BOARD_MANIFESTS_NONE_BUT_A_CRATE`). It reads the scope, not a sentence,
    for the reason the module comment gives: the board's items discuss
    dependencies constantly, so a prose trigger would refuse the records that
    only describe the rule.

    A closed record is not judged: its paths are the ones its lane landed, so
    widening it would claim work the lane never did. `LIVE_STATES` is the bound.
    """
    if item.kind in KINDS_WITHOUT_A_LANE:
        return []
    root = item_tree(item)
    if root is None:
        return []
    problems: list[str] = []
    for path in evidence_paths(item):
        if (root / path).exists():
            # The tree has it: the evidence runs a file, it does not create one.
            continue
        if claims_another_item(item, path, items):
            # The record names the item that owns it. Not this item's work.
            continue
        if not scope_covers(item, path):
            if path.startswith("scripts/gates/"):
                problems.append(
                    f"{item.id}: BOARD_SCOPE_MISSING_GATE_SCRIPT: the evidence "
                    f"runs `{path}`, which the tree does not have, so this item "
                    f"creates it and `scope` does not name it; add `{path}` to "
                    "`scope`, or name the item that writes it in the Work"
                )
            else:
                problems.append(
                    f"{item.id}: BOARD_SCOPE_MISSING_FORCED_PATH: the evidence "
                    f"names `{path}`, which the tree does not have, so this item "
                    f"creates it and `scope` does not name it; add `{path}` to "
                    "`scope`, or name the item that writes it in the Work"
                )
        if path.startswith("crates/"):
            crate = path.split("/")[1]
            if not (root / "crates" / crate).exists():
                problems.extend(
                    f"{item.id}: BOARD_SCOPE_MISSING_CENSUS_MANIFEST: "
                    f"`{path}` is in `crates/{crate}`, which the tree "
                    "does not have, so this item creates a crate; the "
                    f"census renders its manifest, so `scope` must also "
                    f"name `{forced}`; add it, or name the item that "
                    "does"
                    for forced in ("scripts/scaffold.py", "Cargo.lock")
                    if not scope_covers(item, forced)
                )
            continue
        if not path.startswith("scripts/gates/"):
            continue
        for forced in GATE_STEP_PATHS:
            if scope_covers(item, forced):
                continue
            problems.append(
                f"{item.id}: BOARD_SCOPE_MISSING_GATE_STEP: `{path}` is a new "
                "gate step, and a step is two files - the gate that runs it and "
                f"the fixture that carries one stand-in per step - so `scope` must "
                f"also name `{forced}`; add it, or name the item that does"
            )
    # The dependency half of the census row. A scope that names a manifest is a
    # record whose work edits a generated file: the census renders every manifest
    # byte for byte, and a manifest edit that declares a dependency moves the
    # lock. The crate half above can only fire for a crate the tree does not
    # have, so without this the commonest shape - a new dependency in an existing
    # crate - was unchecked, and H8.67 sat on the board naming `Cargo.lock` and
    # not the census script while `validate` said ok.
    #
    # It reads the claim, not a sentence, for the reason above: every item that
    # discusses dependencies would otherwise be refused for describing them.
    if item.state in LIVE_STATES:
        claims = [
            claim
            for claim in (*item.scope, *item.exclusive)
            if MANIFEST_CLAIM.match(claim) is not None
        ]
        # One refusal per missing path, not one per claim: an item that names the
        # crate's manifest and the bare `Cargo.toml` has made one claim twice, and
        # two identical refusals read as two defects.
        for forced in ("scripts/scaffold.py", "Cargo.lock"):
            if not claims or scope_covers(item, forced):
                continue
            problems.append(
                f"{item.id}: BOARD_SCOPE_MISSING_CENSUS_MANIFEST: `{claims[0]}` "
                "is a generated manifest - the census renders it byte for byte "
                "and the lock follows the dependency it declares - so `scope` "
                f"must also name `{forced}`; add it, or name the item that does"
            )
    # The contradiction, read from the fields rather than from the prose. An
    # item that says it adds no dependency cannot be the item that creates a
    # crate, because the census renders that crate's manifest and the manifest
    # declares the dependency. The trigger is the scope, not a phrase: the
    # board's items discuss dependencies constantly - this item's own Work
    # quotes the rule - so a text match would refuse records that only describe
    # it.
    if item.manifests == "none":
        for claim in (*item.scope, *item.exclusive):
            crate = CRATE_SCOPE.match(claim)
            if crate is None or (root / "crates" / crate.group(1)).exists():
                continue
            problems.append(
                f"{item.id}: BOARD_MANIFESTS_NONE_BUT_A_CRATE: `scope` names "
                f"`{claim}` in `crates/{crate.group(1)}`, which the tree does not "
                "have, so this item creates a crate and a manifest - but "
                "`manifests` is `none`; set `manifests: required` and claim the "
                "census keys, or drop the crate from the record"
            )
            break
    return problems


# ------------------------------------------------------ a new skill
#
# Installing a skill moves the catalog count. `crates/automata-skills/tests/shipped.rs`
# pins `SHIPPED` and its `every_shipped_skill_parses` fails with "the catalog
# installs a skill the shipped list does not name: left: 51, right: 50", and the
# same test's crate doc requires `.automata/skills/README.md` in that commit. Both
# files sit outside a skill item's obvious scope, so five items - U1a to U1e -
# carried the same short record, and the first lane to reach the defect blocked
# rather than widen its own scope.
#
# This is the forced-file class with a different input: the evidence-driven rule
# above reads the paths a command runs, and a skill item's evidence runs the
# gate, never the skill it writes. So the trigger is the scope's own claim - a
# skill the tree does not have - which is the same "a path the tree lacks is a
# path the item creates" reading, applied to the claim instead of the command.
#
# A skill the tree already has is an edit, and an edit moves no count: the
# directory's presence is the exemption, exactly as a module under an existing
# crate is an edit. A wildcard claim names no skill, an `audit` and an `epic`
# write nothing, and a closed record's scope is the set of paths its lane
# landed - the same three bounds the rows above carry.


def skill_registration_problems(item: Item, items: dict[str, Item]) -> list[str]:
    """Refusals for a scope that installs a skill without its registration.

    A scope claim naming `.automata/skills/<name>/**` or `.automata/skills/<name>/SKILL.toml`
    for a name the tree does not have is the item that installs that skill. The
    catalog then holds one more skill than `SHIPPED` names, and
    `crates/automata-skills/tests/shipped.rs` fails on the count. Both that file and
    `.automata/skills/README.md` travel with the skill, or the Work names the item
    that registers them.

    The refusal names both paths and the assertion that fails without them, so
    the next lane reads the reason instead of rediscovering it the way U1a's did.
    """
    if item.kind in KINDS_WITHOUT_A_LANE:
        return []
    if item.state not in LIVE_STATES:
        return []
    root = item_tree(item)
    if root is None:
        return []
    problems: list[str] = []
    for claim in (*item.scope, *item.exclusive):
        match = SKILL_CLAIM.match(claim)
        if match is None:
            continue
        name = match.group(1)
        if (root / WORKSPACE_DIR / "skills" / name).exists():
            # The tree has the skill: this item edits one, it does not install
            # one, and an edit moves no count.
            continue
        missing = [
            path
            for path in SKILL_REGISTRATION_PATHS
            if not scope_covers(item, path)
            and not claims_another_item(item, path, items)
        ]
        if not missing:
            continue
        problems.append(
            f"{item.id}: BOARD_SCOPE_MISSING_SKILL_REGISTRATION: `{claim}` "
            f"names the skill `{name}`, which the tree does not have, so this "
            "item installs it - and installing a skill moves the catalog count, "
            "so `crates/automata-skills/tests/shipped.rs` (which pins `SHIPPED` and "
            'fails with "the catalog installs a skill the shipped list does not '
            f'name") and `{WORKSPACE_DIR}/skills/README.md` travel with it; '
            "`scope` does "
            "not name " + ", ".join(f"`{path}`" for path in missing) + "; add "
            "it, or name the item that registers it in the Work"
        )
        break
    return problems


# ------------------------------------------------------ module declarations
#
# A scope that names a module under one crate's `src/` is a scope whose item is
# creating that module. A Rust module cannot compile until the crate root
# declares it: `lib.rs` carries `mod foo;` (a binary crate does it in
# `main.rs`), and the merge refuses the root once the lane writes it because
# the scope never named it. Six lanes in one session stopped on exactly this -
# K3.12, K3.8, V4.3, R2.6, K3.4b and K3.14 - each after the module was written
# and tested, each reporting the same one-line deviation.
#
# The merge still refuses the out-of-scope root (`BOARD_OUT_OF_SCOPE`), and
# `dead_scope_entries` still refuses the claim once the lane can see the tree.
# Neither is weakened here. This is the earlier warning, at the two moments the
# scope can still be edited: `start` and `brief`. `validate` does not call it,
# because a refusal there would red every queued item that creates a module
# before its lane exists - the count was 42 of 72 open items - and a rule that
# reds the ordinary record is a rule a lane routes around.

# One crate's `src/`: the literal crate segment means a wildcard claim
# (`crates/*/src/**`) names no crate, and the rule does not guess at one.
MODULE_SCOPE = re.compile(r"^crates/([A-Za-z0-9_.-]+)/src(?:/|$)")

# The files that declare a crate's modules, in the order the warning prefers
# them: `lib.rs`, or `main.rs` when the crate has no library.
CRATE_ROOT_FILES = ("src/lib.rs", "src/main.rs")


def scope_matches_a_file(root: Path, pattern: str) -> bool:
    """Whether a scope pattern matches at least one existing file in `root`.

    The question is asked of the tree rather than of a remembered list: a scope
    claims paths, and the tree says which of them exist. A path the tree cannot
    read answers False, so an unreadable directory is not mistaken for a match.
    """
    return any(candidate.is_file() for candidate in root.glob(pattern))


def module_scope_warnings(item: Item) -> list[str]:
    """Warnings for a scope that names a module its crate cannot declare.

    A claim under `crates/<crate>/src/` that matches no existing file is a
    module the item is about to create. If neither the crate root file nor the
    crate directory is in `scope` or `exclusive`, the lane will write the root
    out of scope and the merge will refuse it, so the record says so now, while
    the scope can still be widened. The message names the dead claim and the
    root file, and the two entries that fix it.

    The control is the tree: a glob that already matches a file (`src/**`, or
    `src/fs*.rs` when `fs.rs` exists) names no new module and stays silent.
    A scope that names `src/lib.rs`, `src/main.rs` or the crate directory has
    already declared the root and is silent too.

    This never refuses: `start` prints it and starts the lane, and `brief.py`
    prints it to the implementer. Both callers have already sent an audit and
    an epic away, because neither takes a lane and no scope could satisfy the
    warning, so the function does not repeat that exemption.
    """
    root = item_tree(item)
    if root is None:
        return []
    warnings: list[str] = []
    warned: set[str] = set()
    for claim in item.scope:
        match = MODULE_SCOPE.match(claim)
        if match is None:
            continue
        crate = match.group(1)
        if crate in warned:
            continue
        roots = [f"crates/{crate}/{name}" for name in CRATE_ROOT_FILES]
        if any(scope_covers(item, path) for path in roots) or scope_covers(
            item, f"crates/{crate}"
        ):
            continue
        if scope_matches_a_file(root, claim):
            continue
        root_file = next(
            (path for path in roots if (root / path).is_file()),
            roots[0],
        )
        catch_all = f"crates/{crate}/src/**"
        warnings.append(
            f"{item.id}: the scope names `{claim}`, which matches no file, and "
            f"a module in `crates/{crate}/src` cannot compile until "
            f"`{root_file}` declares it; add `{catch_all}` and `{root_file}` "
            "to the scope now"
        )
        warned.add(crate)
    return warnings


def scope_head(pattern: str) -> str:
    """Return the longest literal directory prefix of a scope pattern.

    `crates/*/src/**` yields `crates`, because the wildcard may stand for any
    crate and only `crates` itself is a path the pattern promises exists.
    `crates/automata-budget/src/**` yields `crates/automata-budget/src`, and an entry with
    no wildcard at all yields the whole path.
    """
    text = pattern.rstrip("/").removesuffix("/**")
    kept: list[str] = []
    for segment in text.split("/"):
        if any(ch in segment for ch in "*?["):
            break
        kept.append(segment)
    return "/".join(kept)


def scope_anchor(head: str, root: Path, ref: str) -> str | None:
    """Return the deepest prefix of `head` that names something in the tree.

    Two trees are asked, because a scope may legitimately name a path the merge
    creates and one it deletes. The working tree holds the staged merge's
    result, so a crate the item adds is there; `ref` is the branch the merge
    lands on, so a directory the item removes is still there.

    `None` when not even the first segment exists, and `""` for a head that is
    empty already - a pattern whose first segment is a wildcard, which claims
    every directory and so names nothing that can be missing.
    """

    def present(path: str) -> bool:
        if (root / path).exists():
            return True
        probe = run(["git", "cat-file", "-e", f"{ref}:{path}"], root, check=False)
        return probe.returncode == 0

    if not head:
        return ""
    segments = head.split("/")
    anchor = ""
    for index in range(1, len(segments) + 1):
        candidate = "/".join(segments[:index])
        if not present(candidate):
            return anchor or None
        anchor = candidate
    return anchor


def dead_scope_entries(item: Item, root: Path, ref: str) -> list[str]:
    """Scope entries naming a missing child of a directory that exists.

    An entry that cannot match anything is not a harmless surplus: it reads as
    a claim, so `scope_problems` looks like it is enforcing a rule it can never
    fire on, and `glob_overlaps` lets two lanes be dispatched onto files only
    one of them named. H8.127 lost a merge to the matcher half of this bug; the
    record half is any typo, such as `crates/automata-budgte/src/**`, which matches
    nothing and silently conflicts with nothing.

    # Why the test is "under an existing directory", not "matches no path"

    "Matches no path" is the honest defect and the wrong rule: a scope names
    the work an item has not done yet, so on this tree 53 scope entries name a
    prefix that does not exist, and every one of them is a crate, a fixture
    directory or a document its item is going to create. Refusing those refuses
    the ordinary case, and a rule that reds a correct record is a rule a lane
    routes around.

    What a typo cannot imitate is the *shape* of the miss. `crates` is a
    directory in the tree and `crates/automata-budgte` is not, so the entry claims a
    child of something that exists and is absent: the item either misspelled a
    sibling or kept a stale claim, and both are record defects worth a refusal.

    The one shape left alone is an entry whose *first* segment is missing, such
    as `src/a/**` in a tree with no `src` at all. Nothing in the tree can tell a
    new top-level tree from a typo there, and the board's own fixtures and items
    routinely scope one (`src/a/**` is the default test scope), so refusing it
    would refuse the ordinary case in the one form where no evidence exists
    either way.

    # Why this is judged at merge and not by `validate`

    `validate` has no tree to judge against and reads the whole board, so it
    would refuse every queued item that creates a directory. At merge the
    item's own tree is in front of us and holds what the item built, so the
    claim is asked at the one moment it can be true - and the refusal names the
    entry rather than the changed paths, which is the difference between "your
    record is wrong" and "your work is wrong".
    """
    dead: list[str] = []
    for pattern in item.scope:
        head = scope_head(pattern)
        anchor = scope_anchor(head, root, ref)
        if anchor is not None and anchor != head:
            dead.append(pattern)
    return dead


def merge_paths(root: Path) -> list[str] | None:
    """List the files the staged merge introduces, relative to the repository root.

    Measured against `HEAD`, which while a merge is staged is the target branch:
    the index holds the merge result, so `git diff --cached HEAD` is exactly the
    tree change the merge makes.

    The board tree is included. It used to be filtered out here, which meant the
    board was the one tree no scope check ever saw: a lane could change another
    item's `kind` or `state` and `merge` would not notice. The refusal is where
    that is judged (`BOARD_LANE_TOUCHED_BOARD`), and a check cannot judge a path
    it has already dropped.

    # Why not `MERGE_HEAD^1..MERGE_HEAD`

    That was the rule, and it is wrong for the commonest case on this board. A
    lane whose tip is a single commit has one parent and the rule happens to
    hold, which is why it survived. But a lane that brought `automata/dev` up to date
    - which the brief instructs, and which 25-commits-behind lanes must - has a
    **merge commit** as its tip, and `MERGE_HEAD^1` is then the lane's
    pre-merge tip, not `automata/dev`. The diff becomes the `automata/dev` work the lane
    pulled in, and the item's own files never appear in it.

    Reproduced in a four-commit repository: lane work `laneonly.txt`, `automata/dev`
    work `devonly.txt`, lane merges `automata/dev` in. The old rule reported
    `devonly.txt`; the rule below reports `laneonly.txt`.

    The failure mode is worse than a false refusal. A lane-merged branch whose
    item changed a file outside its scope would have that file **absent** from
    the diff, so `BOARD_OUT_OF_SCOPE` never fired and the scope check silently
    passed - the exact defect class this check exists to catch.
    """
    try:
        result = subprocess.run(
            ["git", "diff", "--name-only", "--cached", "HEAD"],
            check=False,
            # `--cached` compares the index to `HEAD`, so an unrelated
            # uncommitted edit in the working tree cannot leak into the set.
            # While a merge is staged the index holds the merge result, which is
            # the window this check runs in.
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
        )
    except OSError, subprocess.SubprocessError:
        return None
    if result.returncode != 0:
        return None
    return [line.strip() for line in result.stdout.splitlines() if line.strip()]


def _index_tree(root: Path) -> str:
    """Resolve the tree the index currently names.

    While a merge is staged the index holds the merge result, so this is the
    tree a plain `git commit` would record. `write-tree` reads the index and
    writes no object the commit would not write itself.
    """
    return run(["git", "write-tree"], root).stdout.strip()


def _restore_merge_index(root: Path, tree: str) -> None:
    """Put the merge's staged tree back in the index before it is committed.

    `git merge --no-commit` stages exactly the merge result: git refuses to
    start with a dirty index, so nothing else can be staged *before* the merge.
    The gate then runs, and a coordinator who edits and stages the board in that
    window would otherwise ride into the merge commit under a `feat(merge):`
    message. That is the incident this guard exists for: the tree was right and
    the commit under review was not the commit that landed.

    `read-tree` writes the index only. The coordinator's edit stays in the
    working tree, unstaged, and can be committed on its own once the landing is
    done. It is deliberately not `git reset --hard` or `git checkout --`, which
    would delete work; the board does not discard another writer's tree.
    """
    current = _index_tree(root)
    if current == tree:
        return
    staged = run(
        ["git", "diff", "--cached", "--name-only", tree],
        root,
        check=False,
    )
    paths = [line.strip() for line in staged.stdout.splitlines() if line.strip()]
    run(["git", "read-tree", tree], root)
    listing = "\n".join(f"  {path}" for path in paths)
    print(
        f"note: {len(paths)} path(s) were staged while the merge ran and are "
        f"not in the merge commit:\n{listing}"
    )


def items_conflict(left: Item, right: Item) -> str | None:
    """Name what the two items collide on, or None when nothing does."""
    for a in left.exclusive:
        for b in right.exclusive:
            if a == b:
                return f"exclusive key {a}"
    for a in left.scope:
        for b in right.scope:
            if glob_overlaps(a, b):
                return f"scope overlap {a} ~ {b}"
    return None


def running_conflict(
    item: Item, running: list[Item], *, scope: bool = True
) -> str | None:
    """Name the reason a candidate must wait for a lane already in flight.

    An exclusive key is a declared claim on a resource, made in the record
    before either lane writes anything. The graph cannot speak for it: two
    items can have disjoint impact closures and still both claim
    `scripts/gates/offline.sh`, because the claim lives in the front matter and
    not in the diff. So the exclusive half is checked against every running
    lane whatever the graph answered.

    `scope` is the half the graph owns. When the graph did not answer
    (`scope=True`), that lane is the only evidence the next candidate would
    share the tree with it, so the declared scope is compared as well. When the
    graph answered, `scope=False`: its silence on a pair is the answer, so the
    scope text must not override it. R2.30b held `python/automata_runtime/**` while
    the graph was absent and `plan` offered R2.31 under its `ai/**`; that is
    the case `scope=True` exists for. `running` is the set `compute_plan`
    already builds for the impact call: an in-progress item that holds a lane,
    never an epic or an audit. The wording names the lane as running so a
    coordinator can tell "wait for its merge" from "wait for a slot", and it
    takes the same shape as the candidate-to-candidate reason.
    """
    for other in running:
        for a in item.exclusive:
            for b in other.exclusive:
                if a == b:
                    return (
                        f"conflicts with {other.id}: exclusive key {a} "
                        "(running lane, wait for its merge)"
                    )
        if scope:
            for a in item.scope:
                for b in other.scope:
                    if glob_overlaps(a, b):
                        return (
                            f"conflicts with {other.id}: scope overlap {a} ~ {b} "
                            "(running lane, wait for its merge)"
                        )
    return None


# ----------------------------------------------------------------- resources


def machine_headroom() -> tuple[int, float, int]:
    """Cores, one-minute load and available memory in GiB.

    This is the only place the process asks the machine anything, and it is
    injectable on purpose: `AUTOMATA_CORES`, `AUTOMATA_LOAD` and `AUTOMATA_MEM_GIB` override it,
    so a test can assert the lane arithmetic without depending on whatever else
    the host is doing. A test that reads real load passes on an idle machine and
    fails on a busy one, which is a test that measures the wrong thing.
    """
    cores_raw = os.environ.get("AUTOMATA_CORES") or ""
    load_raw = os.environ.get("AUTOMATA_LOAD") or ""
    mem_raw = os.environ.get("AUTOMATA_MEM_GIB") or ""
    try:
        cores = int(cores_raw) if cores_raw else (os.cpu_count() or 1)
    except ValueError:
        cores = os.cpu_count() or 1
    if load_raw:
        try:
            load = float(load_raw)
        except ValueError:
            load = 0.0
    else:
        try:
            load = os.getloadavg()[0]
        except OSError, AttributeError:
            load = 0.0
    if mem_raw:
        try:
            mem = int(mem_raw)
        except ValueError:
            mem = 0
    else:
        mem = total_memory_gib()
    return max(1, cores), load, mem


def meminfo(field: str) -> int:
    """One field of `/proc/meminfo`, in GiB, or `0` when it cannot be read.

    Read from the file rather than a dependency. `0` means "the host will not
    tell us", which callers treat as "do not gate" rather than "no memory": a
    host that refuses to answer must not be mistaken for a full one.
    """
    try:
        with Path("/proc/meminfo").open(encoding="ascii") as handle:
            for line in handle:
                if line.startswith(field + ":"):
                    return int(line.split()[1]) // (1024 * 1024)
    except OSError, ValueError, IndexError:
        return 0
    return 0


def total_memory_gib() -> int:
    """Physical memory, which is the stable capacity number."""
    return meminfo("MemTotal")


def available_memory_gib() -> int:
    """Free plus reclaimable memory, which is the transient pressure number.

    `AUTOMATA_FREE_MEM_GIB` overrides it, beside the cores and total-memory
    overrides `machine_headroom` honours, so a test can drive the free-memory
    floor without depending on what the host has left. A value that is not an
    integer reads as `0`, the same "the host will not tell us" answer
    `meminfo` gives, rather than as a full machine.
    """
    raw = os.environ.get("AUTOMATA_FREE_MEM_GIB") or ""
    if raw:
        try:
            return int(raw)
        except ValueError:
            return 0
    return meminfo("MemAvailable")


# What one lane costs, in GiB, when it is building.
#
# Measured, not guessed: three lanes were running with nothing but the model
# waiting on them, `/proc/meminfo` showed 9 GiB available, and no rustc process
# existed. A lane that is waiting on a model costs almost nothing, so this is the
# peak of an incremental cargo build of the whole workspace rather than a steady
# state. An override exists because a host with different crate counts will differ.
LANE_MEMORY_GIB = 2

# What the host needs for itself: the desktop, the coordinator, the page cache
# and the editor. A capacity estimate that ignores it produces a number the
# machine cannot honour, which is how a plan looks reasonable and then swaps.
HOST_RESERVE_GIB = 10


@dataclass(frozen=True)
class LaneCapacity:
    """The machine's lane ceiling, before the committed work is subtracted.

    One read of the machine, so `available_lanes` and `lane_report` cannot
    disagree about the number they draw from it: the capacity estimate, the
    free-memory floor and the reason are three views of this value.
    """

    # `min(max_subagents, cores)`, lowered by the memory capacity estimate.
    total: int
    # The cores the machine reported.
    cores: int
    # The one-minute load. Reported, never a gate.
    load: float
    # Total physical memory, in GiB.
    memory_gib: int
    # Free plus reclaimable memory, in GiB.
    free_gib: int
    # `"memory"` when the capacity estimate lowered `total`; else `None`.
    bound: str | None


def lane_capacity(max_subagents: int) -> LaneCapacity:
    """Read the machine once and return the lane ceiling it allows.

    Memory bounds the TOTAL number of lanes, not the free count, so it has to
    be applied before subtracting what is already running. Comparing a free
    count against a total is how a full machine reports room for more.
    """
    cores, load, memory = machine_headroom()
    total = min(max_subagents, cores)
    bound = None
    if memory > 0:
        capacity = max(0, (memory - HOST_RESERVE_GIB) // LANE_MEMORY_GIB)
        if capacity < total:
            total = capacity
            bound = "memory"
    return LaneCapacity(
        total=total,
        cores=cores,
        load=load,
        memory_gib=memory,
        free_gib=available_memory_gib(),
        bound=bound,
    )


def _free_lanes(
    capacity: LaneCapacity, requested: int | None, already_running: int
) -> int:
    """How many more may start, from one already-read capacity.

    The one arithmetic both `available_lanes` and `lane_report` use. The
    capacity estimate is static, so it can be right on average and wrong right
    now; `free_gib` is the transient floor. It is a floor rather than the
    estimate because using it as the estimate is the same mistake load average
    made - it drops *while* lanes build, so it would lock the board at whatever
    was already running.
    """
    lanes = capacity.total - already_running
    if capacity.free_gib > 0 and capacity.free_gib < LANE_MEMORY_GIB:
        lanes = 0
    if requested is not None:
        lanes = min(lanes, requested)
    return max(0, lanes)


def _lane_reason(capacity: LaneCapacity, already_running: int) -> str | None:
    """Why no more lanes may start, one word, or `None` when one may.

    A zero is never bare: it is `memory` (the free-memory floor or the
    capacity estimate) or `cap` (the configured maximum or the core ceiling).
    Load is reported but is never a reason, because it is never a gate. A
    caller's own ceiling (`available_lanes`'s `requested`) is not a board
    fact: the board read has no caller ceiling, so no such reason reaches a
    client.
    """
    if capacity.free_gib > 0 and capacity.free_gib < LANE_MEMORY_GIB:
        return "memory"
    if capacity.total <= already_running:
        return "memory" if capacity.bound == "memory" else "cap"
    return None


def available_lanes(
    requested: int | None, max_subagents: int, already_running: int = 0
) -> int:
    """How many *more* implementers may start now.

    Gated by three things, and deliberately not by load average.

    - **The configured maximum**, minus the lanes already dispatched. This is the
      real bound: a lane spends most of its life waiting on a model, which costs
      no CPU, and gating on the number already running is the only measure of
      committed work.
    - **Memory**, because a cargo build of this workspace peaks near
      `LANE_MEMORY_GIB` and swapping is worse than waiting.
    - **Cores**, as an absolute ceiling.

    **Load is reported, never used.** It was the gate, and it was wrong: load
    average lags, so it is high precisely while existing lanes are building, and
    a new lane waiting on a model contributes nothing to it. Gating dispatch on
    load therefore refused to start work exactly when a lane could have been
    doing model work for free. The number is still printed, because an operator
    reading the plan wants to see it.
    """
    return _free_lanes(lane_capacity(max_subagents), requested, already_running)


def lane_report(max_subagents: int, already_running: int = 0) -> dict[str, Any]:
    """Return the lane read the daemon serves: the cap, the free count and the reason.

    `available` is `available_lanes`' arithmetic, from the same single read of
    the machine, not a second implementation of it. The extra members are what
    an operator needs to tell "the board is full" from "the board is absent".
    There is no `requested` ceiling here: that is `plan --lanes N`'s, not the
    board's, and a wire reason that no caller can produce is a lie.
    """
    capacity = lane_capacity(max_subagents)
    return {
        "available": _free_lanes(capacity, None, already_running),
        "cap": capacity.total,
        "reason": _lane_reason(capacity, already_running),
        "cores": capacity.cores,
        "load": capacity.load,
        "memory_gib": capacity.memory_gib,
        "free_memory_gib": capacity.free_gib,
    }


# --------------------------------------------------------------------- waves


def impact_helper() -> Path:
    """Find the `automata-coord` binary that answers the graph-impact question.

    `AUTOMATA_COORD` overrides it for tests. The default is the binary beside the
    board's own checkout, not `repo_root()`: a linked worktree builds its own
    `target/`, and the hint the refusal prints tells the caller to build in the
    tree the board runs from.
    """
    override = os.environ.get("AUTOMATA_COORD") or ""
    if override:
        return Path(override)
    return board_script_root() / "target" / "debug" / "automata-coord"


def board_script_root() -> Path:
    """Resolve the checkout this `dispatch.py` belongs to: `scripts/coord` -> root."""
    return Path(__file__).resolve().parents[2]


@dataclass
class ImpactAnswer:
    """What the helper answered about one candidate set.

    `state` is the graph's own word - `absent`, `empty`, `complete` or `cut` -
    plus `unasked` when fewer than two items carry a scope and there is no pair
    to send. `checked` is false when the graph was not indexed (absent or
    empty) or the question was not asked: the wave proceeds from the conflicts
    the board can see. `complete` is false for a cut graph, where only the
    pairs the helper reports serialize: an unknown pair when a closure was
    incomplete, an `at:<node>` pair when the scopes meet, and an omitted pair
    is proven disjoint. `reason` names why it is not complete, so `plan`
    reports a cause instead of a bare boolean, and the human line does not
    call an unasked question an unindexed graph.
    """

    state: str
    checked: bool
    complete: bool
    reason: str | None
    overlaps: dict[tuple[str, str], str]


@dataclass
class CutScope:
    """One item's scope-seeded closure that hit the graph's budget.

    The helper sends one for each closure it cut; `cut_reason` turns them into
    the sentence the plan and the TUI print. The workspace fallback sends none,
    because a page has no scope to name.
    """

    id: str
    globs: list[str]
    budget: int
    matched: int


def cut_reason(cuts: list[CutScope]) -> str:
    """Write the one sentence that names what a cut graph could not close.

    The words are `GraphState::reason`'s in `crates/automata-coord/src/impact.rs`:
    the helper sends the facts and both sides render the same sentence, so the
    plan and the TUI name the same closure. A cut with no closure facts is the
    whole-workspace fallback, which keeps the page's own wording.
    """
    if not cuts:
        return "the workspace graph page was cut"
    return "; ".join(
        f"the closure for {cut.id}'s scope "
        + ", ".join(f"`{glob}`" for glob in cut.globs)
        + f" was cut at the {cut.budget}-node budget ({cut.matched} matched)"
        for cut in cuts
    )


def impact_reason(other: str, where: str, cut: str | None) -> str:
    """Render the held reason for one graph-impact conflict.

    `where` is the helper's third field: `at:<node>` for a shared node, or
    `unknown` when no shared node was found and at least one closure was
    incomplete, so the pair is not proven disjoint. `cut` is the answer's
    reason, which names the closure that was cut (or the fallback page).
    """
    if where == "unknown":
        return (
            f"graph impact with {other} is unknown: "
            f"{cut or 'the workspace graph page was cut'}, "
            "so a disjoint pair cannot be proven"
        )
    return f"graph impact with {other}: the scopes meet at {where[3:]}"


def read_impact(running: list[Item], candidates: list[Item]) -> ImpactAnswer:
    """Ask `automata-coord` which of these items reach a shared graph node.

    One subprocess, one graph read, one scheduler answer: the helper owns the
    graph query and the scheduler owns the rule, so the board does not grow a
    second implementation of either. A missing helper is a refusal, never a
    silent scope-only wave; a helper that refuses its input or its graph is a
    refusal too.

    The graph's state decides the board's behaviour, and the states are not
    interchangeable: absent and empty were never indexed, so `checked` is false
    and the wave proceeds; cut was indexed with an incomplete closure, so only
    the pairs the helper reports serialize: an unknown pair when a closure was
    incomplete, an `at:<node>` pair when the scopes meet, and an omitted pair
    is proven disjoint. A cut reason names the closure that was cut - its item,
    globs, budget and matched count - so the plan does not blame the workspace
    page that was never read; the fallback page keeps its own wording. An
    absent graph read as "everything conflicts" stops the board; read as
    "nothing conflicts" it is the silent scope-only wave this helper prevents.
    """
    participants = [
        item
        for item in [*running, *candidates]
        if item.kind not in KINDS_WITHOUT_A_LANE
    ]
    if len(participants) < PAIR:
        return ImpactAnswer(
            state="unasked",
            checked=False,
            complete=False,
            reason="fewer than two items carry a scope",
            overlaps={},
        )
    binary = impact_helper()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        msg = "BOARD_NO_IMPACT_HELPER"
        raise BoardError(
            msg,
            f"the graph impact helper {binary} is missing or not executable, "
            "so this wave cannot be checked for graph-impact conflicts",
            "cargo build -p automata-coord --locked",
        )
    lines = [f"{item.id}\t{pattern}" for item in participants for pattern in item.scope]
    proc = subprocess.run(
        [str(binary), "--root", str(board_script_root())],
        input="\n".join(lines) + "\n",
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        input_error = proc.returncode == 1
        raise BoardError(
            "BOARD_IMPACT_INPUT" if input_error else "BOARD_IMPACT_UNAVAILABLE",
            f"the graph impact helper refused ({binary} exited "
            f"{proc.returncode}):\n{proc.stderr.strip()}",
            "fix the scope the helper names; `plan` cannot judge a board the "
            "graph helper will not read"
            if input_error
            else "the graph exists but could not be read; repair or remove it",
        )
    state: str | None = None
    overlaps: dict[tuple[str, str], str] = {}
    cuts: list[CutScope] = []
    for line in proc.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) == GRAPH_FIELDS and fields[0] == "graph":
            state = fields[1]
            continue
        if len(fields) >= CUT_FIELDS and fields[0] == "cut":
            try:
                budget = int(fields[2])
                matched = int(fields[3])
            except ValueError:
                msg = "BOARD_IMPACT_OUTPUT"
                raise BoardError(
                    msg,
                    f"the graph impact helper wrote a cut line with a "
                    f"non-numeric budget or matched count: {line!r}",
                ) from None
            if not fields[1] or any(not glob for glob in fields[4:]):
                msg = "BOARD_IMPACT_OUTPUT"
                raise BoardError(
                    msg,
                    f"the graph impact helper wrote an empty cut scope: {line!r}",
                )
            cuts.append(CutScope(fields[1], fields[4:], budget, matched))
            continue
        if len(fields) != REASON_FIELDS or not fields[0] or not fields[1]:
            msg = "BOARD_IMPACT_OUTPUT"
            raise BoardError(
                msg,
                f"the graph impact helper wrote a line the board cannot read: {line!r}",
            )
        left, right, where = fields
        if where != "unknown" and not where.startswith("at:"):
            msg = "BOARD_IMPACT_OUTPUT"
            raise BoardError(
                msg,
                f"the graph impact helper answered {where!r} for {left}/{right}; "
                "expected `unknown` or `at:<node>`",
            )
        overlaps[(left, right) if left <= right else (right, left)] = where
    if state is None:
        msg = "BOARD_IMPACT_OUTPUT"
        raise BoardError(
            msg,
            "the graph impact helper wrote no `graph` line",
            "an answer without its graph state cannot be told from a cut graph",
        )
    if state in ("absent", "empty"):
        if overlaps or cuts:
            msg = "BOARD_IMPACT_OUTPUT"
            raise BoardError(
                msg,
                f"the graph impact helper answered {state!r} with "
                f"{len(overlaps)} pair line(s) and {len(cuts)} cut line(s); "
                "a graph that was not indexed has neither to report",
            )
        return ImpactAnswer(
            state=state,
            checked=False,
            complete=False,
            reason=(
                f"the code graph is absent at {WORKSPACE_DIR}/index/graph.db"
                if state == "absent"
                else "the code graph has no nodes"
            ),
            overlaps={},
        )
    if state == "complete":
        if cuts:
            msg = "BOARD_IMPACT_OUTPUT"
            raise BoardError(
                msg,
                f"the graph impact helper answered complete with "
                f"{len(cuts)} cut line(s); a complete graph has no cut "
                "closure to report",
            )
        return ImpactAnswer(
            state="complete",
            checked=True,
            complete=True,
            reason=None,
            overlaps=overlaps,
        )
    if state == "cut":
        return ImpactAnswer(
            state="cut",
            checked=True,
            complete=False,
            reason=cut_reason(cuts),
            overlaps=overlaps,
        )
    msg = "BOARD_IMPACT_OUTPUT"
    raise BoardError(
        msg,
        f"the graph impact helper wrote graph state {state!r}; expected "
        "absent, empty, complete or cut",
    )


def compute_plan(
    items: dict[str, Item],
    lanes: int,
    budget: int | None,
    impact: Callable[[list[Item], list[Item]], ImpactAnswer] | None = None,
) -> tuple[list[Item], list[tuple[str, str]], list[tuple[str, str]], ImpactAnswer]:
    """Return the next wave, what is held, what is blocked, and the impact.

    The blocked set is separate from the held set on purpose. An item held for a
    lane cap or a scope conflict will run next wave; an item blocked by a
    dependency or a withdrawn one cannot run at all until something else
    changes. Reporting them together would hide the difference.

    `impact` is the one graph question, injected so the command owns the
    subprocess and the planner stays pure enough to read. It sees the running
    items and every ready candidate, because which candidate is "earlier"
    depends on the selection order below.
    """
    blocked = [
        (item.id, reason)
        for item in items.values()
        if item.state == STATE_OPEN
        and item.kind != "epic"
        and not readiness(item, items)[0]
        for reason in [readiness(item, items)[1] or "not ready"]
    ]
    candidates = [
        item
        for item in items.values()
        if item.kind != "epic" and is_dispatchable(item, items)
    ]
    candidates.sort(key=lambda item: (item.milestone, -item.weight, item.id))
    # A running item holds a lane, so its graph impact is already in the tree
    # the next candidate will change. In-review work is frozen and consumes no
    # lane; it is not a conflict partner here.
    running = sorted(
        (
            item
            for item in items.values()
            if item.state == STATE_IN_PROGRESS and item.kind not in KINDS_WITHOUT_A_LANE
        ),
        key=lambda item: item.id,
    )
    answer = (
        impact(running, candidates)
        if impact is not None
        else ImpactAnswer(
            state="unasked",
            checked=False,
            complete=False,
            reason="the graph impact question was not asked",
            overlaps={},
        )
    )

    chosen: list[Item] = []
    held: list[tuple[str, str]] = []
    used_weight = 0

    for item in candidates:
        # An epic is a contract, not a unit: it never occupies a lane or a wave.
        # Its children are the candidates; skipping it here also keeps it out of
        # the held list, where "takes no lane" would read as work waiting for a
        # slot rather than a container for the work.
        if item.kind == "epic":
            continue
        # A kind that takes no lane is never in a wave, so offering it one is a
        # slot the plan hands to work `start` then refuses. The reason is the
        # same every wave, which is why it is held rather than blocked: nothing
        # has to change for it to run, it simply runs through a reviewer.
        if item.kind in KINDS_WITHOUT_A_LANE:
            held.append(
                (
                    item.id,
                    (
                        f"{article(item.kind)} {item.kind} takes no lane: report it "
                        "against the landed commit and review that"
                    ),
                )
            )
            continue
        if len(chosen) >= lanes:
            held.append((item.id, f"lane cap {lanes} reached"))
            continue
        if used_weight + item.weight > LANE_WEIGHT_CAP * lanes:
            held.append((item.id, f"wave weight cap {LANE_WEIGHT_CAP * lanes} reached"))
            continue
        if budget is not None and item.weight > budget:
            held.append(
                (item.id, f"budget headroom {budget} below weight {item.weight}")
            )
            continue
        # The graph question comes after the slot and budget questions for the
        # same reason the scope conflict does: a candidate held for a cap is not
        # competing for the tree, so it must not serialize the ones that are.
        impact_hit = None
        for other in [*running, *chosen]:
            key = (item.id, other.id) if item.id <= other.id else (other.id, item.id)
            where = answer.overlaps.get(key)
            if where is not None:
                impact_hit = (other.id, where)
                break
        if impact_hit:
            other_id, where = impact_hit
            held.append((item.id, impact_reason(other_id, where, answer.reason)))
            continue
        # A declared exclusive key is checked against a running lane in every
        # graph state. The graph answers what a diff touches, and the claim
        # lives in the front matter instead, so a graph that found the two
        # scopes disjoint has said nothing about two items both claiming
        # `scripts/gates/offline.sh`. The graph is still the authority for
        # declared scope: when it answered, its silence on a pair is that
        # pair's answer (a cut graph included), and the scope text must not
        # override it. When it did not answer (unasked, absent or empty), the
        # running lane is the only evidence the candidate would share the tree
        # with it, so the scope is compared too. R2.30b held
        # `python/automata_runtime/**` while the graph was absent and `plan`
        # offered R2.31 under `python/automata_runtime/ai/**`; nothing else looked
        # at the running lane. `running` excludes in-review work on purpose: it
        # holds no lane, and treating it as a partner would over-hold the
        # queue. A chosen candidate below keeps its own check.
        running_why = running_conflict(item, running, scope=not answer.checked)
        if running_why is not None:
            held.append((item.id, running_why))
            continue
        conflict = None
        for other in chosen:
            why = items_conflict(item, other)
            if why is not None:
                conflict = f"conflicts with {other.id}: {why}"
                break
        if conflict is not None:
            held.append((item.id, conflict))
            continue
        chosen.append(item)
        used_weight += item.weight
        if budget is not None:
            budget -= item.weight

    return chosen, held, blocked, answer


def remaining_waves(items: dict[str, Item], lanes: int) -> list[list[str]]:
    """Simulate the schedule with every open item eventually finishing.

    Used for reporting only: it answers "how many rounds remain", not "what
    runs next".
    """
    # Work already in flight will finish, so the simulation treats it as
    # closed: a report that says "0 waves remain" because three items are being
    # worked on would be false.
    shadow = {
        item_id: (
            STATE_CLOSED
            if item.state in (STATE_IN_PROGRESS, STATE_IN_REVIEW)
            else item.state
        )
        for item_id, item in items.items()
    }
    waves: list[list[str]] = []
    guard = 0
    while guard < WAVE_GUARD:
        guard += 1
        ready = [
            item
            for item in items.values()
            if shadow[item.id] == STATE_OPEN
            # An audit consumes no lane, so counting it as a wave slot would say
            # the schedule is longer than it is. It still has to be *finished*,
            # and `close` finishes it on its verdict.
            and item.kind not in KINDS_WITHOUT_A_LANE
            and all(shadow.get(dep, STATE_CLOSED) == STATE_CLOSED for dep in item.deps)
        ]
        if not ready:
            break
        ready.sort(key=lambda item: (item.milestone, -item.weight, item.id))
        wave: list[Item] = []
        for item in ready:
            if len(wave) >= lanes:
                break
            if any(items_conflict(item, other) for other in wave):
                continue
            wave.append(item)
        if not wave:
            break
        for item in wave:
            shadow[item.id] = STATE_CLOSED
        waves.append([item.id for item in wave])
    return waves


# -------------------------------------------------------------------- output


def print_board(items: dict[str, Item]) -> None:
    """Print the board as a table, in state order and then id order."""
    order = {STATE_IN_PROGRESS: 0, STATE_IN_REVIEW: 1, STATE_OPEN: 2, STATE_CLOSED: 3}
    rows = sorted(items.values(), key=lambda item: (order.get(item.state, 9), item.id))
    width_id = max(len(item.id) for item in rows)
    width_state = max(len(item.state) for item in rows)
    print(
        f"{'id':<{width_id}}  {'state':<{width_state}}  {'size':<4}  "
        f"{'eff':<6}  {'kind':<9}  detail"
    )
    for item in rows:
        detail = item.title
        if item.state == STATE_CLOSED:
            detail = f"[{item.outcome or 'pending close'}] {item.title}"
        elif item.state == STATE_IN_REVIEW and item.merge_attempt is not None:
            # The conflict is a fact about the landing, and the item is still in
            # review. Printing "verdict pending" here would hide the hand-off the
            # coordinator has to act on; printing a reopened state would be false.
            attempt = item.merge_attempt
            detail = (
                f"[conflict: {len(attempt.conflicted_paths)} path(s), "
                f"{attempt.regions} region(s); verdict {item.verdict or 'pending'}] "
                f"{item.title}"
            )
        elif item.state == STATE_IN_REVIEW:
            detail = f"[verdict {item.verdict or 'pending'}] {item.title}"
        elif item.state == STATE_OPEN:
            ready, reason = readiness(item, items)
            detail = f"[{'ready' if ready else reason}] {item.title}"
        print(
            f"{item.id:<{width_id}}  {item.state:<{width_state}}  "
            f"{item.size:<4}  {item.effort:<6}  {item.kind:<9}  {detail}"
        )
    counts: dict[str, int] = {}
    for item in items.values():
        counts[item.state] = counts.get(item.state, 0) + 1
    summary = ", ".join(f"{name}={counts[name]}" for name in STATES if name in counts)
    print(f"\n{len(items)} items: {summary}")


# ---------------------------------------------------------------------- repo


def repo_root() -> Path:
    """Find the repository's main worktree, whichever worktree this runs from.

    Walking up for the board is wrong: the board tree is tracked, so every
    linked worktree has one, and the coordinator would resolve its own worktree
    as the repository. That made `merge` look for the coordinator worktree
    inside the coordinator worktree.

    The main worktree is the directory whose `.git` is a directory. In a linked
    worktree `.git` is a file, so the repository is found through the shared
    git directory instead.
    """
    here = Path(__file__).resolve()
    for parent in here.parents:
        dot_git = parent / ".git"
        if dot_git.is_dir():
            return parent
        if dot_git.is_file():
            # A linked worktree. `--git-common-dir` is absolute and points at
            # the shared `.git` directory, whose parent is the main worktree.
            common = run(
                ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
                parent,
                check=False,
            )
            if common.returncode == 0 and common.stdout.strip():
                return Path(common.stdout.strip()).parent
            break
    msg = f"cannot find the repository: no .git directory above {here.parent}"
    raise CannotRunError(msg)


def board_dir(root: Path) -> Path:
    """Return the board's todo directory under `root`.

    `.automata/todo`. The flip (H8.115e) renamed the tree and H8.115g removed the
    old-name fallback, so a checkout before the flip is out of scope: its board
    is not found and the caller reports a cannot-run rather than reading a tree
    the migration left behind. The name is resolved by `workspace.py`, the one
    implementation every live script shares.
    """
    workspace = (
        workspace_dir(root, "todo") or workspace_dir(root) or root / WORKSPACE_DIR
    )
    return workspace / "todo"


def board_rel(root: Path) -> str:
    """Render the board directory relative to `root`, as `git diff` prints it."""
    return board_dir(root).relative_to(root).as_posix()


def spec_path(root: Path) -> str:
    """Render the design of record relative to `root`, as `git diff` prints it."""
    return f"{board_rel(root)}/SPEC.md"


def board_item_row(path: str, root: Path) -> bool:
    """Whether `path` is one item's row under the board tree.

    `load_board` treats every top-level `*.md` in the board tree as an item
    except the two documents it names - the schedule `INDEX.md` and the design
    of record - so that is the same set here. A row is the coordinator's
    whatever an item's scope says; only the documents are a lane's to land, and
    only when the scope names them.
    """
    board = board_rel(root)
    prefix = f"{board}/"
    if not path.startswith(prefix):
        return False
    name = path[len(prefix) :]
    if "/" in name or not name.endswith(".md"):
        return False
    return name != "INDEX.md" and path != spec_path(root)


def worktrees_dir(root: Path) -> Path:
    """Find the linked-worktree container in `root`.

    The container holds the coordinator worktree and the lanes and is ignored.
    It lives under the workspace directory, so it follows the one name rather
    than a constant of its own; the coordinator's re-home moves the existing
    checkouts under `.automata/worktrees` after this slice merges.
    """
    workspace = (
        workspace_dir(root, "worktrees") or workspace_dir(root) or root / WORKSPACE_DIR
    )
    return workspace / "worktrees"


def worktree_paths(root: Path) -> list[tuple[Path, str]]:
    """Every linked worktree with its checked-out branch, as git records them.

    `git worktree list --porcelain` is the record, not a path convention. The
    coordinator's checkout moved at the workspace rename and moves again at the
    re-home, and a path constant cannot follow either of those. A block is
    `worktree <path>`, then `HEAD <sha>`, then `branch refs/heads/<name>` or
    `detached`, with a blank line between blocks.
    """
    listing = run(["git", "worktree", "list", "--porcelain"], root, check=False)
    if listing.returncode != 0:
        return []
    entries: list[tuple[Path, str]] = []
    path: Path | None = None
    branch = ""
    for line in [*listing.stdout.splitlines(), ""]:
        if line.startswith("worktree "):
            path = Path(line.removeprefix("worktree "))
            branch = ""
        elif line.startswith("branch "):
            branch = line.removeprefix("branch refs/heads/")
        elif not line and path is not None:
            entries.append((path, branch))
            path = None
    return entries


def coord_worktree(root: Path) -> Path:
    """Find the coordinator's linked worktree, by the branch it holds.

    The integration branch is checked out in exactly one worktree, the
    coordinator's. Asking git which one is what survives the moves: the
    worktree container's path changed at the rename and changes again at the
    re-home, so a container-name constant is the one thing that cannot answer.
    """
    for path, branch in worktree_paths(root):
        if branch == INTEGRATION_BRANCH:
            return path
    return worktrees_dir(root) / "coord"


def lane_worktree(root: Path, item: Item) -> Path:
    """Resolve the worktree a lane owns: the one it recorded, else its default.

    An item that has not started records no worktree, so the default path is
    where `start` will put it. The two are one expression used by four
    commands, and naming it keeps the `str | None` narrowing in one place.
    """
    if item.worktree is not None:
        return root / item.worktree
    return worktrees_dir(root) / item.id


def board_root() -> Path:
    """Where the authoritative board lives.

    The board tree is tracked, so its content depends on which branch a
    worktree has checked out. The integration branch is the truth, and it is
    checked out in the coordinator worktree; the primary checkout sits on the
    release line and is therefore behind. Reading the board from the primary
    checkout would show a stale wave and let the same item be started twice.
    """
    root = repo_root()
    for path, branch in worktree_paths(root):
        if branch == INTEGRATION_BRANCH and board_dir(path).is_dir():
            return path
    return root


def run(
    cmd: list[str], cwd: Path, *, check: bool = True
) -> subprocess.CompletedProcess[str]:
    """Run one command, and turn a non-zero exit into a board refusal."""
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, check=False)
    if check and proc.returncode != 0:
        msg = "BOARD_COMMAND_FAILED"
        raise BoardError(
            msg,
            f"{' '.join(cmd)} exited {proc.returncode}\n{proc.stderr.strip()}",
            f"run it by hand in {cwd}",
        )
    return proc


def require_git(root: Path) -> None:
    """Refuse unless `root` is a git repository, which F0.1 creates."""
    if not (root / ".git").exists():
        msg = f"{root} is not a git repository; F0.1 creates one before any lane runs"
        raise CannotRunError(msg)


def registered_worktree_branch(root: Path, path: Path) -> str | None:
    """Return the branch a repository worktree has checked out, or None.

    `None` means `path` is not a worktree this repository knows: an ordinary
    directory that happens to sit where a lane's worktree would be. The empty
    string means a worktree on a detached HEAD, which is a checkout but not a
    lane's branch. The two are different refusals, so they are different
    answers.

    `git worktree list --porcelain` is the source rather than a `rev-parse`
    inside `path`: a plain directory inside the repository answers with the
    repository's own HEAD, which would look like a valid branch.
    """
    proc = run(["git", "worktree", "list", "--porcelain"], root)
    wanted = path.resolve()
    current: Path | None = None
    branch = ""
    for line in proc.stdout.splitlines():
        if line.startswith("worktree "):
            if current == wanted:
                return branch
            current = Path(line[len("worktree ") :]).resolve()
            branch = ""
        elif line.startswith("branch refs/heads/"):
            branch = line[len("branch refs/heads/") :]
    return branch if current == wanted else None


# The gate a landing runs. `scoped.sh` runs the steps a diff can move;
# `offline.sh` is the release gate and runs everything, including the suites a
# single landing cannot reach. A merge that ran the release gate cost six to
# forty minutes per landing for a change that touched one crate.
SCOPED_GATE = "bash scripts/gates/scoped.sh"


def default_gate(root: Path) -> str:
    """Resolve the gate a landing runs, falling back when the tree has no scoped gate.

    The board's own tests build a throwaway repository and run `merge` in it.
    Such a tree has no `scripts/gates/`, so the scoped gate would exit 127 and
    the test would read that as a red tree. Falling back to the release gate
    keeps those fixtures honest: they exercise the board, not the gate.
    """
    # The landing runs in the coordinator worktree, which is where the tree's
    # own gate scripts live: `repo_root()` is the main checkout and its HEAD may
    # lag behind `automata/dev`, so asking it would answer about the wrong tree.
    for base in (coord_worktree(root), root):
        if (base / "scripts" / "gates" / "scoped.sh").is_file():
            return SCOPED_GATE
    return "bash scripts/gates/offline.sh"


def gate_lock_path(root: Path) -> Path:
    """Return the one advisory lock file every full gate in this workspace shares.

    Under the main worktree's `target/`, not the worktree that runs the gate:
    `target/` is ignored and every linked worktree resolves the same repository,
    so two `merge` invocations from two shells contend for one file. A lock
    inside the coordinator worktree would also be deleted with the worktree, and
    a lock that can vanish under its holder serialises nothing.
    """
    return root / "target" / "gates" / "gate.lock"


def _gate_holder(lock: Path) -> str:
    """Read the line the current holder wrote, or a shape a person can act on."""
    try:
        text = lock.read_text(encoding="utf-8").strip()
    except OSError:
        text = ""
    return text or "a gate whose holder left no name"


def _run_streaming(gate: str, root: Path) -> subprocess.CompletedProcess[str]:
    """Run the gate, echoing its progress while keeping the text for a refusal.

    `capture_output=True` swallowed the whole run: `offline.sh` prints one
    `  <step>  ok` line per step (scripts/gates/lib.sh `step`/`pass`), and a
    landing that took forty minutes on a loaded host showed the coordinator
    nothing until it finished. The gate's own output is the only progress
    signal a merge has, so it is streamed here and accumulated separately for
    the refusal message, which needs the tail rather than a live view.

    stderr is folded into stdout because the gate already writes both into the
    same log and its own ordering matters: a step's `ok` and the warning it
    printed belong on adjacent lines.
    """
    lines: list[str] = []
    process = subprocess.Popen(  # noqa: S602 (the gate is a shell command)
        gate,
        cwd=root,
        shell=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    assert process.stdout is not None  # noqa: S101 (PIPE was requested)
    for line in process.stdout:
        lines.append(line)
        # The gate's lines already carry their own indentation; a prefix would
        # break the `  step  ok` alignment a reader scans.
        sys.stdout.write(line)
        sys.stdout.flush()
    process.stdout.close()
    code = process.wait()
    return subprocess.CompletedProcess(
        args=gate, returncode=code, stdout="".join(lines), stderr=""
    )


def run_gate(root: Path, gate: str) -> subprocess.CompletedProcess[str]:
    """Run the full gate under the workspace's one advisory lock.

    Four `offline.sh` runs at once on sixteen cores took the host to load 81:
    each lane's landing ran the gate beside the others, and each waited on the
    others' cargo builds. The gate is the one step whose cost is the whole
    workspace's, so exactly one runs at a time and a second waits for it,
    naming the holder it waits for.

    The lock is a file, not a board field: a second `merge` in another shell
    never sees this process's memory, and a refusal there would only tell the
    caller to try again. `flock` is the primitive because the kernel releases
    it when the holder exits for any reason, a signal and a kill included. That
    is what makes an abandoned lock recoverable without hand-editing state: the
    next lander takes it. Nothing else may take this lock - a lane's own
    evidence run is not the gate and is not serialised here.
    """
    lock = gate_lock_path(repo_root())
    lock.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(lock, os.O_RDWR | os.O_CREAT, 0o644)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print(
                f"gate: waiting for {_gate_holder(lock)}; one gate at a time",
                flush=True,
            )
            fcntl.flock(fd, fcntl.LOCK_EX)
        # The holder's name is written while it holds the lock, so a waiter that
        # read it read a live holder: a dead one cannot hold the lock at all.
        os.ftruncate(fd, 0)
        os.write(fd, f"pid {os.getpid()}: {gate}\n".encode())
        return _run_streaming(gate, root)
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)


def _refuse_mid_merge(command: str) -> None:
    """Refuse a board edit while the coordinator's merge is staged.

    `merge` stages a lane, runs the gate, commits the merge, writes the item's
    close row and commits that row as a second commit. The order is forced: the
    row carries `merge_commit: <head>`, which a commit cannot contain in its own
    tree. Every board-mutating command except `merge` itself is refused in that
    window, because the landing owns the board until it finishes. The
    `prepare-commit-msg` hook refuses the commit such an edit would land under,
    but the hook cannot refuse the edit; this refuses it at the command, where
    the message can name the command and the worktree.

    A lane's board commands are refused too: they write the same board through
    `board_root()`, and the landing is not the lane's to edit either.
    """
    coord = coord_worktree(repo_root())
    if not coord.is_dir():
        return
    if (
        run(
            ["git", "rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
            coord,
            check=False,
        ).returncode
        != 0
    ):
        return
    msg = "BOARD_MERGE_IN_PROGRESS"
    raise BoardError(
        msg,
        f"{command} would edit the board while {coord} is mid-merge",
        "a landing owns the board until it finishes: let the running "
        "`merge <ID>` complete, or discard an abandoned one with "
        f"`git -C {coord} merge --abort`, then run {command} again",
    )


def _abort_merge(coord: Path) -> str:
    """Discard the staged merge, or report what git said and what survives.

    Every recovery path in `cmd_merge` throws a staged merge away through this
    one call, so the rule is the same at each - the close's rule for a worktree
    or a branch: a cleanup that fails is never silent and never reported as
    done. It used to be eight `git merge --abort` calls with `check=False`; a
    failed one left the merge staged, and the next board write was refused by
    `prepare-commit-msg` with a message that never named the command which
    failed to clear it.

    The result is the clause a caller puts first in its refusal hint. Only this
    helper writes `the merge was discarded`, and only when git says the abort
    succeeded, so the board cannot claim a discard that did not happen. A
    failure carries git's own message and the manual step; when `MERGE_HEAD` is
    already gone the clause says there was nothing to discard, because that is
    not a discard either.
    """
    proc = run(["git", "merge", "--abort"], coord, check=False)
    if proc.returncode == 0:
        return "the merge was discarded"
    # Git's message is inserted before the caller's own `; next step`; drop the
    # final period so the two do not become `missing).;`.
    reason = proc.stderr.strip().removesuffix(".")
    staged = (
        run(
            ["git", "rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
            coord,
            check=False,
        ).returncode
        == 0
    )
    if not staged:
        return f"no merge was staged to discard: `git merge --abort` said: {reason}"
    return (
        "the merge was not discarded: `git merge --abort` failed: "
        f"{reason}; it is still staged, so run "
        f"`git -C {coord} merge --abort` by hand before the next board write"
    )


# ------------------------------------------------------------- item mutation


def _plain_scalar(text: str) -> bool:
    """Whether a string can be written unquoted and read back as itself.

    A finding is prose, so it contains `: ` and quote characters; written bare
    in a YAML block list, `- the guard: one level low` is a MAPPING, and the
    next read turns it into a dict. The old writer did exactly that and the
    parser stringified the dict, so every review added another layer of
    escapes to the previous finding. Quote what is not plain.
    """
    if not text or text != text.strip():
        return False
    if any(char in text for char in "\n\r\t"):
        return False
    if ": " in text or " #" in text or text.endswith(":"):
        return False
    if text[0] in "-?:,[]{}#&*!|>'\"%@`" or text[0] in "+." or text[0].isdigit():
        return False
    return text.lower() not in {"true", "false", "null", "~", "yes", "no", "on", "off"}


def _json_scalar(value: Any) -> str:  # noqa: ANN401 (a rendered value)
    """JSON that YAML also reads, lone surrogates escaped rather than written."""
    text = json.dumps(value, ensure_ascii=False)
    try:
        text.encode("utf-8")
    except UnicodeEncodeError:
        return json.dumps(value)
    return text


# The board's prose fields. A state, a sha, a path and an enum word are written
# bare; a sentence is written through the plain/JSON rule so it reads back as
# itself.
FREE_TEXT_FIELDS = {"reason", "blocked_by"}


def _render_value(name: str, value: Any) -> str:  # noqa: ANN401
    if isinstance(value, list):
        if not value:
            return f"{name}: []\n"
        # A block list is read as scalars or as single-key mappings, decided by
        # its first entry, so a mixed list cannot be represented. Refuse rather
        # than write a file the parser will read as something else.
        mapping = [isinstance(entry, dict) for entry in value]
        if any(mapping) and not all(mapping):
            msg = "BOARD_BAD_LIST"
            raise BoardError(
                msg,
                f"{name}: a block list is scalars or mappings, never both",
            )
        rows = []
        if all(mapping):
            for entry in value:
                if len(entry) != 1:
                    msg = "BOARD_BAD_LIST"
                    raise BoardError(
                        msg,
                        f"{name}: a mapping entry is one `key: value` line",
                    )
                ((key, item),) = entry.items()
                rendered = (
                    item
                    if isinstance(item, str) and _plain_scalar(item)
                    else _json_scalar(item)
                )
                rows.append(f"  - {key}: {rendered}\n")
            return f"{name}:\n" + "".join(rows)
        rows.extend(
            f"  - {entry if _plain_scalar(entry) else _json_scalar(entry)}\n"
            for entry in value
        )
        return f"{name}:\n" + "".join(rows)
    if isinstance(value, bool):
        return f"{name}: {'true' if value else 'false'}\n"
    if isinstance(value, dict):
        # A closed-shape field, `merge_attempt` today. One line, JSON object, the
        # same encoding the reader parses; a nested block would need a third
        # indentation level the front-matter subset does not have.
        return f"{name}: {_json_scalar(value)}\n"
    if isinstance(value, str) and name in FREE_TEXT_FIELDS:
        # Prose takes the same plain/JSON rule as a block list. Written raw, a
        # reason with ` #` lost its tail to the comment stripper, a leading `[`
        # read as an inline list, and a newline wrote a second front-matter key.
        # Machine scalars (a sha, a state, a path) stay bare: quoting them would
        # make every diff noisier for no round-trip it does not already have.
        return f"{name}: {value if _plain_scalar(value) else _json_scalar(value)}\n"
    return f"{name}: {value}\n"


def relocate_board_paths(items: dict[str, Item], root: Path) -> None:
    """Point loaded rows at the board tree as it now stands in `root`.

    The marker flip renames the tree under a board that was loaded before
    the merge, so every captured row path names the old tree and the
    post-merge close would read a file the rename moved. A row whose path
    no longer exists but whose name stands in the board tree as resolved
    now is repointed; a row that exists where it was is left alone, and a
    row missing from both is left stale for the caller to refuse on.
    """
    board = board_dir(root)
    for it in items.values():
        if it.path.exists():
            continue
        candidate = board / it.path.name
        if candidate.exists():
            it.path = candidate


def rewrite_front_matter(item: Item, updates: dict[str, Any]) -> None:
    """Rewrite only the fields named in `updates`, preserving the rest.

    A value of REMOVE deletes the key and its continuation lines. Nothing else
    in the file moves, so a diff on an item is the transition and nothing more.
    """
    text = item.path.read_text(encoding="utf-8")
    end = text.find("\n---\n", 4)
    head, tail = text[: end + 5], text[end + 5 :]

    lines = head.splitlines(keepends=True)
    # The closing `---` must stay last: a key appended after it lands in the
    # body, where the parser never looks. Peel it off before walking.
    if not lines or lines[-1].strip() != "---":
        msg = "BOARD_BAD_FRONT_MATTER"
        raise BoardError(
            msg,
            f"{item.path.name}: front matter does not end with ---",
        )
    closing = lines.pop()
    body_head = lines

    out: list[str] = []
    pending = dict(updates)
    index = 0
    while index < len(body_head):
        line = body_head[index]
        name = line.split(":", 1)[0].strip() if ":" in line else None
        if name in pending and not line.startswith("  "):
            value = pending.pop(name)
            if value is not REMOVE:
                out.append(_render_value(name, value))
            index += 1
            while index < len(body_head) and body_head[index].startswith("  "):
                index += 1
            continue
        out.append(line)
        index += 1

    for name, value in pending.items():
        if value is REMOVE:
            continue
        out.append(_render_value(name, value))

    item.path.write_text("".join(out) + closing + tail, encoding="utf-8")


# ------------------------------------------------- one transition, one commit


def _body_field(label: str, value: str, width: int = 80) -> list[str]:
    """`Label: value` as body lines the message checker accepts.

    A finding, a block reason or an evidence line is prose the board did not
    write, and `scripts/check-commit-msg` refuses a body line over 80
    characters. Wrapping here is what keeps a generated message passing the
    check for every value an item can carry, not only for the short ones. The
    wrap reads no clock and no host state, so the message stays byte-stable.
    """
    text = " ".join(str(value).split())
    if not text:
        return [label]
    prefix = f"{label}: "
    indent = "  "
    lines: list[str] = []
    remaining = text
    room = max(width - len(prefix), 10)
    while True:
        lead = prefix if not lines else indent
        if len(remaining) <= room:
            lines.append(lead + remaining)
            return lines
        cut = remaining.rfind(" ", 0, room + 1)
        if cut <= 0:
            # No space to break on: cut the token rather than write a line
            # over the limit the checker enforces.
            cut = room
        lines.append(lead + remaining[:cut].rstrip())
        remaining = remaining[cut:].lstrip()
        room = max(width - len(indent), 10)


def transition_message(
    item: Item,
    transition: str,
    previous: str,
    *,
    commit: str | None = None,
    reviewer: str | None = None,
    finding: str | None = None,
    blocked: str | None = None,
    reason: str | None = None,
    evidence: str | None = None,
) -> str:
    """Generate the commit message for one board transition, byte-stable per input.

    A hand-written message is where the row and the record drift apart, so the
    message is generated from the transition and the item. Nothing in it reads
    the clock, the host or the filesystem, and every list it walks is an
    argument, so the same item and the same transition produce the same bytes -
    which is what lets a test assert the message exactly rather than its shape.

    `item.state` and `item.outcome` are the values after the transition: every
    caller writes them before calling. `previous` is the state the transition
    started from, which the commands capture before the first rewrite.
    """
    # An empty field is an absent field, and every one of these six arrives
    # straight from `argparse`: `--evidence ''`, `--blocked ''` and `--reason ''`
    # are empty strings, not `None`. The committed message is the board's durable
    # record, so an empty value must produce the bytes it always has - no line -
    # which is what `or None` says once, in the same form `load_board` uses for
    # the item's own fields.
    commit = commit or None
    reviewer = reviewer or None
    finding = finding or None
    blocked = blocked or None
    reason = reason or None
    evidence = evidence or None
    if transition == "close":
        subject = f"chore(board): close {item.id} as {item.outcome}"
    else:
        verb = {
            "report": "report",
            "blocked": "block",
            "pass": "pass",
            "fail": "fail",
            "reopen": "reopen",
        }[transition]
        at = f" at {commit[:8]}" if commit is not None else ""
        subject = f"chore(board): {verb} {item.id}{at}"
    body = [f"Item: {item.id}", f"Transition: {previous} -> {item.state}"]
    if commit is not None:
        body += _body_field("Commit", commit)
    if reviewer is not None:
        body += _body_field("Reviewer", reviewer)
    if blocked is not None:
        body += _body_field("Blocked-by", blocked)
    if finding is not None:
        body += _body_field("Finding", finding)
    if reason is not None:
        body += _body_field("Reason", reason)
    if evidence is not None:
        body += _body_field("Evidence", evidence)
    return "\n".join([subject, "", *body])


def prospective_item(item: Item, updates: dict[str, Any]) -> Item:
    """Render the item as it will read once `updates` are written.

    The message is built from this copy and checked before the file is
    touched, so a message the checker refuses cannot leave a half-transition
    on the board. `REMOVE` maps to the field being absent, which for the
    dataclass is `None`; `findings` is a list, and its absent value is the
    empty list the reader produces.
    """
    changes: dict[str, Any] = {}
    for name, value in updates.items():
        if name in ("findings", "resources"):
            changes[name] = [] if value is REMOVE else list(value)
        else:
            changes[name] = None if value is REMOVE else value
    return replace(item, **changes)


def apply_updates(item: Item, updates: dict[str, Any]) -> None:
    """Make the in-memory item match the row `updates` just wrote."""
    for name, value in updates.items():
        if name in ("findings", "resources"):
            setattr(item, name, [] if value is REMOVE else list(value))
        else:
            setattr(item, name, None if value is REMOVE else value)


# ------------------------------------------------- external lane resources
#
# A lane builds caches under /var/tmp and mutation copies under /tmp/opencode;
# the merge removes the worktree, so those outlive it and are how four lanes
# filled a shared disk. An item tracks the paths its lane created, and every
# command that tears the lane down deletes exactly those paths. The rules below
# are the safety boundary: a path outside the two scratch roots, a path not
# named for the item, a path naming another live item, or a symlink is refused,
# because a cleanup that deletes the wrong tree is worse than a cache that
# waits. `report` validates before writing; the teardown validates again, since
# a path can be replaced between the report and the merge.

# The two scratch roots AGENTS.md approves by name. They are spelled here on
# purpose: the board refuses a resource outside them, so the value is the rule.
RESOURCE_ROOTS = (Path("/tmp/opencode"), Path("/var/tmp"))  # noqa: S108 (approved)


def normalised_id(value: str) -> str:
    """Normalise the item id to a lowercase alphanumeric token.

    The lanes name their caches `s56mut-target` and `a616-mut` as often as
    `S5.6-...`, so the match is on the normalised form; the point is that the
    path says which lane owns it, not that it spells the id the board's way.
    """
    return re.sub(r"[^a-z0-9]", "", value.lower())


def resource_root(path: Path) -> Path | None:
    """Return the allowed scratch root `path` sits under, or None."""
    for root in RESOURCE_ROOTS:
        if path == root or root in path.parents:
            return root
    return None


def resource_problems(
    item: Item, resources: list[str], items: dict[str, Item]
) -> list[str]:
    """Why `resources` is unsafe to track for `item`; empty when it is safe."""
    problems: list[str] = []
    me = normalised_id(item.id)
    live = [
        (other.id, normalised_id(other.id))
        for other in items.values()
        if other.id != item.id and other.state != STATE_CLOSED
    ]
    for raw in resources:
        if not raw:
            problems.append("an empty path is not a resource")
            continue
        if any(char in raw for char in "*?[]{}~$"):
            problems.append(f"{raw}: a glob, home or variable is not a path")
            continue
        path = Path(raw)
        if not path.is_absolute():
            problems.append(f"{raw}: not an absolute path")
            continue
        if any(part == ".." for part in path.parts):
            problems.append(f"{raw}: `..` is not allowed")
            continue
        root = resource_root(path)
        if root is None:
            problems.append(
                f"{raw}: outside the allowed scratch roots "
                f"({', '.join(str(root) for root in RESOURCE_ROOTS)})"
            )
            continue
        if path == root:
            problems.append(f"{raw}: is the scratch root itself")
            continue
        # The lane owns the first component under the root, and it says which
        # lane: `A6.16-buildcache`, `s56mut-target`, `a616-mut`. A path whose
        # first component does not start with the item's normalised id is not
        # this lane's to delete, and a component that starts with another live
        # item's id is that lane's. Matching the basename anywhere would let a
        # single-letter id match the word "cache".
        first = normalised_id(path.relative_to(root).parts[0])
        if not first.startswith(me):
            problems.append(f"{raw}: the first component does not start with {item.id}")
        else:
            # Ids are prefixes of one another: H8.138 starts with H8.13, and
            # H8.13 is live. The path names the longest matching live id, so
            # H8.138 may track H8.138-buildcache while a path that names the
            # longer A6.163 is refused to A6.16. A same-length token is two ids
            # spelled differently (S5.6 and S56) and names neither.
            for other_id, token in live:
                if token and len(token) >= len(me) and first.startswith(token):
                    problems.append(f"{raw}: names {other_id}, which is still live")
        # A symlink anywhere below the root can redirect the delete; refuse it
        # now and again at teardown. The root itself is checked too, because a
        # symlinked /tmp/opencode would move every path on the board.
        current = root
        for part in path.relative_to(root).parts:
            if current.is_symlink():
                problems.append(f"{raw}: {current} is a symlink")
                break
            current = current / part
            if not current.exists():
                break
            if current.is_symlink():
                problems.append(f"{raw}: {current} is a symlink")
                break
        if path.exists() and os.path.ismount(path):
            problems.append(f"{raw}: is a mount point")
    return problems


def cleanup_resources(item: Item, items: dict[str, Item]) -> int:
    """Delete the lane's tracked resources; return how many remain.

    Only the paths `report` validated are touched, and they are validated
    again here: the item file is data, and a path replaced by a symlink since
    the report must not be followed. A failure is printed on stderr and
    counted; it never hides behind the merge's success, and `doctor` reports a
    closed item whose resource still exists.
    """
    remaining = 0
    for raw in item.resources:
        problems = resource_problems(item, [raw], items)
        if problems:
            print(f"warning: {problems[0]}; not removed", file=sys.stderr)
            remaining += 1
            continue
        path = Path(raw)
        try:
            if not path.exists() and not path.is_symlink():
                print(f"already gone {raw}")
            elif path.is_dir() and not path.is_symlink():
                shutil.rmtree(path)
                print(f"removed {raw}")
            else:
                path.unlink()
                print(f"removed {raw}")
        except OSError as error:
            print(f"warning: could not remove {raw}: {error}", file=sys.stderr)
            remaining += 1
    return remaining


# -------------------------------------------------------- the lane build cache
#
# Every lane builds into its own `CARGO_TARGET_DIR` - a shared cache once reused
# a fixed binary and nearly produced a false pass - and the path is
# `/var/tmp/<ID>-buildcache`. That is 25 to 35 GB per lane, and it outlives the
# worktree the merge removes: 428 GB across 89 directories was measured on
# 2026-11-29, most of it belonging to items that merged hours earlier, and the
# full disk that follows fails a gate for a reason that has nothing to do with
# the diff.
#
# The path is derived, in `lane_build_cache`, and nowhere else. It is not a
# field on the item: `report --resource` *replaces* the row's list, so a
# recorded cache path is one a lane erases by reporting its own scratch, and a
# lane that reported nothing at all still leaves a cache. One function, read by
# the teardown, the sweep and `doctor`, is the one place the name is decided.

# Where the lanes' build caches live. `AUTOMATA_LANE_CACHE_ROOT` moves it, the same
# shape `TMPDIR` moves the scratch container: two suites' fixtures must never
# derive one path, or one run's merge deletes the other's cache mid-test - the
# concurrency defect the resource test already hit with a fixed `/tmp` name.
DEFAULT_LANE_CACHE_ROOT = Path("/var/tmp")  # noqa: S108 (approved scratch root)


def lane_cache_root() -> Path:
    """Return the directory the lanes' build caches live under."""
    return Path(os.environ.get("AUTOMATA_LANE_CACHE_ROOT") or DEFAULT_LANE_CACHE_ROOT)


def lane_build_cache(item: Item) -> Path:
    """Return the one path a lane's build cache can be at.

    The id, verbatim, so the name says which lane owns the cache and a person
    reading `/var/tmp` can tell whose 30 GB it is. The suffix is the convention
    every lane already builds into, and this function is the only place it is
    spelled.
    """
    return lane_cache_root() / f"{item.id}-buildcache"


def remove_cache(path: Path, *, dry_run: bool) -> bool:
    """Delete one cache path; whether it is gone.

    Never raises, and never swallows either: a removal that cannot finish prints
    a warning and answers False, so a merge is not failed by a directory that
    will not delete while the path is still named on stderr and by `doctor`. A
    symlink is refused rather than followed, for the reason
    `cleanup_resources` refuses one: it can point anywhere, and a name is not
    evidence that the tree at the other end is the board's.
    """
    if path.is_symlink():
        print(f"warning: {path} is a symlink; not removed", file=sys.stderr)
        return False
    if not path.exists():
        return True
    if dry_run:
        print(f"would remove {path}")
        return True
    try:
        if path.is_dir():
            shutil.rmtree(path)
        else:
            path.unlink()
    except OSError as error:
        print(f"warning: could not remove {path}: {error}", file=sys.stderr)
        return False
    print(f"removed {path}")
    return True


def reap_lane_cache(item: Item) -> bool:
    """Delete the lane's build cache once its item is closed; whether it is gone.

    The guard is the item's state, and it is the half that matters: a lane that
    is `in-progress` or `in-review` may be building into its cache right now,
    and a cache removed under a build fails that lane's evidence for a reason it
    cannot diagnose. Every teardown that calls this has already written `closed`
    on the row - the row is the fact and is recorded first - so there the guard
    restates the caller's contract; the sweep is where it does the work, because
    it sees every item's cache, live ones included. A state that is not `closed`
    is treated as live: waiting costs disk, and guessing wrong costs another
    lane's run.
    """
    if item.state != STATE_CLOSED:
        return False
    return remove_cache(lane_build_cache(item), dry_run=False)


def commit_checker(root: Path) -> Path | None:
    """Find the message checker the commit is held to, when the tree carries one.

    The checker lives in `scripts/` on whichever branch holds it: the board's
    worktree when that is on `automata/dev`, or the main worktree when the board is
    read there instead (a fixture, or a repository before `automata/dev` exists). The
    first present wins, because the branch being committed to is the one whose
    rule applies.

    A tree that carries neither is a tree with no message rule: the caller
    writes the row and says the commit was skipped, because a commit whose
    message no gate judged is what this command exists to prevent. Every
    repository that runs the coordinator's loop carries the checker. One that
    does not is a repository before `automata/dev` exists, or one that has not
    installed the hook; the daemon's proof fixture is not such a tree, because
    it copies `scripts/check-commit-msg` and commits its transitions.
    """
    candidates = [root]
    main = repo_root()
    if main != root:
        candidates.append(main)
    for candidate in candidates:
        path = candidate / "scripts" / "check-commit-msg"
        if path.is_file():
            return path
    return None


def check_board_message(root: Path, checker: Path, command: str, message: str) -> None:
    """Refuse a generated message the tree's checker will not accept.

    The message is checked before any row is written, so a refused message
    leaves the board byte-identical to what it was: no transition a command
    refused can be closed by a later command. A tree with no checker has no
    message rule, and the caller has already said so.
    """
    holding = Path(tempfile.mkdtemp(prefix="automata-message-"))
    try:
        message_path = holding / "message.txt"
        message_path.write_text(message + "\n", encoding="utf-8")
        checked = run(
            [sys.executable, str(checker), "--file", str(message_path)],
            root,
            check=False,
        )
        if checked.returncode != 0:
            msg = "BOARD_MESSAGE_REFUSED"
            raise BoardError(
                msg,
                f"{command} generated a message the checker refuses:\n"
                f"{checked.stderr.strip()}\n{message}",
                "nothing was written: the check runs before the row is touched, "
                "so the item keeps the state it had; fix the generator, not the "
                "message",
            )
    finally:
        shutil.rmtree(holding)


def commit_board_rows(
    root: Path,
    command: str,
    message: str,
    relative: Path,
    paths: list[Path],
) -> None:
    """Stage `paths` and commit them under `message` as one board commit.

    The message has been checked by `check_board_message`; the installed
    `commit-msg` hook runs again as the gate. `git commit -- <paths>` records
    the working-tree content of exactly the named rows, so a path that is not
    named stays in the worktree whatever the index holds.

    A renamed row's source no longer exists in the worktree, and `git add`
    refuses it as a pathspec that matches no file. Stage the paths the worktree
    still holds; the commit names every path, so a deletion already staged by
    `git mv`, or still in the index after `rm`, is recorded by
    `git commit -- <paths>` itself.
    """
    holding = Path(tempfile.mkdtemp(prefix="automata-message-"))
    try:
        message_path = holding / "message.txt"
        message_path.write_text(message + "\n", encoding="utf-8")
        present = [path for path in paths if (root / path).exists()]
        if present:
            run(["git", "add", "--all", "--", *(str(path) for path in present)], root)
        staged = run(
            ["git", "diff", "--cached", "--name-only", "--", str(relative)],
            root,
            check=False,
        ).stdout.split()
        if not staged:
            msg = "BOARD_ROW_UNCHANGED"
            raise BoardError(
                msg,
                f"{command} wrote no change to {relative}",
                "a transition that writes nothing is not a transition; nothing "
                "was committed",
            )
        committed = run(
            ["git", "commit", "--file", str(message_path), "--"]
            + [str(path) for path in paths],
            root,
            check=False,
        )
        if committed.returncode != 0:
            msg = "BOARD_COMMIT_FAILED"
            raise BoardError(
                msg,
                f"{command} could not commit {relative}:\n{committed.stderr.strip()}",
                f"the row and the dirty board are written and staged in "
                f"{root}; run `git -C {root} commit` by hand once you know why "
                "the commit was refused",
            )
    finally:
        shutil.rmtree(holding)


def commit_transition(
    item: Item,
    command: str,
    updates: dict[str, Any],
    message: str,
    items: dict[str, Item],
) -> None:
    """Check the message, then write one transition's row into one commit.

    The coordinator used to retype four steps around every transition: write a
    message file, run the checker, `git add` the row, `git commit`. That is the
    command's work now, so the row and its message cannot disagree and the
    coordinator's attention goes to the judgment instead of the typing.

    The order is the correctness rule, not taste. The message is generated
    from a prospective copy of the item, checked, and only then written to the
    row: a refused message leaves the file byte-identical to what it was, so
    no transition a command refused can be closed by a later command. The
    dirty board is read just as early, before any row is written, so a git
    that cannot answer refuses as cannot-run with the board untouched. The
    installed `commit-msg` hook still runs, because this check names the
    reason first and the hook remains the gate.

    The item's own row and every board row whose working-tree content differs
    from HEAD are committed together: the transition records the whole dirty
    board. The board is one graph, so an epic's derived state can depend on a
    row this call never rewrote - `start C` leaves C in-progress and syncs E,
    then `report D` would record E in-progress beside a C that HEAD still has
    open. Staging the item and the epics alone therefore still pairs an epic
    with a missing child; the hook validates the whole worktree, so the commit
    must carry the whole worktree's board. `git commit -- <paths>` commits the
    working-tree content of exactly the named paths, and every dirty board row
    is named. A tree with no checker writes the row and skips the commit,
    saying so: a commit whose message no gate judged is the thing this command
    prevents.
    """
    _refuse_mid_merge(command)
    root = board_root()
    require_git(root)
    try:
        relative = item.path.resolve().relative_to(root.resolve())
    except ValueError:
        msg = (
            f"{item.path} is outside {root}, the worktree that holds the board; "
            "a transition commits in the worktree whose branch owns the row"
        )
        raise CannotRunError(msg) from None
    checker = commit_checker(root)
    if checker is None:
        # No message rule exists in this tree, so the message cannot be
        # checked, and a commit whose message no gate judged is exactly what
        # this command exists to prevent. The transition itself still lands:
        # it is not the gate's business, and refusing it would make the board
        # unusable in a tree its own proof fixture builds. The row is left for
        # a human and the skip is named, never silent. Every repository that
        # runs the coordinator's loop carries the checker and reaches neither
        # this branch nor a hand-typed message.
        rewrite_front_matter(item, updates)
        apply_updates(item, updates)
        sync_epics(items)
        print(
            f"note: {relative} written but not committed: {root} has no "
            "scripts/check-commit-msg, so the message has no gate"
        )
        return
    check_board_message(root, checker, command, message)
    # Read the dirty set before writing anything: a git that cannot answer
    # refuses here, as cannot-run, with every row still as it was. The set is
    # complete because the only rows this call then writes are the item and the
    # epics `sync_epics` returns; the scan already carries every row an earlier
    # command mutated and left uncommitted.
    dirty = dirty_board_rows(root)
    rewrite_front_matter(item, updates)
    apply_updates(item, updates)
    # The whole dirty board must be in the tree the commit records, because the
    # pre-commit hook validates the working tree. `sync_epics` runs here, after
    # the row is updated, because the derivation reads the updated children;
    # its written rows join the scanned ones.
    paths = [relative]
    for written in sync_epics(items):
        try:
            synced = written.resolve().relative_to(root.resolve())
        except ValueError:
            msg = (
                f"{written} is outside {root}, the worktree that holds the "
                "board; the epic it names cannot join the transition commit"
            )
            raise CannotRunError(msg) from None
        if synced not in paths:
            paths.append(synced)
    for dirty_relative in dirty:
        if dirty_relative not in paths:
            paths.append(dirty_relative)
    commit_board_rows(root, command, message, relative, paths)


def commit_landing_row(
    item: Item,
    message: str,
    synced: list[Path],
) -> None:
    """Commit the close row a landing wrote after its merge commit.

    `merge` cannot use `commit_transition`: the row carries the merge commit's
    sha, so it cannot be written before the merge exists, and the merge commit
    cannot carry a row that names itself. The row and its epics are written and
    the message is checked before the gate runs, so a red gate leaves both
    untouched; this is the commit that follows a green one.

    The staged set is the item's row and the epic rows the derivation wrote,
    never the whole dirty board. A coordinator who edits the board while the
    gate runs has an in-flight edit in the worktree, and `_restore_merge_index`
    deliberately left it unstaged so it can be committed on its own; sweeping
    it into the close row would record an unreviewed transition under a
    `chore(board): close ...` message. The pre-commit hook still validates the
    worktree, so an edit that makes the board invalid refuses the commit by
    name instead of landing beside it.
    """
    root = board_root()
    require_git(root)
    try:
        relative = item.path.resolve().relative_to(root.resolve())
    except ValueError:
        msg = (
            f"{item.path} is outside {root}, the worktree that holds the board; "
            "a landing commits in the worktree whose branch owns the row"
        )
        raise CannotRunError(msg) from None
    checker = commit_checker(root)
    if checker is None:
        print(
            f"note: {relative} written but not committed: {root} has no "
            "scripts/check-commit-msg, so the message has no gate"
        )
        return
    paths = [relative]
    for written in synced:
        try:
            epic = written.resolve().relative_to(root.resolve())
        except ValueError:
            msg = (
                f"{written} is outside {root}, the worktree that holds the "
                "board; the epic it names cannot join the landing's commit"
            )
            raise CannotRunError(msg) from None
        if epic not in paths:
            paths.append(epic)
    commit_board_rows(root, "merge", message, relative, paths)


def check_land_message(item: Item, coord: Path) -> str:
    """Generate and check the close row's message before the gate runs.

    The landing writes the row after the merge commit, because the row records
    the merge's sha, so the message cannot be generated from a row that already
    exists. It can still be generated from the prospective row and checked
    here: a message the checker refuses then aborts the landing before the gate
    spends minutes on a tree that cannot be recorded, and a red gate leaves the
    row and the lane untouched.

    It lives here, beside [`commit_landing_row`], and not between two commands:
    the source classifier reads every line between one `def cmd_` and the next
    as the earlier verb's body, so a helper carrying `"outcome": "done"` inside
    the command section is a done write by whichever verb precedes it.
    """
    message = transition_message(
        prospective_item(item, {"state": STATE_CLOSED, "outcome": "done"}),
        "close",
        item.state,
    )
    checker = commit_checker(coord)
    if checker is not None:
        check_board_message(coord, checker, "merge", message)
    return message


def pinned_clock() -> datetime | None:
    """Read the clock git is already running under, when one is pinned.

    The proof fixtures and reproducible builds pin `GIT_COMMITTER_DATE` so two
    runs over one tree make byte-identical commits. A board that stamps
    `started_at` from the wall clock would then differ between a direct dispatch
    and the executor even though nothing else did, which is exactly the
    determinism those fixtures exist to prove. The board honours the same clock,
    in either the ISO form or Git's native `@<epoch> <tz>` form; in ordinary use
    the variable is unset and the wall clock is the only clock.
    """
    raw = os.environ.get("GIT_COMMITTER_DATE", "").strip()
    if not raw:
        return None
    if raw.startswith("@"):
        # Git's native raw form is `@<unix seconds> <tz>`. The offset only
        # affects display, so the epoch alone names the instant. An epoch
        # outside `time_t` raises from `fromtimestamp`, not from the parse, so
        # the conversion is inside the guard: a malformed value falls back to
        # the wall clock the way the ISO branch does, instead of tracebacking
        # out of `start` or `report`.
        try:
            seconds = int(raw[1:].split()[0])
            return datetime.fromtimestamp(seconds, UTC)
        except IndexError, ValueError, OverflowError, OSError:
            return None
    try:
        moment = datetime.fromisoformat(raw)
    except ValueError:
        return None
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=UTC)
    return moment.astimezone(UTC)


def board_now() -> datetime:
    """Return the board's current instant: the pinned git clock, else UTC now."""
    pinned = pinned_clock()
    return pinned if pinned is not None else datetime.now(UTC)


def utc_stamp() -> str:
    """Render the board's timestamp: UTC, seconds, ISO 8601, ASCII and sortable."""
    return board_now().isoformat(timespec="seconds")


def elapsed_minutes(item: Item, now: datetime | None = None) -> int | None:
    """How long the slice has run, or None when the board has no start.

    A malformed `started_at` is None too: the board prints no elapsed line rather
    than refusing a report over a timestamp, because the work is what is being
    reported and the budget is advice.
    """
    if item.started_at is None:
        return None
    raw = item.started_at.strip()
    try:
        started = datetime.fromisoformat(raw)
    except ValueError:
        return None
    if started.tzinfo is None:
        started = started.replace(tzinfo=UTC)
    moment = now or board_now()
    return max(0, int((moment - started).total_seconds() // 60))


def report_budget(item: Item) -> tuple[str | None, list[str]]:
    """Compute the elapsed line and the over-budget warning, without printing.

    The gate's build and test time is outside the edit budget, so this is a
    warning, never a refusal. `cmd_report` writes the returned warning to the
    item as `elapsed`, because the reviewer reads the record, not the terminal
    line that produced it, and prints the lines only after the commit that the
    row and its message agreed on: a message the checker refuses must not have
    already announced the transition.
    """
    minutes = elapsed_minutes(item)
    if minutes is None:
        return None, []
    lines = [f"elapsed: {minutes} minutes since {item.started_at}"]
    if minutes <= SLICE_MINUTES:
        return None, lines
    warning = f"{minutes} minutes on a {SLICE_MINUTES}-minute slice"
    lines.append(
        f"warning: {item.id} ran {minutes} minutes, over the {SLICE_MINUTES}-"
        "minute edit budget; the gate's build and test time sits outside it"
    )
    return warning, lines


def sync_epics(items: dict[str, Item]) -> list[Path]:
    """Write each epic's derived state after a child transition.

    The epic's state is not a field a person edits: it is computed from the
    slices that name it as `parent`, and every successful mutating command ends
    by recording the computed value here. A live epic never carries an outcome;
    a closed one carries the outcome its slices earned, because no other
    command can record it - `close` refuses an already-closed item, and an epic
    becomes closed only by this derivation.

    The rewritten rows are returned, in board order, so a caller can see what
    this call changed. The staging decision is not this list alone: a row
    synced or started by an earlier command (`start`, `abandon`, `reopen`,
    `merge`) is already in the worktree and absent from HEAD, so
    `commit_transition` stages every board row whose working-tree content
    differs from HEAD.

    The write is deliberately outside any `cmd_*`: the field table's drift test
    reads the commands' own rewrites, and this is the board maintaining a
    derived value rather than a transition a caller asked for. The table
    documents the derivation in prose.
    """
    written: list[Path] = []
    for epic in items.values():
        if epic.kind != "epic":
            continue
        derived = derive_epic_state(epic, items)
        updates: dict[str, Any] = {}
        if epic.state != derived:
            updates["state"] = derived
        if derived == STATE_CLOSED:
            # The outcome is derived with the state, but only when the epic has
            # none. A recorded outcome is history: an epic closed by an older
            # board, or one whose withdrawn slice was already known, is left as
            # it was recorded rather than re-derived by an unrelated transition.
            # All slices landed -> done; any slice was withdrawn -> cancelled.
            if epic.outcome is None:
                updates["outcome"] = derive_epic_outcome(epic, items)
        else:
            # A slice reopened: the contract is live again, and neither the
            # outcome nor the reason that closed it is a fact about the current
            # state. Clearing only the outcome left `reason` on an in-progress
            # item, which `validate` refuses; both go together.
            if epic.outcome is not None:
                updates["outcome"] = REMOVE
            if epic.reason is not None:
                updates["reason"] = REMOVE
        if not updates:
            continue
        rewrite_front_matter(epic, updates)
        written.append(epic.path)
        if "state" in updates:
            epic.state = derived
        if "outcome" in updates:
            # REMOVE is the only non-str value the sync puts in this key.
            value = updates["outcome"]
            epic.outcome = value if isinstance(value, str) else None
        if "reason" in updates:
            epic.reason = None
    return written


def dirty_board_rows(root: Path) -> list[Path]:
    """Every board row whose working-tree content differs from HEAD.

    An epic's state is derived, and `main` syncs it after a mutating command
    that does not commit a row (`start`, `abandon`, `reopen`, `merge`). The
    synced row then sits in the worktree, absent from HEAD, while the hook
    validates the worktree. A transition that committed only the item row (or
    only the item and the epics) would record the epic's state beside a child
    the commit does not carry: `start C` leaves C in-progress and syncs E, and
    a later `report D` recorded E in-progress over a C that HEAD still had
    open. The board is one graph, so the transition carries every dirty board
    row, and the tree the hook validated is the tree that lands by
    construction.

    `git status --porcelain` reports both a tracked row whose worktree content
    differs from HEAD and a row HEAD has never seen, and it works on an unborn
    HEAD, where `git diff HEAD` does not. It prints paths relative to `root`,
    the form the caller stages, and a rename as `old -> new`. Both sides of a
    rename are carried: the source's deletion is half the change, and naming
    only the destination leaves the old row in HEAD beside the new one, so the
    commit holds two epics where the worktree holds one.

    A nonzero exit is not an empty board: the dirty set is unknown, so the
    transition refuses rather than committing a partial one. Only a successful
    query with no `.md` path means there is nothing to carry.
    """
    board = board_rel(root)
    status = run(
        ["git", "status", "--porcelain", "--untracked-files=all", "--", board],
        root,
        check=False,
    )
    if status.returncode != 0:
        msg = (
            f"git status --porcelain -- {board} exited {status.returncode} in "
            f"{root}; the dirty board is unknown, so a transition cannot "
            "commit the set the pre-commit hook validated\n"
            f"{status.stderr.strip()}"
        )
        raise CannotRunError(msg)
    rows: list[Path] = []
    seen: set[str] = set()
    for line in status.stdout.splitlines():
        if len(line) < STATUS_PREFIX + 1:
            continue
        path = line[STATUS_PREFIX:]
        # A rename prints `old -> new` on one line. The deletion at `old` is
        # part of the change and must be staged with the addition, or the
        # path-limited commit keeps the old row in HEAD beside the new one.
        candidates = path.split(" -> ", 1) if " -> " in path else [path]
        for candidate in candidates:
            if not candidate.endswith(".md") or candidate in seen:
                continue
            seen.add(candidate)
            rows.append(Path(candidate))
    return rows


# ------------------------------------------------------------------ commands


def _close_epic(
    item: Item, items: dict[str, Item], args: argparse.Namespace, previous: str
) -> int:
    """Close an epic whose slices are all terminal, naming them.

    An epic's state is derived, so after the last child's transition the board
    already shows it closed; this records the outcome that closes the contract
    and names the slices the outcome stands on. It refuses while any child is
    open or in review: a contract cannot close over work still in flight.
    """
    children = children_of(item.id, items)
    if not children:
        msg = "BOARD_EPIC_HAS_NO_CHILDREN"
        raise BoardError(
            msg,
            f"{item.id} is an epic with no children",
            "add the slices before closing the contract",
        )
    open_children = [child for child in children if child.state != STATE_CLOSED]
    if open_children:
        listing = "\n".join(f"  {child.id} {child.state}" for child in open_children)
        msg = "BOARD_EPIC_OPEN_CHILDREN"
        raise BoardError(
            msg,
            f"{item.id} still has {len(open_children)} open child slice(s):\n{listing}",
            "close or cancel every child before closing the epic; a cancelled "
            "child counts as terminal",
        )
    if args.outcome not in OUTCOMES:
        msg = "BOARD_BAD_OUTCOME"
        raise BoardError(
            msg,
            f"outcome {args.outcome!r} is not done, cancelled or superseded",
        )
    if item.state == STATE_CLOSED:
        earned = derive_epic_outcome(item, items)
        if item.outcome is not None and item.outcome != args.outcome:
            # A recorded outcome is history, and a close is not the command that
            # rewrites it - not even to the outcome the slices earned. The
            # record is cleared by reopening a slice, and the derivation then
            # writes the earned outcome on the next transition.
            raise BoardError(
                code="BOARD_ALREADY_CLOSED",
                message=(
                    f"{item.id} is already closed as {item.outcome}; a close "
                    "does not rewrite the recorded outcome"
                ),
                hint=(
                    f"its slices derive {earned}; reopen a slice to clear the "
                    "recorded outcome and let the derivation run again"
                ),
            )
        if args.outcome != earned:
            # The row may carry no outcome yet, which is the shape this item
            # exists to repair. The check names the earned value, not the
            # recorded one, and runs before the reason is written, so a refused
            # close changes nothing and the pre-commit hook never sees a row it
            # must reject.
            raise BoardError(
                code="BOARD_ALREADY_CLOSED",
                message=(
                    f"{item.id} would be closed as {args.outcome}, not as its slices"
                ),
                hint=(
                    f"its slices derive {earned}; a close cannot record an "
                    "outcome the slices did not earn"
                ),
            )
        if item.outcome == args.outcome and args.reason is None:
            # The row already records what this command would write, and a
            # close with no reason adds nothing: it names the slices and commits
            # nothing rather than writing a second row for the same fact.
            print(f"{item.id} is already closed as {item.outcome}")
            print(f"children: {' '.join(child.id for child in children)}")
            return 0
    updates: dict[str, Any] = {
        "state": STATE_CLOSED,
        "outcome": args.outcome,
        "started_at": REMOVE,
        "elapsed": REMOVE,
    }
    if args.reason:
        updates["reason"] = args.reason
    prospective = prospective_item(item, updates)
    message = transition_message(prospective, "close", previous, reason=args.reason)
    commit_transition(item, "close", updates, message, items)
    print(f"{item.id} -> closed as {args.outcome}")
    print(f"children: {' '.join(child.id for child in children)}")
    if args.reason:
        print(f"reason: {args.reason}")
    return 0


# ---------------------------------------------------------------- the index

# The schedule table is derived from the item files, never typed. `INDEX.md`
# says so in its own header, but nothing read it: two failures in one session
# came from the hand-kept copy - rows whose `Deps` column named the item's
# parent instead of its declared deps, and a re-slice that spliced the table by
# hand and dropped every row after R2.30c. The item files are the record; this
# is the only writer of the summary, and the board test runs `--check` on the
# tree it is given so drift reds a gate instead of waiting for a reader.
INDEX_HEADER = "| ID | Item | Size | Effort | Deps |"
INDEX_COLUMNS = 5


@dataclass
class IndexRow:
    """One item row of `INDEX.md`, and the line it was read from."""

    line: int
    ident: str
    title: str
    size: str
    effort: str
    deps: str


@dataclass
class IndexTable:
    """One `## M<n>` section's item table.

    `first` and `end` are zero-based indexes into `INDEX.md`'s lines: `first`
    is the line where the row block begins (or would begin when the table has
    no rows), `end` is one past its last line. `--write` replaces exactly that
    slice, so the heading, the header, the prose and every other table are
    never touched - and a row a hand-splice mangled is replaced without being
    parsed, which is the only way the repair can read a broken table.
    """

    milestone: str
    first: int
    end: int


def _index_cells(line: str) -> list[str]:
    return [cell.strip() for cell in line.strip().strip("|").split("|")]


def _index_section(milestone: str) -> str | None:
    """Resolve the `M<n>` section a front-matter milestone belongs to.

    The field's documented form is `M0`..`M8`, but seven records on this board
    carry `H8` - a typo filed before anything read the field - and the table
    has always grouped them under the M8 heading. The section is identified by
    the milestone's number, so those records stay placed; correcting their
    field changes nothing here. A milestone with no number names no section,
    and the caller refuses it rather than guessing.
    """
    match = re.search(r"(\d+)\s*$", milestone)
    if match is None:
        return None
    return f"M{int(str(match.group(1)))}"


def _index_order(item: Item) -> tuple[tuple[int, int | str], ...]:
    """Sort key for one section's rows: by id, numerically within a component.

    `H8.2` precedes `H8.10`, which plain string order gets wrong and the table
    has always shown. A number sorts before a letter at the same position, and
    the sort is stable, so ids that differ only by case keep the order they
    had; `--check` refuses a real duplicate outright.
    """
    return tuple(_index_component(part) for part in re.split(r"(\d+)", item.id))


def _index_component(part: str) -> tuple[int, int | str]:
    """Sort one id component: a number numerically, a word case-insensitively."""
    if part.isdigit():
        return (0, int(part))
    return (1, part.lower())


def _index_tables(lines: list[str]) -> list[IndexTable]:
    """Read the milestone item tables, or raise why they cannot be read.

    A section is a `## M<n>` heading. Its item table is the five-column header
    from the file, and its rows are the contiguous `|` lines after the
    separator. Anything else in the section - prose, a different table - is
    outside the row block and is never read or written.
    """
    headings = [
        (number, match.group(1))
        for number, line in enumerate(lines)
        if (match := re.match(r"^## (M\d+)\b", line))
    ]
    if not headings:
        msg = (
            "INDEX.md has no `## M<n>` milestone sections: the item tables "
            "cannot be read"
        )
        raise CannotRunError(msg)
    tables: list[IndexTable] = []
    seen: set[str] = set()
    for position, (start, milestone) in enumerate(headings):
        if milestone in seen:
            msg = f"INDEX.md has two `## {milestone}` sections"
            raise CannotRunError(msg)
        seen.add(milestone)
        stop = headings[position + 1][0] if position + 1 < len(headings) else len(lines)
        header = next(
            (
                number
                for number in range(start + 1, stop)
                if lines[number].strip() == INDEX_HEADER
            ),
            None,
        )
        if header is None:
            msg = (
                f"INDEX.md's `## {milestone}` section has no `{INDEX_HEADER}` "
                "item table"
            )
            raise CannotRunError(msg)
        separator = _index_cells(lines[header + 1]) if header + 1 < stop else []
        if len(separator) != INDEX_COLUMNS or set(separator) != {"---"}:
            msg = (
                f"INDEX.md line {header + 2}: the item table under "
                f"`## {milestone}` is not followed by a {INDEX_COLUMNS}-column "
                "separator"
            )
            raise CannotRunError(msg)
        number = header + 2
        while number < stop and lines[number].startswith("|"):
            number += 1
        tables.append(IndexTable(milestone, header + 2, number))
    return tables


def _index_rows(lines: list[str], table: IndexTable) -> list[IndexRow]:
    """Read the table's rows, or raise why a row cannot be read.

    This is the check's half only. A malformed row - a hand-splice that joined
    two rows, an id with no cells after it - is exit 2 here, because comparing
    a row whose cells cannot be found would be guessing; `--write` does not
    call this and replaces the block from the items instead.
    """
    rows: list[IndexRow] = []
    for number in range(table.first, table.end):
        cells = _index_cells(lines[number])
        if len(cells) != INDEX_COLUMNS:
            msg = (
                f"INDEX.md line {number + 1}: item row has {len(cells)} "
                f"columns, not {INDEX_COLUMNS}; run `index --write` to "
                "regenerate the table from the items"
            )
            raise CannotRunError(msg)
        rows.append(IndexRow(number + 1, *cells))
    return rows


def _index_placements(
    items: dict[str, Item], tables: list[IndexTable]
) -> dict[str, list[Item]]:
    """Every item grouped under its milestone's section, ordered by id.

    Every item must land somewhere: a front-matter milestone no section
    declares is an item table that cannot be derived, which is exit 2 rather
    than a missing row the reader would have to guess the section for.
    """
    sections = {table.milestone for table in tables}
    placements: dict[str, list[Item]] = {milestone: [] for milestone in sections}
    for item in sorted(items.values(), key=_index_order):
        section = _index_section(item.milestone)
        if section is None or section not in sections:
            msg = (
                f"{item.path.name} names milestone {item.milestone!r}, which no "
                "`## M<n>` section of INDEX.md declares"
            )
            raise CannotRunError(msg)
        placements[section].append(item)
    return placements


def _index_row(item: Item) -> str:
    """One row line, without its terminator."""
    deps = "-" if not item.deps else ", ".join(item.deps)
    cells = (item.id, item.title, item.size, item.effort, deps)
    if any("|" in cell for cell in cells):
        msg = (
            f"{item.path.name}: a table cell cannot hold `|` (its id, title, "
            "size, effort or a dep names one)"
        )
        raise CannotRunError(msg)
    return f"| {' | '.join(cells)} |"


def _check_index(
    items: dict[str, Item], tables: list[IndexTable], lines: list[str]
) -> int:
    """Compare every row with its item and refuse the first disagreement."""
    placed: dict[str, IndexRow] = {}
    for table in tables:
        for row in _index_rows(lines, table):
            item = items.get(row.ident)
            if item is None:
                msg = "BOARD_INDEX_ROW_UNKNOWN"
                raise BoardError(
                    msg,
                    f"INDEX.md:{row.line}: row {row.ident} has no item file",
                    "the table is derived: run `index --write` to drop the row",
                )
            first = placed.get(row.ident)
            if first is not None:
                msg = "BOARD_INDEX_ROW_DUPLICATE"
                raise BoardError(
                    msg,
                    f"INDEX.md:{row.line}: row {row.ident} is already at line "
                    f"{first.line}",
                    "one item, one row: run `index --write`",
                )
            placed[row.ident] = row
            section = _index_section(item.milestone)
            if section != table.milestone:
                msg = "BOARD_INDEX_ROW_MISPLACED"
                raise BoardError(
                    msg,
                    f"INDEX.md:{row.line}: row {row.ident} is under "
                    f"{table.milestone}, and {item.path.name} names milestone "
                    f"{item.milestone}",
                    "run `index --write`: an item belongs under its milestone's "
                    "heading",
                )
            deps = "-" if not item.deps else ", ".join(item.deps)
            for field_name, cell, value in (
                ("title", row.title, item.title),
                ("size", row.size, item.size),
                ("effort", row.effort, item.effort),
                ("deps", row.deps, deps),
            ):
                if cell != value:
                    msg = "BOARD_INDEX_ROW_STALE"
                    raise BoardError(
                        msg,
                        f"INDEX.md:{row.line}: row {row.ident} {field_name} is "
                        f"{cell!r} in the table and {value!r} in "
                        f"{item.path.name}",
                        "run `index --write`: the item file is the record",
                    )
    missing = [
        item
        for item in sorted(items.values(), key=_index_order)
        if item.id not in placed
    ]
    if missing:
        item = missing[0]
        section = _index_section(item.milestone) or item.milestone
        msg = "BOARD_INDEX_ROW_MISSING"
        raise BoardError(
            msg,
            f"INDEX.md: {item.id} has no row in the {section} table",
            "run `index --write` to derive the row from the item file",
        )
    rows = len(placed)
    print(f"ok: {rows} rows in {len(tables)} milestone tables match {len(items)} items")
    return 0


def cmd_index(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Check the schedule table against the items, or regenerate it.

    `--check` is the gate's assertion; `--write` is the repair. The item files
    are the record: every row of every `## M<n>` table is read and compared to
    the item's front matter, and `--write` replaces only the row block - the
    prose, the state table, the wave table and every other section stay byte
    for byte. It writes a temporary file beside `INDEX.md` and renames it, so a
    killed run cannot truncate the schedule.
    """
    index = Path(args.todo_dir) / "INDEX.md"
    if args.write:
        # The guard runs before the file is read, the same rule every mutating
        # command follows: the landing owns the board until it finishes.
        _refuse_mid_merge("index --write")
    if not index.is_file():
        msg = f"{index} does not exist"
        raise CannotRunError(msg)
    lines = index.read_text(encoding="utf-8").splitlines(keepends=True)
    tables = _index_tables(lines)
    placements = _index_placements(items, tables)
    if args.check:
        return _check_index(items, tables, lines)
    # Replace from the last table backwards, so the indexes of the earlier
    # tables stay valid while the later ones change length.
    for table in reversed(tables):
        terminator = "\r\n" if lines[table.first - 1].endswith("\r\n") else "\n"
        replacement = [
            _index_row(item) + terminator for item in placements[table.milestone]
        ]
        lines[table.first : table.end] = replacement
    temporary = index.with_name(f"{index.name}.tmp")
    try:
        temporary.write_text("".join(lines), encoding="utf-8", newline="")
        temporary.replace(index)
    except OSError:
        temporary.unlink(missing_ok=True)
        raise
    total = sum(len(rows) for rows in placements.values())
    print(f"ok: wrote {total} item rows in {len(tables)} milestone tables")
    return 0


def cmd_kinds(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Count the board by kind, and say how many files still omit the field.

    The migration of an existing board is a mass edit, and a silent mass edit is
    worse than no field at all: nobody can tell a considered `fix` from an
    `implement` somebody forgot to change. So the counts are a command rather
    than a paragraph in a report, and the second number is the one that matters -
    an item whose file does not name a kind is an item whose kind was defaulted.
    """
    counts = dict.fromkeys(KINDS, 0)
    defaulted: list[str] = []
    for item in items.values():
        counts[item.kind] = counts.get(item.kind, 0) + 1
        if not item.kind_explicit:
            defaulted.append(item.id)
    defaulted.sort()
    width = max(len(kind) for kind in KINDS)
    if args.json:
        print(
            json.dumps(
                {
                    "total": len(items),
                    "counts": counts,
                    "defaulted": len(defaulted),
                    "defaulted_ids": defaulted,
                },
                indent=2,
            )
        )
        return 0
    for kind in KINDS:
        print(f"{kind:<{width}}  {counts[kind]}")
    print(f"{'total':<{width}}  {len(items)}")
    if defaulted:
        # The ids, not only the count. A count says the migration is unfinished;
        # the ids say which files to open, and the commit that added this command
        # promised `kinds` would name them.
        print(
            f"\n{len(defaulted)} item file(s) do not name a kind; they read as "
            f"`{DEFAULT_KIND}`, which is the board's history rather than a decision:"
        )
        for item_id in defaulted:
            print(f"  {item_id}")
    else:
        print("\nevery item file names its kind")
    return 0


# The files whose prose may state a crate count. Each one names the census in a
# sentence a reader acts on, so a stale number there is a claim the tree does
# not back. The list is an allowlist, not a scan, and it is short and closed on
# purpose: a scan would need a rule for every legitimate historical number, and
# a rule with exceptions stops being a rule.
#
# **This check does not cover the tree.** It is an allowlist of the paths
# below, so every file outside it may state any number it likes and stay green.
# The design renders under `docs/design/**` do, in all four of their formats, as
# does the note beside them that quotes a sample of the `census` step's output;
# so does the session screen under `crates/automata-tui/**`, whose committed
# snapshots and the rendering code behind them carry that same sample; so do the
# item records, which quote the number their own run printed; and so do the test
# fixtures that plant a number on purpose, to prove a check reads it. Those are
# examples of what the list leaves out, not an inventory of it. A reader must
# not take a green `validate` as "no stale crate count anywhere": the tuple
# below is what the check reads, and nothing else is read at all.
#
# No count is written above on purpose: the number of render files is itself a
# number no command produces, and the first draft of this comment named one that
# a `grep -rl` over `docs/design` did not agree with. A note that exists to
# explain a stale number must not add one - and this file is on the allowlist,
# so a stale count written here is refused by the very check it describes.
CRATE_COUNT_FILES = (
    "README.md",
    "scripts/coord/dispatch.py",
    "scripts/check_commit_msg_test.py",
    "crates/automata-tui-demo/src/mock.rs",
    "crates/automata-tui-demo/tests/snapshots/session-200x60.txt",
)

# `N crates` or `N crate` in prose. The census is `scripts/scaffold.py --list`;
# its `--check` step, which the gate runs before this one, keeps that count
# equal to the directories under the member roots. The space is literal, as in
# the grep the item names: `exit 0  crates` is an exit code and a noun, not a
# count, and a pattern that let whitespace run between them would read it as 0.
CRATE_COUNT_PATTERN = re.compile(r"\b(\d+) crates?\b")


def census_crate_count(root: Path) -> int:
    """Count the crates `scripts/scaffold.py --list` prints.

    The census is the source, and the directories under the member roots are
    what its `--check` keeps equal to it; `--check` is the gate step before
    `board`, so a disagreement has already red the gate by the time this runs.
    The roots are read from `[workspace].members` rather than written here, for
    the reason `check_glob_census` gives: a hand-kept root list cannot see a
    root that was added beside it. A tree with no root manifest - a board
    fixture - has no census, and answers 0.
    """
    manifest = root / "Cargo.toml"
    try:
        workspace = tomllib.loads(manifest.read_text(encoding="utf-8"))
    except OSError, tomllib.TOMLDecodeError:
        return 0
    members = workspace.get("workspace", {}).get("members", [])
    roots: set[Path] = set()
    for member in members:
        if not isinstance(member, str):
            continue
        parent = Path(member).parent
        # A member named at the repository root has no directory of its own.
        if parent == Path():
            continue
        roots.add(parent)
    total = 0
    for member in sorted(roots):
        directory = root / member
        if not directory.is_dir():
            continue
        total += sum(
            1 for child in directory.iterdir() if (child / "Cargo.toml").is_file()
        )
    return total


def check_crate_counts(root: Path) -> list[str]:
    """Refuse a crate count in the tree's prose that the census does not have.

    H8.44b found four files stating a number no command produced, and nothing
    compared them with the census, so they went stale silently. This is that
    comparison: every `N crates` in the allowlist must be the census's number.
    A sentence that names no number cannot drift, which is why the files now
    prefer one; the check is what stops a number creeping back in.
    """
    census = census_crate_count(root)
    problems: list[str] = []
    for relative in CRATE_COUNT_FILES:
        path = root / relative
        if not path.is_file():
            continue
        lines = path.read_text(encoding="utf-8").splitlines()
        for number, line in enumerate(lines, 1):
            for match in CRATE_COUNT_PATTERN.finditer(line):
                stated = int(match.group(1))
                if stated != census:
                    problems.append(
                        f"{relative}:{number} states {stated} crates; "
                        f"the census has {census}"
                    )
    return problems


def cmd_validate(items: dict[str, Item], _args: argparse.Namespace) -> int:
    """Check the graph and the tree's prose; 0 clean, 1 a violation."""
    problems = check_graph(items)
    if not problems:
        problems = check_crate_counts(board_script_root())
    if problems:
        for problem in problems:
            print(f"FAIL {problem}", file=sys.stderr)
        return 1
    print(f"ok: {len(items)} items, graph valid")
    return 0


def cmd_status(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Print every item's state and readiness, as a table or as JSON."""
    if args.json:
        payload = []
        for item in sorted(items.values(), key=lambda i: i.id):
            ready, reason = readiness(item, items)
            payload.append(
                {
                    "id": item.id,
                    "title": item.title,
                    "state": item.state,
                    "size": item.size,
                    "effort": item.effort,
                    "kind": item.kind,
                    "deps": item.deps,
                    "parent": item.parent,
                    "ready": ready,
                    "blocked_reason": reason,
                    "verdict": item.verdict,
                    "outcome": item.outcome,
                    "reason": item.reason,
                    "commit": item.commit,
                    "worktree": item.worktree,
                    "started_at": item.started_at,
                    "elapsed": item.elapsed,
                    "merge_attempt": (
                        item.merge_attempt.field()
                        if item.merge_attempt is not None
                        else None
                    ),
                    "findings": item.findings,
                }
            )
        print(json.dumps(payload, indent=2))
        return 0
    print_board(items)
    return 0


def lane_payload(items: dict[str, Item], max_subagents: int) -> dict[str, Any]:
    """Return the board's lane read: the cap, the free count and the reason.

    The one read a client draws the lane count from. `running` and `weight`
    are the committed work, `ready` is the dependency-free work, and
    `held_by_cap` is how many of those wait for a lane. `lane_report` owns
    the cap arithmetic, so this function never computes a second one.

    It is not a verb of its own: `plan --lanes-read` serves it, because a new
    `cmd_*` would be a new dispatch verb and the orchestrator's census of those
    (`crates/automata-orchestrator/tests/policy/executor.rs`) is another item's to
    widen. A read-only question is a mode of the safe plan verb, not a second
    writer the graph step guard would have to classify.
    """
    running_items = [
        item
        for item in items.values()
        if item.state == STATE_IN_PROGRESS and item.kind not in KINDS_WITHOUT_A_LANE
    ]
    running = len(running_items)
    weight = sum(item.weight for item in running_items)
    ready = sum(
        1
        for item in items.values()
        if item.kind not in KINDS_WITHOUT_A_LANE and is_dispatchable(item, items)
    )
    report = lane_report(max_subagents, running)
    report["running"] = running
    report["ready"] = ready
    report["held_by_cap"] = max(0, ready - report["available"])
    report["weight"] = weight
    # The effort the running work is briefed at, and the item it belongs to.
    #
    # The client draws this beside the model and the agent, because "what is
    # working, and how hard is it being asked to think" is one question. It is
    # the board's own word - the item's `effort` field - and never a guess: no
    # running item, or two running items that disagree, answers `None` rather
    # than a value the reader would act on.
    efforts = {item.effort for item in running_items}
    report["effort"] = efforts.pop() if len(efforts) == 1 else None
    report["effort_item"] = running_items[0].id if running_items else None
    return report


def print_lane_read(report: dict[str, Any]) -> None:
    """Print one lane read for a person."""
    print(
        f"lanes: {report['running']}/{report['cap']}  "
        f"({report['available']} free, {report['ready']} ready, "
        f"{report['held_by_cap']} held by the cap, weight {report['weight']}; "
        f"cores {report['cores']}, load {report['load']:.2f}, "
        f"mem {report['memory_gib']} GiB total "
        f"({report['free_memory_gib']} GiB free))"
    )
    if report["reason"] is not None:
        print(f"reason: {report['reason']}")


def cmd_plan(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Print the next wave, what is held and what is blocked."""
    if args.lanes_read:
        # The read-only mode: no wave, no graph question, and no state. It is
        # here rather than as its own verb because the plan verb is already the
        # safe read the graph guard classifies.
        report = lane_payload(items, args.max_subagents)
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            print_lane_read(report)
        return 0
    problems = check_graph(items)
    if problems:
        for problem in problems:
            print(f"FAIL {problem}", file=sys.stderr)
        return 1
    # An item that takes no lane (an epic, an audit) is not committed work, so
    # it neither spends a lane nor lowers a later candidate's cap. This is the
    # same set `lane_payload` and `compute_plan` count, and a board read that
    # disagreed with the plan would be two answers to one question.
    running = sum(
        1
        for item in items.values()
        if item.state == STATE_IN_PROGRESS and item.kind not in KINDS_WITHOUT_A_LANE
    )
    lanes = available_lanes(args.lanes, args.max_subagents, running)
    chosen, held, blocked, answer = compute_plan(items, lanes, args.budget, read_impact)
    # A conflict is not a wave item and not a reopened one. It is work in flight
    # whose landing failed, so `plan` shows it beside the wave with the paths and
    # the regions the resolver will read; pretending it is open would offer work
    # that is already reviewed, and pretending it is absent would hide a landing
    # the coordinator has to dispatch.
    conflicts = sorted(
        (item for item in items.values() if item.merge_attempt is not None),
        key=lambda item: item.id,
    )
    if args.json:
        payload = {
            "lanes": lanes,
            "impact": {
                "checked": answer.checked,
                "complete": answer.complete,
                "reason": answer.reason,
            },
            "conflicts": [
                {
                    "id": item.id,
                    "state": item.state,
                    "title": item.title,
                    "commit": attempt.commit,
                    "conflicted_paths": list(attempt.conflicted_paths),
                    "regions": attempt.regions,
                }
                for item in conflicts
                if (attempt := item.merge_attempt) is not None
            ],
            "wave": [
                {
                    "id": item.id,
                    "title": item.title,
                    "size": item.size,
                    "weight": item.weight,
                    "effort": item.effort,
                    "kind": item.kind,
                    "deps": item.deps,
                    "parent": item.parent,
                    "scope": item.scope,
                    "exclusive": item.exclusive,
                    "skills": item.skills,
                    "evidence": item.evidence,
                    "worktree": f"{WORKSPACE_DIR}/worktrees/{item.id}",
                    "branch": f"{LANE_BRANCH_PREFIX}-{item.id}",
                }
                for item in chosen
            ],
            "held": [{"id": item_id, "reason": reason} for item_id, reason in held],
            "blocked": [
                {"id": item_id, "reason": reason} for item_id, reason in blocked
            ],
        }
        print(json.dumps(payload, indent=2))
        return 0
    cores, load, memory = machine_headroom()
    print(
        f"free lanes: {lanes}  (running {running}, cap {args.max_subagents}, "
        f"cores {cores}, load {load:.2f}, mem {memory} GiB total "
        f"({available_memory_gib()} GiB free))"
    )
    if answer.state == "complete":
        print("impact: complete")
    elif answer.state == "cut":
        print(f"impact: cut ({answer.reason}; overlapping pairs are serialized)")
    elif answer.state in ("absent", "empty"):
        print(
            f"impact: not indexed ({answer.reason}); the wave proceeds from "
            "scope (chosen and running), exclusive, lane and budget conflicts"
        )
    else:
        print(f"impact: not checked ({answer.reason}); the wave proceeds without it")
    print(f"wave: {len(chosen)} items, weight {sum(i.weight for i in chosen)}")
    for item in chosen:
        print(
            f"  {item.id:<8} {item.size:<3} {item.effort:<7} {item.kind:<9} {item.title}"
        )
    if held:
        print(f"held: {len(held)}")
        for item_id, reason in held:
            print(f"  {item_id:<8} {reason}")
    if blocked:
        print(f"blocked: {len(blocked)}")
        for item_id, reason in blocked:
            print(f"  {item_id:<8} {reason}")
    if conflicts:
        # Not "held" and not "blocked": the item is in review with a passing
        # verdict behind it, and the landing is what failed. Say the state and
        # the hand-off so nobody reopens it.
        print(f"conflicts: {len(conflicts)}")
        for item in conflicts:
            attempt = item.merge_attempt
            if attempt is None:  # `conflicts` is the items that have one
                continue
            print(
                f"  {item.id:<8} in-review: {len(attempt.conflicted_paths)} path(s), "
                f"{attempt.regions} region(s) from {attempt.commit[:8]}; "
                f"dispatch `brief.py {item.id} --role resolver`"
            )
    return 0


def brief_command(item: Item, role: str, commit: str | None = None) -> str:
    """Return the `brief.py` command that dispatches one item.

    One string, built in one place: `next` prints it and a reader runs it, so
    the role and the frozen sha are named by the board rather than retyped by
    hand. `--commit` is printed only for the role that reads it, because a
    resolver command with a stale sha would name a commit it is not resolving.
    """
    command = f"python3 scripts/coord/brief.py {item.id} --role {role}"
    if commit is not None:
        command = f"{command} --commit {commit}"
    return command


def cmd_next(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Print the wave and the brief command that dispatches each item.

    This is the coordinator's loop as one read. It composes `plan`'s wave
    computation and `brief.py`'s command string, and it starts nothing: no
    worktree, no branch, no state change, no board write, no commit. A command
    that both proposed and started work would be one a coordinator could not
    run to look.

    The wave is `compute_plan`'s, not a second selection: the lane cap, the
    declared scope, the exclusive keys (which carry the `manifests` claim) and
    the graph impact are the board's own conflict rules, and `next` must not
    grow another notion of "these two can run together". Two candidates that
    conflict are therefore never both in the printed wave.

    The reviewer line is the defect this command exists to prevent. A reviewer
    is dispatched only against a commit the board has frozen, which is an item
    the board shows `in-review`; the line carries that sha. An item that is
    `in-progress` gets the implementer line and never the reviewer line, even
    when a review is already running against a commit the board has not been
    told is frozen. Dispatching a reviewer before the report is what let the
    board say `in-progress` while a review ran against an unfrozen commit.
    """
    problems = check_graph(items)
    if problems:
        for problem in problems:
            print(f"FAIL {problem}", file=sys.stderr)
        return 1
    running = sum(
        1
        for item in items.values()
        if item.state == STATE_IN_PROGRESS and item.kind != "epic"
    )
    lanes = available_lanes(args.lanes, args.max_subagents, running)
    chosen, held, blocked, _answer = compute_plan(
        items, lanes, args.budget, read_impact
    )
    running_items = sorted(
        (
            item
            for item in items.values()
            if item.state == STATE_IN_PROGRESS and item.kind != "epic"
        ),
        key=lambda item: item.id,
    )
    review_items = sorted(
        (item for item in items.values() if item.state == STATE_IN_REVIEW),
        key=lambda item: item.id,
    )
    print(f"free lanes: {lanes}  (running {running}, cap {args.max_subagents})")
    print(f"wave: {len(chosen)} items, weight {sum(item.weight for item in chosen)}")
    for item in chosen:
        # An open item is work to be implemented, whatever its kind: a resolver
        # brief exists only after a landing conflict has been recorded, and an
        # audit never reaches a wave because it takes no lane.
        print(f"  {item.id:<8} {brief_command(item, 'implementer')}")
    print(f"running: {len(running_items)}")
    for item in running_items:
        # Never a reviewer line here. The board shows the item `in-progress`,
        # which is exactly "not frozen"; a review may be running, but it is
        # running against a commit the board has not recorded.
        print(f"  {item.id:<8} {brief_command(item, 'implementer')}")
    print(f"review: {len(review_items)}")
    for item in review_items:
        if item.merge_attempt is not None:
            # The work is reviewed and the landing failed: a resolver is the
            # hand-off, and a second reviewer brief would be a review of a
            # commit nobody asked to review again.
            print(f"  {item.id:<8} {brief_command(item, 'resolver')}")
            continue
        # `check_graph` refuses an in-review item without a frozen commit, so
        # the reviewer line always names one; the field is read here, not
        # re-checked.
        print(f"  {item.id:<8} {brief_command(item, 'reviewer', item.commit)}")
    if held:
        print(f"held: {len(held)}")
        for item_id, reason in held:
            print(f"  {item_id:<8} {reason}")
    if blocked:
        print(f"blocked: {len(blocked)}")
        for item_id, reason in blocked:
            print(f"  {item_id:<8} {reason}")
    return 0


def cmd_start(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Start a lane: create its worktree, or adopt the one a block left behind."""
    _refuse_mid_merge("start")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    if item.kind == "epic":
        msg = "BOARD_EPIC_TAKES_NO_LANE"
        raise BoardError(
            msg,
            f"{item.id} is an epic: a contract, not a slice, so it takes no lane",
            "dispatch its children; `plan` lists them as the wave, and `start` "
            "one of them instead",
        )
    if item.state != STATE_OPEN:
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}, not open",
            "only an open item can start",
        )
    ready, reason = readiness(item, items)
    if not ready:
        # A blocked item has no route back: `start` refuses it and `report`
        # needs it to be in-progress, so a coordinator that has *resolved* the
        # obstacle cannot say so. K3.12 sat that way after its scope was
        # widened - the reason it named was no longer true and nothing could
        # clear it. `--unblock` takes the coordinator's word and records it in
        # the transition, so the claim is in the commit rather than in a field
        # somebody edited by hand.
        if not (args.unblock and item.blocked_by is not None):
            msg = "BOARD_NOT_READY"
            raise BoardError(
                msg,
                f"{item.id} cannot start: {reason}",
                "`plan` lists what is dispatchable now",
            )
        ready = True
    # The kind decides who may take the lane. `start` creates an implementer's
    # worktree, and an `audit` writes nothing: its product is a verdict about
    # work that already landed, so a lane for it could only produce changes the
    # item has no scope for. An audit is dispatched as a reviewer against the
    # frozen commit, not as an implementer in a worktree.
    if item.kind in KINDS_WITHOUT_A_LANE:
        msg = "BOARD_KIND_TAKES_NO_LANE"
        raise BoardError(
            msg,
            f"{item.id} is {article(item.kind)} {item.kind} item, and "
            f"{article(item.kind)} {item.kind} writes nothing",
            f"dispatch a reviewer against the landed commit instead; "
            f"`report {item.id} --commit <sha>` records it in review without a "
            f"lane, and `brief.py {item.id} --role reviewer --commit <sha>` "
            "writes that brief",
        )
    # A scope that creates a module without naming the crate root is a record
    # defect the lane discovers after it has written and tested the module. It
    # is a warning rather than a refusal because `validate` refusing it would
    # red every queued item that creates a module before its lane exists; here
    # the scope can still be widened, and the lane starts either way.
    for warning in module_scope_warnings(item):
        print(f"warning: {warning}")
    root = repo_root()
    require_git(root)
    worktree = lane_worktree(root, item)
    branch = item.branch or f"{LANE_BRANCH_PREFIX}-{item.id}"
    adopted = False
    if worktree.exists():
        # An open item whose lane is still on disk is the shape `report
        # --blocked` leaves: the row goes back to open, the worktree and branch
        # stay. Refusing here left a lane that was actively working with no
        # route back to the board - `report` refuses from open - so the only
        # ways out were deleting its uncommitted work or faking a transition.
        # Adoption is the third way: the row moves, the disk does not.
        actual = registered_worktree_branch(root, worktree)
        if actual is None:
            msg = "BOARD_WORKTREE_NOT_A_WORKTREE"
            raise BoardError(
                msg,
                f"{worktree} exists but is not a worktree of {root}",
                "move it aside or remove it; `start` adopts only a directory "
                "git already knows as a worktree",
            )
        if actual != branch:
            msg = "BOARD_WORKTREE_OTHER_BRANCH"
            raise BoardError(
                msg,
                f"{worktree} is on {actual or 'a detached HEAD'}, not {branch}",
                "adopting it would put the lane on another branch's commits; "
                "check it out on the item's branch, or remove it",
            )
        # A lane cut from the integration branch can be hundreds of commits
        # behind it and still be this item's work: H8.137's lane was 529 behind
        # automata/dev. `merge-base --is-ancestor automata/dev <branch>` would call that
        # "not descended" and refuse the very lane this command exists to
        # rescue, so the test is that the two branches share history at all.
        base = run(["git", "merge-base", INTEGRATION_BRANCH, branch], root, check=False)
        if base.returncode != 0:
            msg = "BOARD_WORKTREE_NOT_ON_INTEGRATION"
            raise BoardError(
                msg,
                f"{worktree} is on {branch}, which does not descend from "
                f"{INTEGRATION_BRANCH}",
                "retire the worktree and start the item from the integration "
                "branch; adopting it would put the lane on an unrelated history",
            )
        adopted = True
    else:
        worktree.parent.mkdir(parents=True, exist_ok=True)
        # A lane whose worktree was removed but whose branch survives keeps its
        # commits, so start re-attaches rather than creating a second branch of
        # the same name. `-b` fails on an existing branch and the work is then
        # stranded on a ref no worktree holds.
        exists = run(
            ["git", "rev-parse", "--verify", "--quiet", branch], root, check=False
        )
        if exists.returncode == 0:
            run(["git", "worktree", "add", str(worktree), branch], root)
        else:
            run(
                [
                    "git",
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    str(worktree),
                    INTEGRATION_BRANCH,
                ],
                root,
            )
    if adopted:
        # Adoption is the same lane continuing, so its start time, elapsed
        # warning, findings and external resources still describe the work on
        # disk; only the block is lifted. Nothing here writes to the worktree:
        # the uncommitted files are what the route exists to keep.
        rewrite_front_matter(
            item,
            {
                "state": STATE_IN_PROGRESS,
                "worktree": str(worktree.relative_to(root)),
                "branch": branch,
                "blocked_by": REMOVE,
            },
        )
        item.state = STATE_IN_PROGRESS
        item.worktree = str(worktree.relative_to(root))
        item.branch = branch
        item.blocked_by = None
        print(f"adopted {item.id} in {worktree} on {branch}; its files are untouched")
    else:
        started = utc_stamp()
        rewrite_front_matter(
            item,
            {
                "state": STATE_IN_PROGRESS,
                "worktree": str(worktree.relative_to(root)),
                "branch": branch,
                "started_at": started,
                "elapsed": REMOVE,
                "commit": REMOVE,
                "verdict": REMOVE,
                # The block was the reason this item could not be dispatched,
                # and `start` is only reachable once that is settled - by a
                # dependency closing, or by `--unblock` taking the coordinator's
                # word. Leaving it wrote an in-progress item that the board
                # still called blocked: V0.1e carried a block naming a missing
                # key and a missing dependency long after both were resolved.
                "blocked_by": REMOVE,
                # A new lane starts with no external resources; the list is
                # about the lane that ended, and every teardown deletes what it
                # names.
                "resources": REMOVE,
                # `findings` is kept, and the rule is one line: a fresh item has
                # none, so nothing is written and nothing is lost. `start` is
                # also how a lane that failed review is re-dispatched - the item
                # goes back to `open` through `report --blocked`, or its block is
                # resolved - and clearing the field there deleted the review the
                # new lane is answering. H8.127's second reviewer read the brief
                # instead of the board because of it, and the brief is not the
                # record. `verdict` is still cleared: the old verdict is not a
                # fact about the new commit, which is why `report` clears it too.
            },
        )
        item.state = STATE_IN_PROGRESS
        item.worktree = str(worktree.relative_to(root))
        item.branch = branch
        item.started_at = started
        print(f"started {item.id} in {worktree} on {branch}")
    print(f"kind: {item.kind}")
    print()
    print("delegate this lane (the coordinator runs the subagent tool; this")
    print("script cannot, and a lane nobody delegates is a worktree nobody works):")
    print()
    chain = dispatch_chain(item.effort)
    print(f"  agent    {DELEGATED_AGENT[item.kind]}")
    print(f"  model    {chain[0]}")
    print(f"  variant  {item.effort}    (the item's effort, a field on the model)")
    if len(chain) > 1:
        print(f"  fallback {' -> '.join(chain[1:])}")
    print(
        f"  brief    python3 scripts/coord/brief.py {item.id} "
        f"--role {ROLE_FOR_KIND[item.kind]}"
    )
    return 0


def cmd_abandon(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Return a lane nobody is working on to `open`, and remove its worktree.

    The board has no handle on an agent, so it cannot know a lane was abandoned;
    it can only know the lane left no mark. `doctor` names such a lane, and this
    is the command it names.

    It refuses to discard work. A lane with a commit ahead of `automata/dev` or with
    uncommitted changes is not abandoned - it is someone's work that has not
    reported - so this refuses and says so. `--force` is deliberately absent:
    losing an unreported commit is worse than a stale row, and a person who
    really wants the lane gone can remove the worktree by hand.

    The finding stays. "The lane left no mark" is a claim about the lane's git
    state - its worktree, its branch, its unreported commits - and not about the
    item's record of why it needs work. A finding is a fact about the item, and
    the next `start` is the reader that needs it: `merge -> reopen (finding) ->
    abandon` is reachable, and `reopen` is exactly the command that exists to
    record a finding against work that landed. Clearing it there left an `open`
    row that could not say why, which is the loss H8.140's reviewer proved. The
    line `close` draws is the same one: it removes findings only for `done`, so
    a cancelled item keeps the finding that stopped it. Withdrawing the work is
    not answering the review.
    """
    _refuse_mid_merge("abandon")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    if item.state != STATE_IN_PROGRESS:
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}; only an in-progress item can be abandoned",
        )
    root = repo_root()
    require_git(root)

    ahead, uncommitted, since = lane_activity(item, root)
    if ahead > 0 or uncommitted > 0:
        msg = "BOARD_LANE_HAS_WORK"
        raise BoardError(
            msg,
            f"{item.id} has {ahead} commit(s) ahead of {INTEGRATION_BRANCH} and "
            f"{uncommitted} uncommitted file(s); that is work, not an abandoned lane",
            "report it, or remove the worktree by hand if it is genuinely dead",
        )

    worktree = lane_worktree(root, item) if item.worktree is not None else None
    branch = item.branch
    if worktree is not None and worktree.is_dir():
        run(["git", "worktree", "remove", str(worktree)], root)
    if branch is not None:
        # `-D`, not `-d`: the branch has no commits of its own, so git's
        # "not fully merged" guard would refuse a branch that is exactly at
        # `automata/dev`. The work check above is what protects real work.
        proc = run(["git", "branch", "-D", branch], root, check=False)
        if proc.returncode != 0:
            present = run(
                ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
                root,
                check=False,
            )
            if present.returncode == 0:
                # The withdrawal is the command's result and still happens; a
                # branch that survives it is named rather than swallowed, so
                # the next `start` or a person cleaning up knows it is there.
                print(
                    f"note: branch {branch} was not deleted: "
                    f"{proc.stderr.strip()}; remove it by hand"
                )

    rewrite_front_matter(
        item,
        {
            "state": STATE_OPEN,
            "worktree": REMOVE,
            "branch": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
            "commit": REMOVE,
            "verdict": REMOVE,
            "resources": REMOVE,
        },
    )
    item.state = STATE_OPEN
    item.worktree = None
    item.branch = None
    item.started_at = None
    item.elapsed = None
    idle = "unknown" if since is None else f"{int(since // 60)} min"
    print(f"abandoned {item.id}: back to open, idle {idle}, no work discarded")
    return 0


def cmd_report(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Report a lane's outcome and commit the board row it produces."""
    _refuse_mid_merge("report")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    # The state the transition starts from: the generated message names the
    # edge, and the item object is rewritten as the command proceeds.
    previous = item.state
    if item.kind == "epic":
        msg = "BOARD_EPIC_HAS_NO_REPORT"
        raise BoardError(
            msg,
            f"{item.id} is an epic; its state is derived from its children",
            "report a child slice, and close the epic when they are all terminal",
        )
    takes_a_lane = item.kind not in KINDS_WITHOUT_A_LANE
    # The supersedes line belongs to a report that names a commit. Printing it
    # in the state branch announced a new commit before the command had even
    # looked at `--blocked`, so `report --blocked` on an in-review audit said a
    # commit superseded the reviewed one and then moved the item to open with
    # nothing reported at all.
    supersedes = ""
    if item.state == STATE_IN_REVIEW and takes_a_lane:
        # A second round on a lane already in review. The reviewer has the
        # earlier commit, and the new one supersedes it: the item goes back to
        # in-progress, the stale verdict is cleared, and the next review reads
        # the commit that is actually there. Refusing here left a lane unable to
        # report its own fix round, which is how an item sits in review on a
        # commit nobody reviewed. The write happens once, below, after the
        # generated message has passed the checker; a refused message must not
        # leave the item already moved back to in-progress.
        supersedes = (
            f"{item.id} -> in-progress: a new commit supersedes the one in review"
        )
    elif item.state == STATE_IN_REVIEW:
        # An audit already in review reports again in place: the new commit
        # supersedes the old one and the stale verdict is cleared, but there is
        # no lane to send it back to, so it stays in review. This is the only
        # route a second audit round has, and dropping to `in-progress` here
        # would strand the item exactly as the missing `open` case did.
        supersedes = (
            f"{item.id} -> in-review: a new commit supersedes the one in review"
        )
    elif item.state == STATE_IN_PROGRESS and takes_a_lane:
        pass
    elif item.state == STATE_OPEN and not takes_a_lane:
        # An item that takes a lane reports from in-progress, because the lane
        # holds the commit. A kind that takes no lane has no in-progress to
        # report from - `start` refuses it one - so `open` is where its report
        # begins. Without this, every route to a verdict runs through a lane, and
        # the kind whose product is a verdict can never produce one.
        pass
    else:
        hint = (
            f"start {item.id} first, or `report {item.id} --blocked <reason>`"
            if takes_a_lane
            else f"{item.id} is {article(item.kind)} {item.kind} item: it reports "
            f"from `open`, not from `{item.state}`"
        )
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}; only an in-progress or in-review item "
            "takes a report, and an open one takes it only when its kind takes "
            "no lane",
            hint,
        )
    if args.blocked is not None:
        if args.commit:
            msg = "BOARD_AMBIGUOUS_REPORT"
            raise BoardError(
                msg,
                "a report is either a commit or a block, never both",
            )
        blocked_updates: dict[str, Any] = {
            "state": STATE_OPEN,
            "blocked_by": args.blocked,
            "worktree": REMOVE,
            # A block takes the item out of `in-review`, and an audit can be
            # blocked after a passing review. A verdict on an open item is
            # invalid (`validate` refuses it), so leaving it here would let a
            # legal command build an invalid board.
            "verdict": REMOVE,
            # Likewise the recorded conflict: an item that went back to open
            # has no frozen commit whose landing is in flight, and the
            # conflict will be recorded again if the landing is retried.
            "merge_attempt": REMOVE,
        }
        warning, budget_lines = report_budget(item)
        if warning is not None:
            blocked_updates["elapsed"] = warning
        prospective = prospective_item(item, blocked_updates)
        message = transition_message(
            prospective, "blocked", previous, blocked=args.blocked
        )
        commit_transition(item, "report", blocked_updates, message, items)
        cleanup_resources(item, items)
        for line in budget_lines:
            print(line)
        print(f"{item.id} -> open, blocked: {args.blocked}")
        return 0
    if not args.commit:
        msg = "BOARD_REPORT_NO_COMMIT"
        raise BoardError(
            msg,
            "a report needs --commit <sha> or --blocked <reason>",
            "a report without a frozen commit is not a report",
        )
    # A lane item was readiness-checked by `start`, which refuses to create the
    # worktree otherwise. An audit skips `start`, so this is the only place its
    # dependencies are consulted - and they matter for the same reason: an audit
    # verifies work that already landed, and a dependency that has not landed has
    # nothing to verify yet. `--blocked` is handled above and stays available,
    # because recording that an item is stuck is how it becomes unblocked.
    if not takes_a_lane and item.state == STATE_OPEN:
        ready, reason = readiness(item, items)
        if not ready and item.blocked_by is not None and reason == item.blocked_by:
            # The report that names a commit is the report that lifts the block
            # (`blocked_by: REMOVE` below), so the block itself cannot refuse
            # it. Before this, `fields.md`'s "a report that names a commit
            # removes it" was false for the one kind that reports from `open`:
            # the only routes back were an undocumented `--blocked ""` or a hand
            # edit. Ask readiness again with the field lifted: an open
            # dependency still refuses, because a report cannot repair the
            # graph.
            ready, reason = readiness(replace(item, blocked_by=None), items)
        if not ready:
            msg = "BOARD_NOT_READY"
            raise BoardError(
                msg,
                f"{item.id} cannot be reported: {reason}",
                "an audit verifies landed work, so its dependencies must be done "
                "first; `plan` lists what is dispatchable now",
            )

    # A reported commit must be reachable from the item's own lane branch. A
    # sha from another branch, or one that does not exist, would freeze the
    # reviewer on work that is not the item's, and the merge would then land
    # something nobody reviewed.
    #
    # A kind that takes no lane has no lane branch to check against, and does not
    # want one: an audit verifies work that already landed, so the commit it
    # names must be an ancestor of automata/dev. That is a stricter test than the lane
    # one, not a looser one - it refuses a lane commit that has not merged yet,
    # which is exactly the work an audit has nothing to say about.
    root = repo_root()
    require_git(root)
    branch = item.branch or f"{LANE_BRANCH_PREFIX}-{item.id}"
    resolved = run(
        ["git", "rev-parse", "--verify", "--quiet", f"{args.commit}^{{commit}}"],
        root,
        check=False,
    )
    if resolved.returncode != 0:
        msg = "BOARD_UNKNOWN_COMMIT"
        raise BoardError(
            msg,
            f"{args.commit} is not a commit in this repository",
        )
    sha = resolved.stdout.strip()
    if takes_a_lane:
        reachable = run(
            ["git", "merge-base", "--is-ancestor", sha, branch], root, check=False
        )
        if reachable.returncode != 0:
            msg = "BOARD_COMMIT_NOT_ON_LANE"
            raise BoardError(
                msg,
                f"{sha[:8]} is not on {branch}",
                "the report must name a commit on the item's lane branch, "
                "not one from another branch or the main checkout",
            )
    else:
        landed = run(
            ["git", "merge-base", "--is-ancestor", sha, INTEGRATION_BRANCH],
            root,
            check=False,
        )
        if landed.returncode != 0:
            msg = "BOARD_AUDIT_COMMIT_NOT_LANDED"
            raise BoardError(
                msg,
                f"{sha[:8]} is not on {INTEGRATION_BRANCH}",
                f"{article(item.kind)} {item.kind} verifies work that already "
                f"landed, so the commit it names must be an ancestor of "
                f"{INTEGRATION_BRANCH}; work still in a lane has nothing to "
                f"audit yet",
            )
    resources = list(dict.fromkeys(item.resources))
    if args.resource:
        resources = list(dict.fromkeys(str(path) for path in args.resource))
        problems = resource_problems(item, resources, items)
        if problems:
            msg = "BOARD_BAD_RESOURCE"
            raise BoardError(
                msg,
                "; ".join(problems),
                "a tracked resource must be an absolute path under "
                "/tmp/opencode or /var/tmp, in a directory named for this item, "
                "and not a symlink; name the path the lane used, or leave it "
                "untracked and remove it yourself",
            )
    report_updates = {
        "state": STATE_IN_REVIEW,
        "commit": sha,
        "verdict": REMOVE,
        "blocked_by": REMOVE,
        # A report replaces the lane's resource list; an empty one removes the
        # field so a stale path cannot sit on the next report. Every teardown
        # command deletes what the list names before the lane disappears.
        "resources": resources or REMOVE,
        # The conflict a previous landing recorded is cleared here by default,
        # as it was before this check existed.
        "merge_attempt": REMOVE,
    }
    # A resolution report keeps the conflict it is resolving. `merge_attempt`
    # says "this landing failed on these paths"; a commit built on the failed
    # landing still answers that, and `review --commit` needs the record to
    # accept the resolution. Clearing it unconditionally made the board's own
    # printed recovery - `report`, `review --commit`, `merge` - refuse at the
    # second step, so `_resolution_problem` and `_generated_drift` never ran on
    # a resolution that came through `report` (S5.4b, H8.124). A report that
    # does not contain the conflicted commit is unrelated to it and clears the
    # field, which is the default above.
    if item.merge_attempt is not None:
        contains = run(
            ["git", "merge-base", "--is-ancestor", item.merge_attempt.commit, sha],
            root,
            check=False,
        )
        if contains.returncode == 0:
            report_updates.pop("merge_attempt")
    warning, budget_lines = report_budget(item)
    if warning is not None:
        report_updates["elapsed"] = warning
    prospective = prospective_item(item, report_updates)
    message = transition_message(
        prospective, "report", previous, commit=sha, evidence=args.evidence
    )
    commit_transition(item, "report", report_updates, message, items)
    if supersedes:
        print(supersedes)
    print(f"{item.id} -> in-review at {sha}")
    if args.evidence:
        print(f"evidence: {args.evidence}")
    for line in budget_lines:
        print(line)
    return 0


def cmd_review(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Record a reviewer's verdict, which is what `merge` requires."""
    _refuse_mid_merge("review")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    previous = item.state
    if item.kind == "epic":
        msg = "BOARD_EPIC_HAS_NO_REVIEW"
        raise BoardError(
            msg,
            f"{item.id} is an epic; its children carry the verdicts",
            "review the child slices, then close the epic when they are terminal",
        )
    if item.state != STATE_IN_REVIEW:
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}; only an in-review item takes a verdict",
        )
    if item.verdict is not None:
        msg = "BOARD_ALREADY_REVIEWED"
        raise BoardError(
            msg,
            f"{item.id} already has verdict {item.verdict}",
            "a second verdict needs a new commit and a new report",
        )
    # A verdict has an author. Without this the coordinator can mark its own
    # work passed, which is what happened 48 times before the field existed -
    # every item closed by a `review --verdict pass` the coordinator typed.
    if not args.reviewer:
        raise BoardError(
            code="BOARD_REVIEWER_REQUIRED",
            message=f"{item.id} cannot take a verdict without --reviewer",
            hint="dispatch a reviewer subagent against the frozen commit and record "
            "its session id; a verdict the coordinator issues to itself is not "
            "a review",
        )
    # A resolution is a new commit, reviewed like any other. `--commit` is how it
    # becomes the frozen commit: the report already froze the commit that
    # conflicted, and the resolution is not on the lane. Requiring the recorded
    # conflict keeps the flag from becoming a second, unreviewed report path.
    reviewed_resolution: str | None = None
    if args.commit:
        if item.merge_attempt is None:
            msg = "BOARD_NO_MERGE_ATTEMPT"
            raise BoardError(
                msg,
                f"{args.commit} names a resolution, and {item.id} records no "
                "landing conflict",
                "review the commit that `report` froze, or re-report the new one",
            )
        root = repo_root()
        require_git(root)
        resolved = run(
            ["git", "rev-parse", "--verify", "--quiet", f"{args.commit}^{{commit}}"],
            root,
            check=False,
        )
        if resolved.returncode != 0:
            msg = "BOARD_UNKNOWN_COMMIT"
            raise BoardError(
                msg,
                f"{args.commit} is not a commit in this repository",
            )
        reviewed_resolution = resolved.stdout.strip()
        if reviewed_resolution == item.merge_attempt.commit:
            raise BoardError(
                code="BOARD_CONFLICT_UNRESOLVED",
                message=f"{reviewed_resolution[:8]} is the commit whose landing "
                f"conflicted, not a resolution of it",
                hint=f"dispatch `python3 scripts/coord/brief.py {item.id} --role "
                "resolver`, then pass the resolution commit with --commit",
            )
        contains = run(
            [
                "git",
                "merge-base",
                "--is-ancestor",
                item.merge_attempt.commit,
                reviewed_resolution,
            ],
            root,
            check=False,
        )
        if contains.returncode != 0:
            msg = "BOARD_RESOLUTION_INCOMPLETE"
            raise BoardError(
                msg,
                f"{reviewed_resolution[:8]} does not contain "
                f"{item.merge_attempt.commit[:8]}, the commit whose landing "
                "conflicted",
                "a resolution is built on the reviewed work, not beside it",
            )
        landed = run(
            [
                "git",
                "merge-base",
                "--is-ancestor",
                reviewed_resolution,
                INTEGRATION_BRANCH,
            ],
            root,
            check=False,
        )
        if landed.returncode == 0:
            msg = "BOARD_ALREADY_MERGED"
            raise BoardError(
                msg,
                f"the resolution {reviewed_resolution[:8]} is already on "
                f"{INTEGRATION_BRANCH}, so there is nothing left to land",
                "the board is behind the tree; record the landing with `reconcile`",
            )
    # A pass with no commit on a conflicted item would review the very commit
    # that failed to land, and leave a verdict `review --commit` then refuses as
    # already reviewed. The route is the resolution: the check names it instead
    # of letting the coordinator paint itself into that corner.
    if args.verdict == "pass" and item.merge_attempt is not None and not args.commit:
        raise BoardError(
            code="BOARD_CONFLICT_UNRESOLVED",
            message=f"{item.id} records a landing conflict against "
            f"{item.merge_attempt.commit[:8]}; a pass on that commit cannot land it",
            hint=f"dispatch `python3 scripts/coord/brief.py {item.id} --role "
            "resolver`, then pass the resolution commit with --commit",
        )
    if args.verdict == "pass":
        pass_updates: dict[str, Any] = {
            "verdict": "pass",
            "reviewer": args.reviewer,
            "findings": REMOVE,
        }
        if reviewed_resolution is not None:
            pass_updates["commit"] = reviewed_resolution
        prospective = prospective_item(item, pass_updates)
        message = transition_message(
            prospective,
            "pass",
            previous,
            commit=prospective.commit,
            reviewer=args.reviewer,
        )
        commit_transition(item, "review", pass_updates, message, items)
        # A pass on a kind that lands no code has nothing to merge, so the next
        # step is `close --outcome done`, not `merge`. Saying so here is the
        # difference between a route and a verdict nobody can act on.
        if item.kind in KINDS_WITHOUT_A_LANE:
            print(
                f"{item.id} -> in-review, verdict pass; close it with "
                f"`close {item.id} --outcome done`"
            )
            return 0
        print(f"{item.id} -> in-review, verdict pass; ready to merge")
        return 0
    if not args.findings:
        raise BoardError(
            code="BOARD_FINDING_REQUIRED",
            message="a fail verdict needs --findings",
            hint="a blocking finding without a reason cannot be acted on",
        )
    findings = [*item.findings, args.findings]
    if item.kind in KINDS_WITHOUT_A_LANE:
        # A failing audit has no lane to send the work back to, so it returns to
        # `open` - the state its report begins from - and keeps the commit and
        # the finding, which is what the next round reads. The defect the audit
        # found is a finding against the item that landed the work, not against
        # the audit; this record is where the coordinator reads it.
        fail_updates: dict[str, Any] = {
            "state": STATE_OPEN,
            "verdict": REMOVE,
            "reviewer": args.reviewer,
            "findings": findings,
        }
        prospective = prospective_item(item, fail_updates)
        message = transition_message(
            prospective,
            "fail",
            previous,
            commit=prospective.commit,
            reviewer=args.reviewer,
            finding=args.findings,
        )
        commit_transition(item, "review", fail_updates, message, items)
        print(f"{item.id} -> open with a blocking finding: {args.findings}")
        return 0
    fail_updates = {
        "state": STATE_IN_PROGRESS,
        "verdict": REMOVE,
        "reviewer": args.reviewer,
        "findings": findings,
        "merge_attempt": REMOVE,
    }
    prospective = prospective_item(item, fail_updates)
    message = transition_message(
        prospective,
        "fail",
        previous,
        commit=prospective.commit,
        reviewer=args.reviewer,
        finding=args.findings,
    )
    commit_transition(item, "review", fail_updates, message, items)
    print(f"{item.id} -> in-progress with a blocking finding: {args.findings}")
    return 0


def _unmerged_paths(coord: Path) -> list[str]:
    """List the paths git left unmerged in the coordinator worktree."""
    out = run(
        ["git", "diff", "--name-only", "--diff-filter=U", "-z"],
        coord,
        check=False,
    ).stdout
    return [path for path in out.split("\0") if path]


def _conflict_regions(coord: Path, paths: list[str]) -> int:
    """Count the conflict hunks across the unmerged paths.

    A conflict marker begins a hunk, so the count is the number of
    `<<<<<<< ` lines at the start of a line. A binary path carries no marker,
    and an empty file after a modify/delete carries none either; both still
    count as one region each, because the resolver has one decision to make
    there and a zero would understate the brief.
    """
    total = 0
    for path in paths:
        try:
            text = (coord / path).read_text(encoding="utf-8", errors="replace")
        except OSError:
            text = ""
        hunks = len(re.findall(r"(?m)^<<<<<<< ", text))
        total += hunks or 1
    return total or len(paths)


def _record_merge_attempt(
    item: Item, commit: str, paths: list[str], regions: int
) -> None:
    """Set the recorded conflict in memory, beside the write `cmd_merge` does.

    The write itself is in `cmd_merge` rather than here because the field table's
    drift test reads the `cmd_*` functions with `ast` and would not see a write
    hidden in a helper. Keeping the two adjacent is the smaller lie.
    """
    item.merge_attempt = MergeAttempt(
        commit=commit, conflicted_paths=tuple(paths), regions=regions
    )
    item.verdict = None


def _commit_blob(coord: Path, rev: str, path: str) -> str | None:
    """Return the blob sha of `path` in `rev`, or None when the path is absent.

    `ls-tree -- path` rather than `<rev>:<path>` so a path containing a colon or
    a space is still one path and not a revision expression.
    """
    proc = run(["git", "ls-tree", "-z", rev, "--", path], coord, check=False)
    entry = proc.stdout.split("\0", 1)[0]
    meta, _, _name = entry.partition("\t")
    parts = meta.split()
    if len(parts) == LS_TREE_FIELDS and parts[1] == "blob":
        return parts[2]
    return None


def _index_blob(coord: Path, path: str) -> str | None:
    """Return the staged blob sha of `path`, or None when the resolution dropped it."""
    proc = run(["git", "ls-files", "-s", "-z", "--", path], coord, check=False)
    for entry in proc.stdout.split("\0"):
        if not entry:
            continue
        meta, _, _name = entry.partition("\t")
        parts = meta.split()
        if len(parts) == LS_TREE_FIELDS and parts[2] == "0":
            return parts[1]
    return None


def _dropped_paths(coord: Path, resolution: str) -> dict[str, str]:
    """Parse the `Dropped: <path>: <reason>` lines out of the resolution's message.

    A conflict region usually wants both halves. When a side is genuinely gone,
    the resolution commit says which path and why; the evidence rule accepts a
    missing path only with that reason. This is the "superseded, with the
    reason" half of the brief, made mechanical.
    """
    body = run(["git", "log", "-1", "--format=%B", resolution], coord).stdout
    dropped: dict[str, str] = {}
    for line in body.splitlines():
        match = re.match(r"^Dropped:\s+(\S.*?):\s+(\S.*)$", line.strip())
        if match:
            dropped[match.group(1).strip()] = match.group(2).strip()
    return dropped


def _resolution_problem(
    coord: Path, attempt: MergeAttempt, resolution: str
) -> BoardError | None:
    """Return the evidence rule a staged resolution must satisfy, or None.

    Three checks, in the order the brief names them:

    1. every conflicted path is still in the staged merge, or the resolution
       commit names it as dropped with a reason;
    2. no side was taken whole on any path. A path whose resolved blob equals
       one parent's blob is that side taken whole, uniformly or not: a mixed
       take (ours here, theirs there) loses one side's work on each path, and
       the old every-path-took-one-side test could not see it. The path is a
       real merge only when its blob is neither parent's. A taken path is
       accepted when the resolution commit names it in a `Dropped:` line;
    3. the generated-artefact check is the caller's, because it needs to run a
       command rather than compare blobs.
    """
    dropped = _dropped_paths(coord, resolution)
    missing = [
        path
        for path in attempt.conflicted_paths
        if _index_blob(coord, path) is None and path not in dropped
    ]
    if missing:
        listing = "\n".join(f"  {path}" for path in missing)
        return BoardError(
            "BOARD_CONFLICT_PATH_UNACCOUNTED",
            f"the resolution leaves {len(missing)} conflicted path(s) "
            f"unaccounted for:\n{listing}",
            "keep the path's work, or name it in the resolution commit message "
            "as `Dropped: <path>: <why the side was superseded>`",
        )

    differing = 0
    taken: list[tuple[str, str]] = []
    for path in attempt.conflicted_paths:
        result = _index_blob(coord, path)
        if result is None:
            # Dropped, and the check above accepted the reason.
            continue
        ours = _commit_blob(coord, "HEAD", path)
        theirs = _commit_blob(coord, attempt.commit, path)
        if ours == theirs:
            # Both sides already agreed on this path; no side can be lost here.
            continue
        differing += 1
        # The rule is per path, not per tree. A resolution that takes ours on
        # one path and theirs on another is still two sides taken whole, one on
        # each path; the uniform-check this replaces saw neither, because no
        # single side covered every path. A path is a real merge only when its
        # blob is neither parent's.
        if result == ours:
            taken.append((path, f"{INTEGRATION_BRANCH}'s blob (--ours)"))
        elif result == theirs:
            taken.append((path, f"{attempt.commit[:8]}'s blob (--theirs)"))
    unaccounted = [(path, side) for path, side in taken if path not in dropped]
    if unaccounted:
        listing = "\n".join(f"  {path}: {side}" for path, side in unaccounted)
        return BoardError(
            "BOARD_WHOLESALE_RESOLUTION",
            f"{len(unaccounted)} of {differing} differing conflicted path(s) "
            f"take one side whole with no recorded reason:\n{listing}",
            "a path whose resolved blob equals one parent is that side taken "
            "whole, whether or not the others took the same side; keep both, or "
            "name it as `Dropped: <path>: <why the side was superseded>` in the "
            "resolution commit",
        )
    return None


def _is_generated_artefact(paths: tuple[str, ...]) -> bool:
    return any(
        fnmatch.fnmatch(path, pattern)
        for path in paths
        for pattern in GENERATED_ARTEFACT_PATTERNS
    )


def _generated_drift(coord: Path, paths: tuple[str, ...]) -> str | None:
    """Run the census check when the conflict touched a generated artefact.

    A conflict in a generated file means the regeneration is part of the
    resolution. `merge` cannot regenerate for the resolver, because the tree it
    would write is not the tree the reviewer read; it can refuse a tree whose
    `--check` says the artefact and its source disagree. Returns the checker's
    output when it is red, and None when the paths are authored or the checker
    is absent (a fixture has no census to check).
    """
    if not _is_generated_artefact(paths):
        return None
    script = coord / "scripts" / "scaffold.py"
    if not script.exists():
        print(
            "generated: scripts/scaffold.py is absent; the artefact check did not run"
        )
        return None
    proc = subprocess.run(
        [sys.executable, str(script), "--check"],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0:
        return None
    return f"{proc.stdout[-2000:]}{proc.stderr[-2000:]}".strip()


def _landed_head(coord: Path, commit: str) -> str:
    """Find the commit on automata/dev that carried `commit` into the branch.

    A `--no-ff` landing leaves a merge whose second parent is the reviewed
    commit, and that merge is what `merge_commit` records. A commit on automata/dev's
    first-parent line was not merged at all - it landed by fast-forward or was
    committed there directly, which is how the coordinator writes the board -
    so it is its own landing, the way `bootstrap` records the commit that
    created the repository. A commit reachable only through a merge that does
    not name it as a parent landed inside a branch that moved past the reviewed
    commit: that is unreviewed work, and this refuses rather than record a
    landing for it.
    """
    first_parent = run(["git", "rev-list", "--first-parent", "HEAD"], coord).stdout
    if commit in first_parent.split():
        return commit
    merges = run(
        ["git", "rev-list", "--merges", "--ancestry-path", f"{commit}..HEAD"],
        coord,
        check=False,
    ).stdout.split()
    for candidate in reversed(merges):
        parents = run(
            ["git", "rev-list", "--parents", "-n", "1", candidate], coord
        ).stdout.split()
        if commit in parents[1:]:
            return candidate
    raise BoardError(
        code="BOARD_REVIEWED_NOT_MERGED",
        message=f"{commit[:8]} is an ancestor of {INTEGRATION_BRANCH}, but no merge "
        f"names it as a parent and it is not on {INTEGRATION_BRANCH}'s own line",
        hint="the reviewed commit landed inside a branch that moved past it; report "
        "the commit the lane actually holds and review that",
    )


def _lane_holds_tracked_edits(worktree: Path) -> bool:
    """Whether a lane worktree holds an edit to a tracked file.

    The distinction this draws is the whole rule for a forced removal. An
    untracked or ignored file in a lane is derived: a build cache, a captured
    log, a scratch note. A modified **tracked** file is not - it is work that
    never reached the reviewed commit, so removing the worktree would destroy
    something nobody reviewed and nobody landed. A status that cannot be read is
    treated as unsafe for the same reason.
    """
    status = run(
        ["git", "status", "--porcelain", "--untracked-files=no"],
        worktree,
        check=False,
    )
    if status.returncode != 0:
        return True
    return bool(status.stdout.strip())


def _reclaim_build_cache(worktree: Path) -> None:
    """Delete a lane's `target/` after a failed removal.

    It is derived, it is the largest thing a lane leaves behind - twenty to
    twenty-six gigabytes in this tree - and a full filesystem has cost three
    gate runs in one afternoon. A removal that could not finish must not keep
    paying that rent.
    """
    target = worktree / "target"
    if not target.exists():
        return
    proc = run(["rm", "-rf", str(target)], worktree, check=False)
    if proc.returncode != 0:
        print(f"note: {target} was not reclaimed: {proc.stderr.strip()}")


def _retire_lane_worktree(item: Item, root: Path, worktree: Path, branch: str) -> bool:
    """Remove a lane worktree once the row says closed. Whether it is gone.

    Three attempts, in order of how much they may discard:

    1. `git worktree remove`, which refuses a worktree with any local state;
    2. `git worktree remove --force`, **only** when the worktree holds no edit
       to a tracked file. What it discards is untracked and ignored - a build
       cache, a captured log - and the commit this landing recorded is already
       on `automata/dev`, so nothing reviewed is lost. This is the attempt that makes
       the common case work: before it, one stray file in a lane kept a
       twenty-five gigabyte worktree alive forever;
    3. no third attempt. A worktree with a modified tracked file is left alone,
       its build cache is reclaimed, and the survivor is refused by name with
       `BOARD_WORKTREE_NOT_REMOVED`.

    The third case is a refusal and not a warning because the file it protects
    is unreviewed work: a person has to look at it. The landing itself is
    already recorded by then, so the refusal says that and names the two
    commands that finish the cleanup. `doctor` reports a closed item whose
    worktree still exists, which is the second net.
    """
    if not worktree.exists():
        return True
    removed = run(["git", "worktree", "remove", str(worktree)], root, check=False)
    if removed.returncode == 0:
        return True
    if not _lane_holds_tracked_edits(worktree):
        forced = run(
            ["git", "worktree", "remove", "--force", str(worktree)],
            root,
            check=False,
        )
        if forced.returncode == 0:
            return True
        removed = forced
    _reclaim_build_cache(worktree)
    msg = "BOARD_WORKTREE_NOT_REMOVED"
    raise BoardError(
        msg,
        f"{item.id} is closed, but its worktree {worktree} holds an edit to a "
        f"tracked file and was not removed: {removed.stderr.strip()}",
        "the landing is recorded and only the cleanup failed; that edit never "
        f"reached the reviewed commit, so inspect it, then remove the worktree "
        f"with `git -C {root} worktree remove --force {worktree}` and delete "
        f"{branch} by hand",
    )


def _retire_lane_branch(item: Item, coord: Path, branch: str) -> bool:
    """Delete a merged lane branch. Whether it is gone.

    `-d` is the guard against deleting unreported work: it refuses a branch
    that is not an ancestor of `automata/dev`. The branch is only reached after the
    worktree is gone, so nothing else can hold it, and a merge that landed has
    put the reviewed commit on `automata/dev` by construction - which is why `-d` is
    enough here and `-D` is never needed.

    A survivor is refused by name: the landing is the fact and it is recorded,
    so the refusal is about the leftover branch, not about the merge.
    """
    proc = run(["git", "branch", "-d", branch], coord, check=False)
    if proc.returncode == 0:
        return True
    present = run(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
        coord,
        check=False,
    )
    if present.returncode != 0:
        # Already gone: nothing is left to collide with.
        return True
    msg = "BOARD_BRANCH_NOT_DELETED"
    raise BoardError(
        msg,
        f"{item.id} merged but {branch} could not be deleted: {proc.stderr.strip()}",
        "the merge landed; delete the branch by hand once you know why",
    )


def _retire_lanes(
    item: Item,
    root: Path,
    coord: Path,
    branch: str,
    attempt: MergeAttempt | None,
) -> None:
    """Remove the lane's worktree, build cache and branch once the row is closed.

    Shared by a landing that performed a merge and one that recorded a landing
    already in automata/dev, so the cleanup cannot differ between the two. The two
    halves are `_retire_lane_worktree` and `_retire_lane_branch`, which
    `reconcile` also calls: one rule for every path that closes a landed item.

    `git worktree prune` runs before the branch delete, not after. A lane whose
    directory went away by hand - a `rm -rf`, a clean that took the tree, a
    worktree removed on another machine - stays in `git worktree list` until the
    metadata is pruned, and a stale registration still *uses* the branch, so
    `git branch -d` refuses it as "used by worktree". Pruning first frees the
    branch and makes the next `start` find a clean path.
    """
    worktree = lane_worktree(root, item)
    # The cache goes first, and before the two removals that can refuse. It is
    # the largest thing a lane leaves behind - twenty-five to thirty-five
    # gigabytes - and a worktree held for one unlanded file or a branch git will
    # not delete must not also keep that rent alive. Nothing is deleted under a
    # running build here: the row already says closed, which is what
    # `reap_lane_cache`'s guard restates.
    reap_lane_cache(item)
    _retire_lane_worktree(item, root, worktree, branch)
    # The resolver's worktree is transient, like the reviewer's: `merge` removes
    # it after the resolution has landed. A missing one is not an error - the
    # resolver may have cleaned it up - but a leftover is named rather than
    # hidden.
    resolver_worktree = worktrees_dir(root) / f"resolve-{item.id}"
    if resolver_worktree.exists():
        removed = run(
            ["git", "worktree", "remove", str(resolver_worktree)], root, check=False
        )
        if removed.returncode != 0:
            forced = run(
                ["git", "worktree", "remove", "--force", str(resolver_worktree)],
                root,
                check=False,
            )
            if forced.returncode != 0:
                print(
                    f"note: {resolver_worktree} was not removed: "
                    f"{forced.stderr.strip()}"
                )
    run(["git", "worktree", "prune"], root, check=False)
    _retire_lane_branch(item, coord, branch)
    if attempt is not None:
        resolve_branch = f"{RESOLVE_BRANCH_PREFIX}-{item.id}"
        proc = run(["git", "branch", "-d", resolve_branch], coord, check=False)
        if proc.returncode != 0 and "not found" not in proc.stderr.lower():
            print(f"note: {resolve_branch} was not deleted: {proc.stderr.strip()}")


# The merge preflight: format and lint the tree before the gate starts.
#
# `scoped.sh`'s lint step denies clippy and rustc warnings, but it runs after
# the merge is staged and the gate has already started building. A warning
# found there throws the landing away for a one-line fix. The preflight asks the
# same questions of the same merged tree first, names the failing crates, and
# writes a `fix` item skeleton under `target/evidence/` for the coordinator.
#
# It is the gate's own script, `scripts/gates/preflight.py`, so the check, its
# tests and its fix skeleton live beside the gate steps they mirror. It never
# files the item and never starts the gate: a red preflight is a refusal that
# names the skeleton, and the coordinator decides what to do with it.
PREFLIGHT_SCRIPT = Path("scripts") / "gates" / "preflight.py"
# The gate contract's cannot-run code, which the preflight carries through.
PREFLIGHT_CANNOT_RUN = 2


def _preflight_or_refuse(root: Path, abort: Callable[[], str] | None = None) -> None:
    """Refuse the landing when the preflight is red, after naming the skeleton.

    `abort` is the staged-merge cleanup. The already-landed path has no staged
    merge to discard, so it passes none; the staged path passes
    `_abort_merge`'s result in the hint, because a refusal that leaves the
    coordinator mid-merge blocks every later board command.
    """
    script = board_script_root() / PREFLIGHT_SCRIPT
    if not script.is_file():
        # A board fixture has no gate tree, and the board's own tests merge in
        # one. A real tree that lost the script is a cannot-run: nothing was
        # checked, so the landing must not proceed.
        if not (root / "Cargo.toml").is_file():
            print(f"preflight: {script} is not present; skipping the lint")
            return
        message = f"the merge preflight script {script} is missing"
        raise CannotRunError(message)
    try:
        proc = subprocess.run(
            [sys.executable, str(script)],
            cwd=root,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as error:
        message = f"the merge preflight could not run: {error}"
        raise CannotRunError(message) from error
    sys.stdout.write(proc.stdout)
    sys.stderr.write(proc.stderr)
    if proc.returncode == 0:
        return
    if proc.returncode == PREFLIGHT_CANNOT_RUN:
        message = f"the merge preflight could not run (exit 2): {proc.stderr.strip()}"
        raise CannotRunError(message)
    hint = (
        "fix the findings and re-run the merge; the skeleton the coordinator "
        "files is target/evidence/preflight-fix.md"
    )
    if abort is not None:
        hint = f"{abort()}; {hint}"
    raise BoardError(
        code="BOARD_PREFLIGHT_RED",
        message=(
            "the merge preflight failed before the gate:\n"
            f"{proc.stdout[-2000:]}{proc.stderr[-2000:]}"
        ),
        hint=hint,
    )


def cmd_merge(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Land a reviewed lane: gate the merge, commit it, close the item."""
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    # A kind that lands no code has no branch to merge and no tree to gate. Left
    # to the branch lookup below this would fail as a missing branch, which reads
    # as a board defect rather than as the wrong command.
    if item.kind in KINDS_WITHOUT_A_LANE:
        msg = "BOARD_KIND_HAS_NO_MERGE"
        raise BoardError(
            msg,
            f"{item.id} is {article(item.kind)} {item.kind} item, and "
            f"{article(item.kind)} {item.kind} lands no code",
            f"nothing to merge: close it on its verdict with "
            f"`close {item.id} --outcome done`",
        )
    if item.state != STATE_IN_REVIEW:
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}; only an in-review item merges",
        )
    if item.verdict != "pass":
        raise BoardError(
            code="BOARD_NOT_APPROVED",
            message=f"{item.id} has verdict {item.verdict or 'pending'}",
            hint="a reviewer must pass it before it merges",
        )
    if item.reviewer is None:
        raise BoardError(
            code="BOARD_UNREVIEWED",
            message=f"{item.id} has a passing verdict with no reviewer recorded",
            hint="a verdict needs an author; run `review <id> --verdict pass "
            "--reviewer <session>` after a reviewer has actually run",
        )
    for dep_id in item.deps:
        dep = items.get(dep_id)
        if dep is None or not dep.is_done:
            msg = "BOARD_DEPS_OPEN"
            raise BoardError(
                msg,
                f"{item.id} depends on {dep_id}, which is not done",
                "merge in dependency order",
            )
    # A lander that started the landing hands its detection here rather than
    # leaving the coordinator worktree mid-merge. The detection is exactly the
    # two commits' conflict: the reviewed commit whose landing failed, and every
    # path git reported. The board reproduces the conflict and records its own
    # count, so the record is one shape whichever entry started the landing.
    detected_commit = args.detected_commit
    detected_paths = list(args.detected_path or [])
    detected = detected_commit is not None
    if detected != bool(detected_paths):
        msg = "BOARD_DETECTION_INCOMPLETE"
        raise BoardError(
            msg,
            f"{item.id}: a lander detection is a commit and its unmerged paths",
            "pass --detected-commit and at least one --detected-path, or neither; "
            "the board records a conflict it can reproduce, not a guess",
        )
    root = repo_root()
    require_git(root)
    coord = coord_worktree(root)
    if not coord.exists():
        msg = "BOARD_NO_COORD_WORKTREE"
        raise BoardError(
            msg,
            f"{coord} does not exist",
            "the coordinator merges from its own worktree, never from an implementer's",
        )
    # A coordinator worktree already mid-merge cannot start a landing, and a
    # lander that handed off without aborting leaves exactly this state. Refuse
    # it by name, before git reports a bare "you have not concluded your merge",
    # so the hand-off cannot be mistaken for a merge this board can record.
    if (
        run(
            ["git", "rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
            coord,
            check=False,
        ).returncode
        == 0
    ):
        msg = "BOARD_MERGE_IN_PROGRESS"
        raise BoardError(
            msg,
            f"{coord} is already mid-merge",
            "a landing hand-off must abort the coordinator merge first; run "
            f"`git -C {coord} merge --abort`, then run the merge again",
        )
    branch = item.branch or f"{LANE_BRANCH_PREFIX}-{item.id}"
    attempt = item.merge_attempt

    # A recorded conflict is resolved on a commit of its own. `merge` refuses to
    # re-land the commit that conflicted: the resolution is new code, it is
    # reviewed, and `review --commit` is what freezes it. `merge_attempt.commit`
    # stays the commit whose landing conflicted, so the evidence rule can compare
    # the resolution against the two sides that actually disagreed.
    reviewed = item.commit
    if attempt is not None:
        if reviewed is None:
            raise BoardError(
                code="BOARD_CONFLICT_UNRESOLVED",
                message=f"{item.id} records a landing conflict with no reviewed commit",
            )
        resolved = run(
            ["git", "rev-parse", "--verify", "--quiet", f"{reviewed}^{{commit}}"],
            coord,
            check=False,
        )
        if resolved.returncode != 0:
            msg = "BOARD_UNKNOWN_COMMIT"
            raise BoardError(
                msg,
                f"{reviewed} is not a commit in this repository",
            )
        reviewed = resolved.stdout.strip()
        if reviewed == attempt.commit:
            raise BoardError(
                code="BOARD_CONFLICT_UNRESOLVED",
                message=f"{item.id}'s landing conflict was recorded against "
                f"{attempt.commit[:8]}, which is still the reviewed commit",
                hint=f"the conflict is a piece of work: dispatch "
                f"`python3 scripts/coord/brief.py {item.id} --role resolver`, "
                f"freeze the resolution with `review {item.id} --verdict pass "
                f"--reviewer <session> --commit <resolution sha>`, then merge it",
            )
        contains = run(
            ["git", "merge-base", "--is-ancestor", attempt.commit, reviewed],
            coord,
            check=False,
        )
        if contains.returncode != 0:
            msg = "BOARD_RESOLUTION_INCOMPLETE"
            raise BoardError(
                msg,
                f"the reviewed commit {reviewed[:8]} does not contain "
                f"{attempt.commit[:8]}, the commit whose landing conflicted",
                "a resolution is built on the reviewed work, not beside it",
            )
        target = reviewed
    else:
        target = branch

    # The reviewed commit whose landing is being attempted. It is the board's
    # record key, so the lander's detection is checked against it before any
    # merge runs: a detection for another commit is a different landing.
    attempt_commit = reviewed or target
    if detected and detected_commit != attempt_commit:
        msg = "BOARD_LANDER_MISMATCH"
        raise BoardError(
            msg,
            f"{item.id}: the lander detected a conflict on "
            f"{detected_commit[:8]}, but this item's landing is "
            f"{attempt_commit[:8]}",
            "the detection names the reviewed commit whose landing conflicted; "
            "nothing was recorded, because a different commit is a different "
            "landing and its paths prove nothing here",
        )

    # A reviewed commit already on automata/dev has no landing left to perform. The
    # old refusal made the state unreachable by command: `close --outcome done`
    # refuses a kind that takes a lane, and `reconcile` needs a merge commit
    # that a fast-forwarded board change never has. H8.64a is that case - its
    # whole deliverable is the board tree, its commit is on automata/dev, and the row sat
    # in-review with a passing verdict. The proof is ancestry; the record is the
    # merge that carried the commit when one did, the commit itself when it
    # landed on automata/dev's own line; and the gate still runs, because a close
    # without a merge is still a close.
    landed_target = reviewed or target
    landed_sha = run(
        ["git", "rev-parse", "--verify", "--quiet", f"{landed_target}^{{commit}}"],
        coord,
        check=False,
    )
    if (
        landed_sha.returncode == 0
        and run(
            ["git", "merge-base", "--is-ancestor", landed_sha.stdout.strip(), "HEAD"],
            coord,
            check=False,
        ).returncode
        == 0
    ):
        # A lane that moved past its reviewed commit is not this landing: those
        # commits were never reported or reviewed, and closing would strand
        # them while the branch deletion then fails after the row is written.
        branch_tip = run(
            ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
            coord,
            check=False,
        )
        if (
            branch_tip.returncode == 0
            and run(
                [
                    "git",
                    "merge-base",
                    "--is-ancestor",
                    branch_tip.stdout.strip(),
                    "HEAD",
                ],
                coord,
                check=False,
            ).returncode
            != 0
        ):
            msg = "BOARD_LANE_AHEAD_OF_BOARD"
            raise BoardError(
                msg,
                f"{item.id}'s reviewed commit is on {INTEGRATION_BRANCH}, but "
                f"{branch} has commits past it",
                "the lane moved after its report; report the commit the lane "
                "actually holds and review that before merging",
            )
        if reviewed is None:
            msg = "BOARD_ALREADY_MERGED"
            raise BoardError(
                msg,
                f"{item.id}'s lane is already an ancestor of {INTEGRATION_BRANCH} "
                "and the item records no reviewed commit",
                "a merge records the commit a reviewer froze; report the "
                "commit the work landed at and review it",
            )
        head = _landed_head(coord, landed_sha.stdout.strip())
        message = check_land_message(item, coord)
        # The tree is already the integration branch, so there is no staged
        # merge to discard; a red preflight refuses the close and leaves the
        # item in-review for the fix.
        _preflight_or_refuse(coord)
        gate = args.gate or default_gate(root)
        proc = run_gate(coord, gate)
        if proc.returncode != 0:
            raise BoardError(
                code="BOARD_GATE_RED",
                message=f"the integrated tree is not green: {gate} exited "
                f"{proc.returncode}\n{proc.stdout[-2000:]}{proc.stderr[-2000:]}",
                hint=f"the work landed but {INTEGRATION_BRANCH} is broken; the item "
                "stays in-review until the tree is fixed",
            )
        rewrite_front_matter(
            item,
            {
                "state": STATE_CLOSED,
                "outcome": "done",
                "merge_commit": head,
                "verdict": REMOVE,
                "blocked_by": REMOVE,
                "findings": REMOVE,
                "merge_attempt": REMOVE,
                "started_at": REMOVE,
                "elapsed": REMOVE,
            },
        )
        item.state = STATE_CLOSED
        item.outcome = "done"
        item.merge_commit = head
        item.merge_attempt = None
        synced = sync_epics(items)
        # The close row is its own commit: it records the sha of the landing it
        # names, which the landing commit cannot contain. It is committed before
        # the cleanup, so a branch that refuses to be deleted leaves a board
        # that already says closed rather than a dirty one.
        commit_landing_row(item, message, synced)
        _retire_lanes(item, root, coord, branch, attempt)
        print(
            f"{item.id} closed at {head[:8]}: the reviewed commit was already "
            f"on {INTEGRATION_BRANCH}; worktree and branch removed"
        )
        return 0

    # The worktrees share one object database, so the branch is already
    # reachable from the coordinator worktree. No fetch, no network.
    #
    # The merge is staged but not committed until the gate is green. Merging
    # first and aborting on a red gate does not work: `git merge --abort` only
    # undoes a conflicted merge, so once the commit exists a red gate has
    # already landed the change. `--no-commit` keeps the merge in the working
    # tree, where it can be thrown away with nothing to rewrite.
    #
    # The message is written here rather than left to git: `git merge`'s
    # generated subject is "Merge branch 'x'", which is not
    # `type(scope): description`, and the commit-msg hook refuses it.
    merge_message = (
        f"feat(merge): land {item.id} {item.title[:40].rstrip()}\n"
        "\n"
        f"Item: {item.id}\n"
        f"Branch: {branch}\n"
    )
    if attempt is not None:
        # The landing is a resolution, and the message says what it resolved;
        # the next audit of this merge reads the two sides from here.
        merge_message += (
            f"Resolution: {reviewed}\n"
            f"Conflict: {len(attempt.conflicted_paths)} path(s), "
            f"{attempt.regions} region(s)\n"
            f"Conflicted-commit: {attempt.commit}\n"
        )

    # A lane must never change board state. The item files are tracked, so a lane
    # that edits one would merge a transition it had no authority to make, and
    # the board would then disagree with itself in a way no later check can
    # untangle. An implementer that needs a state change reports it; the
    # coordinator records it. Every item row is refused, not only the item's own
    # file and not only paths the scope does not name: a lane whose scope names
    # the board tree still cannot move another item's row, because the row is the
    # coordinator's. The scope is a filter on the item's work, never a licence to
    # write the coordinator's rows.
    #
    # The board files that are not rows are documents an item's Work can
    # legitimately deliver - the design of record, which H8.64 changed and whose
    # merge was refused, and the schedule `INDEX.md`, whose check and table must
    # land together. Their diff is in the item, so the reviewer reads it like any
    # other document. The allowance is conditional: a lane whose scope does not
    # name the path is refused exactly as before, and a row is refused whatever
    # the scope says.
    #
    # `A...B` is the diff from the merge base to B, so the lane is the right
    # side: this asks "what did the lane change", not "what did automata/dev change".
    # For a resolution, B is the reviewed resolution commit, because that is
    # what the landing carries. The pathspec comes from the board resolver, so
    # a merge that runs after the flip still names the tree it is judging.
    board = board_rel(coord)
    changed = run(
        ["git", "diff", "--name-only", f"HEAD...{target}", "--", f"{board}/"],
        coord,
        check=False,
    ).stdout.split()
    touched = [
        path
        for path in changed
        if board_item_row(path, coord)
        or not any(glob_matches(pattern, path) for pattern in item.scope)
    ]
    if touched:
        listing = "\n".join(f"  {path}" for path in touched)
        msg = "BOARD_LANE_TOUCHED_BOARD"
        raise BoardError(
            msg,
            f"{target} changed {len(touched)} board path(s):\n{listing}",
            f"take {INTEGRATION_BRANCH}'s side for every item row: the "
            "coordinator owns the board whatever an item's scope says. A lane "
            "may change a board file that is not an item row only when its "
            "scope names it.",
        )

    # The message is generated and checked before the merge is staged, so a
    # message the checker refuses cannot leave a half-merge in the coordinator
    # worktree that every later board command is then refused over.
    message = check_land_message(item, coord)

    merged = run(
        ["git", "merge", "--no-ff", "--no-commit", target],
        coord,
        check=False,
    )
    if merged.returncode == 0 and detected:
        # The lander said the same two commits conflict; this merge says they
        # do not. One of the two read a different tree, so neither is a record
        # the resolver can use. Discard the staged merge and refuse.
        abort = _abort_merge(coord)
        msg = "BOARD_LANDER_MISMATCH"
        raise BoardError(
            msg,
            f"{item.id}: the lander detected a conflict on "
            f"{attempt_commit[:8]}, but the board's merge of the same commit is "
            f"clean",
            f"{abort}; the detection is stale, or it came from another tree, "
            "and nothing was recorded",
        )
    if merged.returncode != 0:
        paths = _unmerged_paths(coord)
        in_merge = (
            run(
                ["git", "rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
                coord,
                check=False,
            ).returncode
            == 0
        )
        if paths and in_merge:
            regions = _conflict_regions(coord, paths)
            if detected and paths != detected_paths:
                # The record is the board's reproduction, but the lander's
                # paths are what the caller was told to hand off. A difference
                # means the two entries did not see one conflict, and recording
                # either would make one of them wrong.
                abort = _abort_merge(coord)
                listing = "\n".join(
                    [
                        f"  lander: {', '.join(detected_paths)}",
                        f"  board:  {', '.join(paths)}",
                    ]
                )
                msg = "BOARD_LANDER_MISMATCH"
                raise BoardError(
                    msg,
                    f"{item.id}: the lander reported {len(detected_paths)} "
                    f"path(s), the board reproduced {len(paths)}:\n{listing}",
                    f"{abort}; the two entries must see one conflict and "
                    "nothing was recorded, so re-run the landing once the "
                    "coordinator worktree is clean",
                )
            # Record the fact before discarding the git state. The conflict is
            # reproducible from the two commits, so the recorded paths and
            # regions are what the resolver reads, not the index that held them.
            # The item stays in-review: its commit is still the one a reviewer
            # passed, and what failed is the landing. The verdict is cleared
            # because the next reviewer reads the resolution, and a verdict left
            # behind would refuse its review with BOARD_ALREADY_REVIEWED.
            recorded = {
                "commit": attempt_commit,
                "conflicted_paths": paths,
                "regions": regions,
            }
            abort = _abort_merge(coord)
            rewrite_front_matter(item, {"merge_attempt": recorded, "verdict": REMOVE})
            _record_merge_attempt(item, attempt_commit, paths, regions)
            listing = "\n".join(f"  {path}" for path in paths)
            msg = "BOARD_MERGE_CONFLICT"
            raise BoardError(
                msg,
                f"{item.id}'s landing conflicted: {len(paths)} path(s), "
                f"{regions} region(s)\n{listing}\n"
                f"recorded on the item; it stays in-review, because the work is "
                f"done and reviewed and what failed is the landing",
                f"{abort}; dispatch the resolver with "
                f"`python3 scripts/coord/brief.py {item.id} --role resolver`, "
                f"review its resolution with `review {item.id} --verdict pass "
                f"--reviewer <session> --commit <sha>`, then run `merge "
                f"{item.id}` again",
            )
        # Any other failure leaves no half-merge behind either.
        abort = _abort_merge(coord)
        msg = "BOARD_COMMAND_FAILED"
        raise BoardError(
            msg,
            f"git merge {target} exited {merged.returncode}\n{merged.stderr.strip()}",
            f"{abort}; run it by hand in {coord}",
        )

    # The merge staged its result in the index. Record that tree now, before the
    # gate runs: the merge commit must record the tree the merge produced, and
    # nothing a writer stages during the gate. A coordinator's in-flight edit is
    # restored out of the index before the commit, so it stays in the working
    # tree instead of landing under the merge's message.
    merge_tree = _index_tree(coord)

    # The scope check runs on the staged merge, before the gate, because a file
    # outside the item's globs is a record defect the reviewer will find and the
    # gate never will. It was written and left unwired once: the audit then found
    # eleven items whose scope could not hold their own work, which is what a
    # check nobody calls costs.
    staged = merge_paths(coord)
    if staged is None:
        # Not fatal: a board that cannot read the merge cannot judge it, and
        # refusing here would block every merge on a git it cannot parse.
        print("scope: could not read the staged merge; skipping the check")
    else:
        outside = scope_problems(item, staged)
        if outside:
            # A lane that merged another item's reviewed branch lands that
            # item's files. The check above measures the tree, so it reports
            # them; `carried_paths` asks the board whether each one is another
            # item's reviewed work, and refuses anything it cannot prove.
            carried, problems = carried_paths(item, outside, items, root, branch)
            if carried:
                listing = "\n".join(f"  {path}" for path in carried)
                print(
                    f"scope: {len(carried)} path(s) carried from another item's "
                    f"reviewed commit:\n{listing}"
                )
            if problems:
                abort = _abort_merge(coord)
                listing = "\n".join(f"  {problem}" for problem in problems)
                msg = "BOARD_OUT_OF_SCOPE"
                raise BoardError(
                    msg,
                    f"{item.id} changes {len(problems)} path(s) outside its scope "
                    f"that no reviewed item carries:\n{listing}",
                    f"{abort}; widen the item's scope to name them, or take the "
                    "change out of the item, because a reviewer treats an "
                    "out-of-scope path as blocking",
                )

    # And the other half of the same record defect: an entry that names nothing.
    # It is judged after the out-of-scope refusal because a lane whose change is
    # outside every glob is the more useful thing to say first, and because a
    # dead entry on a mis-scoped lane would otherwise hide the stray path. See
    # `dead_scope_entries` for why this is here rather than in `validate`.
    dead = dead_scope_entries(item, coord, "HEAD")
    if dead:
        abort = _abort_merge(coord)
        listing = "\n".join(f"  {entry}" for entry in dead)
        noun = "entry" if len(dead) == 1 else "entries"
        msg = "BOARD_SCOPE_MATCHES_NOTHING"
        raise BoardError(
            msg,
            f"{item.id} claims {len(dead)} scope {noun} naming a missing child "
            f"of a directory that exists:\n{listing}",
            f"{abort}; fix the entry to name a path that exists - a typo here "
            "matches nothing, so the conflict detector cannot see a lane that "
            "touches the same files",
        )

    if attempt is not None:
        # The evidence rule that separates a resolution from a merge that merely
        # applies: every conflicted path is accounted for, no side was taken
        # wholesale, and a generated artefact was regenerated by its generator.
        # `reviewed` is `item.commit`, and the refusal above is what guarantees it.
        assert reviewed is not None  # noqa: S101 (refused above)
        problem = _resolution_problem(coord, attempt, reviewed)
        if problem is not None:
            abort = _abort_merge(coord)
            problem.hint = f"{abort}; {problem.hint}".rstrip("; ")
            raise problem
        drift = _generated_drift(coord, attempt.conflicted_paths)
        if drift is not None:
            abort = _abort_merge(coord)
            msg = "BOARD_GENERATED_DRIFT"
            raise BoardError(
                msg,
                f"the resolution did not regenerate the artefact its conflict "
                f"touched:\n{drift}",
                f"{abort}; regenerate it (`python3 scripts/scaffold.py`) and "
                "commit the result as part of the resolution; do not hand-edit "
                "a generated file until the check is green",
            )

    # The lint before the gate. The gate's own lint step runs after the whole
    # scoped build has started, and a warning found there discards the landing
    # for a one-line fix; this names the crate and writes the fix skeleton
    # while the merge is still cheap to abort. It is workspace-wide even
    # though the gate's test step is targeted: a planted warning in an
    # untouched crate is invisible to the closure, and the release gate should
    # not be the first place a landing hears about it.
    _preflight_or_refuse(coord, lambda: _abort_merge(coord))

    gate = args.gate or default_gate(root)
    proc = run_gate(coord, gate)
    if proc.returncode != 0:
        abort = _abort_merge(coord)
        raise BoardError(
            code="BOARD_GATE_RED",
            message=f"gate failed on the merged tree: {gate} exited {proc.returncode}\n"
            f"{proc.stdout[-2000:]}{proc.stderr[-2000:]}",
            hint=f"{abort}; fix the item and re-report",
        )

    # Only now is the merge committed, so the tree that lands is the tree the
    # gate passed on.
    _restore_merge_index(coord, merge_tree)
    run(["git", "commit", "-m", merge_message], coord)
    head = run(["git", "rev-parse", "HEAD"], coord).stdout.strip()

    # The reviewed commit must be a parent of the merge, or the tree that
    # landed is not the tree that was attested. For a resolution the reviewed
    # commit is the resolution itself; the commit that conflicted is an ancestor
    # of it, checked above.
    parents = run(
        ["git", "rev-list", "--parents", "-n", "1", head], coord
    ).stdout.split()
    if reviewed is not None and reviewed not in parents[1:]:
        raise BoardError(
            code="BOARD_REVIEWED_NOT_MERGED",
            message=f"the reviewed commit {reviewed[:8]} is not a parent of the merge "
            f"{head[:8]}",
            hint="the merge landed something other than what was reviewed",
        )

    # The merge may have renamed the board tree under the loaded rows (the
    # flip); repoint them before recording the close against the old name.
    relocate_board_paths(items, coord)
    rewrite_front_matter(
        item,
        {
            "state": STATE_CLOSED,
            "outcome": "done",
            "merge_commit": head,
            "verdict": REMOVE,
            "blocked_by": REMOVE,
            "findings": REMOVE,
            "merge_attempt": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
        },
    )
    item.state = STATE_CLOSED
    item.outcome = "done"
    item.merge_commit = head
    item.merge_attempt = None
    # The child's transition is recorded; reflect it in its epic before the
    # cleanup below, because a branch deletion that fails must not leave the
    # contract stale after the item file already says closed.
    synced = sync_epics(items)

    # The close row names the merge's sha, so it is a commit of its own after
    # the merge: a commit cannot carry a row that records itself. Committing it
    # here is what makes `merge` a land - the item, its epic and the lane all
    # end in one command - and it happens before the cleanup, so a branch that
    # refuses to be deleted leaves a board that says closed, not a dirty one.
    commit_landing_row(item, message, synced)

    _retire_lanes(item, root, coord, branch, attempt)
    cleanup_resources(item, items)
    # A reviewer records nothing, so the scratch it leaves under the item's
    # prefix is not in `resources`; sweep it here, by the same owner rule the
    # backlog sweep uses, now that the close row is committed and the item is
    # closed. A removal that fails is a warning, never a red landing.
    leftover = sweep_item_scratch(item, items)
    if leftover:
        print(
            f"note: {len(leftover)} scratch path(s) for {item.id} were not "
            "removed; `dispatch.py clean` will name them again",
            file=sys.stderr,
        )
    if attempt is not None:
        print(
            f"merged {item.id} at {head} after a resolution: "
            f"{len(attempt.conflicted_paths)} path(s), {attempt.regions} region(s)"
        )
    else:
        print(f"merged {item.id} at {head}; worktree and branch removed")
    return 0


def cmd_bootstrap(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Close the one item that creates the repository.

    Every other item runs in a worktree on `automata/dev`, which means `automata/dev` must
    already exist. The item that creates the repository cannot satisfy that, so
    it is the single legal exception, and the exception is provable: this
    command refuses once `automata/dev` exists. It is not a general escape hatch.
    """
    _refuse_mid_merge("bootstrap")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    # repo_root() raises CannotRunError when there is no repository, so there is
    # nothing to check here: a missing repository is exit 2, not a refusal.
    root = repo_root()
    has_integration = (
        run(
            ["git", "rev-parse", "--verify", "--quiet", INTEGRATION_BRANCH],
            root,
            check=False,
        ).returncode
        == 0
    )
    if has_integration:
        msg = "BOARD_BOOTSTRAP_DONE"
        raise BoardError(
            msg,
            f"{INTEGRATION_BRANCH} already exists, so the bootstrap exception no "
            "longer applies",
            "start the item in a worktree and merge it like any other",
        )
    if item.state != STATE_OPEN:
        msg = "BOARD_WRONG_STATE"
        raise BoardError(
            msg,
            f"{item.id} is {item.state}, not open",
        )
    if item.deps:
        msg = "BOARD_BOOTSTRAP_HAS_DEPS"
        raise BoardError(
            msg,
            f"{item.id} has dependencies, so it is not the bootstrap item",
        )
    if not args.commit:
        msg = "BOARD_REPORT_NO_COMMIT"
        raise BoardError(msg, "bootstrap needs --commit <sha>")
    rewrite_front_matter(
        item,
        {
            "state": STATE_CLOSED,
            "outcome": "done",
            "commit": args.commit,
            # There is no merge: the item's work is the commit that created the
            # repository. Both fields name it, because leaving merge_commit
            # empty would read as "closed as done without landing anywhere".
            "merge_commit": args.commit,
            "blocked_by": REMOVE,
            "verdict": REMOVE,
            "worktree": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
        },
    )
    item.state = STATE_CLOSED
    item.outcome = "done"
    item.commit = args.commit
    item.merge_commit = args.commit
    print(f"{item.id} closed by bootstrap at {args.commit}")
    print(f"next: create {INTEGRATION_BRANCH}, then the coordinator worktree")
    return 0


def cmd_reconcile(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Close an item whose reviewed work is already on automata/dev.

    This exists for one situation: a merge landed but the board did not record
    it, so the item sits in review while its code is in the branch. That is a
    defect in the board, not in the work, and the honest repair is to prove the
    work is there and record the commit that carried it, rather than to hand-edit
    a state.

    The proof is mechanical and it is the whole command: the reviewed commit
    must be an ancestor of automata/dev, and the merge commit named must have it as a
    parent. If either fails, nothing is written.
    """
    _refuse_mid_merge("reconcile")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    # A kind that lands no code has no merge to reconcile, and the rewrite at
    # the end writes `merge_commit` - which `validate` then refuses on an audit.
    # Left unguarded, this command would build an invalid board from a legal
    # one, the same class as `report --blocked` leaving a verdict behind. Refuse
    # before anything is proven or written.
    if item.kind in KINDS_WITHOUT_A_LANE:
        msg = "BOARD_KIND_HAS_NO_MERGE"
        raise BoardError(
            msg,
            f"{item.id} is {article(item.kind)} {item.kind} item, and "
            f"{article(item.kind)} {item.kind} lands no code",
            f"nothing to reconcile: close it on its verdict with "
            f"`close {item.id} --outcome done`, not on a merge commit",
        )
    if item.state == STATE_CLOSED:
        raise BoardError(
            code="BOARD_ALREADY_CLOSED",
            message=f"{item.id} is already closed as {item.outcome}",
        )
    if item.commit is None:
        msg = "BOARD_NO_REVIEWED_COMMIT"
        raise BoardError(
            msg,
            f"{item.id} records no reviewed commit, so there is nothing to reconcile",
        )
    root = repo_root()
    require_git(root)
    coord = coord_worktree(root)
    if not coord.exists():
        msg = "BOARD_NO_COORD_WORKTREE"
        raise BoardError(
            msg,
            f"{coord} does not exist",
            "the integration branch is not checked out, so nothing can be proven",
        )

    ancestor = run(
        ["git", "merge-base", "--is-ancestor", item.commit, INTEGRATION_BRANCH],
        coord,
        check=False,
    )
    if ancestor.returncode != 0:
        raise BoardError(
            code="BOARD_NOT_MERGED",
            message=f"the reviewed commit {item.commit[:8]} is not an ancestor of "
            f"{INTEGRATION_BRANCH}",
            hint="the work has not landed; this command cannot make it have landed",
        )

    merge = args.merge_commit
    if not merge:
        # Name the merge that carried it: the first merge commit on automata/dev whose
        # second parent is the reviewed commit.
        found = run(
            [
                "git",
                "rev-list",
                "--merges",
                "--ancestry-path",
                f"{item.commit}..{INTEGRATION_BRANCH}",
            ],
            coord,
            check=False,
        )
        candidates = [line for line in found.stdout.split() if line]
        if not candidates:
            msg = "BOARD_NO_MERGE_FOUND"
            raise BoardError(
                msg,
                f"no merge commit carries {item.commit[:8]} into {INTEGRATION_BRANCH}",
                "pass --merge-commit with the sha you verified by hand",
            )
        merge = candidates[-1]

    resolved = run(
        ["git", "rev-parse", "--verify", "--quiet", f"{merge}^{{commit}}"],
        coord,
        check=False,
    )
    if resolved.returncode != 0:
        msg = "BOARD_UNKNOWN_COMMIT"
        raise BoardError(msg, f"{merge} is not a commit")
    merge = resolved.stdout.strip()

    parents = run(
        ["git", "rev-list", "--parents", "-n", "1", merge], coord
    ).stdout.split()
    if item.commit not in parents[1:]:
        raise BoardError(
            code="BOARD_REVIEWED_NOT_MERGED",
            message=f"the reviewed commit {item.commit[:8]} is not a parent of {merge[:8]}",
            hint="the merge landed something other than what was reviewed",
        )

    gate = args.gate or default_gate(root)
    message = check_land_message(item, coord)
    proc = run_gate(coord, gate)
    if proc.returncode != 0:
        raise BoardError(
            code="BOARD_GATE_RED",
            message=f"the integrated tree is not green: {gate} exited {proc.returncode}\n"
            f"{proc.stdout[-2000:]}{proc.stderr[-2000:]}",
            hint="the work landed but the branch is broken; fix it before closing",
        )

    rewrite_front_matter(
        item,
        {
            "state": STATE_CLOSED,
            "outcome": "done",
            "merge_commit": merge,
            "verdict": REMOVE,
            "blocked_by": REMOVE,
            "findings": REMOVE,
            # The reviewed commit this landing carried is the resolution, so the
            # conflict it resolved is settled; a closed item carrying one would
            # claim a landing is still in flight.
            "merge_attempt": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
        },
    )
    item.state = STATE_CLOSED
    item.outcome = "done"
    item.merge_commit = merge
    # Recording a landing is a landing: the epic's derived state is written and
    # the row is committed here, the same pair `merge` performs. Leaving them
    # out left the contract stale and the row in the worktree, which the next
    # board commit then carried under an unrelated message.
    synced = sync_epics(items)
    commit_landing_row(item, message, synced)

    # The row is the fact and is recorded first; the cleanup is the same pair
    # the close uses, so a worktree or branch that survives is refused by name
    # instead of vanishing under a "reconciled" line. The build cache is reaped
    # first for the reason `_retire_lanes` gives: a refused worktree must not
    # also keep thirty gigabytes alive.
    worktree = lane_worktree(root, item)
    branch = item.branch or f"{LANE_BRANCH_PREFIX}-{item.id}"
    reap_lane_cache(item)
    _retire_lane_worktree(item, root, worktree, branch)
    _retire_lane_branch(item, coord, branch)
    print(f"reconciled {item.id}: reviewed {item.commit[:8]} landed at {merge[:8]}")
    return 0


def cmd_attest(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Record a reviewer's verdict on work that has already landed.

    The audit case, and it is not a loophole. An item merged before its reviewer
    existed has a merge commit and no reviewer; `review` refuses it (closed),
    `merge` refuses it (already an ancestor), and the only way left was editing
    the front matter by hand, which is the manual state edit the board forbids.

    So this command exists, and it is deliberately narrow:

    - the item must be closed, or in-progress with a `merge_commit`;
    - the named commit must be an **ancestor** of `automata/dev` - the work really
      landed, and this is not a way to close unmerged work;
    - the reviewer and the finding are both required, so an attestation always
      has an author and a sentence explaining it.

    It records the reviewer and re-closes with `outcome: done`. It does not
    change the merge commit, and it does not pretend the work was reviewed
    before it landed - the attestation says it was reviewed afterwards, which is
    what happened.
    """
    _refuse_mid_merge("attest")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    if item.merge_commit is None:
        msg = "BOARD_NO_MERGE_COMMIT"
        raise BoardError(
            msg,
            f"{item.id} records no merge commit, so there is nothing to attest",
            "an attestation is for work that already landed; use `review` for "
            "work in a lane. An audit lands no code, so its route is `report "
            f"{item.id} --commit <sha>`, `review`, then `close --outcome done`",
        )
    # A re-attestation by the same reviewer is the "reopened, finding resolved
    # without a code change" case: the record already carries the verdict that
    # sent it back, and closing it is the same act, not a second review. Any
    # other reviewer is a second opinion, which `review` is for.
    if item.reviewer is not None and item.reviewer != args.reviewer:
        msg = "BOARD_ALREADY_REVIEWED"
        raise BoardError(
            msg,
            f"{item.id} already records reviewer {item.reviewer}",
            "a second opinion needs a new commit and a `review`",
        )
    if args.verdict != "pass":
        msg = "BOARD_ATTEST_PASS_ONLY"
        raise BoardError(
            msg,
            "an attestation records a pass; a failure reopens the item",
            f"run `reopen {item.id} --findings ... --reviewer ...` instead",
        )
    root = repo_root()
    require_git(root)
    ancestor = run(
        ["git", "merge-base", "--is-ancestor", item.merge_commit, INTEGRATION_BRANCH],
        root,
        check=False,
    )
    if ancestor.returncode != 0:
        raise BoardError(
            code="BOARD_NOT_MERGED",
            message=f"{item.merge_commit[:8]} is not an ancestor of "
            f"{INTEGRATION_BRANCH}",
            hint="an attestation only records a review of work that landed",
        )
    rewrite_front_matter(
        item,
        {
            "state": STATE_CLOSED,
            "reviewer": args.reviewer,
            "outcome": "done",
            "findings": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
        },
    )
    item.state = STATE_CLOSED
    item.reviewer = args.reviewer
    item.outcome = "done"
    item.findings = []
    print(f"{item.id} attested by {args.reviewer} at {item.merge_commit[:8]}")
    print(f"note: {args.note}")
    return 0


def cmd_reopen(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Return a closed item to in-progress with a reviewer's finding.

    A reviewer can find a blocking defect in work that is already merged. Before
    this command existed, that had no expression: `review` refuses a closed item,
    `close` refuses a closed item, and the only remaining option was to edit the
    file by hand - which is the manual state editing the board forbids.

    The state goes to `in-progress`, not `in-review`: the defect is in the tree,
    so the item has work left rather than a verdict to collect. The old verdict
    and its reviewer are cleared, because a pass that a reviewer has since
    overturned is not a fact about the current tree. `merge_commit` is kept, so
    the fix's reviewer can still see what landed.
    """
    _refuse_mid_merge("reopen")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    if item.kind == "epic":
        msg = "BOARD_EPIC_HAS_NO_REOPEN"
        raise BoardError(
            msg,
            f"{item.id} is an epic; its state is derived from its children",
            "reopen the child slice with the finding, and the contract follows",
        )
    if item.state != STATE_CLOSED:
        raise BoardError(
            code="BOARD_NOT_CLOSED",
            message=f"{item.id} is {item.state}; only a closed item can be reopened",
        )
    # A reopen sends the item back to work, and only a `done` close left work
    # that landed. `close` removes the worktree field for every outcome, so
    # reopening a cancelled or superseded item wrote `in-progress` with no lane -
    # a board its own `validate` refuses ("in-progress without a worktree"). The
    # work was withdrawn, so there is nothing to return to.
    if item.outcome != "done":
        raise BoardError(
            code="BOARD_REOPEN_NOT_DONE",
            message=f"{item.id} is closed as {item.outcome}; only a done item has work "
            "to return to",
            hint="a cancelled or superseded item's work was withdrawn, so a reopen "
            "would build an in-progress item with no lane; file a new item for "
            "the defect instead",
        )
    # Reopening sends the item back to work, and a kind that takes no lane has no
    # work to return to: its in-progress state would be a lane that does not
    # exist. A finding against an audit is a finding against the item the audit
    # reviewed, and that item is the one to reopen.
    if item.kind in KINDS_WITHOUT_A_LANE:
        msg = "BOARD_KIND_TAKES_NO_LANE"
        raise BoardError(
            msg,
            f"{item.id} is {article(item.kind)} {item.kind} item, and "
            f"{article(item.kind)} {item.kind} has no work to return to",
            "a finding against an audit is a finding against the work it "
            "reviewed: reopen that item, or record the finding as a new item",
        )
    if not args.findings:
        raise BoardError(
            code="BOARD_FINDING_REQUIRED",
            message="a reopen needs the reviewer's finding",
            hint="an item returned to work with no reason is a state edit, not a "
            "review outcome",
        )
    if not args.reviewer:
        raise BoardError(
            code="BOARD_REVIEWER_REQUIRED",
            message="a reopen needs the reviewer that found the defect",
        )
    findings = [*item.findings, args.findings]
    # A reopen is the lane's second sitting: it creates the worktree and the
    # branch the item will be worked in, exactly as `start` does for an open
    # item. Without it the row said in-progress while the lane the merge deleted
    # was missing, which `doctor` reports as drift and no implementer can use.
    root = repo_root()
    require_git(root)
    worktree = worktrees_dir(root) / item.id
    branch = f"{LANE_BRANCH_PREFIX}-{item.id}"
    worktree.parent.mkdir(parents=True, exist_ok=True)
    if not worktree.exists():
        exists = run(
            ["git", "rev-parse", "--verify", "--quiet", branch], root, check=False
        )
        if exists.returncode == 0:
            run(["git", "worktree", "add", str(worktree), branch], root)
        else:
            run(
                [
                    "git",
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    str(worktree),
                    INTEGRATION_BRANCH,
                ],
                root,
            )
    updates: dict[str, Any] = {
        "state": STATE_IN_PROGRESS,
        "worktree": str(worktree.relative_to(root)),
        "branch": branch,
        "outcome": REMOVE,
        "verdict": REMOVE,
        "reviewer": args.reviewer,
        "findings": findings,
        "resources": REMOVE,
        "commit": REMOVE,
        "started_at": utc_stamp(),
        "elapsed": REMOVE,
    }
    prospective = prospective_item(item, updates)
    message = transition_message(
        prospective,
        "reopen",
        item.state,
        reviewer=args.reviewer,
        finding=args.findings,
    )
    commit_transition(item, "reopen", updates, message, items)
    print(f"{item.id} -> in-progress; reopened by {args.reviewer}")
    print(f"finding: {args.findings}")
    return 0


def cmd_close(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Close an item: record the outcome and commit the row."""
    _refuse_mid_merge("close")
    item = items.get(args.id)
    if item is None:
        msg = "BOARD_UNKNOWN_ITEM"
        raise BoardError(msg, f"no item {args.id}")
    previous = item.state
    if args.outcome == "done" and args.reason:
        msg = "BOARD_REASON_NOT_WITHDRAWN"
        raise BoardError(
            msg,
            "--reason records why work was withdrawn, and a done item was not "
            "withdrawn",
            "drop --reason, or close the item as cancelled or superseded",
        )
    if item.kind == "epic":
        return _close_epic(item, items, args, previous)
    if item.state == STATE_CLOSED:
        raise BoardError(
            code="BOARD_ALREADY_CLOSED",
            message=f"{item.id} is already closed as {item.outcome}",
        )
    if args.outcome == "done":
        # `done` is a claim about what landed, so for everything that lands code
        # it is only reachable through a merge. The one exception is the kind
        # that lands nothing: an audit's product is the verdict, and the verdict
        # is already recorded, so closing it is attestation-style bookkeeping
        # over a reviewed commit. It is not a loosening of the seal - the
        # conditions are the same ones `merge` checks, minus the merge itself:
        # a passing verdict, from a reviewer the board can name.
        if item.kind not in KINDS_WITHOUT_A_LANE:
            raise BoardError(
                code="BOARD_OUTCOME_DONE_NEEDS_MERGE",
                message="an item becomes done by merging, not by closing it",
                hint="use `merge` after a passing review",
            )
        if item.state != STATE_IN_REVIEW or item.verdict != "pass":
            msg = "BOARD_OUTCOME_DONE_NEEDS_VERDICT"
            raise BoardError(
                msg,
                f"{item.id} has no passing verdict (state {item.state}, "
                f"verdict {item.verdict or 'none'})",
                f"an {item.kind} becomes done on its verdict: run `review "
                f"{item.id} --verdict pass --reviewer <session>` first, after "
                f"`report {item.id} --commit <sha>` put it in review",
            )
        if item.reviewer is None:
            raise BoardError(
                code="BOARD_UNREVIEWED",
                message=f"{item.id} has a passing verdict with no reviewer recorded",
                hint="a verdict needs an author",
            )
        done_updates: dict[str, Any] = {
            "state": STATE_CLOSED,
            "outcome": "done",
            "verdict": REMOVE,
            "blocked_by": REMOVE,
            "findings": REMOVE,
            "worktree": REMOVE,
            "started_at": REMOVE,
            "elapsed": REMOVE,
        }
        prospective = prospective_item(item, done_updates)
        message = transition_message(prospective, "close", previous)
        commit_transition(item, "close", done_updates, message, items)
        cleanup_resources(item, items)
        # The cache goes with the row: a closed item has no lane, and the
        # teardown, the sweep and `doctor` all read the one derivation in
        # `lane_build_cache`. A survivor is a warning and a `doctor` finding,
        # never a failed close.
        reap_lane_cache(item)
        print(f"{item.id} -> closed as done on its verdict, audited at {item.commit}")
        return 0
    if args.outcome not in ("cancelled", "superseded"):
        msg = "BOARD_BAD_OUTCOME"
        raise BoardError(
            msg,
            f"outcome {args.outcome!r} is not cancelled or superseded",
        )
    close_updates: dict[str, Any] = {
        "state": STATE_CLOSED,
        "outcome": args.outcome,
        "blocked_by": REMOVE,
        "verdict": REMOVE,
        "worktree": REMOVE,
        "merge_commit": REMOVE,
        # A cancelled or superseded item lands nowhere, so a recorded
        # conflict about its landing is no longer a fact about anything.
        "merge_attempt": REMOVE,
        "started_at": REMOVE,
        "elapsed": REMOVE,
    }
    # The reason is a fact about the board, not a line in a terminal that
    # scrolls away. Written in the same transition as the outcome it explains;
    # a cancelled item cannot be reopened, so nothing removes it.
    if args.reason:
        close_updates["reason"] = args.reason
    prospective = prospective_item(item, close_updates)
    message = transition_message(prospective, "close", previous, reason=args.reason)
    commit_transition(item, "close", close_updates, message, items)
    cleanup_resources(item, items)
    reap_lane_cache(item)
    print(f"{item.id} -> closed as {args.outcome}")
    if args.reason:
        print(f"reason: {args.reason}")
    return 0


# --------------------------------------------------------------- clean, finish
#
# The two commands that end a run. `clean` retires what the board has already
# landed and reclaims the scratch a lane left behind; `finish` refuses to end
# while anything can still write, commits the rows the board is carrying, and
# prints the digest a person reads before walking away. Neither invents a
# transition: they only finish work the board has already recorded.

# Lane scratch under `$TMPDIR/opencode` outlives the worktree that made it. The
# entry's name is the item id, and a day is long enough that no live lane's
# file is inside the window and short enough that a full disk is reclaimed
# without a person remembering a path.
STALE_SCRATCH_SECONDS = 24 * 60 * 60


def scratch_dir() -> Path:
    """Return the board's scratch container under the process temporary directory.

    `/tmp/opencode` when `TMPDIR` is `/tmp`, and `$TMPDIR/opencode` when a lane
    or the shell moved it. The board's external resources live under the same
    container, so one rule names both.
    """
    return Path(tempfile.gettempdir()) / "opencode"


def scratch_tokens(items: dict[str, Item]) -> dict[str, Item]:
    """Map every spelling of every item id to the item it names.

    The lanes write `A6.16-clippy.log` and `a616-mut` for the same item, so the
    literal id and its normalised form both count. Built once and read per
    entry: the cache root holds a couple of thousand names, and a match that
    walked every item for every one of them cost nine seconds a `doctor`.
    """
    tokens: dict[str, Item] = {}
    for item in items.values():
        for token in (item.id, item.id.lower(), normalised_id(item.id)):
            if token:
                tokens.setdefault(token, item)
    return tokens


def scratch_owner(name: str, tokens: dict[str, Item]) -> Item | None:
    """Return the item whose id a scratch entry's name carries, or None.

    The match is on a separator, never on a bare prefix: a single-letter
    fixture id `F` must not claim `fixture-...`, which is the test harness's
    directory and not the board's scratch. So a name is a token when it *is* one
    or it continues with `-`, `_` or `.`, which is why only the prefixes that
    end at a separator are looked up. Where two ids match - one id is another
    plus a suffix, as `A` and `A-B` would be - the longest token owns the entry,
    so a sweep reads the state of the lane that owns the path rather than the
    shortest id it happens to start with.
    """
    owner = tokens.get(name)
    best = len(name) if owner is not None else 0
    for index, char in enumerate(name):
        if char not in "-_.":
            continue
        found = tokens.get(name[:index])
        if found is not None and index > best:
            owner, best = found, index
    return owner


def claimed_entries(
    items: dict[str, Item], root: Path, *, owner: Item | None = None
) -> list[tuple[Path, Item]]:
    """Return every entry under `root` that an item's name claims.

    The name match is `scratch_owner`'s separator rule, so a single-letter id
    `F` does not claim `fixture-...`, and where two ids match the longest owns
    the entry. `owner` narrows the answer to one item's entries, which is what a
    landing asks for; without it every claimed entry is returned, which is what
    the backlog sweep reads. One matcher and one walk, so the two sweeps cannot
    drift apart.
    """
    if not root.is_dir():
        return []
    tokens = scratch_tokens(items)
    claimed: list[tuple[Path, Item]] = []
    for entry in sorted(root.iterdir()):
        found = scratch_owner(entry.name, tokens)
        if found is None:
            continue
        if owner is not None and found is not owner:
            continue
        claimed.append((entry, found))
    return claimed


def stale_scratch(items: dict[str, Item]) -> list[Path]:
    """Entries under `$TMPDIR/opencode` that name an item and are over a day old.

    Only the top level is read: a lane's scratch is a directory or a log named
    for the item, and walking deeper would make the delete a tree walk over
    paths no item named.
    """
    now = time.time()
    stale: list[Path] = []
    for entry, _owner in claimed_entries(items, scratch_dir()):
        try:
            stamp = entry.lstat().st_mtime
        except OSError:
            continue
        if now - stamp > STALE_SCRATCH_SECONDS:
            stale.append(entry)
    return stale


def sweep_scratch(items: dict[str, Item], *, dry_run: bool) -> list[Path]:
    """Remove the stale scratch the board can name; return what survived.

    A symlink is never followed and never removed: it can point anywhere, and a
    stale name is not evidence that the thing at the other end is the board's.
    `--dry-run` names what it would remove and removes nothing.
    """
    failed: list[Path] = []
    for entry in stale_scratch(items):
        if entry.is_symlink():
            print(
                f"warning: {entry}: stale scratch is a symlink; left in place",
                file=sys.stderr,
            )
            failed.append(entry)
            continue
        if dry_run:
            print(f"would remove stale scratch {entry}")
            continue
        try:
            if entry.is_dir():
                shutil.rmtree(entry)
            else:
                entry.unlink()
        except OSError as error:
            print(
                f"warning: could not remove stale scratch {entry}: {error}",
                file=sys.stderr,
            )
            failed.append(entry)
        else:
            print(f"removed stale scratch {entry}")
    return failed


def cache_entries(items: dict[str, Item]) -> list[tuple[Path, Item]]:
    """Return every entry under the cache root that an item's name claims.

    The cache root is `/var/tmp` on this host, which belongs to the machine and
    not to the board, so only an entry whose name is an item's is a candidate:
    the derived `H8.144-buildcache`, and also `H8.144-mut` and `H8.144-testtmp`,
    because a lane writes its scratch beside its cache and every one of them is
    the lane's. An entry that names no item is left without a line: it is
    somebody else's, and this command does not report on the machine's disk.
    """
    return claimed_entries(items, lane_cache_root())


def sweep_lane_caches(items: dict[str, Item], *, dry_run: bool) -> list[Path]:
    """Remove every closed item's cache; return what survived.

    The backlog half of the merge's reap. A cache whose item closed before the
    board reaped one sits on disk forever, and the 175 GB that one pass of a
    shell loop reclaimed is what this replaces with a command.

    A live item's cache is kept and named. A lane that is `in-progress` or
    `in-review` may be building into it at this moment, and a cache removed
    under a build fails that lane's evidence for a reason it cannot diagnose -
    the same guard `reap_lane_cache` states, and the only place it can fail.
    `--dry-run` names what it would remove and removes nothing.
    """
    survivors: list[Path] = []
    for entry, owner in cache_entries(items):
        if owner.state != STATE_CLOSED:
            print(
                f"kept {entry}: {owner.id} is {owner.state}; a live lane's cache "
                "is not the board's to delete"
            )
            continue
        if not remove_cache(entry, dry_run=dry_run):
            survivors.append(entry)
    return survivors


def reap_abandoned_target(item: Item, worktree: Path, *, dry_run: bool) -> bool:
    """Reap an abandoned lane's derived `target/`, and keep the lane itself.

    A lane is abandoned when its item is `open` - not `in-progress` or
    `in-review`, where a build may be running - and its worktree holds no edit
    to a tracked file. What this removes is `<worktree>/target`, the derived
    build output, and nothing else: the worktree, its branch and every source
    file stay exactly where they are, so a resumed lane pays a rebuild and loses
    nothing but time. A worktree with a tracked edit never reaches here -
    `cmd_clean`'s dirty check leaves it whole - and only a human removes a
    worktree.

    The lane is named either way, so a reader can tell an abandoned lane from a
    live one: `reaped` when the build output went, `kept` when there was
    nothing to reap. A `target/` that is a symlink is refused rather than
    followed, for the reason `remove_cache` refuses one: it can point anywhere,
    and a name is not evidence that the tree at the other end is the board's.
    Returns whether nothing is left behind, so a reap that could not finish is
    counted like any other path `clean` left in place.
    """
    target = worktree / "target"
    # The symlink test comes before the exists() test, and the order is the
    # rule: exists() follows the link, so a dangling target symlink answers
    # False and takes the "no target to reap" arm - reported clean while the
    # link is still on disk. A path left behind is exactly what the return
    # value exists to report, so the refusal has to be asked first.
    if target.is_symlink():
        print(f"warning: {target} is a symlink; not reaped", file=sys.stderr)
        return False
    if not target.exists():
        print(
            f"kept {worktree}: {item.id} is open and holds no tracked edit, and "
            "there is no target to reap"
        )
        return True
    if dry_run:
        print(f"would reap {target}: {item.id} is open and holds no tracked edit")
        return True
    try:
        shutil.rmtree(target)
    except OSError as error:
        print(f"warning: could not reap {target}: {error}", file=sys.stderr)
        return False
    print(
        f"reaped {target}: {item.id} is open and holds no tracked edit; "
        "the worktree and branch are kept"
    )
    return True


def sweep_item_scratch(
    item: Item, items: dict[str, Item], *, dry_run: bool = False
) -> list[Path]:
    """Remove every scratch entry this item's name claims; return what survived.

    The landing's half of the reap. A reviewer is not an implementer and records
    nothing, so `/var/tmp/<ID>-review-*`, `/var/tmp/<ID>-r2-*` and
    `/tmp/opencode/<ID>-*` outlive every merge that does not sweep them; 130 GiB
    of exactly that was measured on 2026-12-12. Both roots are read, because a
    lane writes scratch under the scratch container and beside its cache.

    The owner is `scratch_owner`'s separator rule, so an item id that prefixes
    another (`U9`, `U9d1`) cannot claim its neighbour's path. There is no age
    gate: `stale_scratch`'s day protects a lane that may still be writing, and
    this runs after the close row is committed, so the item is closed and its
    own scratch cannot be live. A symlink is refused by `remove_cache`, never
    followed, and a removal that fails is named and counted, never a red
    landing.
    """
    survivors: list[Path] = []
    roots = [scratch_dir()]
    cache_root = lane_cache_root()
    if cache_root != roots[0]:
        roots.append(cache_root)
    for root in roots:
        for entry, _owner in claimed_entries(items, root, owner=item):
            if not remove_cache(entry, dry_run=dry_run):
                survivors.append(entry)
    return survivors


def headroom(path: Path) -> str:
    """Free and total space on the filesystem holding `path`, as one line."""
    try:
        usage = shutil.disk_usage(path)
    except OSError as error:
        msg = f"cannot read the disk headroom at {path}: {error}"
        raise CannotRunError(msg) from None
    free = usage.free / (1024**3)
    total = usage.total / (1024**3)
    return f"{free:.0f} GiB free of {total:.0f} GiB"


def is_ancestor(root: Path, sha: str, ref: str) -> bool:
    """Whether `sha` is contained in `ref`."""
    if not sha:
        return False
    return (
        run(
            ["git", "merge-base", "--is-ancestor", sha, ref], root, check=False
        ).returncode
        == 0
    )


def lane_tip(item: Item, root: Path) -> str | None:
    """Read the commit a lane worktree currently holds, or None.

    The worktree's HEAD is the lane's own tip: it is the branch's tip while the
    branch is attached, and it stays a commit when the branch is gone. The
    branch lookup is the fallback for a worktree that is missing.
    """
    worktree = lane_worktree(root, item)
    if worktree.is_dir():
        head = run(
            ["git", "-C", str(worktree), "rev-parse", "--verify", "--quiet", "HEAD"],
            root,
            check=False,
        )
        if head.returncode == 0:
            return head.stdout.strip()
    branch = item.branch or f"{INTEGRATION_BRANCH}-{item.id}"
    tip = run(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
        root,
        check=False,
    )
    if tip.returncode != 0:
        return None
    return tip.stdout.strip()


def cmd_clean(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Remove merged lane worktrees and branches, and stale scratch.

    The rule is the one `_retire_lane_worktree` applies to a landing: a lane's
    uncommitted edit to a tracked file is unreviewed work, so the lane is left
    exactly as it is and the command exits 2; untracked and ignored derivations
    are what a forced removal may discard. A lane whose work is not in `automata/dev`
    is not this command's to throw away either: its commits are work to report,
    which `doctor` names. Only a closed item's lane whose tip is already an
    ancestor of the integration branch is retired.

    The scratch sweep and the headroom line are the other half of ending a run:
    the merge deletes the worktree, but a lane's external caches outlive it, and
    the disk they filled was what killed gates. `$TMPDIR/opencode` is scanned
    for entries named for an item and older than `STALE_SCRATCH_SECONDS`, and
    the build caches of closed items are reaped from the cache root - a cache is
    the largest thing a lane leaves behind, and the 428 GB was almost entirely
    made of them. That is the backlog sweep, and it lives here rather than in a
    subcommand of its own because `crates/automata-orchestrator` classifies every
    `dispatch.py` verb and a new one is a second change this item does not
    scope; `clean` is already the command that reclaims what a lane leaves.

    A lane neither the landing nor the backlog sweep can reach is the
    **abandoned** one: its item is `open` and its worktree holds no tracked
    edit. `merge` never ran for it and `clean` must not retire it - a resumed
    lane keeps its worktree and branch - but its `target/` is derived build
    output and is the largest thing it leaves on the disk. So `clean` reaps
    exactly that and says so, and the worktree, the branch and every source file
    stay. An `in-progress` or `in-review` lane is never touched: a build may be
    running, and a `target/` removed under it fails that lane's evidence.

    `--dry-run` names everything it would remove - worktrees, branches, scratch,
    caches, an abandoned lane's `target/` - and removes nothing. It exits 0: a
    preview that failed because the workspace is not clean would be the wrong
    answer to the question it asks.

    Exit 2 means something is stuck: a dirty lane, an unmerged branch, a
    removal that failed, or a worktree with no matching item was left in place
    and named. A lane kept because it is live is the normal state after every
    merge, so it prints its line and does not set the code - an exit that fires
    on the expected case is one a reader learns to ignore. A clean exit 0 means
    the command removed everything it could prove was landed and stale.
    """
    dry_run = bool(args.dry_run)
    root = repo_root()
    require_git(root)
    # `git branch -d` proves containment against HEAD, not against `automata/dev`, so
    # the delete runs where `automata/dev` is checked out: the coordinator worktree.
    coord = coord_worktree(root)
    branch_base = coord if coord.is_dir() else root
    left: list[str] = []
    has_integration = (
        run(
            ["git", "rev-parse", "--verify", "--quiet", INTEGRATION_BRANCH],
            root,
            check=False,
        ).returncode
        == 0
    )
    known: set[Path] = set()
    for item in sorted(items.values(), key=lambda entry: entry.id):
        branch = item.branch or f"{INTEGRATION_BRANCH}-{item.id}"
        worktree = lane_worktree(root, item)
        known.add(worktree)
        branch_tip = run(
            ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
            root,
            check=False,
        )
        branch_sha = branch_tip.stdout.strip() if branch_tip.returncode == 0 else None
        if not worktree.exists() and branch_sha is None:
            continue
        if worktree.exists() and _lane_holds_tracked_edits(worktree):
            print(f"dirty {worktree}: a tracked edit is unreviewed work; left in place")
            left.append(f"{item.id} (dirty)")
            continue
        if worktree.exists() and item.state == STATE_OPEN:
            # An abandoned lane: the item is open (not a build that may be
            # running) and its worktree holds no tracked edit (the dirty check
            # above left any such lane whole). Only the derived `target/` is
            # reaped; the worktree, its branch and every source file stay, so a
            # resumed lane pays a rebuild and nothing else. This is not a lane
            # left "in place" in the sense that reds the run: the board has done
            # what it can with it, and a target that could not be reaped is the
            # only survivor it counts.
            if not reap_abandoned_target(item, worktree, dry_run=dry_run):
                left.append(f"{item.id} (target)")
            continue
        if worktree.exists() and item.state != STATE_CLOSED:
            print(
                f"kept {item.id}: the lane is {item.state}, not closed; "
                "clean does not retire live work"
            )
            # A live lane is correctly kept, not a stuck one: it prints its
            # line and does not set the exit code, or every post-merge run
            # would exit 2 for the normal case and train a reader to ignore it.
            continue
        if worktree.exists():
            tip = lane_tip(item, root)
            if not has_integration or not is_ancestor(
                root, tip or "", INTEGRATION_BRANCH
            ):
                print(
                    f"kept {item.id}: {worktree} holds work that is not in "
                    f"{INTEGRATION_BRANCH}"
                )
                left.append(f"{item.id} (unmerged)")
                continue
            if dry_run:
                print(f"would remove worktree {worktree}")
            else:
                removed = run(
                    ["git", "worktree", "remove", str(worktree)], root, check=False
                )
                if removed.returncode != 0:
                    # The tracked-edit check above is what makes this safe:
                    # forcing discards only untracked and ignored files.
                    removed = run(
                        ["git", "worktree", "remove", "--force", str(worktree)],
                        root,
                        check=False,
                    )
                if removed.returncode != 0:
                    print(
                        f"warning: {worktree} was not removed: "
                        f"{removed.stderr.strip()}",
                        file=sys.stderr,
                    )
                    left.append(f"{item.id} (worktree)")
                    continue
                print(f"removed worktree {worktree}")
                run(["git", "worktree", "prune"], root, check=False)
        if branch_sha is None:
            continue
        if item.state != STATE_CLOSED:
            print(
                f"kept {branch}: {item.id} is {item.state}; its branch is not "
                "clean's to delete"
            )
            # Correctly kept, like the worktree above: not a stuck path.
            continue
        if not has_integration or not is_ancestor(root, branch_sha, INTEGRATION_BRANCH):
            print(
                f"kept {branch}: it holds commits that are not in {INTEGRATION_BRANCH}"
            )
            left.append(f"{branch} (unmerged)")
            continue
        if dry_run:
            print(f"would remove branch {branch}")
            continue
        deleted = run(["git", "branch", "-d", branch], branch_base, check=False)
        still = run(
            ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
            root,
            check=False,
        )
        if deleted.returncode != 0 and still.returncode == 0:
            print(
                f"warning: {branch} was not deleted: {deleted.stderr.strip()}",
                file=sys.stderr,
            )
            left.append(f"{branch} (branch)")
        else:
            print(f"removed branch {branch}")
    worktrees = worktrees_dir(root)
    if worktrees.is_dir():
        for entry in sorted(worktrees.iterdir()):
            if not entry.is_dir() or entry in known:
                continue
            if entry.name == "coord" or entry.name.startswith(("review-", "resolve-")):
                continue
            print(f"kept {entry}: worktree with no matching item")
            left.append(f"{entry.name} (no item)")
    left.extend(f"{entry} (scratch)" for entry in sweep_scratch(items, dry_run=dry_run))
    left.extend(
        f"{entry} (build cache)" for entry in sweep_lane_caches(items, dry_run=dry_run)
    )
    print(f"disk: {headroom(root)}")
    if dry_run:
        print("clean: --dry-run named what it would remove and removed nothing")
        return 0
    if left:
        print(
            f"clean: {len(left)} path(s) left in place; the workspace is not clean",
            file=sys.stderr,
        )
        return 2
    print("clean: nothing merged or stale is left")
    return 0


def gate_holder(root: Path) -> str | None:
    """Return the holder of the workspace gate lock, or None when no gate is live.

    The lock is advisory and the kernel releases it when the holder dies, so a
    successful non-blocking acquire is proof no process is running a gate. A
    lock file with no holder is left by a crashed gate and is not live.
    """
    lock = gate_lock_path(root)
    if not lock.exists():
        return None
    try:
        fd = os.open(lock, os.O_RDONLY)
    except OSError:
        return None
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return _gate_holder(lock)
        finally:
            with contextlib.suppress(OSError):
                fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)
    return None


def close_board(items: dict[str, Item]) -> int:
    """Commit every board row the run is still carrying; return how many.

    A command that writes a row commits it, but `start`, `abandon`, `attest` and
    `bootstrap` leave their transition in the worktree for the next board commit
    to carry. Ending a run on that tree is how a row lands under the next
    command's message, so `finish` commits it here under its own generated
    message. A tree with no checker writes nothing and says so, for the same
    reason every other transition does: no message is committed unless a gate
    judged it.

    The commit happens in `board_root()`, the worktree whose branch owns the
    rows - on this tree the coordinator worktree, not `repo_root()`. The main
    worktree's board is the release line's copy, so committing there reports
    every row committed while the coordinator worktree stays dirty; that is the
    failure this command exists to prevent, and it is the one a test with
    `tracked_board_fixture` pins.
    """
    board = board_root()
    require_git(board)
    sync_epics(items)
    dirty = dirty_board_rows(board)
    if not dirty:
        print("board: every row is already committed")
        return 0
    checker = commit_checker(board)
    if checker is None:
        print(
            f"board: {len(dirty)} row(s) left uncommitted: {board} has no "
            "scripts/check-commit-msg, so the message has no gate"
        )
        return len(dirty)
    message = (
        "chore(board): finish the run\n"
        "\n"
        f"The board carries {len(dirty)} outstanding row(s) before the run ends.\n"
        "Committing them here leaves the next command a tree with no uncommitted\n"
        "transition.\n"
    )
    check_board_message(board, checker, "finish", message)
    commit_board_rows(board, "finish", message, Path(board_rel(board)), dirty)
    print(f"board: committed {len(dirty)} outstanding row(s)")
    return len(dirty)


def suspend_host() -> None:
    """Ask the host to suspend, and refuse by name when the tool cannot.

    `AUTOMATA_SYSTEMCTL_BIN` names the binary, the same shape `AUTOMATA_COORD` gives the
    graph helper: a test can prove the request is made without suspending the
    machine that runs it, and an operator on a host with `loginctl` can point it
    there. It is only reached with `--suspend`.
    """
    binary = os.environ.get("AUTOMATA_SYSTEMCTL_BIN", "systemctl")
    if shutil.which(binary) is None:
        msg = f"{binary} is not on PATH, so `--suspend` cannot suspend the host"
        raise CannotRunError(msg)
    proc = subprocess.run(
        [binary, "suspend"], capture_output=True, text=True, check=False
    )
    if proc.returncode != 0:
        msg = f"{binary} suspend exited {proc.returncode}: {proc.stderr.strip()}"
        raise CannotRunError(msg)


def cmd_finish(items: dict[str, Item], args: argparse.Namespace) -> int:
    """End a run: refuse live work, commit the board, print the digest.

    Nothing may be writing when the run ends. A gate holds the workspace lock
    while it runs, a landing holds `MERGE_HEAD` until it commits or aborts, and
    an `in-progress` item is a lane with an implementer on it. Suspending over
    any of the three loses work or leaves the board and the tree disagreeing,
    so each is refused by name before the board is touched.

    What remains is bookkeeping the coordinator used to retype: commit the rows
    the board is carrying, print the digest, and suspend only when the caller
    asked for it. A suspend is never implied by a successful finish.
    """
    _refuse_mid_merge("finish")
    root = repo_root()
    require_git(root)
    holder = gate_holder(root)
    if holder is not None:
        msg = "BOARD_GATE_LIVE"
        raise BoardError(
            msg,
            f"a gate is running under {holder}; finish would end the run over it",
            "wait for the gate to finish, or kill it by name and let the next "
            "one take the lock",
        )
    live = [
        item.id
        for item in items.values()
        if item.state == STATE_IN_PROGRESS and item.kind != "epic"
    ]
    if live:
        msg = "BOARD_LANE_LIVE"
        raise BoardError(
            msg,
            f"{len(live)} lane(s) are still in-progress: {' '.join(sorted(live))}",
            "a live lane is work in flight; report, abandon or merge it before "
            "finishing the run",
        )
    close_board(items)
    counts: dict[str, int] = {}
    for item in items.values():
        counts[item.state] = counts.get(item.state, 0) + 1
    summary = ", ".join(f"{name}={counts[name]}" for name in STATES if name in counts)
    coord = coord_worktree(root)
    head_base = coord if coord.is_dir() else root
    head = run(
        ["git", "-C", str(head_base), "rev-parse", "--short", "HEAD"],
        root,
        check=False,
    ).stdout.strip()
    subject = run(
        ["git", "-C", str(head_base), "log", "-1", "--format=%s"],
        root,
        check=False,
    ).stdout.strip()
    print(f"board: {len(items)} items: {summary}")
    where = INTEGRATION_BRANCH if coord.is_dir() else "HEAD"
    print(f"head: {where} at {head} {subject}")
    print(f"disk: {headroom(root)}")
    if args.suspend:
        print("suspend: requested")
        suspend_host()
        print("suspend: sent")
    else:
        print("suspend: not requested (pass --suspend to suspend the host)")
    return 0


def cmd_waves(items: dict[str, Item], args: argparse.Namespace) -> int:
    """Project how many waves remain, assuming the running lanes finish.

    A wave projection is a forward-looking number, so it is computed from the
    machine's *capacity*, not from the lanes free right now. Using the free
    count made this command report "0 waves remain at 0 lanes" whenever more
    lanes were running than the cap - a projection that says there is nothing
    left to do because the machine is busy is worse than no projection, and it
    reads as if the board were empty.
    """
    running = sum(
        1
        for item in items.values()
        if item.state == STATE_IN_PROGRESS and item.kind != "epic"
    )
    capacity = available_lanes(args.lanes, args.max_subagents, 0)
    free_now = available_lanes(args.lanes, args.max_subagents, running)
    waves = remaining_waves(items, capacity)
    print(
        f"{len(waves)} waves remain at {capacity} lanes "
        f"({free_now} free now, {running} running)"
    )
    for index, wave in enumerate(waves, start=1):
        print(f"  wave {index:>2}: {' '.join(wave)}")
    return 0


def lane_activity(item: Item, root: Path) -> tuple[int, int, float | None]:
    """How much evidence there is that something is working on this lane.

    Returns `(commits_ahead, uncommitted, seconds_since_activity)`.

    The board cannot ask "is an agent alive" - it has no handle on one. What it
    can ask is whether the lane has left a mark: a commit ahead of the
    integration branch, an uncommitted change, or a file touched recently. A
    lane with none of the three is not working, whatever its state field says.

    This exists because the state field lied. Four items sat `in-progress` with
    zero commits and zero uncommitted files for half an hour: `start` creates a
    worktree and flips the state, and nothing tied either to an agent actually
    running. The count of `in-progress` items is used to compute lane capacity,
    so four phantoms made the board believe it was four lanes busier than it
    was, and the report to the owner said five lanes were running when one was.
    """
    worktree = lane_worktree(root, item) if item.worktree is not None else None
    if worktree is None or not worktree.is_dir():
        return 0, 0, None

    commits_ahead = 0
    ahead_of = f"{INTEGRATION_BRANCH}..HEAD"
    try:
        result = subprocess.run(
            ["git", "-C", str(worktree), "rev-list", "--count", ahead_of],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if result.returncode == 0:
            commits_ahead = int(result.stdout.strip() or 0)
    except OSError, subprocess.SubprocessError, ValueError:
        commits_ahead = 0

    uncommitted = 0
    try:
        result = subprocess.run(
            ["git", "-C", str(worktree), "status", "--porcelain"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if result.returncode == 0:
            uncommitted = len(
                [line for line in result.stdout.splitlines() if line.strip()]
            )
    except OSError, subprocess.SubprocessError:
        uncommitted = 0

    # The newest mtime anywhere in the worktree, `target/` excluded: a build
    # touches thousands of files that say nothing about whether a person or an
    # agent is still thinking about the item.
    newest = 0.0
    for directory, subdirectories, files in os.walk(worktree):
        subdirectories[:] = [
            name for name in subdirectories if name not in ("target", ".git")
        ]
        for name in files:
            try:
                stamp = (Path(directory) / name).stat().st_mtime
            except OSError:
                continue
            newest = max(newest, stamp)
    since = None if newest == 0.0 else max(0.0, time.time() - newest)
    return commits_ahead, uncommitted, since


# A lane that has left no mark for this long is reported as stale. Generous on
# purpose: a lane reading a large crate and thinking has no reason to touch a
# file, so the threshold has to be well past a plausible silent stretch.
STALE_LANE_SECONDS = 45 * 60


def landed_lane_branch(item: Item, root: Path, first_parent: set[str]) -> str | None:
    """Return the item's lane branch when its work already landed on automata/dev.

    `merge` deletes the branch after it closes the item, so a surviving branch
    whose tip is in `automata/dev` is the mark of a merge that landed behind the
    board's back - the state `reconcile` repairs. "The tip is an ancestor of
    `automata/dev`" alone would call every untouched lane merged: a branch that has
    not committed sits on `automata/dev`'s first-parent line, and only a `--no-ff`
    merge leaves the lane tip as a second parent. That difference is the check.
    """
    branch = item.branch or f"{INTEGRATION_BRANCH}-{item.id}"
    tip = run(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/heads/{branch}"],
        root,
        check=False,
    )
    if tip.returncode != 0:
        return None
    sha = tip.stdout.strip()
    if not sha or sha in first_parent:
        return None
    merged = run(
        ["git", "merge-base", "--is-ancestor", sha, INTEGRATION_BRANCH],
        root,
        check=False,
    )
    if merged.returncode != 0:
        return None
    return branch


def cmd_doctor(items: dict[str, Item], _args: argparse.Namespace) -> int:
    """Check the board against the tree, and report what does not hold."""
    problems = check_graph(items)
    root = repo_root()
    if not (root / ".git").exists():
        problems.append("not a git repository; F0.1 has not run")
    open_lane_paths: set[Path] = set()
    for item in items.values():
        present = bool(item.worktree) and (root / item.worktree).exists()
        if item.state == STATE_CLOSED:
            # A closed item was merged by someone who believed a reviewer had
            # passed it. `reviewer` is what makes that belief checkable, and its
            # absence is reported rather than assumed: 48 items closed before the
            # field existed, every one of them on the coordinator's own verdict.
            # An epic is the exception: it has no verdict of its own, and its
            # children carry the reviews that closed them. So is a withdrawn
            # item: `close` is the transition that has no review in it, so a
            # cancelled or superseded row has no reviewer to record, and asking
            # it for one reported 16 rows of drift the board could not have.
            if item.outcome == "done" and item.reviewer is None and item.kind != "epic":
                problems.append(
                    f"{item.id}: closed with no reviewer recorded; the verdict "
                    "was the coordinator's own, which is not a review"
                )
            # A closed item's worktree is removed by the merge. One that is
            # still on disk is leftover state, not a lane.
            if present:
                problems.append(f"{item.id}: closed but {item.worktree} still exists")
            # A merge or close deletes the external resources the lane tracked.
            # One still on disk is a cleanup that failed, and a cleanup that
            # fails silently is how 50 GiB of build cache sat on the root.
            for raw in item.resources:
                if Path(raw).exists():
                    problems.append(
                        f"{item.id}: closed but tracked resource {raw} still exists"
                    )
        elif item.state == STATE_OPEN:
            # An open item with a lane still on disk is the shape a blocked
            # report leaves behind: the row says nobody holds the work, and
            # the worktree says somebody may. `report --blocked` removes the
            # `worktree` field (validate forbids it on open), so the lane is
            # resolved from the branch it still records, or from the default
            # path. The two readings need opposite answers - adopt a live lane,
            # remove a dead one - and nothing in git can tell them apart, so
            # the command names both and leaves the judgment to a human.
            lane = lane_worktree(root, item)
            if lane.exists():
                open_lane_paths.add(lane.resolve())
                shown = item.worktree or str(lane.relative_to(root))
                problems.append(
                    f"{item.id}: open but its worktree {shown} still exists; "
                    "either a lane is running and the board does not know it, "
                    "or the lane died and the worktree is stale; only a human "
                    "can tell which (a live lane is adopted by "
                    f"`dispatch.py start {item.id} --unblock`; a dead one must "
                    "be removed by hand)"
                )
        elif item.state in (STATE_IN_PROGRESS, STATE_IN_REVIEW):
            if item.worktree is not None and not present:
                problems.append(
                    f"{item.id}: {item.state} but {item.worktree} is missing"
                )
                continue
            # A lane past `STALE_LANE_SECONDS` is dead in one of three ways, and
            # each has a different repair. Commits ahead of `automata/dev` are work
            # that was finished and never reported - P1.8k sat that way for
            # three hours - so the message names the tip and the `report`
            # command. No commit and no uncommitted file is an empty lane that
            # was abandoned without saying so, and `abandon` is the repair. A
            # lane holding only uncommitted files is work too; it is not
            # `abandon`'s to discard, so it is named and left alone.
            if item.state == STATE_IN_PROGRESS and present:
                ahead, uncommitted, since = lane_activity(item, root)
                if since is not None and since > STALE_LANE_SECONDS:
                    minutes = int(since // 60)
                    if ahead > 0:
                        tip = lane_tip(item, root)
                        where = tip[:8] if tip is not None else "an unknown commit"
                        command = (
                            f"`dispatch.py report {item.id} --commit {tip}`"
                            if tip is not None
                            else f"`dispatch.py report {item.id} --commit <sha>`"
                        )
                        extra = (
                            f" and {uncommitted} uncommitted file(s)"
                            if uncommitted
                            else ""
                        )
                        problems.append(
                            f"{item.id}: in-progress but the lane holds {ahead} "
                            f"commit(s) ahead of {INTEGRATION_BRANCH} at "
                            f"{where}{extra}, idle "
                            f"{minutes} min; that is work to report at its tip "
                            f"(run {command})"
                        )
                    elif uncommitted == 0:
                        problems.append(
                            f"{item.id}: in-progress but the lane has no commit "
                            f"ahead of {INTEGRATION_BRANCH} and has been idle "
                            f"{minutes} min; "
                            f"it is empty and abandoned "
                            f"(run `dispatch.py abandon {item.id}`)"
                        )
                    else:
                        problems.append(
                            f"{item.id}: in-progress but the lane has "
                            f"{uncommitted} uncommitted file(s) and has been idle "
                            f"{minutes} min; that is work, not an abandoned lane "
                            f"(commit it and report it)"
                        )
    # A closed item's build cache is derived rather than a field, so this counts
    # it with the same one function the teardown and the sweep read. It is one
    # problem and not one per item: every survivor has the same repair, `clean`,
    # and a board carrying a year of backlog would otherwise put hundreds of
    # lines into the digest `wave.sh` prints every turn.
    leftover_caches = sorted(
        {
            owner.id
            for _entry, owner in cache_entries(items)
            if owner.state == STATE_CLOSED
        }
    )
    if leftover_caches:
        named = ", ".join(leftover_caches[:DOCTOR_NAMES])
        more = "" if len(leftover_caches) <= DOCTOR_NAMES else ", ..."
        problems.append(
            f"{len(leftover_caches)} closed item(s) still have a build cache or "
            f"scratch under {lane_cache_root()} ({named}{more}); run "
            f"`dispatch.py clean`"
        )
    worktrees = worktrees_dir(root)
    if worktrees.is_dir():
        known = {
            Path(item.worktree).name
            for item in items.values()
            if item.worktree is not None
        }
        for entry in worktrees.iterdir():
            if not entry.is_dir() or entry.name in known:
                continue
            # An open item's lane was already named by the drift above, with
            # the readings that make it actionable; repeating it here as an
            # ownerless worktree would say less about the same directory.
            if entry.resolve() in open_lane_paths:
                continue
            # `coord` is the integration checkout, not a lane. `review-<ID>` is
            # the detached checkout a reviewer reads the frozen commit in;
            # `resolve-<ID>` is the lane a resolver builds a conflict resolution
            # on. Both are transient by construction, so neither is drift while
            # it exists - but a resolve worktree for an item with no recorded
            # conflict is not a resolver's, it is leftover state with a name that
            # looks official.
            if entry.name == "coord":
                continue
            if (
                entry.name.startswith("review-")
                and entry.name[len("review-") :] in items
            ):
                continue
            if entry.name.startswith("resolve-"):
                owner = entry.name[len("resolve-") :]
                if owner in items and items[owner].merge_attempt is not None:
                    continue
            problems.append(f"{entry.name}: worktree with no matching item")
    # A branch that landed while its item is still in flight is the third drift
    # the command exists for: the work is on automata/dev and the board says it is
    # not done. `merge` normally closes the item and deletes the branch in one
    # command, so this is what a merge that stopped halfway leaves behind, and
    # `reconcile` is the repair. Closed items are skipped: a cancelled item's
    # branch is not a landing the outcome should have recorded.
    integration = run(
        ["git", "rev-parse", "--verify", "--quiet", INTEGRATION_BRANCH],
        root,
        check=False,
    )
    if integration.returncode == 0:
        first_parent = set(
            run(
                ["git", "rev-list", "--first-parent", INTEGRATION_BRANCH],
                root,
                check=False,
            ).stdout.split()
        )
        for item in items.values():
            if item.state == STATE_CLOSED:
                continue
            branch = landed_lane_branch(item, root, first_parent)
            if branch is not None:
                problems.append(
                    f"{item.id}: {branch} is merged into {INTEGRATION_BRANCH} but "
                    f"the item is {item.state}, not closed as done "
                    f"(run `dispatch.py reconcile {item.id}`)"
                )
    if problems:
        for problem in problems:
            print(f"DRIFT {problem}", file=sys.stderr)
        return 1
    print("ok: no drift")
    return 0


# ---------------------------------------------------------------------- main


def build_parser() -> argparse.ArgumentParser:
    """Build the argument parser every subcommand is dispatched from."""
    parser = argparse.ArgumentParser(
        prog="dispatch.py",
        description="Deterministic board tool for the automata work graph.",
    )
    parser.add_argument(
        "--todo-dir",
        default=None,
        help=f"override the todo directory (default: <repo>/{WORKSPACE_DIR}/todo)",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("validate", help="check the item graph").set_defaults(
        func=cmd_validate
    )
    kinds = sub.add_parser(
        "kinds", help="count the board by kind, and the files that omit it"
    )
    kinds.add_argument("--json", action="store_true")
    kinds.set_defaults(func=cmd_kinds)
    status = sub.add_parser("status", help="print the board")
    status.add_argument("--json", action="store_true")
    status.set_defaults(func=cmd_status)
    sub.add_parser("doctor", help="report drift").set_defaults(func=cmd_doctor)

    plan = sub.add_parser("plan", help="compute the next wave")
    plan.add_argument("--json", action="store_true")
    plan.add_argument("--lanes", type=int, default=None)
    plan.add_argument("--max-subagents", type=int, default=4)
    plan.add_argument("--budget", type=int, default=None, help="available work credits")
    plan.add_argument(
        "--lanes-read",
        action="store_true",
        help="return the lane count, the free lanes and why none is free, and no wave",
    )
    plan.set_defaults(func=cmd_plan)

    waves = sub.add_parser("waves", help="print remaining waves")
    waves.add_argument("--lanes", type=int, default=None)
    waves.add_argument("--max-subagents", type=int, default=4)
    waves.set_defaults(func=cmd_waves)

    next_cmd = sub.add_parser(
        "next", help="print the wave and the brief command for each item"
    )
    next_cmd.add_argument("--lanes", type=int, default=None)
    next_cmd.add_argument("--max-subagents", type=int, default=4)
    next_cmd.add_argument(
        "--budget", type=int, default=None, help="available work credits"
    )
    next_cmd.set_defaults(func=cmd_next)
    index = sub.add_parser(
        "index",
        help="check INDEX.md's item tables against the items, or regenerate them",
    )
    mode = index.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--check",
        action="store_true",
        help="refuse the first row that disagrees with its item file",
    )
    mode.add_argument(
        "--write",
        action="store_true",
        help="regenerate every item row from the item files, in place",
    )
    index.set_defaults(func=cmd_index)

    start = sub.add_parser("start", help="create the worktree")
    start.add_argument("id")
    start.add_argument(
        "--unblock",
        action="store_true",
        help="start a blocked item whose obstacle the coordinator has resolved",
    )
    start.set_defaults(func=cmd_start)

    abandon = sub.add_parser("abandon", help="return a lane with no work on it to open")
    abandon.add_argument("id")
    abandon.set_defaults(func=cmd_abandon)

    report = sub.add_parser("report", help="record an implementer report")
    report.add_argument("id")
    report.add_argument("--commit", default=None)
    report.add_argument("--blocked", default=None)
    report.add_argument("--evidence", default=None)
    report.add_argument(
        "--resource",
        action="append",
        default=[],
        metavar="PATH",
        help="an external scratch path this lane used; repeatable and removed on merge",
    )
    report.set_defaults(func=cmd_report)

    review = sub.add_parser("review", help="record a reviewer verdict")
    review.add_argument("id")
    review.add_argument("--verdict", required=True, choices=list(VERDICTS))
    review.add_argument("--findings", default=None)
    review.add_argument(
        "--reviewer",
        required=True,
        help="the reviewer session that issued this verdict",
    )
    review.add_argument(
        "--commit",
        default=None,
        help="the commit reviewed when it is not the one already frozen: the "
        "resolution of a recorded landing conflict",
    )
    review.set_defaults(func=cmd_review)

    merge = sub.add_parser("merge", help="merge, gate, close, clean up")
    merge.add_argument("id")
    merge.add_argument("--gate", default=None)
    merge.add_argument(
        "--detected-commit",
        default=None,
        help="the reviewed commit a lander's landing conflict was detected on: "
        "the board reproduces the conflict, records the same attempt and "
        "refuses a mismatch",
    )
    merge.add_argument(
        "--detected-path",
        action="append",
        default=None,
        help="one path the lander reported unmerged; repeat for every path",
    )
    merge.set_defaults(func=cmd_merge)

    bootstrap = sub.add_parser(
        "bootstrap",
        help="close the item that created the repository (legal once, only)",
    )
    bootstrap.add_argument("id")
    bootstrap.add_argument("--commit", required=True)
    bootstrap.set_defaults(func=cmd_bootstrap)

    reconcile = sub.add_parser(
        "reconcile",
        help="close an item whose reviewed work already landed",
    )
    reconcile.add_argument("id")
    reconcile.add_argument("--merge-commit", default=None)
    reconcile.add_argument("--gate", default=None)
    reconcile.set_defaults(func=cmd_reconcile)

    attest = sub.add_parser(
        "attest", help="record a reviewer's pass on work that already landed"
    )
    attest.add_argument("id")
    attest.add_argument("--verdict", required=True, choices=["pass"])
    attest.add_argument("--reviewer", required=True)
    attest.add_argument("--note", required=True)
    attest.set_defaults(func=cmd_attest)

    reopen = sub.add_parser(
        "reopen", help="return a closed item to in-progress with a finding"
    )
    reopen.add_argument("id")
    reopen.add_argument("--findings", required=True)
    reopen.add_argument("--reviewer", required=True)
    reopen.set_defaults(func=cmd_reopen)

    close = sub.add_parser("close", help="close without merging")
    close.add_argument("id")
    close.add_argument(
        "--outcome",
        required=True,
        help="cancelled or superseded; `done` is refused except on an audit, "
        "which lands no code and closes on its verdict",
    )
    close.add_argument("--reason", default=None)
    close.set_defaults(func=cmd_close)

    clean = sub.add_parser(
        "clean", help="remove merged lanes and stale scratch; refuse a dirty lane"
    )
    clean.add_argument(
        "--dry-run",
        action="store_true",
        help="name everything it would remove and remove nothing",
    )
    clean.set_defaults(func=cmd_clean)

    finish = sub.add_parser(
        "finish", help="end a run: refuse live work, commit the board, print the digest"
    )
    finish.add_argument(
        "--suspend",
        action="store_true",
        help="suspend the host after the digest; never implied by a clean finish",
    )
    finish.set_defaults(func=cmd_finish)

    return parser


def main(argv: list[str]) -> int:
    """Dispatch one subcommand; return the exit code it answers with."""
    args = build_parser().parse_args(argv)
    try:
        if args.todo_dir:
            todo_dir = Path(args.todo_dir).resolve()
        elif args.command == "index":
            # The schedule is a property of the tree it describes, and the
            # board test checks the tree it runs in - the same reason the
            # offline gate passes `--todo-dir` to `validate`. `board_root()`
            # would make a lane rewrite the coordinator's checkout instead of
            # its own, and the lane's gate would never see the table it lands.
            todo_dir = board_dir(board_script_root())
        else:
            todo_dir = board_dir(board_root())
        items = load_board(todo_dir)
        # `index` is the one command that reads the board it describes rather
        # than the authoritative one; keep the resolved path so it does not
        # re-resolve to a different worktree.
        args.todo_dir = str(todo_dir)
        # `argparse` stores the command as `Any`, so the exit code it answers
        # with is named as the int every `cmd_*` returns.
        result = int(args.func(items, args))
        if result == 0 and args.command in MUTATING_COMMANDS:
            # A child's transition changes the contract above it. A command
            # that commits its own row syncs and stages the epic before that
            # commit (`commit_transition`), so the tree the commit records is
            # the tree the pre-commit hook validated; this call covers the
            # commands that do not commit a row and is a no-op for the rest.
            # It runs only after the command succeeded, so a refusal leaves
            # the board untouched, and a read-only command never repairs a
            # hand edit.
            sync_epics(items)
    except BoardError as error:
        print(f"{error.code}: {error.message}", file=sys.stderr)
        if error.hint:
            print(f"hint: {error.hint}", file=sys.stderr)
        return 1
    except CannotRunError as error:
        print(f"cannot run: {error}", file=sys.stderr)
        return 2
    else:
        return result


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
