#!/usr/bin/env python3
"""Tests for the workspace's workflow documents.

The typed graph is `automata_plan::workflow`'s: it owns the node kinds, the actions,
the conditions, the bounds and the DAG rules, and `cargo test -p automata-plan --
workflow` proves them. What Rust cannot answer is whether the *names* a workflow
writes exist in this repository, because the crate reads no filesystem: the
catalog is an argument there.

The board and audit documents landed with A6.20b and the executor's golden
test; this checker runs their own cases and still exercises its refusals on an
inline probe, because a checker nobody has watched refuse is a checker that may
be refusing nothing:

- a script's command must be a real program under `scripts/`, and a
  `dispatch.py` command must be a subcommand `dispatch.py` accepts;
- a record is a node with no kind, a label and no work; a human node has a
  human action whose answers are a non-empty closed set, and a condition on its
  output names one of those answers;
- a gate must be a real file under `scripts/gates/`;
- a skill must have `<workspace>/skills/<name>/SKILL.toml`;
- an agent role must be one of `automata-roles`' four `RoleId` values;
- a node's `state`, when it has one, must be one of `dispatch.STATES`;
- an edge endpoint must be a node;
- and, when the board is present, its transitions are the board's: start moves
  `open -> in-progress`, report moves `in-progress -> in-review`, the reviewer's
  fail returns to work with no invented bound, merge closes and runs the gate on
  the merged tree, a landing conflict is `merge_attempt`, and the audit route is
  the shorter one.

The audit's transitions and its cancelled/superseded close are checked against
`dispatch.py`, and the documents' own cases run because the documents are
present. The refusals are tested, because a checker nobody has watched refuse is
a checker that may be refusing nothing.

Usage
    python3 scripts/coord/workflow_test.py [-v]

Exit codes
    0  all cases pass
    1  a case failed
    2  the tests could not run
"""

from __future__ import annotations

import argparse
import ast
import copy
import re
import sys
import tomllib
import traceback
from pathlib import Path
from typing import TYPE_CHECKING, Any

from workspace import workspace_dir

if TYPE_CHECKING:
    from collections.abc import Callable

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
# The workspace name is resolved by `workspace.py`, the one implementation of
# it. None means `.automata` is absent, which `main` reports as a cannot-run rather
# than reading `.` as an empty tree. The two paths below are set from it once
# main has ruled the absence out.
WORKSPACE = workspace_dir(ROOT)
# Both are read by the cases, and `main` refuses an absent workspace before one
# runs, so the sentinel is never read: naming it here keeps every case free of a
# `None` check that cannot fail.
_ABSENT = ROOT / "no-workspace"
WORKFLOWS = (WORKSPACE or _ABSENT) / "workflows"
SKILLS = (WORKSPACE or _ABSENT) / "skills"
DISPATCH = HERE / "dispatch.py"
ROLES = ROOT / "crates" / "automata-roles" / "src" / "role.rs"

# Where a script command's program may live, relative to the repository root.
COMMAND_DIRECTORIES = ("scripts/coord", "scripts", "scripts/gates")

VERBOSE = False


# -------------------------------------------------------------------- the sources


def dispatch_verbs() -> set[str]:
    """Read the subcommands `dispatch.py` declares, from its source."""
    tree = ast.parse(DISPATCH.read_text(encoding="utf-8"))
    verbs: set[str] = set()
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        function = node.func
        if not isinstance(function, ast.Attribute) or function.attr != "add_parser":
            continue
        if node.args and isinstance(node.args[0], ast.Constant):
            value = node.args[0].value
            if isinstance(value, str):
                verbs.add(value)
    return verbs


def commands() -> set[str]:
    """Return the program names a script node may name, as written in a document."""
    names: set[str] = set()
    for directory in COMMAND_DIRECTORIES:
        base = ROOT / directory
        if not base.is_dir():
            continue
        for path in base.glob("*.py"):
            names.add(path.name)
            names.add(f"{directory}/{path.name}")
    return names


def states() -> tuple[str, ...]:
    """Read the four board states from the board rather than a second copy."""
    if str(HERE) not in sys.path:
        sys.path.insert(0, str(HERE))
    try:
        import dispatch
    except ImportError as error:
        raise SystemExit(f"cannot import scripts/coord/dispatch.py: {error}") from error
    return tuple(dispatch.STATES)


def roles() -> set[str]:
    """Read the four `RoleId` names from `automata-roles`' source."""
    text = ROLES.read_text(encoding="utf-8")
    return set(re.findall(r'Self::[A-Za-z]+ => "([a-z]+)"', text))


# --------------------------------------------------------------- document access


def load(path: Path) -> dict[str, Any]:
    """Parse one workflow document."""
    with path.open("rb") as handle:
        return tomllib.load(handle)


def nodes(document: dict[str, Any]) -> dict[str, Any]:
    value = document.get("nodes")
    return value if isinstance(value, dict) else {}


def node(document: dict[str, Any], name: str) -> dict[str, Any] | None:
    value = nodes(document).get(name)
    return value if isinstance(value, dict) else None


def edges(document: dict[str, Any]) -> list[Any]:
    value = document.get("edges")
    return value if isinstance(value, list) else []


def edge(document: dict[str, Any], source: str, name: str) -> dict[str, Any] | None:
    for candidate in edges(document):
        if (
            isinstance(candidate, dict)
            and candidate.get("from") == source
            and candidate.get("name") == name
        ):
            return candidate
    return None


def target(document: dict[str, Any], source: str, name: str) -> str | None:
    found = edge(document, source, name)
    if found is None:
        return None
    to = found.get("to")
    return to if isinstance(to, str) else None


def actions(item: dict[str, Any]) -> list[Any]:
    value = item.get("on_enter", item.get("on_transition", []))
    return value if isinstance(value, list) else []


def kind_of(item: dict[str, Any]) -> str | None:
    kind = item.get("kind")
    return kind if isinstance(kind, str) else None


def agent_roles(item: dict[str, Any]) -> list[str]:
    """Every role an item names: its kind table and its agent actions."""
    found: list[str] = []
    if kind_of(item) == "agent" and isinstance(item.get("role"), str):
        found.append(item["role"])
    for action in actions(item):
        agent = action.get("agent") if isinstance(action, dict) else None
        if isinstance(agent, dict) and isinstance(agent.get("role"), str):
            found.append(agent["role"])
    return found


def skills_of(item: dict[str, Any]) -> list[str]:
    """Every skill an item names: its kind table and its agent actions."""
    found: list[str] = []
    if isinstance(item.get("skills"), list):
        found.extend(skill for skill in item["skills"] if isinstance(skill, str))
    for action in actions(item):
        agent = action.get("agent") if isinstance(action, dict) else None
        if isinstance(agent, dict) and isinstance(agent.get("skills"), list):
            found.extend(skill for skill in agent["skills"] if isinstance(skill, str))
    return found


def command_of(item: dict[str, Any]) -> str | None:
    command = item.get("command")
    if kind_of(item) == "script" and isinstance(command, str):
        return command
    for action in actions(item):
        if isinstance(action, dict):
            found = action.get("command")
            if isinstance(found, str):
                return found
    return None


def gate_of(item: dict[str, Any]) -> str | None:
    gate = item.get("gate")
    if kind_of(item) == "gate" and isinstance(gate, str):
        return gate
    for action in actions(item):
        if isinstance(action, dict):
            found = action.get("gate")
            if isinstance(found, str):
                return found
    return None


# ------------------------------------------------------------------- the checks


def human_answers(item: dict[str, Any]) -> dict[str, list[str]]:
    """Return the closed answers each human action offers, by output name."""
    found: dict[str, list[str]] = {}
    for action in actions(item):
        if not isinstance(action, dict):
            continue
        human = action.get("human")
        output = action.get("output")
        if isinstance(human, dict) and isinstance(output, str):
            offered = human.get("answers")
            if isinstance(offered, list):
                found[output] = [value for value in offered if isinstance(value, str)]
    return found


def check_condition(
    condition: object,
    answers: dict[str, list[str]],
    refuse: Callable[[str], None],
    where: str,
) -> None:
    """One condition, recursively: a human output must be compared to an answer."""
    if not isinstance(condition, dict):
        refuse(f"{where} has a condition that is not a table")
        return
    for group in ("all", "any"):
        if group in condition:
            children = condition[group]
            if not isinstance(children, list):
                refuse(f"{where} has `{group}` that is not a list")
                return
            for child in children:
                check_condition(child, answers, refuse, where)
            return
    if "field" in condition:
        return
    for output, value in condition.items():
        if output in answers and value not in answers[output]:
            refuse(
                f"{where} compares `{output}` to {value!r}, which is not one of "
                + ", ".join(answers[output])
            )


def check_names(document: dict[str, Any], path: Path) -> list[str]:
    """Every name a document writes that this repository does not have."""
    problems: list[str] = []

    def refuse(message: str) -> None:
        problems.append(f"{path.name}: {message}")

    if document.get("version") != 1:
        refuse(f"version is {document.get('version')!r}; this test reads version 1")
    name = document.get("name")
    if name != path.stem:
        refuse(f"name {name!r} does not match the file stem {path.stem!r}")
    if not nodes(document):
        refuse("`nodes` is empty or not a table")
        return problems
    entry = document.get("entry")
    if entry not in nodes(document):
        refuse(f"entry {entry!r} is not a node")

    known_states = states()
    known_verbs = dispatch_verbs()
    known_programs = commands()
    known_roles = roles()

    def check_command(command: str, where: str) -> None:
        words = command.split()
        program = words[0] if words else ""
        if program not in known_programs:
            refuse(f"{where} runs {program!r}, which scripts/ does not hold")
        elif program.endswith("dispatch.py") and (
            len(words) < 2 or words[1] not in known_verbs
        ):
            verb = words[1] if len(words) > 1 else ""
            refuse(
                f"{where} runs `dispatch.py {verb}`, which is not a subcommand "
                "of dispatch.py"
            )

    def check_actions(item: dict[str, Any], where: str) -> None:
        command = command_of(item)
        if command is not None:
            check_command(command, where)
        gate = gate_of(item)
        if gate is not None and not (ROOT / gate).is_file():
            refuse(f"{where} names gate {gate!r}, which does not exist")
        for role in agent_roles(item):
            if role not in known_roles:
                refuse(
                    f"{where} names role {role!r}; automata-roles defines "
                    + ", ".join(sorted(known_roles))
                )
        for skill in skills_of(item):
            manifest = SKILLS / skill / "SKILL.toml"
            if not manifest.is_file():
                refuse(
                    f"{where} names skill {skill!r}, which has no "
                    f"{manifest.relative_to(ROOT)}"
                )
        answers = human_answers(item)
        for action in actions(item):
            if not isinstance(action, dict):
                continue
            human = action.get("human")
            if not isinstance(human, dict):
                continue
            prompt = human.get("prompt")
            if not isinstance(prompt, str) or not prompt:
                refuse(f"{where} has a human action with no prompt")
            offered = human.get("answers")
            if not isinstance(offered, list) or not offered:
                refuse(f"{where} has a human action with no answers")
            elif any(not isinstance(value, str) or not value for value in offered):
                refuse(f"{where} has a human answer that is not a non-empty string")
            elif len(set(offered)) != len(offered):
                refuse(f"{where} lists a human answer twice; the set is closed")
        predicate = item.get("exit", item.get("when"))
        if predicate is not None:
            check_condition(predicate, answers, refuse, where)

    for node_id in sorted(nodes(document)):
        item = node(document, node_id)
        if not isinstance(item, dict):
            refuse(f"node {node_id!r} is not a table")
            continue
        kind = kind_of(item)
        if kind is None:
            # A record is not a fifth kind: no kind, a label, and no work. The
            # label is what the card draws; the absence of a kind is what tells
            # a client this is not a human approval.
            label = item.get("label")
            if not isinstance(label, str) or not label:
                refuse(f"node {node_id!r} is a record and needs a label")
            for field in (
                "command",
                "gate",
                "role",
                "brief",
                "prompt",
                "output",
                "evidence",
                "yields_verdict",
                "skills",
            ):
                if field in item:
                    refuse(f"node {node_id!r} is a record and cannot carry {field!r}")
            if actions(item):
                refuse(f"node {node_id!r} is a record and cannot carry actions")
            state = item.get("state")
            if state is not None and state not in known_states:
                refuse(
                    f"node {node_id!r} has state {state!r}; the board has "
                    + ", ".join(known_states)
                )
            continue
        if kind not in ("script", "agent", "gate", "human"):
            refuse(
                f"node {node_id!r} has kind {kind!r}; expected script, agent, gate or human"
            )
            continue
        state = item.get("state")
        if state is not None and state not in known_states:
            refuse(
                f"node {node_id!r} has state {state!r}; the board has "
                + ", ".join(known_states)
            )
        check_actions(item, f"node {node_id!r}")
        if kind == "human" and not human_answers(item):
            refuse(
                f"node {node_id!r} is a human node with no human action; a question "
                "nobody can answer is not a gate"
            )
        if kind == "gate" and not any(
            isinstance(action.get("gate"), str)
            and action.get("gate") == item.get("gate")
            for action in actions(item)
        ):
            refuse(f"node {node_id!r} is a gate whose on_enter does not run its gate")
        # The kind is the card's summary and `on_enter` is the work. When both
        # are present they must name the same primary command or role, or the
        # card and the executor drift apart.
        if actions(item):
            if kind == "script" and not any(
                action.get("command") == item.get("command") for action in actions(item)
            ):
                refuse(
                    f"node {node_id!r} is a script whose on_enter does not run its command"
                )
            if kind == "agent" and not any(
                isinstance(action.get("agent"), dict)
                and action["agent"].get("role") == item.get("role")
                for action in actions(item)
            ):
                refuse(
                    f"node {node_id!r} is an agent whose on_enter does not run its role"
                )

    for index, candidate in enumerate(edges(document)):
        if not isinstance(candidate, dict):
            refuse(f"edge {index} is not a table")
            continue
        for side in ("from", "to"):
            if candidate.get(side) not in nodes(document):
                refuse(
                    f"edge {index} has {side} = {candidate.get(side)!r}, which is not a node"
                )
        check_actions(candidate, f"edge {index}")
        bound = candidate.get("max_retries")
        if bound is not None:
            if candidate.get("name") not in ("retry", "loop"):
                refuse(
                    f"edge {index} ({candidate.get('from')!r} -> "
                    f"{candidate.get('to')!r}) bounds {candidate.get('name')!r}; "
                    "max_retries belongs only on retry and loop"
                )
            elif not isinstance(bound, int) or isinstance(bound, bool) or bound < 1:
                refuse(
                    f"edge {index} ({candidate.get('from')!r} -> "
                    f"{candidate.get('to')!r}) has a bound of {bound!r}; a loop needs "
                    "max_retries >= 1"
                )
    return problems


def check_lane_board(document: dict[str, Any], path: Path) -> list[str]:
    """Check the lane board's transitions and conditions against dispatch.py."""
    problems: list[str] = []

    def refuse(message: str) -> None:
        problems.append(f"{path.name}: {message}")

    if document.get("entry") != "open":
        refuse(f"entry is {document.get('entry')!r}; the lane board begins at `open`")

    open_node = node(document, "open") or {}
    if open_node.get("state") != "open":
        refuse("`open` must carry state open")
    if kind_of(open_node) != "human" or not human_answers(open_node):
        refuse("`open` must be a human question with a closed answer set")

    # start creates the worktree and moves open -> in-progress.
    start = node(document, "start") or {}
    if kind_of(start) != "script" or not str(start.get("command", "")).startswith(
        "dispatch.py start"
    ):
        refuse("`start` must run `dispatch.py start`")
    if start.get("state") != "in-progress":
        refuse("`start` must leave the item in-progress")
    if target(document, "open", "on_success") != "start":
        refuse("the open node's success must go to `start`")
    if target(document, "start", "on_success") != "implement":
        refuse("`start` must go to `implement`")

    # The brief, the implementer and the report are one action list: an artifact
    # crosses a node only through the item, so the brief and the commit stay in
    # the node that produced them.
    implement = node(document, "implement") or {}
    if kind_of(implement) != "agent" or implement.get("state") != "in-progress":
        refuse("`implement` must be an agent in in-progress")
    implement_actions = actions(implement)
    brief_at = next(
        (
            index
            for index, action in enumerate(implement_actions)
            if str(action.get("command", "")).startswith("brief.py")
        ),
        None,
    )
    agent_at = next(
        (
            index
            for index, action in enumerate(implement_actions)
            if isinstance(action.get("agent"), dict)
            and action["agent"].get("role") == "implementer"
        ),
        None,
    )
    report_at = next(
        (
            index
            for index, action in enumerate(implement_actions)
            if str(action.get("command", "")).startswith("dispatch.py report")
        ),
        None,
    )
    if brief_at is None or agent_at is None or report_at is None:
        refuse(
            "`implement` must run the brief, then the implementer, then "
            "`dispatch.py report`, in one action list"
        )
    elif not (brief_at < agent_at < report_at):
        refuse("`implement` must run the brief, the agent and the report in that order")
    else:
        if implement_actions[agent_at].get("from") != brief_at + 1:
            refuse("the implementer must read the brief with `from`")
        if implement_actions[report_at].get("from") != agent_at + 1:
            refuse("the report must read the commit with `from`")
    if target(document, "implement", "on_success") != "review":
        refuse("`implement` must go to `review`")

    # The reviewer's verdict is the agent's output; pass lands, fail returns to
    # work with no invented bound.
    review = need(document, "review") or {}
    if kind_of(review) != "agent" or review.get("state") != "in-review":
        refuse("`review` must be an agent in in-review")
    exit_value = review.get("exit")
    if not isinstance(exit_value, dict) or "any" not in exit_value:
        refuse("`review` must exit on a verdict: `exit = { any = [...] }`")
    else:
        verdicts = [
            child.get("verdict")
            for child in exit_value["any"]
            if isinstance(child, dict)
        ]
        if sorted(verdicts) != ["fail", "pass"]:
            refuse(f"`review`'s exit must name pass and fail; it names {verdicts!r}")

    pass_edge = need_edge(document, "review", "verdict pass") or {}
    if pass_edge.get("to") != "closed":
        refuse("`review`'s pass verdict must land in `closed`")
    if pass_edge.get("when") != {"verdict": "pass"}:
        refuse('`review`\'s pass edge must carry `when = { verdict = "pass" }`')
    landing = [
        action
        for action in pass_edge.get("on_transition", [])
        if isinstance(action, dict)
    ]
    if not any(
        str(action.get("command", "")).startswith("dispatch.py merge")
        for action in landing
    ):
        refuse(
            "the pass edge must run `dispatch.py merge`; the merged-tree gate is "
            "inside it, so the command is the gate source"
        )
    fail_edge = need_edge(document, "review", "verdict fail") or {}
    if fail_edge.get("to") != "implement":
        refuse("`review`'s fail verdict must return to `implement`")
    if fail_edge.get("when") != {"verdict": "fail"}:
        refuse('`review`\'s fail edge must carry `when = { verdict = "fail" }`')
    if fail_edge.get("max_retries") is not None:
        refuse(
            "the board does not bound a fail verdict; a fail returns to work unbounded"
        )

    # A landing that conflicted is the merge's on_error, conditioned on the
    # recorded merge_attempt; the resolver freezes its resolution with a review
    # that names it.
    conflict = need_edge(document, "review", "on_error") or {}
    if conflict.get("to") != "resolve":
        refuse("a landing conflict must go to the resolver")
    if conflict.get("when") != {"field": "merge_attempt", "present": True}:
        refuse(
            "the merge's error edge must test `merge_attempt`; not every merge error "
            "is a conflict"
        )
    resolve = need(document, "resolve") or {}
    if kind_of(resolve) != "agent":
        refuse("`resolve` must be an agent")
    for role in agent_roles(resolve):
        if role not in roles():
            refuse(
                f"`resolve` names role {role!r}, which automata-roles does not define"
            )
    resolver_actions = actions(resolve)
    resolver_outputs = [
        action.get("output") for action in resolver_actions if isinstance(action, dict)
    ]
    if not resolver_outputs or "resolution" not in resolver_outputs:
        refuse("the resolver's output is the resolution, not `merge_attempt`")
    if "merge_attempt" in resolver_outputs:
        refuse(
            "`merge_attempt` is the conflict record the merge writes, not the resolver's output"
        )
    if not any(
        "--commit" in str(action.get("command", ""))
        and "{resolution}" in str(action.get("command", ""))
        for action in resolver_actions
    ):
        refuse("the resolution's review must pass `--commit {resolution}`")
    resolve_pass = edge(document, "resolve", "verdict pass") or {}
    if resolve_pass.get("to") != "closed":
        refuse("a passing resolution must land in `closed`")
    resolve_landing = [
        action
        for action in resolve_pass.get("on_transition", [])
        if isinstance(action, dict)
    ]
    if not any(
        str(action.get("command", "")).startswith("dispatch.py merge")
        for action in resolve_landing
    ):
        refuse("a passing resolution must run `dispatch.py merge`")

    # The closed state is a record: no kind, no work, and a reopen that is a
    # reviewer's finding against a done item only.
    closed = node(document, "closed") or {}
    if kind_of(closed) is not None:
        refuse("`closed` must be a record: no kind")
    if actions(closed):
        refuse("the closed node runs no work: the merge already closed the item")
    if target(document, "closed", "on_refusal") != "reopen":
        refuse("a finding against closed work must reach `reopen`")
    reopen_edge = edge(document, "closed", "on_refusal") or {}
    if reopen_edge.get("when") != {"field": "outcome", "equals": "done"}:
        refuse("only a done item reopens; a cancelled one has no work to return to")

    # close (cancelled/superseded) leaves every live state.
    for live in ("open", "implement", "review"):
        if target(document, live, "always") != "close":
            refuse(f"`{live}` must be able to reach `close`")
    close = need(document, "close") or {}
    if kind_of(close) != "script" or not str(command_of(close) or "").startswith(
        "dispatch.py close"
    ):
        refuse("`close` must run `dispatch.py close`")
    if target(document, "close", "on_success") != "closed":
        refuse("`close` must land in `closed`")

    # reopen is closed -> in-progress with a finding and a reviewer.
    reopen = node(document, "reopen") or {}
    if not str(command_of(reopen) or "").startswith("dispatch.py reopen"):
        refuse("`reopen` must run `dispatch.py reopen`")
    if target(document, "reopen", "on_success") != "implement":
        refuse("`reopen` must return the item to `implement`")

    # The board has no retry or loop edge; a bound here would be invented.
    for candidate in edges(document):
        if isinstance(candidate, dict) and candidate.get("name") in ("retry", "loop"):
            refuse(
                f"the board has no bound for {candidate.get('name')!r} "
                f"({candidate.get('from')!r} -> {candidate.get('to')!r})"
            )
    return problems


def check_audit_board(document: dict[str, Any], path: Path) -> list[str]:
    """Check the audit route: open -> report -> review -> close done."""
    problems: list[str] = []

    def refuse(message: str) -> None:
        problems.append(f"{path.name}: {message}")

    if document.get("entry") != "open":
        refuse(f"entry is {document.get('entry')!r}; the audit begins at `open`")
    report = node(document, "report") or {}
    if report.get("state") != "open":
        refuse("the audit reports from open, not from a lane")
    if not str(command_of(report) or "").startswith("dispatch.py report"):
        refuse("the audit's report must run `dispatch.py report`")
    if target(document, "open", "on_success") != "report":
        refuse("the audit's open node must go to `report`")
    if target(document, "report", "on_success") != "review":
        refuse("the audit's report must go to `review`")
    if target(document, "review", "verdict pass") != "close_done":
        refuse("an audit pass closes the item as done")
    if target(document, "review", "verdict fail") != "open":
        refuse("a failing audit returns to open with a finding")
    fail = need_edge(document, "review", "verdict fail") or {}
    if fail.get("max_retries") is not None:
        refuse("the audit bounds no fail verdict")
    close_done = node(document, "close_done") or {}
    if not str(command_of(close_done) or "").startswith(
        "dispatch.py close"
    ) or "--outcome done" not in str(command_of(close_done)):
        refuse("`close_done` must run `dispatch.py close --outcome done`")
    if target(document, "close_done", "on_success") != "closed":
        refuse("`close_done` must land in `closed`")

    # An audit that stops being worth doing is withdrawn from every live state,
    # and `closed` is the same record the lane board uses.
    for live in ("open", "report", "review"):
        if target(document, live, "always") != "close":
            refuse(f"`{live}` must be able to reach the cancelled/superseded `close`")
    close = need(document, "close") or {}
    if not str(command_of(close) or "").startswith("dispatch.py close"):
        refuse("the audit's `close` must run `dispatch.py close`")
    if target(document, "close", "on_success") != "closed":
        refuse("the audit's `close` must land in `closed`")
    closed = node(document, "closed") or {}
    if kind_of(closed) is not None or actions(closed):
        refuse("the audit's `closed` must be a record with no work")
    return problems


def check(document: dict[str, Any], path: Path) -> list[str]:
    """Every name and board fact this document gets wrong."""
    problems = check_names(document, path)
    name = document.get("name")
    if name == "board":
        problems.extend(check_lane_board(document, path))
    elif name == "audit":
        problems.extend(check_audit_board(document, path))
    else:
        problems.append(f"{path.name}: no board check knows the workflow {name!r}")
    return problems


def shipped_documents() -> list[Path]:
    """Every workflow document the repository ships.

    A6.20 moved the board and audit to A6.20b, so a lane may legitimately have
    none. The checker still runs its refusal cases on an inline probe; the
    document cases appear only when the documents do.
    """
    if not WORKFLOWS.is_dir():
        return []
    return sorted(WORKFLOWS.glob("*.toml"))


# ------------------------------------------------------------------- the probe

# A minimal document for the checker's refusal cases. It is not the board.
PROBE = r"""
version = 1
name = "probe"
sealed = true
entry = "run"

[nodes.run]
kind = "script"
command = "brief.py {id}"
on_enter = [{ command = "brief.py {id}", output = "run" }]

[nodes.gate]
kind = "gate"
gate = "scripts/gates/offline.sh"
on_enter = [{ gate = "scripts/gates/offline.sh", output = "gate" }]
exit = { gate = "green" }

[nodes.review]
kind = "agent"
role = "reviewer"
brief = "the commit"
output = "review_report"
evidence = "required"
yields_verdict = true
on_enter = [{ agent = { role = "reviewer", brief = "the commit", evidence = "required" }, output = "review_report" }]

[[edges]]
from = "run"
to = "gate"
name = "on_success"

[[edges]]
from = "gate"
to = "review"
name = "on_success"
"""


def probe() -> dict[str, Any]:
    """Render a fresh inline document for one refusal case."""
    return copy.deepcopy(tomllib.loads(PROBE))


def need_edge(document: dict[str, Any], source: str, name: str) -> dict[str, Any]:
    """Return the edge `source`-`name`, which every case below knows `PROBE` has."""
    found = edge(document, source, name)
    if found is None:
        print(
            f"cannot run: the probe document has no edge {source!r}/{name!r}",
            file=sys.stderr,
        )
        raise SystemExit(2)
    return found


def need(document: dict[str, Any], name: str) -> dict[str, Any]:
    """Return the node `name`, which every case below knows `PROBE` has.

    A `None` here means the probe itself lost a node, so it is a cannot-run
    rather than a case that reds on a subscript of `None`.
    """
    found = node(document, name)
    if found is None:
        print(f"cannot run: the probe document has no node {name!r}", file=sys.stderr)
        raise SystemExit(2)
    return found


def shipped(name: str) -> dict[str, Any]:
    """Load a shipped document fresh for mutation."""
    path = WORKFLOWS / f"{name}.toml"
    if not path.is_file():
        # "cannot run" is the gate's 2, and `SystemExit` with a string exits 1.
        # Printing and exiting 2 keeps the wording and the code in agreement; the
        # case loop cannot catch this, because `SystemExit` is not an `Exception`.
        print(f"cannot run: {path} does not exist", file=sys.stderr)
        raise SystemExit(2)
    return copy.deepcopy(load(path))


# ------------------------------------------------------------ generic cases


def case_a_missing_command_is_named() -> None:
    document = probe()
    need(document, "run")["command"] = "missing.py {id}"
    actions(need(document, "run"))[0]["command"] = "missing.py {id}"
    problems = check_names(document, Path("probe.toml"))
    assert any("missing.py" in problem for problem in problems), problems


def case_a_missing_dispatch_verb_is_named() -> None:
    document = probe()
    need(document, "run")["command"] = "dispatch.py missing {id}"
    actions(need(document, "run"))[0]["command"] = "dispatch.py missing {id}"
    problems = check_names(document, Path("probe.toml"))
    assert any(
        "dispatch.py" in problem and "missing" in problem for problem in problems
    ), problems


def case_a_missing_gate_is_named() -> None:
    document = probe()
    need(document, "gate")["gate"] = "scripts/gates/missing.sh"
    problems = check_names(document, Path("probe.toml"))
    assert any("scripts/gates/missing.sh" in problem for problem in problems), problems


def case_a_missing_skill_is_named() -> None:
    document = probe()
    need(document, "review")["skills"] = ["missing-skill"]
    problems = check_names(document, Path("probe.toml"))
    assert any("missing-skill" in problem for problem in problems), problems


def case_a_missing_role_is_named() -> None:
    document = probe()
    need(document, "review")["role"] = "resolver"
    problems = check_names(document, Path("probe.toml"))
    assert any("resolver" in problem for problem in problems), problems


def case_a_fifth_state_is_named() -> None:
    document = probe()
    need(document, "gate")["state"] = "blocked"
    problems = check_names(document, Path("probe.toml"))
    assert any("blocked" in problem for problem in problems), problems


def case_an_edge_to_nowhere_is_named() -> None:
    document = probe()
    need_edge(document, "run", "on_success")["to"] = "absent"
    problems = check_names(document, Path("probe.toml"))
    assert any("absent" in problem for problem in problems), problems


# ----------------------------------------------------------- document cases


def case_the_shipped_documents_are_clean() -> None:
    for path in shipped_documents():
        problems = check(load(path), path)
        assert not problems, "; ".join(problems)


def case_a_bounded_fail_verdict_is_named() -> None:
    document = shipped("board")
    need_edge(document, "review", "verdict fail")["max_retries"] = 3
    problems = check_lane_board(document, Path("board.toml"))
    assert any("unbounded" in problem for problem in problems), problems


def case_a_close_step_after_merge_is_named() -> None:
    document = shipped("board")
    need_edge(document, "review", "verdict pass")["to"] = "close"
    problems = check_lane_board(document, Path("board.toml"))
    assert any(
        "pass verdict must land in `closed`" in problem for problem in problems
    ), problems


def case_a_resolver_output_of_merge_attempt_is_named() -> None:
    document = shipped("board")
    actions(need(document, "resolve"))[0]["output"] = "merge_attempt"
    problems = check_lane_board(document, Path("board.toml"))
    assert any("merge_attempt" in problem for problem in problems), problems


def case_a_merge_error_without_merge_attempt_is_named() -> None:
    document = shipped("board")
    need_edge(document, "review", "on_error")["when"] = {
        "field": "blocked_by",
        "present": True,
    }
    problems = check_lane_board(document, Path("board.toml"))
    assert any("merge_attempt" in problem for problem in problems), problems


def case_an_audit_fail_that_closes_is_named() -> None:
    document = shipped("audit")
    need_edge(document, "review", "verdict fail")["to"] = "close_done"
    problems = check_audit_board(document, Path("audit.toml"))
    assert any("failing audit returns to open" in problem for problem in problems), (
        problems
    )


def case_a_record_without_a_label_is_named() -> None:
    document = probe()
    document["nodes"]["closed"] = {}
    problems = check_names(document, Path("probe.toml"))
    assert any("record and needs a label" in problem for problem in problems), problems


def case_a_record_with_actions_is_named() -> None:
    document = probe()
    document["nodes"]["closed"] = {
        "label": "closed",
        "on_enter": [{"command": "brief.py {id}", "output": "brief"}],
    }
    problems = check_names(document, Path("probe.toml"))
    assert any("record and cannot carry actions" in problem for problem in problems), (
        problems
    )


def case_a_human_action_without_answers_is_named() -> None:
    document = probe()
    document["nodes"]["ask"] = {
        "kind": "human",
        "on_enter": [
            {"human": {"prompt": "Start?", "answers": []}, "output": "answer"}
        ],
    }
    problems = check_names(document, Path("probe.toml"))
    assert any("human action with no answers" in problem for problem in problems), (
        problems
    )


def case_a_human_answer_outside_the_set_is_named() -> None:
    document = probe()
    document["nodes"]["ask"] = {
        "kind": "human",
        "on_enter": [
            {"human": {"prompt": "Start?", "answers": ["start"]}, "output": "answer"}
        ],
        "exit": {"any": [{"answer": "hold"}]},
    }
    problems = check_names(document, Path("probe.toml"))
    assert any("not one of start" in problem for problem in problems), problems


GENERIC_CASES = [
    ("a missing command is refused by name", case_a_missing_command_is_named),
    (
        "a missing dispatch subcommand is refused by name",
        case_a_missing_dispatch_verb_is_named,
    ),
    ("a missing gate is refused by name", case_a_missing_gate_is_named),
    ("a missing skill is refused by name", case_a_missing_skill_is_named),
    ("a missing role is refused by name", case_a_missing_role_is_named),
    ("a fifth state is refused by name", case_a_fifth_state_is_named),
    ("an edge to a missing node is refused by name", case_an_edge_to_nowhere_is_named),
    ("a record without a label is refused", case_a_record_without_a_label_is_named),
    ("a record with actions is refused", case_a_record_with_actions_is_named),
    (
        "a human action without answers is refused",
        case_a_human_action_without_answers_is_named,
    ),
    (
        "a human answer outside the set is refused",
        case_a_human_answer_outside_the_set_is_named,
    ),
]

BOARD_CASES = [
    (
        "a fail verdict with a retry bound is refused",
        case_a_bounded_fail_verdict_is_named,
    ),
    ("a close step after the merge is refused", case_a_close_step_after_merge_is_named),
    (
        "a resolver output of merge_attempt is refused",
        case_a_resolver_output_of_merge_attempt_is_named,
    ),
    (
        "a merge error that is not a conflict is refused",
        case_a_merge_error_without_merge_attempt_is_named,
    ),
]

AUDIT_CASES = [
    ("an audit fail that closes is refused", case_an_audit_fail_that_closes_is_named),
]


def cases() -> list[tuple[str, Callable[[], None]]]:
    """Read the cases this lane can run.

    The refusal cases always run. The board and audit cases run only when the
    documents are present; A6.20b owns them, and a document case with no
    document is a skip, not a pass.
    """
    selected: list[tuple[str, Callable[[], None]]] = list(GENERIC_CASES)
    documents = shipped_documents()
    if documents:
        selected.insert(
            0,
            (
                "the shipped workflow documents name only real commands, gates, skills and roles",
                case_the_shipped_documents_are_clean,
            ),
        )
        if (WORKFLOWS / "board.toml").is_file():
            selected.extend(BOARD_CASES)
        if (WORKFLOWS / "audit.toml").is_file():
            selected.extend(AUDIT_CASES)
    return selected


def main(argv: list[str]) -> int:
    global VERBOSE
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-v", "--verbose", action="store_true", help="name each case")
    args = parser.parse_args(argv)
    VERBOSE = args.verbose

    if not DISPATCH.is_file():
        print(f"cannot run: {DISPATCH} does not exist", file=sys.stderr)
        return 2
    if not ROLES.is_file():
        print(f"cannot run: {ROLES} does not exist", file=sys.stderr)
        return 2
    if WORKSPACE is None:
        print(
            f"cannot run: no workspace directory under {ROOT}; the checker "
            "would read an empty tree and pass silently",
            file=sys.stderr,
        )
        return 2
    if not shipped_documents():
        print(
            "note: no workflow documents in this lane; A6.20b owns the "
            "workspace's workflows, so only the checker's refusal cases run"
        )

    selected = cases()
    failed = 0
    for name, case in selected:
        if VERBOSE:
            print(f"CASE {name}")
        try:
            case()
        except AssertionError as error:
            failed += 1
            print(f"FAIL {name}")
            print(f"     {error}")
        except tomllib.TOMLDecodeError as error:
            # A committed document that does not parse is a violation of this
            # tree, not a missing tool: the gate's contract is 1 for a violation
            # and 2 for "could not run", and a syntax error in a document the
            # repository ships is the former. Reporting it as 2 sends the reader
            # looking for a broken interpreter instead of a broken document.
            failed += 1
            print(f"FAIL {name}")
            print(f"     the document does not parse: {error}")
        except OSError as error:
            # An unreadable file is environmental: the tool could not read the
            # tree, so this is the gate's 2 rather than a verdict on the tree.
            print(f"cannot run: {error}", file=sys.stderr)
            return 2
        except Exception:  # noqa: BLE001 (a broken case is a failure)
            failed += 1
            print(f"FAIL {name}")
            traceback.print_exc()

    if failed:
        print(f"{failed} of {len(selected)} cases failed")
        return 1
    print(f"OK  {len(selected)} cases passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
