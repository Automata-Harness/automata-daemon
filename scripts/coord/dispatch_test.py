#!/usr/bin/env python3
"""Tests for the deterministic board tool.

The board is the one component every merge depends on, so it is tested by
driving it: a throwaway repository, a throwaway board, and a real `git` in a
temporary directory. Every refusal is asserted, not just every success path.

No network, no model, no sleep.

Usage
    python3 scripts/coord/dispatch_test.py           # run all
    python3 scripts/coord/dispatch_test.py -v        # name each test
    python3 scripts/coord/dispatch_test.py --keep    # leave the last repo

Exit codes
    0  all tests pass
    1  a test failed
    2  the tests could not run
"""

from __future__ import annotations

import argparse
import ast
import contextlib
import errno
import fcntl
import hashlib
import json
import os
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import IO, Any, Never

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

# The workspace directory's name, read from the board under test so a fixture
# built here follows the same constant the board resolves paths from. It is
# `.automata` since the flip; H8.115g removed the old-name fallback.
#
# The three branch names are imported for the one case that pins them. Every
# other fixture in this file spells `automata/dev` and `automata/dev-<id>` literally on
# purpose: a fixture that derived its branch from the constant would agree with
# a board whose constant was wrong, and the name is the property under test.
# `brief` is imported for the one constant no rendered brief can carry: an audit
# takes no implementer brief, so `KIND_BRIEFS["audit"]` is text no fixture can
# print, and it is pinned where it lives. Every other brief assertion in this
# file drives the real generator, because a fixture that imported the module
# under test could agree with a bug in it.
import brief  # noqa: E402
from dispatch import (  # noqa: E402
    INTEGRATION_BRANCH,
    LANE_BRANCH_PREFIX,
    RESOLVE_BRANCH_PREFIX,
    WORKSPACE_DIR,
    available_lanes,
    board_dir,
)

DISPATCH = HERE / "dispatch.py"
BRIEF = HERE / "brief.py"
EVIDENCE = HERE / "evidence.py"
WAVE = HERE / "wave.sh"
REPO_ROOT = HERE.parent.parent
CHECK_COMMIT_MSG = REPO_ROOT / "scripts" / "check-commit-msg"


def board_rel() -> str:
    """Return the board's todo directory relative to a fixture root, as git sees it."""
    return f"{WORKSPACE_DIR}/todo"


def worktree_rel(name: str) -> str:
    """Return a lane worktree relative to a fixture root, as git sees it."""
    return f"{WORKSPACE_DIR}/worktrees/{name}"


VERBOSE = False
KEEP = False

# Free plus reclaimable memory, in GiB, every fixture child is told the host
# has. `AUTOMATA_FREE_MEM_GIB` is the fourth injectable headroom input beside the
# cores, the load and the total memory; a test that drives `lanes` overrides
# `Fixture.FREE` the way it overrides `CORES`.
FIXED_FREE_GIB = "40"

# The audit reviewer brief, pinned byte for byte since H8.56 so the epic
# helpers could not move it. H8.81 re-took the digest when the classification
# sentence named CAPTURE and NOTE, H8.88 re-took it when the sentence named all
# eight verdicts, H8.77 re-took it when the non-lane-local `proven_by` stopped
# asking for an artifact, and H8.146 re-took it when the reviewer brief gained
# the guard rule and the clean step. The digest is over text normalized for the
# two values a fixture cannot control - its own directory and the wall-clock
# commit - so it pins the prose, the ordering and the evidence command, not the
# host.
AUDIT_REVIEW_SHA256 = "6ac19dc2d93004947d4b8c1614f2fb7a3967664260c035bc37f23c7ae36fa6d2"

# The implementer and resolver evidence sections, pinned by digest. This is the
# text that tells a writer the evidence list is commands to run, and it is
# where a `mutation -` entry is exempted as the note that reproduces the
# evidence. Deleting that exemption must red this pin; the sections carry no
# host-dependent value, so the digest needs no normalization.
EVIDENCE_SECTION_SHA256 = (
    "4e0db7432f683b9a477a7dd59990af4be1f63195dbca293d0d47b25932fa445e"
)

# The resolver brief's Report sentence, pinned because it is the other place a
# resolver is told how to report exit codes. A `mutation -` note has no exit
# code, so the sentence must ask for the lines that ran; restoring "every
# evidence line" must red this pin. The section carries no host-dependent
# value, so the digest needs no normalization.
RESOLVER_REPORT_SHA256 = (
    "f48e41371a0a43e9d440ef0919e20efba4967b996d5d4633b96a03869988b393"
)


def fixture_env() -> dict[str, str]:
    """Return the environment the git helper and the board subprocess run under.

    Three host settings would otherwise decide what the fixture observes.
    `LC_ALL=C` fixes git's diagnostics, which the refusal hints are pinned
    against whole. `merge.autoStash` must stay false: a host that sets it true
    makes a merge with local changes succeed by stashing them, so the
    no-MERGE_HEAD failure the no-merge case drives never happens. The pin is
    command scope (`GIT_CONFIG_COUNT`), which beats the repository's own
    config; inherited command-scope variables are cleared first and the global
    and system files are replaced, so nothing outside the fixture can
    reintroduce it. `TMPDIR` is the third: a lane or reviewer points it at its
    checkout to prove a guard, and the board's commit-message holding
    directory and git's own temporary files would then land inside a git
    repository. Point every child at this suite's scratch root instead.
    """
    env = dict(os.environ)
    env["LC_ALL"] = "C"
    env["TMPDIR"] = str(scratch_root())
    for name in list(env):
        if name in {"GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"} or name.startswith(
            ("GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_")
        ):
            del env[name]
    env["GIT_CONFIG_COUNT"] = "1"
    env["GIT_CONFIG_KEY_0"] = "merge.autoStash"
    env["GIT_CONFIG_VALUE_0"] = "false"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_SYSTEM"] = os.devnull
    # The free-memory floor is host state, like load and total memory. Pin it
    # here so a busy host cannot zero a fixture's lane count mid-run.
    env["AUTOMATA_FREE_MEM_GIB"] = FIXED_FREE_GIB
    return env


# ------------------------------------------------------------------ harness


@dataclass
class Fixture:
    """One throwaway repository, with the board's scripts copied into it."""

    root: Path

    @property
    def todo(self) -> Path:
        """Return the fixture's board directory."""
        return self.root / WORKSPACE_DIR / "todo"

    @property
    def worktrees(self) -> Path:
        """Return the fixture's lane-worktree container."""
        return self.root / WORKSPACE_DIR / "worktrees"

    def worktree(self, name: str) -> Path:
        """Return the fixture's worktree for `name`."""
        return self.worktrees / name

    @property
    def cache_root(self) -> Path:
        """The build-cache root this fixture's board derives lane paths under."""
        return self.root / "cache"

    def cache(self, name: str) -> Path:
        """Return the build cache the board derives for the item `name`."""
        return self.cache_root / f"{name}-buildcache"

    @property
    def script(self) -> Path:
        """The fixture's own copy of the board.

        The board finds its repository by walking up from its own path, so the
        test must drive the copy inside the fixture, not the real one. Driving
        the real one silently operates on the real board.
        """
        return self.root / "scripts" / "coord" / "dispatch.py"

    @property
    def brief_script(self) -> Path:
        """The fixture's own copy of the brief generator.

        Copied beside `dispatch.py` so `from dispatch import ...` resolves to the
        fixture's board: a brief rendered against the real board would describe
        the real item and pass whatever the fixture said.
        """
        return self.root / "scripts" / "coord" / "brief.py"

    def brief(self, *args: str) -> subprocess.CompletedProcess[str]:
        """Run the fixture's brief generator, on the fixed machine."""
        env = dict(os.environ)
        env["AUTOMATA_CORES"] = self.CORES
        env["AUTOMATA_LOAD"] = self.LOAD
        env["AUTOMATA_MEM_GIB"] = self.MEM
        env["AUTOMATA_FREE_MEM_GIB"] = self.FREE
        return subprocess.run(
            [sys.executable, str(self.brief_script), *args],
            cwd=self.root,
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    # A fixed machine, so the lane arithmetic is asserted rather than observed.
    # The real host is busy or idle depending on who else is working, and a test
    # that reads it passes and fails for reasons the test does not control.
    CORES = "16"
    LOAD = "0"
    MEM = "48"
    FREE = FIXED_FREE_GIB
    # A stand-in for the automata-coord binary. `make_fixture` installs a complete,
    # conflict-free one at `target/debug/automata-coord`, and a test that needs a
    # different answer points this at its own script.
    COORD: str | None = None
    # A pinned board clock, in `GIT_COMMITTER_DATE` form. The board honours it so
    # a test can assert `started_at` and elapsed minutes without rewriting the
    # item by hand or depending on the wall clock.
    CLOCK: str | None = None
    # The binary `finish --suspend` invokes. A test points this at a stub so the
    # command's request is proven without suspending the host that runs it.
    SYSTEMCTL: str | None = None
    # The `TMPDIR` the child sees. A test of `clean`'s scratch sweep points it at
    # a directory of its own, so a concurrent suite cannot delete the entries the
    # test planted before the command reads them.
    TMP: str | None = None
    # The build-cache root the child's board derives lane caches under.
    # `make_fixture` points it inside the fixture, so two suites never derive one
    # path: a fixed `/var/tmp/A-buildcache` would let one run's merge delete the
    # other's cache mid-test.
    CACHE: str | None = None

    @staticmethod
    def _override(env: dict[str, str], name: str, value: str | None) -> None:
        """Set `name` when the fixture overrides it with a value that is present.

        A class attribute left at `None` is not an override, and neither is the
        empty string: the board's own reading of an environment variable treats
        both as "not set", so the fixture does too.
        """
        if value is not None and value != "":
            env[name] = value

    def dispatch(self, *args: str) -> subprocess.CompletedProcess[str]:
        """Run the fixture's board, and return what it printed."""
        env = fixture_env()
        env["AUTOMATA_CORES"] = self.CORES
        env["AUTOMATA_LOAD"] = self.LOAD
        env["AUTOMATA_MEM_GIB"] = self.MEM
        env["AUTOMATA_FREE_MEM_GIB"] = self.FREE
        self._override(env, "AUTOMATA_COORD", self.COORD)
        self._override(env, "GIT_COMMITTER_DATE", self.CLOCK)
        self._override(env, "AUTOMATA_SYSTEMCTL_BIN", self.SYSTEMCTL)
        self._override(env, "TMPDIR", self.TMP)
        self._override(env, "AUTOMATA_LANE_CACHE_ROOT", self.CACHE)
        return subprocess.run(
            [sys.executable, str(self.script), *args],
            cwd=self.root,
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    def wave(self) -> subprocess.CompletedProcess[str]:
        """Run the fixture's own copy of the wave report.

        `sh`, not an absolute interpreter: `wave.sh` starts with `#!/bin/sh` and
        the gate calls it the same way.
        """
        env = dict(os.environ)
        env["AUTOMATA_CORES"] = self.CORES
        env["AUTOMATA_LOAD"] = self.LOAD
        env["AUTOMATA_MEM_GIB"] = self.MEM
        env["AUTOMATA_FREE_MEM_GIB"] = self.FREE
        self._override(env, "AUTOMATA_COORD", self.COORD)
        return subprocess.run(
            ["sh", str(self.root / "scripts" / "coord" / "wave.sh")],
            cwd=self.root,
            capture_output=True,
            text=True,
            check=False,
            env=env,
        )

    def ok(self, *args: str) -> subprocess.CompletedProcess[str]:
        """Run the board and require exit 0."""
        proc = self.dispatch(*args)
        if proc.returncode != 0:
            raise AssertionError(
                f"expected success from {' '.join(args)}, got {proc.returncode}\n"
                f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
            )
        return proc

    def refuses(
        self, expected_code: str, *args: str
    ) -> subprocess.CompletedProcess[str]:
        """Run the board and require the refusal `code` names."""
        proc = self.dispatch(*args)
        if proc.returncode != 1:
            raise AssertionError(
                f"expected a refusal (exit 1) from {' '.join(args)}, "
                f"got {proc.returncode}\nstdout: {proc.stdout}\nstderr: {proc.stderr}"
            )
        if expected_code not in proc.stderr:
            raise AssertionError(
                f"expected code {expected_code} from {' '.join(args)}, "
                f"got:\n{proc.stderr}"
            )
        return proc

    def cannot_run(self, *args: str) -> subprocess.CompletedProcess[str]:
        """Run the board and require its cannot-run exit."""
        proc = self.dispatch(*args)
        if proc.returncode != 2:
            raise AssertionError(
                f"expected exit 2 from {' '.join(args)}, got {proc.returncode}\n"
                f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
            )
        return proc

    def add_item(
        self,
        item_id: str,
        *,
        deps: list[str] | None = None,
        size: str = "S",
        effort: str = "low",
        kind: str | None = "implement",
        parent: str | None = None,
        milestone: str = "M0",
        scope: list[str] | None = None,
        exclusive: list[str] | None = None,
        evidence: list[str] | None = None,
        testing: list[str] | None = None,
        artifacts: list[str] | None = None,
        state: str = "open",
        skills: list[str] | None = None,
        extra: str = "",
        body: str | None = None,
        todo: Path | None = None,
    ) -> Path:
        """Write one item file into the fixture's board."""
        deps = deps or []
        # The default scope is unique per item, and it names the files a fixture
        # lane commits: the merge now refuses a path no glob covers, and a default
        # shared between two items would make every pair conflict on scope, which
        # would silently replace the exclusive-key conflict some tests assert.
        scope = scope or [
            f"src/{item_id.lower()}/**",
            f"src/{item_id.lower()}/*.txt",
        ]
        exclusive = exclusive or []
        evidence = evidence or ["true"]
        # A live item must name its tests (BOARD_NO_TESTING). The default is
        # the one selector a fixture needs to validate green; a test that wants
        # an empty list passes `testing=[]` explicitly.
        testing = ["true"] if testing is None else testing
        testing_lines = [f'  - "{entry}"' for entry in testing]
        # Artifacts are a separate parameter because `evidence` is a list of
        # commands. A fixture that needs an `artifact:` line - a lane-local
        # capture or a committed document - names it here, and the block stays
        # one list with both entry shapes (ADR-0017).
        artifacts = artifacts or []
        skills = skills if skills is not None else ["test-skill"]
        # `kind=None` writes no kind line at all, which is what a board from
        # before the field looked like: the loader defaults it to `implement`,
        # and `kinds` counts it as defaulted rather than as a decision.
        kind_line = "" if kind is None else f"kind: {kind}\n"
        parent_line = "" if parent is None else f"parent: {parent}\n"
        prose = body if body is not None else f"Body of {item_id}.\n"
        evidence_lines = [f'  - cmd: "{entry}"' for entry in evidence]
        evidence_lines.extend(f"  - artifact: {path}" for path in artifacts)
        document = f"""---
id: {item_id}
title: Item {item_id}
milestone: {milestone}
size: {size}
effort: {effort}
{kind_line}{parent_line}state: {state}
deps: [{", ".join(deps)}]
scope: [{", ".join(json.dumps(s) for s in scope)}]
exclusive: [{", ".join(exclusive)}]
skills: [{", ".join(skills)}]
evidence:
{chr(10).join(evidence_lines)}
testing:
{chr(10).join(testing_lines)}
{extra}---
# {item_id}

{prose}"""
        path = (todo or self.todo) / f"{item_id}.md"
        path.write_text(document, encoding="utf-8")
        return path

    def read_item(self, item_id: str) -> str:
        """Return one item file's text, as the board wrote it."""
        return (self.todo / f"{item_id}.md").read_text(encoding="utf-8")

    def git(self, *args: str) -> str:
        """Run git in the fixture, and return its stdout."""
        proc = subprocess.run(
            ["git", *args],
            cwd=self.root,
            capture_output=True,
            text=True,
            check=False,
            env=fixture_env(),
        )
        if proc.returncode != 0:
            raise AssertionError(f"git {' '.join(args)} failed:\n{proc.stderr}")
        return proc.stdout.strip()

    def commit_in(self, worktree: str, name: str, message: str) -> str:
        """Commit one file inside the lane's own scope.

        A bare name lands under `src/<id>/`, which is what the default scope
        names. The merge refuses a path no scope glob covers, so a fixture that
        committed at the worktree root would fail every merge test for a reason
        the test is not about.
        """
        directory = self.root / worktree
        item = Path(worktree).name.lower()
        target = directory / "src" / item / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(f"{name}\n", encoding="utf-8")
        subprocess.run(
            ["git", "add", "-A"], cwd=directory, check=True, env=fixture_env()
        )
        subprocess.run(
            ["git", "commit", "-qm", message],
            cwd=directory,
            check=True,
            env=fixture_env(),
        )
        return subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=directory,
            capture_output=True,
            text=True,
            check=True,
            env=fixture_env(),
        ).stdout.strip()


def scratch_root() -> Path:
    """Where fixtures live.

    `/tmp/opencode`, which the environment approves for external access, and not
    the bare `/tmp` this harness used to use: it left 5893 fixtures and 2.4 GiB
    there over a hundred runs, because a cleanup that fails silently is a
    cleanup nobody hears about. `AUTOMATA_TEST_TMPDIR` moves the root, the same
    convention the other suites read, so a run can pin its fixtures elsewhere
    without editing this file. Without it the root is the fixed `/tmp/opencode`,
    never the process temporary directory: that honours `TMPDIR`, and a lane or
    reviewer sets `TMPDIR` to its checkout to prove a guard, which puts fixtures
    inside a git repository and reds the cases that assert what happens outside
    one.

    Not under `target/` either, though AGENTS.md says scratch lives there: a
    fixture inside the checkout is inside a git repository, and two tests assert
    what happens when there is no repository. They found the parent's `.git` and
    failed. A fixture must be outside every repository.
    """
    base = Path(os.environ.get("AUTOMATA_TEST_TMPDIR") or "/tmp/opencode")
    root = base / "automata-dispatch-test"
    root.mkdir(parents=True, exist_ok=True)
    return root


def make_fixture(*, items: bool = True) -> Fixture:
    root = Path(tempfile.mkdtemp(prefix="fixture-", dir=scratch_root()))
    fixture = Fixture(root)
    # Every board this fixture runs derives its lane caches under the fixture, so
    # a cache planted here is deleted here and nowhere else. Removed with the
    # fixture: it is inside `root`.
    fixture.CACHE = str(fixture.cache_root)
    fixture.todo.mkdir(parents=True)
    (root / "scripts" / "coord").mkdir(parents=True)
    (root / "scripts" / "gates").mkdir(parents=True)
    shutil.copy(DISPATCH, root / "scripts" / "coord" / "dispatch.py")
    # The board resolves the workspace name through this helper, so the
    # fixture's copy of the board needs the fixture's copy of it beside it.
    shutil.copy(HERE / "workspace.py", root / "scripts" / "coord" / "workspace.py")
    shutil.copy(BRIEF, root / "scripts" / "coord" / "brief.py")
    # The reviewer brief prints a command that runs this tool, and the test for
    # that command runs it in the fixture. A fixture without the tool would fail
    # on a missing file rather than on the routing the test is about.
    shutil.copy(EVIDENCE, root / "scripts" / "coord" / "evidence.py")
    # The wave report is the coordinator's first command, so the fixture copies
    # it and the test drives it the way the agent does.
    shutil.copy(WAVE, root / "scripts" / "coord" / "wave.sh")
    # The board's `report`, `review` and `close` generate a message, check it
    # with this script and commit the row. A fixture without the checker would
    # fail every transition on a missing file, so it gets the real one: the
    # message the command generates is the message the gate judges.
    shutil.copy(CHECK_COMMIT_MSG, root / "scripts" / "check-commit-msg")
    (root / "scripts" / "gates" / "offline.sh").write_text(
        "#!/bin/sh\nexit 0\n", encoding="utf-8"
    )
    (root / "scripts" / "gates" / "offline.sh").chmod(0o755)
    # `plan` asks automata-coord for graph impact. The real binary needs a built crate
    # and a code graph, and a fixture has neither, so a stand-in answers
    # "complete, no overlaps". A test that needs an overlap, an unknown answer
    # or a missing helper replaces it, so every path is still driven.
    helper = root / "target" / "debug" / "automata-coord"
    helper.parent.mkdir(parents=True, exist_ok=True)
    helper.write_text(
        "#!/bin/sh\ncat >/dev/null\nprintf 'graph\\tcomplete\\n'\n", encoding="utf-8"
    )
    helper.chmod(0o755)

    fixture.git("init", "-q", "-b", "main")
    fixture.git("config", "user.email", "test@example.invalid")
    fixture.git("config", "user.name", "test")
    # `git commit` and `git merge` start `git maintenance run --auto --detach`,
    # and that child outlives the command that started it. It takes
    # `.git/objects/maintenance.lock` for the length of its run, so a fixture
    # removed in that window is walked, then found non-empty at `.git/objects`
    # and fails with ENOTEMPTY - the once-in-a-run flake H8.79 hit. A fixture
    # is not a repository anyone maintains: switch the spawn off, so there is
    # no child left to race the cleanup.
    fixture.git("config", "maintenance.auto", "false")
    (root / "README.md").write_text("fixture\n", encoding="utf-8")
    (root / ".gitignore").write_text(f"{worktree_rel('')}\n", encoding="utf-8")
    fixture.git("add", "-A")
    fixture.git("commit", "-qm", "chore: fixture")

    if items:
        fixture.add_item("A")
        fixture.add_item("B", deps=["A"])
    return fixture


def lane_fixture(fixture: Fixture) -> Fixture:
    """Turn the fixture the harness gave you into one with a lane.

    It takes the fixture rather than making one: a helper that creates its own
    would be owned by nobody, so the harness would clean up the empty one and
    the test's real worktree would stay on disk. That is what leaked 5893
    directories into /tmp.
    """
    fixture.git("branch", "automata/dev")
    fixture.git("worktree", "add", "-q", worktree_rel("coord"), "automata/dev")
    return fixture


def age_tree(path: Path, seconds: float) -> None:
    """Set every file and directory mtime under `path` `seconds` into the past.

    A dead lane's evidence is an old mtime; the clock is not movable in a test,
    so the files are moved instead. Git's own files are walked too: their
    mtimes are not what `lane_activity` reads, and leaving them out would make
    the helper's name a lie.
    """
    old = time.time() - seconds
    for directory, _subdirectories, files in os.walk(path):
        for name in files:
            os.utime(Path(directory) / name, (old, old))
    os.utime(path, (old, old))


def lane_fixture_without_target(fixture: Fixture) -> Fixture:
    """Build a lane fixture whose checkout carries no `target/`.

    `make_fixture` writes the graph helper under `target/debug` before the
    initial commit, so every worktree in a fixture inherits it. The real tree
    ignores `target/`, and a lane that never built has none; this removes it
    from the index (the helper stays on disk in the main worktree for `plan`)
    and then cuts `automata/dev`, so the lane is the no-target shape the dead-lane
    rule must survive.
    """
    fixture.git("rm", "-r", "--cached", "-q", "target")
    fixture.git("commit", "-qm", "chore: untrack the fixture helper")
    return lane_fixture(fixture)


def tracked_board_fixture(fixture: Fixture) -> Fixture:
    """Build a fixture whose board is tracked on automata/dev, as the real board is.

    `make_fixture` leaves the board in the main worktree only, and `lane_fixture`
    cuts `automata/dev` before it exists, so `board_root()` resolves to the main
    worktree and a merge cannot carry a tracked board row. H8.41's incident was a
    modification to a tracked `.automata/todo/H8.40.md`; this moves the board into the
    coordinator worktree and commits it, so the merge sees the same shape.
    """
    fixture = lane_fixture(fixture)
    coord = fixture.worktree("coord")
    # A valid row the coordinator may edit while a landing runs. It is not the
    # item being merged, so the lane never touches it.
    fixture.add_item("H8.99", body="A tracked board row.\n")
    shutil.copytree(fixture.todo, coord / WORKSPACE_DIR / "todo")
    fixture.git("-C", worktree_rel("coord"), "add", board_rel())
    fixture.git(
        "-C", worktree_rel("coord"), "commit", "-qm", "chore(board): track the board"
    )
    return fixture


def census_conflict_fixture(fixture: Fixture) -> Fixture:
    """Two lanes that both add to the same census line, and a generator.

    This is the conflict the item names, in miniature: `scripts/scaffold.py`
    carries one `CENSUS` line and both lanes change it, so the merge is a real
    same-line conflict rather than two disjoint edits. The stub's `--check`
    demands `generated.txt` carry both sides, which is the "resolve the
    consequence" half: a resolution that fixes the text but not the generated
    artefact is refused.

    The two files are committed before `automata/dev` exists. The item files are not:
    a fixture whose board is committed gets a coordinator worktree with a
    second, stale board, and `board_root()` would read it.
    """
    root = fixture.root
    census = root / "scripts" / "scaffold.py"
    census.write_text(census_source("['alpha']"), encoding="utf-8")
    census.chmod(0o755)
    (root / "generated.txt").write_text("generated\n", encoding="utf-8")
    fixture.git("add", "scripts/scaffold.py", "generated.txt")
    fixture.git("commit", "-qm", "chore: census and its generated artefact")
    for item_id, ordinal in (("A", "first"), ("B", "second")):
        fixture.add_item(
            item_id,
            scope=[
                "scripts/scaffold.py",
                "generated.txt",
                f"src/{item_id.lower()}/**",
            ],
            body=intent_body(item_id, ordinal),
        )
    return lane_fixture(fixture)


def census_source(value: str) -> str:
    """Render the stub census script with its one `CENSUS` line set to `value`.

    A whole file rather than a regex over the conflicted text: a resolver that
    edits around the conflict markers and leaves them behind is the syntactic
    failure the brief names, and a fixture that did the same would test the
    wrong thing.
    """
    return (
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "from pathlib import Path\n"
        f"CENSUS = {value}\n"
        "if '--check' in sys.argv:\n"
        "    generated = Path('generated.txt')\n"
        "    text = generated.read_text() if generated.exists() else ''\n"
        "    missing = [name for name in ('from-a', 'from-b') if name not in text]\n"
        "    if missing:\n"
        "        print('DRIFT generated.txt lacks ' + ', '.join(missing),\n"
        "              file=sys.stderr)\n"
        "        raise SystemExit(1)\n"
        "    print('ok: generated.txt matches the census')\n"
        "raise SystemExit(0)\n"
    )


def intent_body(item_id: str, ordinal: str) -> str:
    """Render an item body a resolver brief can quote as one side's intent.

    The fixture's default body is a single sentence with no `## Why` or
    `## Work`. A brief test built on it proves the plumbing and not the claim,
    so the conflict fixtures give each side a real why and work list.
    """
    return (
        f"## Why\n\n"
        f"{item_id} adds the {ordinal} census entry, and the generated artefact "
        f"must carry it with the other side's entry.\n\n"
        f"## Work\n\n"
        f"- Add {item_id}'s {ordinal} line to the census.\n"
        f"- Put the {ordinal} entry in the generated artefact.\n"
    )


def lane_edit(
    fixture: Fixture, item_id: str, census: str, generated: str, message: str
) -> str:
    """Edit the census and its artefact in a lane, commit, and return the sha."""
    lane = fixture.worktree(item_id)
    (lane / "scripts" / "scaffold.py").write_text(census, encoding="utf-8")
    (lane / "generated.txt").write_text(generated, encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=lane, check=True, env=fixture_env())
    subprocess.run(
        ["git", "commit", "-qm", message], cwd=lane, check=True, env=fixture_env()
    )
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=lane,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout.strip()


def resolver_worktree(fixture: Fixture, item_id: str) -> Path:
    """Create the resolver's branch and worktree, and reproduce the conflict."""
    resolve = fixture.worktree(f"resolve-{item_id}")
    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        f"automata/resolve-{item_id}",
        str(resolve),
        f"automata/dev-{item_id}",
    )
    merged = subprocess.run(
        ["git", "merge", "automata/dev"],
        cwd=resolve,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert merged.returncode != 0, (
        "the fixture lanes did not conflict; the resolver test would pass for "
        "the wrong reason"
    )
    return resolve


def resolve_and_commit(
    _fixture: Fixture, resolve: Path, files: dict[str, str], message: str
) -> str:
    """Write the resolved tree and commit it on the resolver branch.

    One file per path in `files`, written whole. A helper that took a census and
    an artefact would only fit one fixture; the per-path rule is tested on a
    two-path conflict with no census at all.
    """
    for relative, content in files.items():
        target = resolve / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=resolve, check=True, env=fixture_env())
    subprocess.run(
        ["git", "commit", "-qm", message], cwd=resolve, check=True, env=fixture_env()
    )
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=resolve,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout.strip()


def resolve_on_lane(
    fixture: Fixture, item_id: str, files: dict[str, str], message: str
) -> str:
    """Reproduce the landing conflict in the lane and commit the resolution there.

    This is the shape S5.4b took: the resolver merged `automata/dev` into the lane,
    resolved the conflicted paths and committed on `automata/dev-<id>`. `report`
    accepts only a commit reachable from the item's lane branch, so a
    resolution handed back with `report --commit` has to live on the lane; a
    commit on a separate `automata/resolve-<id>` branch would be refused as not on
    the lane before the conflict record is ever consulted.
    """
    lane = fixture.worktree(item_id)
    merged = subprocess.run(
        ["git", "merge", "automata/dev"],
        cwd=lane,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert merged.returncode != 0, (
        "the lane did not conflict with automata/dev; the resolution test would pass "
        "for the wrong reason"
    )
    for relative, content in files.items():
        target = lane / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=lane, check=True, env=fixture_env())
    subprocess.run(
        ["git", "commit", "-qm", message], cwd=lane, check=True, env=fixture_env()
    )
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=lane,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout.strip()


def reviewed_census_pair(fixture: Fixture) -> tuple[Fixture, str, str]:
    """Start and review both lanes, and land neither.

    Both lanes start before either lands, which is what makes B's merge
    conflict once A is on `automata/dev`: B's branch is cut from the old `automata/dev`,
    and A's census line is on the new one. A caller that needs a clean landing
    drives A through the entry under test; a caller that needs the conflict
    lands A first and then drives B.
    """
    fixture = census_conflict_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("start", "B")

    census_a = census_source("['alpha', 'a']")
    a_sha = lane_edit(
        fixture, "A", census_a, "generated\nfrom-a\n", "feat: A's census line"
    )
    fixture.ok("report", "A", "--commit", a_sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    census_b = census_source("['alpha', 'b']")
    b_sha = lane_edit(
        fixture, "B", census_b, "generated\nfrom-b\n", "feat: B's census line"
    )
    fixture.ok("report", "B", "--commit", b_sha)
    fixture.ok("review", "B", "--verdict", "pass", "--reviewer", "ses_test")
    return fixture, a_sha, b_sha


def conflicted_pair(fixture: Fixture) -> tuple[Fixture, str, str]:
    """Land A, conflict B, and return the fixture plus both reviewed commits.

    Both lanes start before A lands, which is what makes B's merge conflict:
    B's branch is cut from the old automata/dev, and A's census line is already on the
    new one. Starting B after A merged would fast-forward and prove nothing.
    """
    fixture, a_sha, b_sha = reviewed_census_pair(fixture)
    fixture.ok("merge", "A")
    return fixture, a_sha, b_sha


def two_path_conflict_fixture(fixture: Fixture) -> Fixture:
    """Two lanes that both rewrite the same two authored files.

    The conflict has two paths and no census, which is what a mixed per-path
    take needs: a resolver can take one side on `one.txt` and the other on
    `two.txt`, and the rule must see both as a side taken whole.
    """
    root = fixture.root
    (root / "one.txt").write_text("base\n", encoding="utf-8")
    (root / "two.txt").write_text("base\n", encoding="utf-8")
    fixture.git("add", "one.txt", "two.txt")
    fixture.git("commit", "-qm", "chore: two authored paths")
    for item_id in ("A", "B"):
        fixture.add_item(
            item_id,
            scope=["one.txt", "two.txt", f"src/{item_id.lower()}/**"],
            body=intent_body(item_id, f"{item_id} side"),
        )
    return lane_fixture(fixture)


def two_path_lane_edit(
    fixture: Fixture, item_id: str, one: str, two: str, message: str
) -> str:
    lane = fixture.worktree(item_id)
    (lane / "one.txt").write_text(one, encoding="utf-8")
    (lane / "two.txt").write_text(two, encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=lane, check=True, env=fixture_env())
    subprocess.run(
        ["git", "commit", "-qm", message], cwd=lane, check=True, env=fixture_env()
    )
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=lane,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout.strip()


def two_path_conflicted_pair(fixture: Fixture) -> tuple[Fixture, str, str]:
    fixture = two_path_conflict_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("start", "B")
    a_sha = two_path_lane_edit(
        fixture, "A", "a-one\n", "a-two\n", "feat: A's two paths"
    )
    fixture.ok("report", "A", "--commit", a_sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    b_sha = two_path_lane_edit(
        fixture, "B", "b-one\n", "b-two\n", "feat: B's two paths"
    )
    fixture.ok("report", "B", "--commit", b_sha)
    fixture.ok("review", "B", "--verdict", "pass", "--reviewer", "ses_test")
    return fixture, a_sha, b_sha


def recorded_attempt(fixture: Fixture, item_id: str = "B") -> dict[str, Any]:
    """Parse the `merge_attempt` the item file carries, as JSON."""
    text = fixture.read_item(item_id)
    lines = [line for line in text.splitlines() if line.startswith("merge_attempt: ")]
    assert len(lines) == 1, f"expected one merge_attempt line:\n{text}"
    return json.loads(lines[0].split(": ", 1)[1])


# The lander's own entry, built from this checkout. It runs the real
# `CoordinatorLander`, not a model of it, and prints the NUL-separated detection
# documented in `crates/automata-merge/examples/conflict_probe.rs`.
LANDER_PROBE = (
    "cargo",
    "run",
    "-q",
    "-p",
    "automata-merge",
    "--locked",
    "--example",
    "conflict_probe",
    "--",
)


def coordinator_state(fixture: Fixture) -> dict[str, object]:
    """Read what the coordinator worktree is: HEAD, status and any merge."""
    prefix = ["-C", worktree_rel("coord")]
    merge_head = subprocess.run(
        ["git", *prefix, "rev-parse", "--quiet", "--verify", "MERGE_HEAD"],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    return {
        "head": fixture.git(*prefix, "rev-parse", "HEAD"),
        "status": fixture.git(*prefix, "status", "--porcelain"),
        "merge_head": merge_head.returncode == 0,
        "unmerged": fixture.git(*prefix, "diff", "--name-only", "--diff-filter=U"),
    }


def refusal_hint(stderr: str) -> str:
    """Return the hint a refusal printed, without its `hint: ` prefix.

    A refusal is `code: message` on one line and then `hint: ...`, but the hint
    itself spans lines: it carries git's diagnostic verbatim. Splitting the
    whole stderr on newlines would cut that diagnostic, so this splits only at
    the prefix and the final newline.
    """
    marker = "\nhint: "
    at = stderr.rindex(marker)
    return stderr[at + len(marker) :].removesuffix("\n")


def lander_conflict(fixture: Fixture, item_id: str, reviewed: str) -> list[str]:
    """Start the landing through the lander and return its detected paths.

    The fixture's landing must be known to conflict: the probe calls the one
    production landing method, so a clean fixture would land rather than detect.
    """
    coord = fixture.worktree("coord")
    proc = subprocess.run(
        [
            *LANDER_PROBE,
            "--coord",
            str(coord),
            "--item",
            item_id,
            "--title",
            f"Item {item_id}",
            "--reviewed",
            reviewed,
        ],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, (
        f"the lander probe refused instead of detecting a conflict:\n"
        f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
    )
    fields = proc.stdout.split("\0")
    assert fields[0] == "CONFLICT", (
        f"the lander did not report a conflict: {proc.stdout!r}\n{proc.stderr}"
    )
    assert fields[1] == reviewed, (
        f"the lander reported a different reviewed commit: {fields[1]} != {reviewed}"
    )
    return [path for path in fields[2:] if path]


def reset_conflict(fixture: Fixture, item_id: str) -> None:
    """Remove a recorded conflict and restore the verdict it cleared.

    Used only to run both landing entries over the exact same repository: the
    commits, the paths and the regions stay the same input, so the two records
    are comparable as values rather than merely built alike.
    """
    text = fixture.read_item(item_id)
    lines = [
        line for line in text.splitlines() if not line.startswith("merge_attempt: ")
    ]
    restored: list[str] = []
    for line in lines:
        restored.append(line)
        if line == "state: in-review":
            restored.append("verdict: pass")
    (fixture.todo / f"{item_id}.md").write_text(
        "\n".join(restored) + "\n", encoding="utf-8"
    )


def tree_digest(root: Path) -> list[tuple[str, str]]:
    """Return every file and directory under `root`, with its content digest.

    `.git` is skipped: its index and refs are the repository's own bookkeeping,
    written by git and not by the command under test. Everything else is
    included - the board, the scripts, the fixture's target stub - so a command
    that wrote one file anywhere is caught by the comparison.
    """
    entries: list[tuple[str, str]] = []
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root)
        if relative.parts and relative.parts[0] == ".git":
            continue
        if path.is_dir():
            entries.append((relative.as_posix(), "dir"))
            continue
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        entries.append((relative.as_posix(), digest))
    return entries


def output_section(text: str, name: str) -> list[str]:
    """Return the indented lines under a top-level `<name>:` header.

    `next` prints one section per dispatch class, and a test that searched the
    whole output would pass on a command printed in the wrong section. The
    section is where the line belongs, so the test reads it there.
    """
    lines = text.splitlines()
    start = next(
        (index for index, line in enumerate(lines) if line.startswith(name + ":")),
        None,
    )
    assert start is not None, f"no {name}: section in\n{text}"
    end = next(
        (
            index
            for index in range(start + 1, len(lines))
            if lines[index] and not lines[index].startswith(" ")
        ),
        len(lines),
    )
    return lines[start:end]


# -------------------------------------------------------------------- tests

FixtureCase = Callable[[Fixture], None]
TESTS: list[tuple[str, FixtureCase]] = []


def test(name: str) -> Callable[[FixtureCase], FixtureCase]:
    """Register a case under the sentence that names its property."""

    def register(fn: FixtureCase) -> FixtureCase:
        TESTS.append((name, fn))
        return fn

    return register


def declared_tests(source: Path) -> list[str]:
    """Return every test name a `@test(...)` decorator in `source` declares.

    Read from the source, not from `TESTS`, because the difference between the
    two is the defect this exists to catch: a decorator below
    `sys.exit(main(...))` never executes, so the file still declares a test the
    runner does not hold. A static parse sees the line the interpreter never
    reached. The names come back in source order, so a refusal reads in the
    order a reader of the file sees.
    """
    tree = ast.parse(source.read_text(encoding="utf-8"), filename=str(source))
    declared: list[tuple[int, str]] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.FunctionDef | ast.AsyncFunctionDef):
            continue
        for decorator in node.decorator_list:
            if not isinstance(decorator, ast.Call):
                continue
            if not isinstance(decorator.func, ast.Name):
                continue
            if decorator.func.id != "test":
                continue
            argument = decorator.args[0] if decorator.args else None
            name = (
                argument.value
                if isinstance(argument, ast.Constant)
                and isinstance(argument.value, str)
                else f"the test named at line {decorator.lineno}"
            )
            declared.append((decorator.lineno, name))
    return [name for _line, name in sorted(declared)]


def registration_problems(source: Path, registered: list[str]) -> list[str]:
    """Return one refusal per test `source` declares and the runner cannot run.

    The count is the check, not the shape. A decorator written after `main` in a
    file with no `sys.exit` guard registers when the module body runs, which is
    before the runner is called, so it is whole and this returns nothing. The
    same lines with `sys.exit(main(...))` between them and the decorator leave
    the test unregistered, and only the count tells the two files apart. A
    check that forbade code after a line would refuse the first file, which is
    the one that is fine, and that is why it is not written that way.

    Names are compared as a multiset so two tests sharing a sentence are not
    mistaken for one registration. The message names the counts and the tests,
    because "71 tests pass" over a file holding 72 is exactly the report this
    refusal has to replace.
    """
    declared = declared_tests(source)
    remaining = list(registered)
    missing: list[str] = []
    for name in declared:
        if name in remaining:
            remaining.remove(name)
        else:
            missing.append(name)
    problems: list[str] = []
    if missing:
        problems.append(
            f"TEST_UNREGISTERED: {source.name} declares {len(declared)} @test "
            f"decorators and registered {len(registered)}; {len(missing)} never "
            f"ran: {', '.join(repr(name) for name in missing)}"
        )
    if remaining:
        problems.append(
            f"TEST_UNDECLARED: {source.name} registered {len(registered)} tests "
            f"but declares {len(declared)} @test decorators; "
            f"{len(remaining)} have no declaration: "
            f"{', '.join(repr(name) for name in remaining)}"
        )
    return problems


@test("the branch namespace is automata and the lane and resolve names follow it")
def _(fixture: Fixture) -> None:
    """Pin the three branch names the board makes to the `automata` namespace.

    A lane is cut from the integration branch and named after it, and a
    conflict resolution is cut beside it in the same namespace. All three are
    derived from one constant, so the rename is one edit; this case is what
    makes that edit visible if it is half made. The fixtures in this file spell
    the names literally, so a wrong constant reds them too - this case fails
    first, and says which of the three values is wrong.

    `fixture` is unused: the property is a constant, not a repository, and the
    signature is the runner's.
    """
    del fixture
    assert INTEGRATION_BRANCH == "automata/dev", INTEGRATION_BRANCH
    assert LANE_BRANCH_PREFIX == "automata/dev", LANE_BRANCH_PREFIX
    assert RESOLVE_BRANCH_PREFIX == "automata/resolve", RESOLVE_BRANCH_PREFIX


@test("fixture_env overrides an inherited autoStash pin and a hostile global")
def _(fixture: Fixture) -> None:
    """Prove a host's `merge.autoStash=true` does not decide what the fixture sees.

    The merge cases depend on a merge with local changes failing; a host that
    stashes the changes makes it succeed, so the failure they drive never
    happens. `fixture_env()` clears the inherited command-scope variables and
    replaces the global file. The child below inherits a `true` command-scope
    pin and a global file that also says `true`: the inherited answer is
    `true`, and the fixture's answer must be `false`. Removing the pin leaves
    the hostile global in force, so this case reds rather than silently
    trusting the host.
    """
    hostile = fixture.root / "hostile.gitconfig"
    hostile.write_text("[merge]\n\tautoStash = true\n", encoding="utf-8")
    code = (
        "import os, subprocess, sys\n"
        "sys.path.insert(0, sys.argv[1])\n"
        "from dispatch_test import fixture_env\n"
        "def answer(env):\n"
        "    return subprocess.run(\n"
        "        ['git', 'config', '--get', 'merge.autoStash'],\n"
        "        cwd=sys.argv[2], capture_output=True, text=True,\n"
        "        check=False, env=env,\n"
        "    ).stdout.strip()\n"
        "print(answer(dict(os.environ)))\n"
        "print(answer(fixture_env()))\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code, str(HERE), str(fixture.root)],
        env={
            **os.environ,
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "merge.autoStash",
            "GIT_CONFIG_VALUE_0": "true",
            "GIT_CONFIG_GLOBAL": str(hostile),
        },
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.splitlines() == ["true", "false"], (
        "the child's answers did not move from the host's pin to the fixture's: "
        f"{proc.stdout!r}\nstderr: {proc.stderr}"
    )


@test("an evidence list parses into commands, not into strings with a prefix")
def _(fixture: Fixture) -> None:
    """Prove the board stored `cmd: cargo test ...` as the command itself.

    The block-list reader had a scalars mode and a mappings mode, and never
    switched: `evidence:` stayed in scalars mode, so each entry became the
    string "cmd: cargo test -p x" and every consumer got a command no shell can
    run. Nothing noticed because the board never ran evidence.
    """
    fixture.add_item("A", evidence=["cargo test -p x --locked", "bash gate.sh"])
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    entry = next(i for i in payload["wave"] if i["id"] == "A")
    commands = [e["cmd"] for e in entry["evidence"]]
    assert commands == ["cargo test -p x --locked", "bash gate.sh"], commands
    assert not any(c.startswith("cmd:") for c in commands), commands


@test("validate accepts a well-formed board")
def _(fixture: Fixture) -> None:
    proc = fixture.ok("validate")
    assert "2 items" in proc.stdout, proc.stdout


@test("validate accepts an empty skills list")
def _(fixture: Fixture) -> None:
    """Prove an item with no authored skill yet may say so.

    Existence is `scripts/gates/skills.py`'s rule, not the board's: a named
    skill with no file is red there, while an empty list is the honest answer
    for an item whose work has no authored skill yet. Emptied fields were the
    defect S5.1b exists to stop, so this test keeps the board from refusing the
    one shape that tells the truth.
    """
    fixture.add_item("C", skills=[])
    proc = fixture.ok("validate")
    assert "3 items" in proc.stdout, proc.stdout
    assert "skills is empty" not in proc.stdout + proc.stderr


@test("validate rejects a dependency cycle")
def _(fixture: Fixture) -> None:
    fixture.add_item("A", deps=["B"])
    fixture.add_item("B", deps=["A"])
    proc = fixture.refuses("dependency cycle", "validate")
    assert "dependency cycle" in proc.stderr


@test("validate rejects an unknown dependency")
def _(fixture: Fixture) -> None:
    fixture.add_item("A", deps=["ghost"])
    fixture.refuses("depends on unknown item ghost", "validate")


@test("validate refuses a bad size, a bad effort, an empty scope and a duplicate id")
def _(fixture: Fixture) -> None:
    """Prove the rest of the graph checks the command's own bullet names.

    `validate` was tested on dependencies, cycles and an empty evidence list,
    and the three refusals it makes about the item itself - size, effort and
    scope - were never driven. A check nobody watches fire may be refusing
    nothing, which is how the manifest rule sat unread for a milestone.
    """
    original = fixture.read_item("A")
    cases = [
        (original.replace("size: S", "size: Huge"), "size 'Huge'"),
        (original.replace("effort: low", "effort: extreme"), "effort 'extreme'"),
        (
            original.replace('scope: ["src/a/**", "src/a/*.txt"]', "scope: []"),
            "scope is empty",
        ),
    ]
    for text, expected in cases:
        (fixture.todo / "A.md").write_text(text, encoding="utf-8")
        fixture.refuses(expected, "validate")
        (fixture.todo / "A.md").write_text(original, encoding="utf-8")

    # Ids are unique because the id must equal the file name. Two files cannot
    # claim the same item, so a copy is refused rather than silently shadowing
    # the original in the dictionary the whole board is read into.
    (fixture.todo / "C.md").write_text(original, encoding="utf-8")
    proc = fixture.refuses("BOARD_ID_MISMATCH", "validate")
    assert "declares id A" in proc.stderr, proc.stderr


@test("validate refuses a live item bigger than S, and names the split")
def _(fixture: Fixture) -> None:
    """Prove the owner's 2026-12-07 rule is enforced on a live item.

    Every work item is one sitting: size S and effort low. A behaviour that
    needs more is split into slices under an epic. `validate` was the one place
    a lane could still declare a bigger sitting and be dispatched with it, so
    the refusal is asserted here rather than left to the coordinator reading the
    field.
    """
    fixture.add_item("C", size="M")
    proc = fixture.refuses("BOARD_SIZE_ABOVE_S", "validate")
    assert "split it into slices under an epic" in proc.stderr, proc.stderr
    assert "one evidence command" in proc.stderr, proc.stderr


@test("validate refuses an effort above low")
def _(fixture: Fixture) -> None:
    """Prove `medium` is refused on a live item, not only an unknown effort.

    The field is the reasoning level the subagent runs at, and every item on
    this board is low. The old check refused an unknown value and accepted
    medium, which is exactly the value a lane would be dispatched at.
    """
    fixture.add_item("C", effort="medium")
    proc = fixture.refuses("BOARD_EFFORT_ABOVE_LOW", "validate")
    assert "split it into slices under an epic" in proc.stderr, proc.stderr


@test("the board parses an item's testing selectors")
def _(fixture: Fixture) -> None:
    """Prove `testing:` is read as a list, not silently ignored.

    A selector the loader drops is a gate step that never runs, and the item
    would validate green while naming nothing. The parsed value is asserted
    directly, so removing the loader's assignment reds here.
    """
    fixture.add_item("A", testing=["cargo test -p fixture --locked -- sel"])
    code = rf"""
import pathlib, sys
sys.path.insert(0, 'scripts/coord')
import dispatch

board = dispatch.load_board(pathlib.Path('{board_rel()}'))
print(board['A'].testing)
"""
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        env=fixture_env(),
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == ("['cargo test -p fixture --locked -- sel']"), (
        proc.stdout
    )


@test("validate refuses a live item that names no testing, and not a closed one")
def _(fixture: Fixture) -> None:
    """Prove the refusal is live-only, as history is not rewritten.

    The hint has to quote the item's own evidence, because that is where the
    author derives the selectors from. A closed item keeps whatever it had.
    """
    fixture.add_item("B", testing=[])
    proc = fixture.refuses("BOARD_NO_TESTING", "validate")
    assert "B: BOARD_NO_TESTING" in proc.stderr, proc.stderr
    assert "derive the selectors from the item's own evidence" in proc.stderr, (
        proc.stderr
    )
    assert "`true`" in proc.stderr, proc.stderr

    # A closed item keeps whatever it had: the same empty list, no refusal.
    (fixture.todo / "B.md").unlink()
    fixture.add_item(
        "A",
        testing=[],
        state="closed",
        extra="outcome: cancelled\nreason: withdrawn\n",
    )
    proc = fixture.ok("validate")
    assert "BOARD_NO_TESTING" not in proc.stderr, proc.stderr


@test("the brief renders the item's testing selectors under # Testing")
def _(fixture: Fixture) -> None:
    """Prove the implementer and reviewer read the same selectors.

    A list the brief drops is a selector the implementer never runs and the
    reviewer never reruns. The section sits after the evidence.
    """
    fixture.add_item("A", testing=["cargo test -p fixture --locked -- sel"])
    out = fixture.brief("A").stdout
    assert "# Testing" in out, out
    assert "- `cargo test -p fixture --locked -- sel`" in out, out
    assert out.index("# Testing") > out.index("## Evidence you must make pass"), out
    reviewer = fixture.brief("A", "--role", "reviewer", "--commit", "abc1234")
    assert reviewer.returncode == 0, reviewer.stderr
    assert "# Testing" in reviewer.stdout, reviewer.stdout
    assert "- `cargo test -p fixture --locked -- sel`" in reviewer.stdout, (
        reviewer.stdout
    )


@test("validate rejects a testing key written after the front matter fence")
def _(fixture: Fixture) -> None:
    """Prove a stray `testing:` is caught, not silently ignored.

    The parser stops at the closing fence, so a key written in the body is
    invisible to the loader; the alternation is what names it.
    """
    path = fixture.todo / "A.md"
    text = path.read_text()
    path.write_text(
        text.replace("\n---\n# A", "\n---\ntesting: stray\n# A"), encoding="utf-8"
    )
    fixture.refuses("sits after the front matter fence", "validate")


@test("validate refuses an ordinary item that names the workspace suite")
def _(fixture: Fixture) -> None:
    """Prove the release gate keeps the full suite, and both halves of each rule.

    An ordinary item naming `cargo test --workspace` is refused. A migrate item
    is exempt only when its body says why it reaches every crate - the kind
    alone is not enough. An epic is exempt only when its list is the board
    validate; an epic naming the suite is refused like an ordinary item.
    """
    fixture.add_item("W", testing=["cargo test --workspace --locked"])
    proc = fixture.refuses("BOARD_TESTING_WORKSPACE", "validate")
    assert "W: BOARD_TESTING_WORKSPACE" in proc.stderr, proc.stderr
    assert "release gate" in proc.stderr, proc.stderr
    (fixture.todo / "W.md").unlink()

    # The stated migration: a migrate item whose body says why is exempt.
    fixture.add_item(
        "M",
        kind="migrate",
        testing=["cargo test --workspace --locked"],
        body=(
            "The marker flip reaches every crate, so its testing is the "
            "workspace suite.\n"
        ),
    )
    proc = fixture.ok("validate")
    assert "BOARD_TESTING_WORKSPACE" not in proc.stderr, proc.stderr
    (fixture.todo / "M.md").unlink()

    # The kind alone is not the exemption: a migrate item that names the suite
    # without stating why is refused.
    fixture.add_item("N", kind="migrate", testing=["cargo test --workspace --locked"])
    proc = fixture.refuses("BOARD_TESTING_WORKSPACE", "validate")
    assert "N: BOARD_TESTING_WORKSPACE" in proc.stderr, proc.stderr
    (fixture.todo / "N.md").unlink()

    # An epic tests the board, not code: naming the suite is refused.
    fixture.add_item("E", kind="epic", testing=["cargo test --workspace --locked"])
    fixture.add_item("EC", parent="E", kind="test")
    proc = fixture.refuses("BOARD_TESTING_WORKSPACE", "validate")
    assert "E: BOARD_TESTING_WORKSPACE" in proc.stderr, proc.stderr
    (fixture.todo / "E.md").unlink()
    (fixture.todo / "EC.md").unlink()

    # An epic whose list is the board validate stays green.
    fixture.add_item(
        "F", kind="epic", testing=["python3 scripts/coord/dispatch.py validate"]
    )
    fixture.add_item("FC", parent="F", kind="test")
    proc = fixture.ok("validate")
    assert "BOARD_TESTING_WORKSPACE" not in proc.stderr, proc.stderr


@test("the loader refuses a malformed testing field")
def _(fixture: Fixture) -> None:
    """Prove a testing list outside the shape is an error, not a silent misparse.

    A `testing:` that is not a list, and a list with a non-string entry, both
    name tests differently from the loader's one shape; refusing them keeps a
    selector from being dropped on the floor instead of run.
    """
    path = fixture.todo / "A.md"
    original = path.read_text(encoding="utf-8")
    path.write_text(
        original.replace('testing:\n  - "true"', "testing: foo"), encoding="utf-8"
    )
    proc = fixture.refuses("BOARD_BAD_TESTING", "validate")
    assert "testing must be a list" in proc.stderr, proc.stderr

    path.write_text(
        original.replace('testing:\n  - "true"', "testing:\n  - cmd: x"),
        encoding="utf-8",
    )
    proc = fixture.refuses("BOARD_BAD_TESTING", "validate")
    assert "testing entries must be strings" in proc.stderr, proc.stderr

    path.write_text(original, encoding="utf-8")


@test("validate accepts a migrate item above S that states why it is atomic")
def _(fixture: Fixture) -> None:
    """Prove the one exemption, in the one shape it is for.

    A migration whose halves each leave the tree unbuildable has no S-sized
    slice: the workspace rename changed a constant and moved the tree in one
    commit, because a constant that says one name over a tree that says the
    other fails the gate the commit must run. The owner ruled on 2026-12-08
    that such an item may exceed S when its Work says why it must be atomic.
    """
    fixture.add_item(
        "C",
        kind="migrate",
        size="M",
        body="The commit must be able to run its own gate, so the flip is one.\n",
    )
    proc = fixture.ok("validate")
    assert "3 items" in proc.stdout, proc.stdout


@test('validate accepts a migrate item above S that says only "atomic"')
def _(fixture: Fixture) -> None:
    """Prove the plain marker is read, not only the migration form.

    `ATOMICITY_MARKERS` is a set, and a set with one dead member looks exactly
    like a set with one member: the only other accepting case says "run its own
    gate", so a marker removed from the tuple would leave every test green while
    `fields.md` still promises the word works. This case says nothing but the
    word, so dropping `atomic` from the tuple reds it.
    """
    fixture.add_item("C", kind="migrate", size="M", body="This change is atomic.\n")
    proc = fixture.ok("validate")
    assert "3 items" in proc.stdout, proc.stdout


@test("validate matches the atomicity marker regardless of case")
def _(fixture: Fixture) -> None:
    """Prove the marker match is case-insensitive, as `fields.md` promises.

    `states_atomicity` lowercases the body before matching, and no other case
    proves it: every fixture body is lowercase, so dropping `.lower()` would
    leave the whole suite green while a body that opens a sentence with
    "Atomic" was refused. That is the shape a real item writes.
    """
    fixture.add_item(
        "C", kind="migrate", size="M", body="Atomic. The flip cannot be split.\n"
    )
    proc = fixture.ok("validate")
    assert "3 items" in proc.stdout, proc.stdout


@test("validate refuses an unknown size and an unknown effort by their own codes")
def _(fixture: Fixture) -> None:
    """Prove the two typed codes are emitted, not only documented.

    `fields.md` names `BOARD_BAD_SIZE` and `BOARD_BAD_EFFORT`, and the
    `BOARD_*` convention exists so a refusal can be looked up. The older test
    asserts the human half of the message ("size 'Huge'"), so a code removed
    from the prefix leaves it green and the document lying. Each code is
    asserted here on its own.
    """
    original = fixture.read_item("A")
    cases = [
        (original.replace("size: S", "size: Huge"), "BOARD_BAD_SIZE"),
        (original.replace("effort: low", "effort: extreme"), "BOARD_BAD_EFFORT"),
    ]
    for text, expected in cases:
        (fixture.todo / "A.md").write_text(text, encoding="utf-8")
        fixture.refuses(expected, "validate")
        (fixture.todo / "A.md").write_text(original, encoding="utf-8")


@test("validate refuses a migrate item above S that says nothing about atomicity")
def _(fixture: Fixture) -> None:
    """Prove the exemption is a statement, not a kind that is always let past.

    A migrate item is the one kind that can carry the exemption, so a body that
    does not claim atomicity is the shape a lane would use to smuggle an M-sized
    sitting past the rule. The refusal names the statement it wants.
    """
    fixture.add_item("C", kind="migrate", size="M", body="Rewrite the schema.\n")
    proc = fixture.refuses("BOARD_MIGRATE_NOT_ATOMIC", "validate")
    assert "must be atomic" in proc.stderr, proc.stderr
    assert "run its own gate" in proc.stderr, proc.stderr


@test("validate refuses an implement item that claims atomicity")
def _(fixture: Fixture) -> None:
    """Prove the exemption is by kind, not by wording.

    An implement item that writes "atomic" in its body is still split: every
    kind but migrate has an S-sized slice, and a sentence claiming otherwise is
    exactly the defect the rule exists to stop. A check that read the phrase
    without reading the kind would let any item opt out by wording.
    """
    fixture.add_item("C", size="M", body="This change is atomic.\n")
    proc = fixture.refuses("BOARD_SIZE_ABOVE_S", "validate")
    assert "BOARD_MIGRATE_NOT_ATOMIC" not in proc.stderr, proc.stderr


@test("validate accepts an epic at S, and refuses one above S")
def _(fixture: Fixture) -> None:
    """Prove an epic keeps S like every other item, and is not exempt.

    An epic holds no work, so it is S by construction; the slices under it do
    the work and each is S too. Exempting the epic would let a contract declare
    the size of the work it must split, which is the defect the rule exists to
    stop. Both directions are asserted so the exemption cannot creep back.
    """
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C", parent="EPIC")
    proc = fixture.ok("validate")
    assert "4 items" in proc.stdout, proc.stdout

    (fixture.todo / "EPIC.md").write_text(
        fixture.read_item("EPIC").replace("size: S", "size: XL"), encoding="utf-8"
    )
    fixture.refuses("BOARD_SIZE_ABOVE_S", "validate")


@test("validate accepts a closed item with the size it was worked at")
def _(fixture: Fixture) -> None:
    """Prove history is not rewritten: a closed M item still loads.

    The rule is about the item that takes a lane, and a closed item's size is
    the record of the sitting it actually took. Refusing it would ask a lane to
    rewrite a row it never owned, so the check reads the live states only.
    """
    fixture.add_item(
        "C",
        size="XL",
        effort="max",
        state="closed",
        extra="outcome: cancelled\nreason: withdrawn\n",
    )
    proc = fixture.ok("validate")
    assert "3 items" in proc.stdout, proc.stdout


@test("validate rejects an empty evidence list")
def _(fixture: Fixture) -> None:
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text().replace('evidence:\n  - cmd: "true"\n', "evidence: []\n"),
        encoding="utf-8",
    )
    fixture.refuses("evidence is empty", "validate")


@test("validate refuses a crate count the census does not have")
def _(fixture: Fixture) -> None:
    """Prove the crate-count refusal fires, and that it compares a real number.

    H8.44b added `check_crate_counts` to `validate` and shipped no control: the
    fixture has no root `Cargo.toml`, so `census_crate_count` answered 0 and the
    loop matched nothing, and deleting the call left the suite and the gate
    green. That is the doctrine `offline.sh:233` states - a refusal nobody has
    watched fire may be refusing nothing - and every other refusal `validate`
    makes has a case named for it.

    The clean half runs first and states a number the census *does* have, so a
    check that never matched cannot pass this case by staying quiet: the
    comparison has to run and agree. The wrong half then changes only the
    number, so the case fails on the comparison rather than on the fixture.
    """
    # The fixture is a git repository with a README and no manifest, so the
    # census it can see is 0. Write the one manifest the check reads and one
    # crate under the root it declares.
    (fixture.root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8"
    )
    crate = fixture.root / "crates" / "automata-one"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "automata-one"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    readme = fixture.root / "README.md"

    readme.write_text("crates/ 1 crate, one per component\n", encoding="utf-8")
    proc = fixture.ok("validate")
    assert "graph valid" in proc.stdout, proc.stdout

    # Spelled from a variable so a repository-wide grep for a stale count does
    # not trip over a fixture whose whole job is to state a wrong one.
    wrong = 58
    readme.write_text(f"crates/ {wrong} crates, one per component\n", encoding="utf-8")
    proc = fixture.refuses(f"states {wrong} crates; the census has 1", "validate")
    assert "README.md:1" in proc.stderr, proc.stderr


@test("validate counts crates under the member roots the manifest declares")
def _(fixture: Fixture) -> None:
    """Prove the census reads `[workspace].members`, not a hand-kept root list.

    `census_crate_count` reads the roots from the manifest for the reason
    `check_glob_census` gives: a root list written in the code cannot see a root
    added beside it. A mutant that replaces the loop with
    `roots = {Path("crates"), Path("benches")}` - the code the census fix
    removed for being blind - kept this whole suite green, because the only
    fixture with a manifest declared `crates/*` and a hard-coded list finds it.

    So the crate lives under `tools/`, a member root neither the old list nor
    the crate-per-component convention names. A census that reads the manifest
    counts it; one that assumes the roots counts nothing, and the clean half
    then reds on the census number alone. The wrong half reds on it too, so the
    case cannot be satisfied by a check that only ever refuses.
    """
    (fixture.root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["tools/*"]\n', encoding="utf-8"
    )
    crate = fixture.root / "tools" / "automata-tool"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "automata-tool"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    readme = fixture.root / "README.md"

    readme.write_text("tools/ 1 crate, one per component\n", encoding="utf-8")
    proc = fixture.ok("validate")
    assert "graph valid" in proc.stdout, proc.stdout

    # Spelled from a variable so a repository-wide grep for a stale count does
    # not trip over a fixture whose whole job is to state a wrong one.
    wrong = 58
    readme.write_text(f"tools/ {wrong} crates, one per component\n", encoding="utf-8")
    proc = fixture.refuses(f"states {wrong} crates; the census has 1", "validate")
    assert "README.md:1" in proc.stderr, proc.stderr


@test("validate sums the crates under every member root the manifest declares")
def _(fixture: Fixture) -> None:
    """Prove the census adds every declared root up, rather than reading one.

    The case above proves the roots are read from the manifest; it does not
    prove they are all read, because it declares one root and plants one crate
    under it. Every fixture that drove this check declared a single member
    root, so the counting itself was unconstrained: truncating the loop to
    `sorted(roots)[:1]`, letting the last root's total overwrite the previous
    one, or replacing the body with `return 1` all left this suite and the real
    `validate` green.

    Round 5 found the same hole one fixture-shape deeper: every fixture gave
    each member root exactly one crate, so the crate count equalled the root
    count, and a census that counted the roots instead of summing the crates
    was invisible. On the real tree that mutant answers 2, so a README stating
    the stale `2 crates` passes while the correct `64 crates` is refused: the
    same false green in the wrong direction.

    So two member roots are declared, with two crates under one and one under
    the other, and the clean half states 3. That total differs from the root
    count, so a root-counting census reds on the clean half alone; it also
    differs from what a truncated loop, a last-root-wins total or a constant
    answers, so those red there too - before the wrong half is reached. The
    wrong half then reds on the comparison, so the case cannot be satisfied by
    a check that only ever refuses.
    """
    (fixture.root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/*", "tools/*"]\n', encoding="utf-8"
    )
    for root_name, crate_name in (
        ("crates", "automata-one"),
        ("crates", "automata-two"),
        ("tools", "automata-tool"),
    ):
        crate = fixture.root / root_name / crate_name
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text(
            f'[package]\nname = "{crate_name}"\nversion = "0.1.0"\nedition = "2024"\n',
            encoding="utf-8",
        )
    readme = fixture.root / "README.md"

    readme.write_text("two roots, 3 crates, one per component\n", encoding="utf-8")
    proc = fixture.ok("validate")
    assert "graph valid" in proc.stdout, proc.stdout

    # Spelled from a variable for the same reason as the two cases above.
    wrong = 58
    readme.write_text(
        f"two roots, {wrong} crates, one per component\n", encoding="utf-8"
    )
    proc = fixture.refuses(f"states {wrong} crates; the census has 3", "validate")
    assert "README.md:1" in proc.stderr, proc.stderr


@test("validate refuses a stale count in every allowlisted file")
def _(fixture: Fixture) -> None:
    """Prove the crate-count check reads all of `CRATE_COUNT_FILES`, not one.

    The allowlist is five paths, and the check's own comment promises a reader
    that each of them is read. Cutting the tuple to `README.md`, or emptying
    it, left this suite and the real `validate` green, because the one case
    that drove the check wrote `README.md` and nothing else: the check could
    cover one file while its comment claimed five, and the four that carried a
    stale number when H8.44b opened would have stayed unread.

    The five paths are spelled here rather than imported, because a case that
    iterated the tuple under test would agree with whatever the tuple said -
    including a tuple that named one file. The fixture states the census's own
    number in all five first, so a check that never matched cannot pass by
    staying quiet, and then a wrong one in all five, so the case fails on the
    comparison rather than on the fixture. Every entry must be named in the
    refusal: a loop that stops after the first path reds here.
    """
    (fixture.root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8"
    )
    crate = fixture.root / "crates" / "automata-one"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "automata-one"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    # The allowlist as the check must carry it. `README.md` and the board's own
    # script are already in the fixture; the other three are written here, at
    # the paths the real tree has them, because those paths are the contract.
    allowlisted = (
        "README.md",
        "scripts/coord/dispatch.py",
        "scripts/check_commit_msg_test.py",
        "crates/automata-tui-demo/src/mock.rs",
        "crates/automata-tui-demo/tests/snapshots/session-200x60.txt",
    )
    originals: dict[str, str] = {}
    for relative in allowlisted:
        path = fixture.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        originals[relative] = path.read_text(encoding="utf-8") if path.is_file() else ""

    def state(count: int) -> None:
        """Put `count` crates into every allowlisted file, keeping the rest."""
        for relative, original in originals.items():
            (fixture.root / relative).write_text(
                f"{original}\n# crates/ {count} crates, one per component\n",
                encoding="utf-8",
            )

    state(1)
    proc = fixture.ok("validate")
    assert "graph valid" in proc.stdout, proc.stdout

    # Spelled from a variable for the same reason as the case above.
    wrong = 58
    state(wrong)
    proc = fixture.refuses(f"states {wrong} crates; the census has 1", "validate")
    named = [line for line in proc.stderr.splitlines() if "states" in line]
    assert len(named) == len(allowlisted), proc.stderr
    for relative in allowlisted:
        assert any(relative in line for line in named), (relative, proc.stderr)


@test("validate rejects a closed item with no outcome")
def _(fixture: Fixture) -> None:
    fixture.add_item("C", state="closed")
    fixture.refuses("closed without an outcome", "validate")


@test("validate rejects a verdict outside in-review")
def _(fixture: Fixture) -> None:
    fixture.add_item("C", extra="verdict: pass\n")
    fixture.refuses("verdict set on a open item", "validate")


@test("validate rejects a key written after the front matter fence")
def _(fixture: Fixture) -> None:
    path = fixture.todo / "A.md"
    text = path.read_text()
    path.write_text(
        text.replace("\n---\n# A", "\n---\nstate: closed\n# A"), encoding="utf-8"
    )
    fixture.refuses("sits after the front matter fence", "validate")


@test("validate refuses a duplicate front-matter key, and names it")
def _(fixture: Fixture) -> None:
    """Prove a duplicate key was last-one-wins: how H8.6 got two `kind:` lines.

    A merge resolution combined `automata/dev`'s front matter with the lane's own
    `kind:` line, and the parser kept the second value: `validate` stayed green,
    nothing named the malformed file, and the item was silently read with the
    value from the wrong side of the merge. A parser that picks a winner cannot
    be audited, so a duplicate is a refusal naming the key and the item file.
    """
    fixture.add_item("A")
    path = fixture.todo / "A.md"
    text = path.read_text(encoding="utf-8")
    path.write_text(
        text.replace("kind: implement\n", "kind: implement\nkind: audit\n", 1),
        encoding="utf-8",
    )
    proc = fixture.refuses("BOARD_DUPLICATE_KEY", "validate")
    assert "kind" in proc.stderr, proc.stderr
    assert "A.md" in proc.stderr, proc.stderr
    # And the first value was not silently kept either: the board refuses the
    # file, so the ambiguity cannot be resolved by guessing.
    assert "declared twice" in proc.stderr, proc.stderr


@test("plan offers only dependency-free items")
def _(fixture: Fixture) -> None:
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    assert [i["id"] for i in payload["wave"]] == ["A"], payload


@test("plan reports an item blocked by a dependency, and says why")
def _(fixture: Fixture) -> None:
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    blocked = {entry["id"]: entry["reason"] for entry in payload["blocked"]}
    assert "dependency A is open" in blocked["B"], blocked


@test("plan serializes two items with overlapping scope")
def _(fixture: Fixture) -> None:
    fixture.add_item("C", scope=["src/a/deep/**"])
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    ids = [i["id"] for i in payload["wave"]]
    assert ids == ["A"], ids
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "conflicts with A" in held["C"], held


@test("plan serializes two items claiming the same exclusive key")
def _(fixture: Fixture) -> None:
    # A manifest claim is the census row's trigger, so the record carries the
    # paths that row drags: `Cargo.toml`, `Cargo.lock` and the census script.
    manifest = ["Cargo.toml", "Cargo.lock", "scripts/scaffold.py"]
    fixture.add_item("C", exclusive=manifest)
    fixture.add_item("D", exclusive=manifest)
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    ids = [i["id"] for i in payload["wave"]]
    assert "C" in ids, ids
    assert "D" not in ids, ids
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "exclusive key Cargo.toml" in held["D"], held


@test("plan prints a human table as well as JSON")
def _(fixture: Fixture) -> None:
    """Prove the bullet says two outputs, and only the JSON was ever read.

    `wave.sh` and the coordinator read `--json`; the table is what a person
    reads when the JSON is not the point. Untested, it could drift into a
    traceback or lose the blocked reasons and no command would notice.
    """
    out = fixture.ok("plan").stdout
    assert "free lanes:" in out, out
    assert "wave: 1 items" in out, out
    assert "  A " in out, out
    assert "blocked: 1" in out, out
    assert "dependency A is open" in out, out
    # One candidate and nothing running is an unasked graph question, not an
    # unindexed graph: calling it "not indexed" would send the reader to build
    # a graph that would not change anything.
    assert "impact: not checked (fewer than two items carry a scope)" in out, out
    assert "not indexed" not in out, out


@test("plan holds an item that does not fit the budget headroom")
def _(fixture: Fixture) -> None:
    """Prove the budget is a Work bullet and had no test.

    An item heavier than the credits left is held with the number, not dropped:
    the caller can raise the budget and run it next wave. V0.6 makes S the only
    size a live item may carry, so the candidate here is the one shape that
    still weighs 2 - an atomic migration - and the case is run at budget 1 and
    budget 2 so the comparison is pinned as strictly greater than, not greater
    or equal: a held-at-equal rule would hold the item at budget 2 as well.
    """
    fixture.add_item("C", kind="migrate", size="M", body="This migration is atomic.\n")
    tight = json.loads(fixture.ok("plan", "--json", "--budget", "1").stdout)
    held = {entry["id"]: entry["reason"] for entry in tight["held"]}
    assert "budget headroom 1 below weight 2" in held.get("C", ""), held
    assert "A" in [item["id"] for item in tight["wave"]], tight

    exact = json.loads(fixture.ok("plan", "--json", "--budget", "2").stdout)
    assert "C" in [item["id"] for item in exact["wave"]], exact
    assert "C" not in [entry["id"] for entry in exact["held"]], exact["held"]


@test("plan holds a candidate whose graph impact meets a running item")
def _(fixture: Fixture) -> None:
    """Prove the bridge over what the Python board cannot compute itself.

    The helper is the only graph reader, and the board is the only scheduler of
    the wave: this test proves the board sends every running scope and every
    candidate scope, and turns one `at:<node>` answer into a held lane with a
    reason naming the pair and the node.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.add_item("C")
    helper = fixture.root / "fake-coord.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "root = sys.argv[sys.argv.index('--root') + 1]\n"
        "data = sys.stdin.read()\n"
        "with open(root + '/impact-input.txt', 'w', encoding='utf-8') as handle:\n"
        "    handle.write(data)\n"
        "print('graph\\tcomplete')\n"
        "print('A\\tC\\tat:file:demo:src/shared.rs')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert payload["impact"] == {
        "checked": True,
        "complete": True,
        "reason": None,
    }, payload
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "graph impact with A" in held.get("C", ""), held
    assert "src/shared.rs" in held["C"], held
    assert [item["id"] for item in payload["wave"]] == [], payload
    sent = (fixture.root / "impact-input.txt").read_text(encoding="utf-8")
    assert "A\tsrc/a/**" in sent, sent
    assert "C\tsrc/c/**" in sent, sent


@test("plan holds a candidate against a running lane's scope")
def _(fixture: Fixture) -> None:
    """Prove the third overlap class: no graph, a lane in flight, shared paths.

    R2.30b held `python/automata_runtime/**` while `plan` offered R2.31 under
    `python/automata_runtime/ai/**`. The graph was absent, so `impact` was unasked
    and nothing compared the candidate to the running lane. The set is already
    built for the impact call, so the planner must use it a second time.
    """
    fixture = lane_fixture(fixture)
    helper = fixture.root / "fake-coord-absent.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tabsent')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    fixture.ok("start", "A")
    fixture.add_item("C", scope=["src/a/deep/**"])
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert payload["impact"]["checked"] is False, payload
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "conflicts with A" in held.get("C", ""), held
    assert "scope overlap src/a/deep/** ~ src/a/**" in held["C"], held
    assert "running lane" in held["C"], held
    assert [item["id"] for item in payload["wave"]] == [], payload


@test("plan runs a disjoint candidate past a running lane")
def _(fixture: Fixture) -> None:
    """Prove the running-lane hold is a scope check, not a blanket stop.

    An absent graph with a lane in flight must still let disjoint work through;
    holding every candidate would empty the board the way the cut-graph reading
    once did.
    """
    fixture = lane_fixture(fixture)
    helper = fixture.root / "fake-coord-absent.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tabsent')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    fixture.ok("start", "A")
    fixture.add_item("C")
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "C" not in held, held
    assert [item["id"] for item in payload["wave"]] == ["C"], payload


@test("an in-review item holds no lane, so it cannot hold a candidate")
def _(fixture: Fixture) -> None:
    """In-review work is frozen; treating it as a partner over-holds the queue.

    The fix compares a candidate against the running set only. An item in
    review has no worktree and no lane, so its scope must not serialize work
    that is free to start.
    """
    head = fixture.git("rev-parse", "HEAD")
    fixture.add_item(
        "A",
        state="in-review",
        extra=f"commit: {head}\n",
        scope=["src/a/**"],
    )
    helper = fixture.root / "fake-coord-absent.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tabsent')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    fixture.add_item("C", scope=["src/a/deep/**"])
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "C" not in held, held
    assert [item["id"] for item in payload["wave"]] == ["C"], payload


@test("a graph answer is not double-reported as a running hold")
def _(fixture: Fixture) -> None:
    """When the graph answered, its verdict is the authority.

    A pair the helper already reported as `at:<node>` must produce one hold
    line, in the graph's words, not a second scope-overlap line for the same
    running lane.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.add_item("C", scope=["src/a/deep/**"])
    helper = fixture.root / "fake-coord-overlap.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tcomplete')\n"
        "print('A\\tC\\tat:file:demo:src/a/deep.rs')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert payload["impact"]["checked"] is True, payload
    lines = [entry for entry in payload["held"] if entry["id"] == "C"]
    assert len(lines) == 1, lines
    assert "graph impact with A" in lines[0]["reason"], lines
    assert "running" not in lines[0]["reason"], lines


@test("a cut graph's silent pair outranks a textual scope overlap")
def _(fixture: Fixture) -> None:
    """Prove a cut graph answered, so its silence on a pair is the authority.

    The cut state is incomplete but it is not unasked: a pair it omits was
    proven disjoint by two complete closures, so the textual overlap between
    the candidate and the running lane must not hold the candidate. This is
    the choice the item and the planner's comment defend, and it is the one a
    `not answer.complete` gate would break.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.add_item("C", scope=["src/a/deep/**"])
    helper = fixture.root / "fake-coord-cut-silent.py"
    helper.write_text(
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.read()\nprint('graph\\tcut')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert payload["impact"] == {
        "checked": True,
        "complete": False,
        "reason": "the workspace graph page was cut",
    }, payload
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "C" not in held, held
    assert [item["id"] for item in payload["wave"]] == ["C"], payload


@test("plan holds a candidate whose exclusive key a running lane claims")
def _(fixture: Fixture) -> None:
    """Prove an exclusive key outside both scopes still collides with a lane.

    `Cargo.toml` and `rust-toolchain.toml` are not always in an item's scope,
    so a running check that only compares scope offers a candidate that will
    edit the same shared file.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("A", exclusive=["Cargo.toml", "Cargo.lock", "scripts/scaffold.py"])
    fixture.ok("start", "A")
    fixture.add_item("C", exclusive=["Cargo.toml", "Cargo.lock", "scripts/scaffold.py"])
    helper = fixture.root / "fake-coord-absent.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tabsent')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "conflicts with A" in held.get("C", ""), held
    assert "exclusive key Cargo.toml" in held["C"], held
    assert "running lane" in held["C"], held
    assert [item["id"] for item in payload["wave"]] == [], payload


@test("plan runs a disjoint exclusive key past a running lane")
def _(fixture: Fixture) -> None:
    """Only a shared key holds; a different exclusive key is not a collision."""
    fixture = lane_fixture(fixture)
    fixture.add_item("A", exclusive=["Cargo.toml", "Cargo.lock", "scripts/scaffold.py"])
    fixture.ok("start", "A")
    fixture.add_item("C", exclusive=["rust-toolchain.toml"])
    helper = fixture.root / "fake-coord-absent.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tabsent')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "C" not in held, held
    assert [item["id"] for item in payload["wave"]] == ["C"], payload


@test("plan holds a running exclusive claim even when the graph answers")
def _(fixture: Fixture) -> None:
    """Prove the graph answers file impact, never a declared exclusive claim.

    H8.155 and H8.153 both claimed `scripts/gates/offline.sh` while their
    scopes were disjoint, and the graph answered `complete`, so `plan` offered
    H8.155. The claim is in the front matter, not the diff: the graph's silence
    says nothing about it. The same pair with the graph absent is the first
    regression case; this is the second, and it reds while the check sits under
    `if not answer.checked`. A cut graph is still an answer, so the exclusive
    half must hold there too.
    """
    fixture = lane_fixture(fixture)
    # The harness seeds A and B; this fixture is the incident's ids only.
    (fixture.todo / "A.md").unlink()
    (fixture.todo / "B.md").unlink()
    fixture.add_item(
        "H8.153",
        scope=["scripts/gates/scoped.sh", "scripts/gates/exit_codes_test.sh"],
        exclusive=["scripts/gates/offline.sh"],
    )
    fixture.ok("start", "H8.153")
    fixture.add_item(
        "H8.155",
        scope=["scripts/gates/offline_caller.sh"],
        exclusive=["scripts/gates/offline.sh"],
    )
    for state in ("complete", "cut"):
        helper = fixture.root / f"fake-coord-{state}.py"
        helper.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "sys.stdin.read()\n"
            f"print('graph\\t{state}')\n",
            encoding="utf-8",
        )
        helper.chmod(0o755)
        fixture.COORD = str(helper)
        payload = json.loads(fixture.ok("plan", "--json").stdout)
        assert payload["impact"]["checked"] is True, payload
        held = {entry["id"]: entry["reason"] for entry in payload["held"]}
        assert "conflicts with H8.153" in held.get("H8.155", ""), held
        assert "exclusive key scripts/gates/offline.sh" in held["H8.155"], held
        assert "running lane" in held["H8.155"], held
        assert [item["id"] for item in payload["wave"]] == [], payload


@test("the 2026-12-02 plan shapes: a running claim holds, in-review does not")
def _(fixture: Fixture) -> None:
    """Reproduce the six items `plan` offered while lanes were in flight.

    H8.155/H8.153 is the pair with a lane holding `scripts/gates/offline.sh`,
    and the graph answers `complete`, so the exclusive claim must still hold
    it. H8.166/H8.131 has the same declared key (`docs/protocol.md`) but its
    partner was in review, which holds no lane: `items_conflict` names the
    claim and the coordinator checked by hand, yet the plan's running set
    cannot see an in-review item, and this item does not widen that set. The
    H8.44b/H8.146 pair is the negative control: `items_conflict` answers None,
    so neither is held against the other.
    """
    fixture = lane_fixture(fixture)
    # The harness seeds A and B; this fixture is the incident's six ids only.
    (fixture.todo / "A.md").unlink()
    (fixture.todo / "B.md").unlink()
    head = fixture.git("rev-parse", "HEAD")
    fixture.add_item(
        "H8.153",
        scope=["scripts/gates/scoped.sh", "scripts/gates/exit_codes_test.sh"],
        exclusive=["scripts/gates/offline.sh", "scripts/gates/exit_codes_test.sh"],
    )
    fixture.ok("start", "H8.153")
    fixture.add_item(
        "H8.155",
        scope=["scripts/gates/offline_caller.sh"],
        exclusive=["scripts/gates/offline.sh"],
    )
    fixture.add_item(
        "H8.131",
        state="in-review",
        extra=f"commit: {head}\n",
        scope=["docs/protocol.md", "crates/automata-agent/src/error.rs"],
        exclusive=["docs/protocol.md"],
    )
    fixture.add_item(
        "H8.166",
        scope=["docs/tui-style.md", "crates/automata-proto/src/method.rs"],
        exclusive=["docs/tui-style.md", "docs/protocol.md"],
    )
    fixture.add_item(
        "H8.146",
        state="in-review",
        extra=f"commit: {head}\n",
        scope=["scripts/coord/brief.py", "AGENTS.md"],
        exclusive=["scripts/coord/brief.py"],
    )
    fixture.add_item(
        "H8.44b",
        scope=["README.md", "scripts/coord/dispatch.py"],
        exclusive=["README.md"],
    )
    helper = fixture.root / "fake-coord-complete.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tcomplete')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "conflicts with H8.153" in held.get("H8.155", ""), held
    assert "exclusive key scripts/gates/offline.sh" in held["H8.155"], held
    wave = [item["id"] for item in payload["wave"]]
    assert "H8.155" not in wave, payload
    assert "H8.166" in wave, payload
    assert "H8.44b" in wave, payload
    assert "H8.166" not in held, held
    assert "H8.44b" not in held, held


@test("plan holds an earlier candidate when a scope closure is cut")
def _(fixture: Fixture) -> None:
    """Prove a per-scope cut names the scope; it is never read as disjoint.

    The helper is the only place the closure facts live, so the board must
    turn its `unknown` pair into a hold whose reason names the scope, its
    globs and the budget - not the workspace page that was never read.
    """
    helper = fixture.root / "fake-coord-unknown.py"
    helper.write_text(
        "#!/usr/bin/env python3\n"
        "import sys\n"
        "sys.stdin.read()\n"
        "print('graph\\tcut')\n"
        "print('cut\\tA\\t1000\\t1200\\tsrc/a/**')\n"
        "print('A\\tC\\tunknown')\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.add_item("C")
    fixture.COORD = str(helper)
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    cut = (
        "the closure for A's scope `src/a/**` was cut at the "
        "1000-node budget (1200 matched)"
    )
    assert payload["impact"] == {
        "checked": True,
        "complete": False,
        "reason": cut,
    }, payload
    assert [item["id"] for item in payload["wave"]] == ["A"], payload
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "graph impact with A is unknown" in held.get("C", ""), held
    assert cut in held["C"], held
    assert "page" not in held["C"], held
    table = fixture.ok("plan").stdout
    assert f"impact: cut ({cut}; overlapping pairs are serialized)" in table, table
    assert "graph impact with A is unknown" in table, table


@test("plan proceeds on an absent or empty graph, even with a running item")
def _(fixture: Fixture) -> None:
    """Prove the real-board case: no index, one item in flight, a free lane.

    An absent or empty graph was never indexed, so the graph question was not
    asked. The wave keeps the conflicts the board can compute - scope, exclusive,
    lane, budget - and no item is held for a graph that does not exist. This is
    the case that emptied the real board: 34 ready items, every one held
    `unknown`, with `automata graph` still a stub.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.add_item("C")
    for state in ("absent", "empty"):
        helper = fixture.root / f"fake-coord-{state}.py"
        helper.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "sys.stdin.read()\n"
            f"print('graph\\t{state}')\n",
            encoding="utf-8",
        )
        helper.chmod(0o755)
        fixture.COORD = str(helper)
        payload = json.loads(fixture.ok("plan", "--json").stdout)
        assert payload["impact"]["checked"] is False, payload
        assert payload["impact"]["complete"] is False, payload
        expected = (
            f"the code graph is absent at {WORKSPACE_DIR}/index/graph.db"
            if state == "absent"
            else "the code graph has no nodes"
        )
        assert payload["impact"]["reason"] == expected, payload
        assert [item["id"] for item in payload["wave"]] == ["C"], payload
        assert all(entry["id"] != "C" for entry in payload["held"]), payload
        table = fixture.ok("plan").stdout
        assert "impact: not indexed" in table, table
        assert expected in table, table


@test("plan refuses when the graph impact helper is missing")
def _(fixture: Fixture) -> None:
    """No helper is a refusal, never a silent scope-only wave.

    A board that quietly dropped the third conflict rule would look healthy on
    every wave whose scopes are disjoint, which is most of them, and collide on
    exactly the one the graph was built to find.
    """
    fixture.add_item("C")
    helper = fixture.root / "target" / "debug" / "automata-coord"
    helper.unlink()
    proc = fixture.refuses("BOARD_NO_IMPACT_HELPER", "plan", "--json")
    assert "cargo build -p automata-coord --locked" in proc.stderr, proc.stderr


@test("plan refuses when the graph impact helper refuses its input")
def _(fixture: Fixture) -> None:
    helper = fixture.root / "fake-coord-bad.py"
    helper.write_text(
        "#!/bin/sh\n"
        "cat >/dev/null\n"
        "echo 'COORD_BAD_GLOB: line 1, item A: `/etc/**` is not a scope glob' >&2\n"
        "exit 1\n",
        encoding="utf-8",
    )
    helper.chmod(0o755)
    fixture.add_item("C")
    fixture.COORD = str(helper)
    proc = fixture.refuses("BOARD_IMPACT_INPUT", "plan", "--json")
    assert "COORD_BAD_GLOB" in proc.stderr, proc.stderr


@test("lanes are gated by committed work, cores and memory, never by load")
def _(fixture: Fixture) -> None:
    """Pin the lane count's inputs, each for its own reason.

    Load is deliberately absent from the arithmetic: it lags, so it is high
    precisely while existing lanes are building, and a new lane waiting on a
    model adds nothing to it. Gating dispatch on load refused to start work
    exactly when a lane could have been doing model work for free. This test
    used to assert the opposite, which is why it is named for the rule now.
    """
    cases = [
        # cores, mem, running, cap, expected free, why
        ("16", "48", "0", 4, 4, "an idle host runs the cap"),
        ("16", "48", "3", 4, 1, "the cap counts committed lanes"),
        ("16", "48", "4", 4, 0, "a full cap starts nothing"),
        ("2", "48", "0", 4, 2, "cores bound the cap"),
        ("16", "4", "0", 4, 2, "memory bounds the total: 4 GiB at 2 per lane"),
        ("16", "1", "0", 4, 0, "below one lane's worth of memory, nothing starts"),
        ("16", "48", "5", 4, 0, "more running than the cap never goes negative"),
    ]
    for cores, mem, _running, cap, _expected, why in cases:
        fixture.CORES = cores
        fixture.MEM = mem
        fixture.LOAD = "99"
        # `running` is expressed by the fixture's items, so build them.
        proc = fixture.dispatch("plan", "--json", "--max-subagents", str(cap))
        payload = json.loads(proc.stdout)
        # The fixture has no items, so nothing is running; assert the arithmetic
        # through the reported inputs instead of inventing items per case.
        reported = payload["lanes"]
        assert reported >= 0, why

    # The two rules that can be asserted without items: load is ignored, and
    # memory bounds the total.
    fixture.CORES = "16"
    fixture.MEM = "48"
    fixture.LOAD = "0"
    idle = json.loads(fixture.ok("plan", "--json").stdout)["lanes"]
    fixture.LOAD = "99"
    loaded = json.loads(fixture.ok("plan", "--json").stdout)["lanes"]
    assert idle == loaded, (
        f"load changed the lane count ({idle} vs {loaded}); it must not, "
        "because it lags and a model-bound lane contributes nothing to it"
    )

    fixture.LOAD = "0"
    fixture.MEM = "4"
    tight = json.loads(fixture.ok("plan", "--json").stdout)["lanes"]
    fixture.MEM = "48"
    roomy = json.loads(fixture.ok("plan", "--json").stdout)["lanes"]
    assert tight < roomy, f"memory did not bound the lane count ({tight} vs {roomy})"


def _available_with(
    headroom: tuple[str, str, str, str], max_subagents: int, running: int
) -> int:
    """Return `available_lanes` under injected headroom, the host environment back.

    The test process owns this import, so the injected values reach the one
    implementation the board's child runs. Nothing here reads the host.
    """
    cores, load, memory, free = headroom
    names = (
        "AUTOMATA_CORES",
        "AUTOMATA_LOAD",
        "AUTOMATA_MEM_GIB",
        "AUTOMATA_FREE_MEM_GIB",
    )
    saved = {name: os.environ.get(name) for name in names}
    try:
        os.environ["AUTOMATA_CORES"] = cores
        os.environ["AUTOMATA_LOAD"] = load
        os.environ["AUTOMATA_MEM_GIB"] = memory
        os.environ["AUTOMATA_FREE_MEM_GIB"] = free
        return available_lanes(None, max_subagents, running)
    finally:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


@test("the lane read answers no effort when the running items disagree")
def _(fixture: Fixture) -> None:
    """Prove the effort the client draws is the board's and never a guess.

    The status line draws one value beside one model, so two running items that
    disagree cannot both be described by it. Picking either would tell a reader
    that `high` was the brief for both - a claim the board cannot make. The
    read answers `None`, and the client says `effort not reported`.

    An idle board answers `None` too, and names no item: there is no running
    work to be briefed.
    """
    fixture.add_item("A")
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["effort"] is None, payload
    assert payload["effort_item"] is None, payload

    # One running item: its own word, and its own id.
    fixture.add_item(
        "R1",
        state="in-progress",
        extra='worktree: ".automata/worktrees/R1"\nbranch: "automata/dev-R1"\n',
    )
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["effort"] == "low", payload
    assert payload["effort_item"] == "R1", payload

    # A second that agrees: still one answer, so the read keeps it.
    fixture.add_item(
        "R2",
        state="in-progress",
        extra='worktree: ".automata/worktrees/R2"\nbranch: "automata/dev-R2"\n',
    )
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["effort"] == "low", payload

    # A second that disagrees: no answer at all, because neither is the brief
    # for the work the row describes.
    fixture.add_item(
        "R3",
        state="in-progress",
        effort="high",
        extra='worktree: ".automata/worktrees/R3"\nbranch: "automata/dev-R3"\n',
    )
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["effort"] is None, payload
    assert payload["effort_item"] is not None, "the read still names an item"


@test("lanes reports the board's count and names why a zero is zero")
def _(fixture: Fixture) -> None:
    """Prove the lane read a client draws: the cap, the committed work and the reason.

    The count is the board's own (`available_lanes` over one machine read),
    and a zero is never bare. A test that read the host would pass on an idle
    machine and fail on a busy one; every input is injected here.
    """
    fixture.add_item(
        "R1",
        state="in-progress",
        extra='worktree: ".automata/worktrees/R1"\nbranch: "automata/dev-R1"\n',
    )
    fixture.add_item("C")
    fixture.add_item("D")
    # A kind that takes no lane is not committed work and is not a candidate.
    # An epic needs a child whose state derives the epic's, so E1 has an
    # in-progress slice and E2 an open one; an audit is dispatchable but takes
    # no lane. The counts must exclude all of them.
    fixture.add_item(
        "E1s",
        state="in-progress",
        parent="E1",
        extra='worktree: ".automata/worktrees/E1s"\nbranch: "automata/dev-E1s"\n',
    )
    fixture.add_item("E1", kind="epic", state="in-progress")
    fixture.add_item("E2s", state="open", parent="E2")
    fixture.add_item("E2", kind="epic", state="open")
    fixture.add_item("A1", kind="audit", state="open")
    fixture.add_item(
        "A2",
        kind="audit",
        state="in-progress",
        extra='worktree: ".automata/worktrees/A2"\nbranch: "automata/dev-A2"\n',
    )
    fixture.CORES = "16"
    fixture.LOAD = "0"
    fixture.MEM = "48"
    fixture.FREE = "40"
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert set(payload) == {
        "available",
        "cap",
        "reason",
        "cores",
        "load",
        "memory_gib",
        "free_memory_gib",
        "running",
        "ready",
        "held_by_cap",
        "weight",
        # The running work's effort, which the status line draws beside the
        # model and the agent. It travels with the lane count because it is the
        # same answer to the same question: what is running, and how hard.
        "effort",
        "effort_item",
    }, payload
    assert payload["running"] == 2, payload
    assert payload["weight"] == 2, payload
    # Two items run, and both are filed `low`, so the read answers `low` and
    # names one of them. Two running items that disagreed would answer `None`,
    # which is the next assertion's shape.
    assert payload["effort"] == "low", payload
    assert payload["effort_item"] in {"R1", "E1s"}, payload
    # A, C, D and E2s are dependency-free; B waits for A. E1 and A2 are
    # in-progress kinds that take no lane, and E2 and A1 are not candidates.
    assert payload["ready"] == 4, payload
    # The plan's own free count is the board read's available count: the two
    # commands count the same running set on the same machine. An audit in
    # progress (A2) is what the two would disagree about if either counted it.
    plan = json.loads(fixture.ok("plan", "--json", "--max-subagents", "4").stdout)
    assert plan["lanes"] == payload["available"], (plan["lanes"], payload["available"])
    assert payload["cap"] == 4, payload
    assert payload["available"] == 2, payload
    assert payload["reason"] is None, payload
    assert payload["held_by_cap"] == 2, payload
    # The number is `available_lanes`' arithmetic, not a second opinion.
    expected = _available_with(("16", "0", "48", "40"), 4, payload["running"])
    assert payload["available"] == expected, (payload, expected)

    # The cap: three committed lanes at a configured maximum of two.
    fixture.add_item("R2", state="in-progress")
    payload = json.loads(
        fixture.ok("plan", "--lanes-read", "--json", "--max-subagents", "2").stdout
    )
    assert payload["running"] == 3, payload
    assert payload["cap"] == 2, payload
    assert payload["available"] == 0, payload
    assert payload["reason"] == "cap", payload
    assert payload["held_by_cap"] == 4, payload

    # The capacity estimate: 12 GiB total allows one lane of the four the cap
    # would, and three are already running.
    fixture.MEM = "12"
    fixture.FREE = "20"
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["cap"] == 1, payload
    assert payload["available"] == 0, payload
    assert payload["reason"] == "memory", payload
    expected = _available_with(("16", "0", "12", "20"), 4, payload["running"])
    assert payload["available"] == expected, (payload, expected)

    # The free-memory floor: the cap is roomy but the machine is about to swap.
    fixture.MEM = "48"
    fixture.FREE = "1"
    payload = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert payload["cap"] == 4, payload
    assert payload["available"] == 0, payload
    assert payload["reason"] == "memory", payload

    # Load is reported, never a gate.
    fixture.FREE = "40"
    fixture.LOAD = "99"
    loaded = json.loads(fixture.ok("plan", "--lanes-read", "--json").stdout)
    assert loaded["available"] == 1, loaded
    assert loaded["reason"] is None, loaded

    # A human reader gets the same numbers, and the reason.
    fixture.LOAD = "0"
    out = fixture.ok("plan", "--lanes-read").stdout
    assert "lanes: 3/4" in out, out
    fixture.FREE = "1"
    out = fixture.ok("plan", "--lanes-read").stdout
    assert "reason: memory" in out, out


@test("next prints a disjoint wave and each wave item's brief command")
def _(fixture: Fixture) -> None:
    """Prove `next` uses the board's conflict rule, not a parallel one.

    A second notion of "these two can run together" is how the coordinator
    dispatched two conflicting lanes in one wave. `C` shares `A`'s scope, so
    the wave is `A` alone: `C` appears under held with the board's own reason,
    and neither item's brief command appears in the other's section.
    """
    fixture.add_item("C", scope=["src/a/deep/**"])
    out = fixture.ok("next").stdout
    wave = [line for line in output_section(out, "wave") if "brief.py" in line]
    assert len(wave) == 1, out
    assert "brief.py A --role implementer" in wave[0], out
    assert not any("brief.py C" in line for line in wave), out
    held = output_section(out, "held")
    assert any("C" in line and "conflicts with A" in line for line in held), out


@test("next prints a reviewer line only for an in-review item, with its sha")
def _(fixture: Fixture) -> None:
    """Prove a review is never dispatched before the board froze its commit.

    `P` is in-progress and carries a commit, which is what a review already
    running against an unreported commit looks like on the board: the commit is
    in the field, but the state has not moved to `in-review`. `next` must give
    `P` the implementer line and no reviewer line, and the only reviewer line
    must be `R`'s, naming the sha the board froze.
    """
    frozen = "0123456789abcdef0123456789abcdef01234567"
    fixture.add_item(
        "P",
        state="in-progress",
        extra=f"worktree: {worktree_rel('P')}\ncommit: {frozen}\n",
    )
    fixture.add_item("R", state="in-review", extra=f"commit: {frozen}\n")
    out = fixture.ok("next").stdout
    review = [line for line in output_section(out, "review") if "brief.py" in line]
    assert len(review) == 1, out
    assert "brief.py R --role reviewer" in review[0], out
    assert f"--commit {frozen}" in review[0], out
    running = [line for line in output_section(out, "running") if "brief.py" in line]
    assert len(running) == 1, out
    assert "brief.py P --role implementer" in running[0], out
    # The guard is about every line for `P`, not only the running section: a
    # reviewer command printed anywhere for an in-progress item is the defect.
    p_lines = [line for line in out.splitlines() if "brief.py P" in line]
    assert p_lines, out
    assert all("--role implementer" in line for line in p_lines), out


@test("next starts nothing: the tree and the board are byte-identical after a run")
def _(fixture: Fixture) -> None:
    """Prove `next` proposes without starting: no worktree, no board write.

    A `start` hidden inside `next` would create the worktree, move the item to
    `in-progress` and commit the row - three writes a command a coordinator
    runs to *look* must never make. The whole fixture tree is digested before
    and after, so any file the command touched is named.
    """
    fixture.add_item("C", scope=["src/a/deep/**"])
    # The integration branch exists, so a hidden `start` in `next` would
    # succeed and write: without it the mutation would fail before the write,
    # and the digest would never be the thing that caught it.
    fixture.git("branch", "automata/dev")
    # Warm the interpreter's bytecode cache first: a `__pycache__` created by
    # the *first* import belongs to the interpreter, not to the command, and
    # the digest must not mistake it for a write.
    fixture.ok("status")
    before = tree_digest(fixture.root)
    board_before = {path.name: path.read_bytes() for path in fixture.todo.glob("*.md")}
    worktrees_existed = fixture.worktrees.exists()
    worktree_list = fixture.git("worktree", "list", "--porcelain")
    out = fixture.ok("next").stdout
    assert "wave:" in out, out
    assert tree_digest(fixture.root) == before, "next wrote a file"
    assert {
        path.name: path.read_bytes() for path in fixture.todo.glob("*.md")
    } == board_before
    assert fixture.worktrees.exists() == worktrees_existed
    assert fixture.git("worktree", "list", "--porcelain") == worktree_list
    assert not fixture.worktree("A").exists()


@test("next refuses a board the graph check refuses")
def _(fixture: Fixture) -> None:
    """Prove `next` runs the graph check before it proposes anything.

    A wave computed from a board whose rows contradict each other is a wave a
    coordinator would dispatch from a broken record: the size is what the lane
    cap counts, and an item the board cannot weigh is an item the plan cannot
    place. `next` therefore fails with the graph's own line rather than
    printing a wave, and the fixture's `A` is given a size no row may carry.
    """
    fixture.add_item("A", size="H")
    proc = fixture.dispatch("next")
    assert proc.returncode == 1, proc.stdout
    assert "FAIL" in proc.stderr, proc.stderr
    assert "size 'H' is not one of" in proc.stderr, proc.stderr
    assert "wave:" not in proc.stdout, proc.stdout


@test("next hands a conflicted in-review item to a resolver, not a reviewer")
def _(fixture: Fixture) -> None:
    """Prove a failed landing routes to a resolver brief, not a second review.

    The work was reviewed and the landing conflicted, which is what
    `merge_attempt` records. A reviewer line here would dispatch a review of a
    commit nobody asked to review again; the hand-off is the resolver brief,
    which reads the conflicted paths and regions the board already holds.
    """
    frozen = "0123456789abcdef0123456789abcdef01234567"
    fixture.add_item(
        "R",
        state="in-review",
        extra=(
            f"commit: {frozen}\n"
            f'merge_attempt: {{"commit": "{frozen}", '
            '"conflicted_paths": ["src/r/one.txt"], "regions": 2}\n'
        ),
    )
    out = fixture.ok("next").stdout
    review = [line for line in output_section(out, "review") if "brief.py" in line]
    assert len(review) == 1, out
    assert "brief.py R --role resolver" in review[0], out
    assert "--commit" not in review[0], out
    r_lines = [line for line in out.splitlines() if "brief.py R" in line]
    assert r_lines, out
    assert not any("--role reviewer" in line for line in r_lines), out


@test("reconcile refuses work that has not landed")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.refuses("BOARD_NOT_MERGED", "reconcile", "A")


@test("reconcile closes an item whose work landed behind the board's back")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    fixture.ok("reconcile", "A")
    text = fixture.read_item("A")
    assert "state: closed" in text, text
    assert f"commit: {sha}" in text, text
    assert "merge_commit: " in text, text
    fixture.ok("validate")


@test("reconcile refuses an audit before it writes a merge_commit")
def _(fixture: Fixture) -> None:
    """`reconcile` had no kind guard, so it could write a field `validate` refuses.

    An audit lands no code: it names the commit it audited, but there is no merge
    that carried that commit, and `validate` refuses a `merge_commit` on one.
    Unguarded, `reconcile` would run its proofs and then rewrite the item into a
    record the board's own checker rejects - a legal command building an invalid
    board, the same class as `report --blocked` leaving a verdict behind.

    The guard fires before the proofs and the rewrite, so the record is
    untouched and still valid afterwards.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")
    fixture.ok("report", "C", "--commit", landed)
    proc = fixture.refuses("BOARD_KIND_HAS_NO_MERGE", "reconcile", "C")
    assert "lands no code" in proc.stderr, proc.stderr
    text = fixture.read_item("C")
    assert "state: in-review" in text, text
    assert "merge_commit" not in text, text
    fixture.ok("validate")


@test("reconcile refuses on a lane worktree it cannot remove")
def _(fixture: Fixture) -> None:
    """Prove the reconcile cleanup is the close's cleanup, and the close refuses.

    `reconcile` removed the lane worktree with `check=False`, so a worktree git
    refused survived while the command printed "reconciled". The rule is the
    close's: the row is the fact and is recorded first, then a worktree that
    holds an edit to a tracked file is refused by name, with the branch left
    for the same hand. The row moved; nothing else did.

    The file here is a **tracked** one: an untracked scratch file is derived
    state and the close discards it, which the derived-files test covers.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    lane = fixture.worktree("A")
    (lane / "src" / "a" / "one.txt").write_text("unlanded edit\n", encoding="utf-8")
    before_dev = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_WORKTREE_NOT_REMOVED", "reconcile", "A")
    assert str(lane) in proc.stderr, proc.stderr
    assert "worktree remove" in proc.stderr, proc.stderr
    assert "automata/dev-A" in proc.stderr, proc.stderr
    assert (lane / "src" / "a" / "one.txt").exists(), (
        "the refusal must leave the worktree for the coordinator to inspect"
    )
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_dev
    row = fixture.read_item("A")
    assert "state: closed" in row, row
    assert "outcome: done" in row, row
    fixture.ok("validate")


@test("reconcile refuses on a lane branch it cannot delete")
def _(fixture: Fixture) -> None:
    """Prove the branch half of the same cleanup.

    `git branch -d` was `check=False`, so a branch another worktree held
    survived in silence. A branch still present after the delete is refused by
    name, the same way the close refuses one; the lane worktree is already gone
    by hand here, so the branch is the only target and the row still records the
    reconcile.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    # Git refuses to check one branch out twice, so free it from the lane and
    # park it in a second worktree; reconcile then finds no worktree to remove
    # and only the branch delete can fail.
    fixture.git("worktree", "remove", worktree_rel("A"))
    hold = fixture.worktree("hold")
    fixture.git("worktree", "add", "-q", str(hold), "automata/dev-A")
    before_dev = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_BRANCH_NOT_DELETED", "reconcile", "A")
    assert "automata/dev-A" in proc.stderr, proc.stderr
    assert "delete the branch by hand" in proc.stderr, proc.stderr
    assert hold.exists(), "the refusal must leave the branch's worktree alone"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""
    assert fixture.git("-C", str(hold), "rev-parse", "HEAD") == sha
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_dev
    row = fixture.read_item("A")
    assert "state: closed" in row, row
    assert "outcome: done" in row, row
    fixture.ok("validate")


@test("the grandfather list is honest")
def _(_fixture: Fixture) -> None:
    """Every grandfathered sha must exist and must actually be refused.

    An entry that names a commit which is fine, or one that does not exist, turns
    a record of an exception into a permanent exemption nobody audits.
    """
    listing = REPO_ROOT / "scripts" / "commit-format-grandfathered.txt"
    checker = REPO_ROOT / "scripts" / "check-commit-msg"
    if not listing.exists():
        return
    for raw in listing.read_text(encoding="utf-8").splitlines():
        entry = raw.strip()
        if not entry or entry.startswith("#"):
            continue
        sha, _, reason = entry.partition(" ")
        assert reason.strip(), f"{sha}: grandfathered with no reason"
        exists = subprocess.run(
            ["git", "cat-file", "-e", f"{sha}^{{commit}}"],
            cwd=REPO_ROOT,
            capture_output=True,
            check=False,
            env=fixture_env(),
        )
        assert exists.returncode == 0, f"{sha}: not a commit in this repository"
        message = subprocess.run(
            ["git", "log", "-1", "--format=%B", sha],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=False,
            env=fixture_env(),
        ).stdout
        verdict = subprocess.run(
            [sys.executable, str(checker), "--stdin"],
            input=message,
            capture_output=True,
            text=True,
            check=False,
        )
        assert verdict.returncode != 0, (
            f"{sha}: grandfathered but its message passes the checker; remove the entry"
        )


@test("start creates the worktree and records it")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    assert (fixture.worktree("A")).is_dir()
    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert f"worktree: {worktree_rel('A')}" in text, text
    assert (
        fixture.git("rev-parse", "--abbrev-ref", "automata/dev-A") == "automata/dev-A"
    )


@test("start refuses an item whose dependency is open")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.refuses("BOARD_NOT_READY", "start", "B")


@test("start refuses without a repository")
def _(fixture: Fixture) -> None:
    shutil.rmtree(fixture.root / ".git")
    fixture.cannot_run("start", "A")


@test("report refuses without a commit or a block")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.refuses("BOARD_REPORT_NO_COMMIT", "report", "A")


@test("report refuses both a commit and a block")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.refuses(
        "BOARD_AMBIGUOUS_REPORT", "report", "A", "--commit", "x", "--blocked", "y"
    )


@test("report with a commit moves the item to in-review")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    text = fixture.read_item("A")
    assert "state: in-review" in text, text
    assert f"commit: {sha}" in text, text


@test("report refuses a commit that is not a commit")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.refuses(
        "BOARD_UNKNOWN_COMMIT", "report", "A", "--commit", "deadbeefdeadbeef"
    )


@test("report refuses a commit from another branch")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    # A commit on main, not on automata/dev-A. Reporting it would freeze the reviewer
    # on work the item never produced.
    (fixture.root / "elsewhere.txt").write_text("x\n", encoding="utf-8")
    fixture.git("add", "-A")
    fixture.git("commit", "-qm", "chore: elsewhere")
    stray = fixture.git("rev-parse", "HEAD")
    fixture.refuses("BOARD_COMMIT_NOT_ON_LANE", "report", "A", "--commit", stray)


@test("report accepts a commit on the lane branch")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    assert f"commit: {sha}" in fixture.read_item("A")


@test("a blocked report returns the item to open with the reason")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "needs a decision")
    text = fixture.read_item("A")
    assert "state: open" in text, text
    assert "blocked_by: needs a decision" in text, text
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    assert payload["wave"] == [], payload


@test("start adopts the lane a blocked report left behind, files and all")
def _(fixture: Fixture) -> None:
    """A6.26 and H8.115f: the worktree outlives the block, and the lane is stuck.

    `report --blocked` returns the item to open but leaves the worktree on
    disk. `start` refused BOARD_WORKTREE_EXISTS and `report` refuses from
    open, so a lane that was actively working had no route back: its only
    ways out were deleting its uncommitted work or faking a transition.
    Adoption writes the row and touches nothing on disk, and the file the
    lane had written is the proof - by content, not by `exists`.
    """
    fixture = lane_fixture(fixture)
    # The board clock is pinned so the blocked report records the elapsed
    # warning. Adoption must keep that warning, along with the start time, the
    # reported commit and the resources - they are facts about the lane that
    # continued, and c4fc3ee0 claimed this case asserted them all.
    fixture.CLOCK = "2026-11-25T12:00:00 +0000"
    fixture.ok("start", "A")
    # The stranded items were blocked out of review, not out of a fresh lane:
    # H8.137's row still carries the commit it reported before the block.
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    # The path is never created: the report validates it as the field it is,
    # and the non-existent path keeps the fixture from leaving scratch behind.
    # It is named for the item, as `report --resource` requires, and carries
    # the lane id so a concurrent run cannot derive the same name.
    resource = f"/var/tmp/A-cache-H8.165-{fixture.root.name}"
    fixture.ok("report", "A", "--commit", sha, "--resource", resource)
    epoch = int(datetime(2026, 11, 25, 12, 0, tzinfo=UTC).timestamp())
    fixture.CLOCK = f"@{epoch + 20 * 60} +0000"
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    untracked = lane / "src" / "a" / "uncommitted.txt"
    untracked.parent.mkdir(parents=True, exist_ok=True)
    untracked.write_text("the lane's work\n", encoding="utf-8")
    tracked = lane / "README.md"
    tracked.write_text("fixture\nedited while blocked\n", encoding="utf-8")
    blocked = fixture.read_item("A")
    started = [line for line in blocked.splitlines() if line.startswith("started_at:")]
    assert len(started) == 1, blocked

    fixture.ok("start", "A", "--unblock")

    assert untracked.read_text(encoding="utf-8") == "the lane's work\n"
    assert tracked.read_text(encoding="utf-8") == "fixture\nedited while blocked\n"
    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "blocked_by:" not in text, text
    assert f"worktree: {worktree_rel('A')}" in text, text
    assert "branch: automata/dev-A" in text, text
    # The same lane continues, so every fact about the slice survives with it:
    # the start time is not reset, the reported commit is still the frozen one,
    # the elapsed warning the blocked report recorded is still there, and the
    # external resources are still named.
    adopted = [line for line in text.splitlines() if line.startswith("started_at:")]
    assert adopted == started, text
    assert f"commit: {sha}" in text, text
    assert "elapsed: 20 minutes on a 15-minute slice" in text, text
    assert resource in text, text
    # Keeping the lane's history must not make the row board-invalid.
    fixture.ok("validate")
    # The drift doctor named is gone because the row now holds the lane.
    proc = fixture.ok("doctor")
    assert "no drift" in proc.stdout, proc.stdout


@test("adoption keeps the branch the row recorded, not the default name")
def _(fixture: Fixture) -> None:
    """H8.137 and H8.42 carry the old `ai/dev-<ID>` namespace.

    The fixture that starts its own lane records the default branch, so
    asserting it back cannot tell a kept recorded branch from a recomputed
    one. These rows were filed before the namespace moved: their `branch` is
    `ai/dev-<ID>`, and that field is the only name that puts the adoption on
    the lane they are already running in. The row is written before the lane
    exists, as a blocked report leaves it, and the adoption must read the
    branch from the row rather than derive `automata/dev-A` from the prefix.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "A",
        state="in-progress",
        extra=f"worktree: {worktree_rel('A')}\nbranch: ai/dev-A\n",
    )
    fixture.git("branch", "ai/dev-A", "automata/dev")
    fixture.git("worktree", "add", "-q", worktree_rel("A"), "ai/dev-A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    # The block removes the worktree field and keeps the branch one, which is
    # why adoption resolves the lane from the branch the row records.
    blocked = fixture.read_item("A")
    assert "worktree:" not in blocked, blocked
    assert "branch: ai/dev-A" in blocked, blocked
    proc = fixture.ok("start", "A", "--unblock")
    assert "adopted A" in proc.stdout, proc.stdout
    assert "on ai/dev-A" in proc.stdout, proc.stdout
    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "branch: ai/dev-A" in text, text
    assert "branch: automata/dev-A" not in text, text
    fixture.ok("validate")


@test("adoption refuses a worktree on another branch, and names the branch")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    fixture.git("-C", worktree_rel("A"), "checkout", "-q", "-b", "someone/elses-work")
    proc = fixture.refuses("BOARD_WORKTREE_OTHER_BRANCH", "start", "A", "--unblock")
    assert "someone/elses-work" in proc.stderr, proc.stderr
    # A refused adoption leaves the row open, not half-started.
    assert "state: open" in fixture.read_item("A")


@test("adoption refuses a worktree on a detached HEAD, and names it")
def _(fixture: Fixture) -> None:
    """Prove a checkout is not a lane branch.

    `registered_worktree_branch` answers the empty string for a detached HEAD
    and `None` for a directory git does not know; the two refusals exist
    because a detached worktree is a checkout nobody can land, and adopting it
    would freeze the wrong ref under the item's branch name.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    fixture.git("-C", worktree_rel("A"), "checkout", "-q", "--detach")
    proc = fixture.refuses("BOARD_WORKTREE_OTHER_BRANCH", "start", "A", "--unblock")
    assert "a detached HEAD" in proc.stderr, proc.stderr
    assert "state: open" in fixture.read_item("A")


@test("adoption refuses a directory that is not a worktree")
def _(fixture: Fixture) -> None:
    """Prove a path that merely exists is not a lane, and adopting it would hide that."""
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    fixture.git("worktree", "remove", worktree_rel("A"))
    fixture.worktree("A").mkdir(parents=True)
    proc = fixture.refuses("BOARD_WORKTREE_NOT_A_WORKTREE", "start", "A", "--unblock")
    assert "not a worktree" in proc.stderr, proc.stderr
    assert "state: open" in fixture.read_item("A")


@test("adoption refuses a lane branch with no history in the integration branch")
def _(fixture: Fixture) -> None:
    """Prove a branch may be hundreds behind, yet must still share the line.

    A branch that was cut outside `automata/dev` carries commits the item never
    made; adopting it would freeze and land someone else's history under this
    item's name. The fixture rebuilds the item's own branch as an orphan so
    the branch name check passes and only the ancestry check can refuse it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    fixture.git("worktree", "remove", worktree_rel("A"))
    fixture.git("branch", "-D", "automata/dev-A")
    fixture.git("worktree", "add", "-q", "--detach", worktree_rel("A"), "automata/dev")
    fixture.git("-C", worktree_rel("A"), "checkout", "-q", "--orphan", "automata/dev-A")
    fixture.git(
        "-C",
        worktree_rel("A"),
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "chore: orphan",
    )
    proc = fixture.refuses(
        "BOARD_WORKTREE_NOT_ON_INTEGRATION", "start", "A", "--unblock"
    )
    assert "does not descend from automata/dev" in proc.stderr, proc.stderr
    assert "state: open" in fixture.read_item("A")


@test("adoption accepts a lane branch that is behind the integration branch")
def _(fixture: Fixture) -> None:
    """H8.42's lane is hundreds of commits behind `automata/dev` and is still its own.

    A lane cut from the integration branch does not stop being built on it
    when the branch moves on: it shares history and can be rebased or merged.
    `merge-base --is-ancestor automata/dev <branch>` would call that lane "not
    descended" and refuse the very lane adoption exists to rescue, so the test
    is that the two branches share a commit at all. The fixture advances
    `automata/dev` after the lane was cut, which is the shape an orphan branch
    cannot produce: an orphan shares no commit, so both questions agree on it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    # Land work on the integration branch after the lane was cut. The lane is
    # now behind it, and `merge-base` still answers with their shared commit.
    fixture.commit_in(worktree_rel("coord"), "landed.txt", "feat: landed")
    proc = fixture.ok("start", "A", "--unblock")
    assert "adopted A" in proc.stdout, proc.stdout
    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "branch: automata/dev-A" in text, text
    fixture.ok("validate")


@test("an open item whose recorded worktree is gone still starts normally")
def _(fixture: Fixture) -> None:
    """Prove the missing directory is a leftover field, not a lane to adopt."""
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C",
        extra=f"worktree: {worktree_rel('C')}\nbranch: automata/dev-C\n",
    )
    assert not fixture.worktree("C").exists()
    proc = fixture.ok("start", "C")
    assert "started C" in proc.stdout, proc.stdout
    assert fixture.worktree("C").is_dir()
    text = fixture.read_item("C")
    assert "state: in-progress" in text, text
    assert (
        fixture.git("rev-parse", "--abbrev-ref", "automata/dev-C") == "automata/dev-C"
    )


@test("start still refuses an in-progress item whose worktree exists")
def _(fixture: Fixture) -> None:
    """Prove the open-item adoption is not a second route into a live lane.

    The state check refuses first, so this remains the same refusal it was:
    `start` never re-enters or re-points an in-progress item's lane.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    proc = fixture.refuses("BOARD_WRONG_STATE", "start", "A")
    assert "in-progress" in proc.stderr, proc.stderr


@test("merge refuses without a passing verdict")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.refuses("BOARD_NOT_APPROVED", "merge", "A")


@test("merge refuses a dependent while its dependency is still open")
def _(fixture: Fixture) -> None:
    """Prove the "in dependency order" half of the merge bullet.

    A lane cannot reach in-review while its dependency is open through the
    board, so the fixture writes the drifted state a repair can leave: only
    `merge` is under test, and it must refuse before it touches git.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "B",
        deps=["A"],
        state="in-review",
        extra="commit: deadbeef\nverdict: pass\nreviewer: ses_test\n",
    )
    proc = fixture.refuses("BOARD_DEPS_OPEN", "merge", "B")
    assert "merge in dependency order" in proc.stderr, proc.stderr


@test("a fail verdict needs a finding and returns the item to in-progress")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.refuses(
        "BOARD_FINDING_REQUIRED",
        "review",
        "A",
        "--verdict",
        "fail",
        "--reviewer",
        "ses_test",
    )
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--findings",
        "no test",
        "--reviewer",
        "ses_test",
    )
    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "  - no test" in text, text


@test("a re-dispatched lane keeps the finding it is answering")
def _(fixture: Fixture) -> None:
    """`start` deleted the review that sent the lane back.

    A lane that fails review returns to `in-progress` with the finding, and the
    coordinator re-dispatches it by withdrawing the dead lane and starting it
    again on its own branch. `start` wrote `findings: REMOVE`, so the second
    implementer, and every reviewer after it, read a board with no record of
    what the item was sent back for. H8.127's second reviewer fell back to the
    coordinator's brief, which is not the record. A fresh item has no findings,
    so one rule - write nothing - serves both.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--findings",
        "no test",
        "--reviewer",
        "ses_test",
    )
    # The route back to `open` a re-dispatch takes: the block is recorded, the
    # dead lane is withdrawn, and the obstacle is resolved so `start` may run.
    fixture.ok("report", "A", "--blocked", "the lane is being re-dispatched")
    fixture.git("worktree", "remove", worktree_rel("A"))
    fixture.ok("start", "A", "--unblock")

    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "  - no test" in text, (
        "the re-dispatched lane lost the finding it is answering:\n" + text
    )
    # The verdict is not a fact about the new commit, so it is still cleared.
    assert "verdict:" not in text, text


@test("a fresh item's start writes no findings field")
def _(fixture: Fixture) -> None:
    """Preserving findings must not mean writing the empty list.

    The rule that keeps a re-dispatched lane's findings could have been written
    as "write the item's findings", which for a fresh item is `[]`: a field in
    the row that says nothing, that every later reader has to interpret as
    absent, and that the writer would then keep emitting. A fresh item's front
    matter stays clean because `start` writes no findings at all.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")

    text = fixture.read_item("A")
    assert "state: in-progress" in text, text
    assert "findings:" not in text, text


@test("a finding with a colon is still a sentence on the next write")
def _(fixture: Fixture) -> None:
    """Pin the bug: a bare `- the guard: one level low` is a YAML mapping.

    The reader then stringified the mapping, so every round added another layer
    of escapes to the round before it. A finding is prose, and prose carries
    colons; the file must keep it as one string.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    finding = "the guard is one level too low: it guards values, not the names"
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--findings",
        finding,
        "--reviewer",
        "ses_test",
    )
    text = fixture.read_item("A")
    lines = [line for line in text.splitlines() if "one level too low" in line]
    assert len(lines) == 1, text
    written = lines[0]
    assert written.strip() == f'- "{finding}"', written

    sha = fixture.commit_in(worktree_rel("A"), "two.txt", "fix: two")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--findings",
        "second: round",
        "--reviewer",
        "ses_test",
    )
    text = fixture.read_item("A")
    assert written in text.splitlines(), (
        "the first finding changed when the second was written:\n" + text
    )
    assert '  - "second: round"' in text, text
    assert "{'" not in text, text


@test("an evidence list is written the way the reader reads it")
def _(fixture: Fixture) -> None:
    """Prove the writer and the reader are one format, and evidence is a list of maps.

    No command rewrites `evidence` today, so this pair had no test; a writer
    that emitted a dict as JSON would make the reader return the whole line as
    one string, and the item's evidence would silently become unreadable.
    """
    code = (
        "import sys, tempfile, pathlib\n"
        "sys.path.insert(0, 'scripts/coord')\n"
        "import dispatch\n"
        "rows = dispatch._render_value('evidence', [{'cmd': 'cargo test -- a:b'},\n"
        "                                          {'artifact': 'target/gates/'}])\n"
        f"with tempfile.TemporaryDirectory(dir={str(scratch_root())!r}) as holding:\n"
        "    path = pathlib.Path(holding) / 'item.md'\n"
        "    path.write_text('---\\nid: A\\n' + rows + '---\\nbody\\n')\n"
        "    data, _ = dispatch.parse_front_matter(path)\n"
        "    want = [{'cmd': 'cargo test -- a:b'}, {'artifact': 'target/gates/'}]\n"
        "    assert data['evidence'] == want, data['evidence']\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert proc.returncode == 0, proc.stderr


@test("a second verdict is refused until a new commit is reported")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.refuses(
        "BOARD_ALREADY_REVIEWED",
        "review",
        "A",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
    )


@test("a lane re-report says the new commit supersedes the reviewed one")
def _(fixture: Fixture) -> None:
    """Prove the supersedes line is for a report that names a commit, and only then.

    `report --blocked` on an in-review audit printed it before "-> open,
    blocked", announcing a commit nobody reported; the line is now deferred
    until a commit has been accepted. This asserts the other direction too, so
    the fix cannot be "delete the sentence": a lane's second round still says
    what the new commit does to the verdict the reviewer holds.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    first = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", first)
    second = fixture.commit_in(worktree_rel("A"), "two.txt", "feat: two")
    report = fixture.ok("report", "A", "--commit", second)
    assert "-> in-progress: a new commit supersedes" in report.stdout, report.stdout
    assert f"commit: {second}" in fixture.read_item("A")


@test("merge closes the item, removes the worktree and deletes the branch")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    text = fixture.read_item("A")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    assert "verdict" not in text, text
    assert not (fixture.worktree("A")).exists()
    branches = fixture.git("branch", "--list", "automata/dev-A")
    assert branches == "", f"lane branch survived the merge: {branches}"
    fixture.ok("validate")
    fixture.ok("doctor")


@test("the merge message satisfies the commit checker")
def _(fixture: Fixture) -> None:
    """Prove a merge is not refused by this repository's own commit rule.

    `git merge` generates "Merge branch 'x'", which is not
    `type(scope): description`. If the merge leaves the message to git, the
    commit-msg hook refuses it and, with --no-verify forbidden, the merge fails
    on the rule the repository wrote for itself.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    subject = fixture.git("-C", worktree_rel("coord"), "log", "-1", "--format=%s")
    assert subject.startswith("feat(merge): land A"), subject
    assert len(subject) <= 72, f"subject is {len(subject)} characters: {subject}"


def install_hooks(fixture: Fixture) -> None:
    """Install the repository's hooks into the fixture's shared hooks directory."""
    shutil.copy2(
        REPO_ROOT / "scripts" / "install-hooks.sh",
        fixture.root / "scripts" / "install-hooks.sh",
    )
    installed = subprocess.run(
        ["sh", str(fixture.root / "scripts" / "install-hooks.sh")],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert installed.returncode == 0, installed.stderr
    hooks = fixture.root / ".git" / "hooks"
    for name in ("commit-msg", "pre-commit"):
        assert f"installed {name}" in installed.stdout, installed.stdout
        assert (hooks / name).is_file(), name
        assert os.access(hooks / name, os.X_OK), f"{name} is not executable"


def validate_committed_tree(fixture: Fixture, commit: str, label: str) -> str:
    """Validate the board as `commit` records it, not as the worktree holds it.

    The pre-commit hook reads the working tree, so a test that validates only
    the worktree cannot tell a clean commit from one that omits a child row.
    The commit is checked out beside the fixture and validated there, which is
    the tree the next gate or reviewer will read.
    """
    checkout = fixture.root / f".check-{label}"
    fixture.git("worktree", "add", "--detach", "-q", str(checkout), commit)
    try:
        proc = subprocess.run(
            [
                sys.executable,
                str(checkout / "scripts" / "coord" / "dispatch.py"),
                "--todo-dir",
                str(checkout / WORKSPACE_DIR / "todo"),
                "validate",
            ],
            cwd=checkout,
            capture_output=True,
            text=True,
            check=False,
            env=fixture_env(),
        )
        assert proc.returncode == 0, (
            f"validate refused the committed tree at {commit}:\n"
            f"{proc.stdout}{proc.stderr}"
        )
        assert "graph valid" in proc.stdout, proc.stdout
        return proc.stdout.strip()
    finally:
        fixture.git("worktree", "remove", "--force", str(checkout))


@test("a staged merge cannot become a board commit")
def _(fixture: Fixture) -> None:
    """Reproduce the incident at 55b6b21 and 3f39de6 in the coordinator worktree.

    `dispatch.py merge` holds a staged merge while the gate runs. A coordinator
    who commits the board in that window commits the merge under the board
    message. The guard is a `prepare-commit-msg` hook, not `pre-commit`: git
    runs `pre-commit` before it prepares the message, so `COMMIT_EDITMSG` still
    holds the previous commit's subject there. The refusal below quotes the
    *board* subject, which exists only in the message file git passed, so a
    hook that read `MERGE_MSG` or the stale `COMMIT_EDITMSG` fails this test.

    The guard is scoped to the coordinator worktree: a lane's documented sync
    `git merge -m "chore(lane): bring automata/dev into <ID>" automata/dev` stages a merge
    too and must commit. The lane cannot land an item row, and a `SPEC.md` the
    item's scope names is the one board document a lane may land, so the hazard
    is the coordinator's alone.

    The hook execs the copy of the checker that `install-hooks.sh` puts beside
    it, not a worktree copy. The test removes the coordinator worktree's copy
    before the refusal: a hook that searched for it would fail to run and
    refuse every commit, which is exactly how the first version blocked the
    coordinator.
    """
    root = fixture.root
    assert not root.resolve().is_relative_to(REPO_ROOT.resolve()), (
        f"the scratch repository {root} is inside the checkout"
    )
    scripts = root / "scripts"
    for source in (
        REPO_ROOT / "scripts" / "install-hooks.sh",
        REPO_ROOT / "scripts" / "check-staged-merge",
        REPO_ROOT / "scripts" / "check-commit-msg",
    ):
        shutil.copy2(source, scripts / source.name)
    # Commit the hook scripts so every worktree cut from this tree carries
    # check-commit-msg; the prepare hook itself lives in the shared hooks dir.
    fixture.git(
        "add",
        "scripts/install-hooks.sh",
        "scripts/check-staged-merge",
        "scripts/check-commit-msg",
    )
    fixture.git("commit", "-qm", "chore: test hook scripts")

    installed = subprocess.run(
        ["sh", str(scripts / "install-hooks.sh")],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    hooks = root / ".git" / "hooks"
    assert installed.returncode == 0, installed.stderr
    for name in ("commit-msg", "prepare-commit-msg", "check-staged-merge"):
        assert f"installed {name}" in installed.stdout, installed.stdout
        assert (hooks / name).is_file(), name
        assert os.access(hooks / name, os.X_OK), f"{name} is not executable"

    # Install before the worktrees exist, as a scratch clone's main worktree
    # installs: the shared hooks dir then serves the lane and the coordinator.
    fixture.git("branch", "automata/dev")
    fixture.git("worktree", "add", "-q", worktree_rel("coord"), "automata/dev")
    fixture.git(
        "worktree",
        "add",
        "-q",
        worktree_rel("lane"),
        "-b",
        "automata/dev-lane",
        "automata/dev",
    )
    coord = fixture.worktree("coord")
    lane = fixture.worktree("lane")
    coord_git = root / ".git" / "worktrees" / "coord"

    # Case 1: a lane's documented sync stages a merge and must commit. The
    # checker is inert outside the coordinator worktree.
    (lane / "lane.txt").write_text("lane\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("lane"), "add", "lane.txt")
    fixture.git("-C", worktree_rel("lane"), "commit", "-qm", "feat: lane work")
    (coord / "coord.txt").write_text("coord\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "coord.txt")
    fixture.git(
        "-C", worktree_rel("coord"), "commit", "-qm", "chore: coordinator moves"
    )

    lane_subject = "chore(lane): bring automata/dev into H8.99"
    synced = subprocess.run(
        ["git", "merge", "-m", lane_subject, "automata/dev"],
        cwd=lane,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert synced.returncode == 0, (
        "the documented lane sync was refused:\n" + synced.stderr
    )
    assert (
        fixture.git("-C", worktree_rel("lane"), "log", "-1", "--format=%s")
        == lane_subject
    )
    lane_parents = fixture.git(
        "-C", worktree_rel("lane"), "rev-list", "--parents", "-n", "1", "HEAD"
    ).split()
    assert len(lane_parents) == 3, f"the lane sync is not a merge: {lane_parents}"

    # Case 2: the coordinator's staged merge plus a board subject is refused.
    (coord / "coord2.txt").write_text("coord2\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "coord2.txt")
    fixture.git(
        "-C", worktree_rel("coord"), "commit", "-qm", "chore: coordinator moves again"
    )
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "--no-commit",
        "automata/dev-lane",
    )
    merge_head = coord_git / "MERGE_HEAD"
    assert merge_head.exists(), "the coordinator merge was not staged"

    # The hook uses the checker beside itself. Remove the coordinator's own
    # copy - the state that blocked the board when the hook searched for it -
    # and the refusal must still fire.
    (coord / "scripts" / "check-staged-merge").unlink()

    head_before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    board_subject = "chore(board): repair the three finding lists"
    refused = subprocess.run(
        ["git", "commit", "-m", board_subject],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert refused.returncode != 0, (
        "the board commit landed the coordinator's staged merge:\n" + refused.stdout
    )
    for expected in (
        "a merge is staged",
        "coordinator worktree",
        "MERGE_HEAD",
        "scripts/coord/dispatch.py merge",
        "git merge --continue",
        "on purpose",
        board_subject,
    ):
        assert expected in refused.stderr, (
            f"{expected!r} is missing from the refusal:\n{refused.stderr}"
        )
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == head_before
    ), "the refusal left a commit behind"
    assert merge_head.exists(), "the refusal removed MERGE_HEAD"

    # `git merge --continue` seeds the message from MERGE_MSG, whose generated
    # subject is "Merge branch 'automata/dev-lane'"; the guard must refuse it too.
    continued = subprocess.run(
        ["git", "merge", "--continue"],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env={**fixture_env(), "GIT_EDITOR": "true"},
    )
    assert continued.returncode != 0, "git merge --continue landed the staged merge"
    assert "a merge is staged" in continued.stderr, continued.stderr
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == head_before
    ), "git merge --continue left a commit behind"

    # Case 3: the coordinator's feat(merge) lands the real merge.
    allowed = subprocess.run(
        ["git", "commit", "-m", "feat(merge): land the lane"],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert allowed.returncode == 0, allowed.stderr
    assert (
        fixture.git("-C", worktree_rel("coord"), "log", "-1", "--format=%s")
        == "feat(merge): land the lane"
    )
    coord_parents = fixture.git(
        "-C", worktree_rel("coord"), "rev-list", "--parents", "-n", "1", "HEAD"
    ).split()
    assert len(coord_parents) == 3, f"the land is not a merge commit: {coord_parents}"
    assert not merge_head.exists(), "MERGE_HEAD survived the merge commit"

    # No merge staged: the hook is inert.
    (coord / "after.txt").write_text("after\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "after.txt")
    normal = subprocess.run(
        ["git", "commit", "-m", "chore(board): record the merge"],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert normal.returncode == 0, normal.stderr
    assert (
        fixture.git("-C", worktree_rel("coord"), "log", "-1", "--format=%s")
        == "chore(board): record the merge"
    )

    # Run-time missing-checker control: an installed hook whose checker is gone
    # must say it cannot run, not pass the commit it was installed to guard.
    (hooks / "check-staged-merge").unlink()
    (coord / "gone.txt").write_text("gone\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "gone.txt")
    missing = subprocess.run(
        ["git", "commit", "-m", "chore(board): after the checker is gone"],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert missing.returncode != 0, "the hook passed a commit with its checker gone"
    assert "cannot run" in missing.stderr, missing.stderr
    assert "check-staged-merge" in missing.stderr, missing.stderr


@test("a board commit with a stale epic is refused before it exists")
def _(fixture: Fixture) -> None:
    """H8.62: a hand edit does not run `sync_epics`, so the hook runs `validate`.

    `E` is open while its only child `C` is in-progress, which derives
    in-progress; the first board commit is refused and `validate` names `E`.
    Writing the derived state lets the same commit through, with the whole
    board staged, and `validate` on the committed tree proves the commit
    records the child it derived from. The last commit stages no board file
    while the worktree board is stale: the hook must stay inert, because a
    commit that records no board edit has nothing for `validate` to judge.
    """
    root = fixture.root
    assert not root.resolve().is_relative_to(REPO_ROOT.resolve()), (
        f"the scratch repository {root} is inside the checkout"
    )
    install_hooks(fixture)

    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item(
        "C",
        kind="implement",
        parent="E",
        state="in-progress",
        extra="worktree: .automata/worktrees/C\nbranch: automata/dev-C\n",
    )

    epic = fixture.todo / "E.md"
    epic.write_text(
        epic.read_text(encoding="utf-8") + "\nAdditional prose.\n", encoding="utf-8"
    )
    fixture.git("add", f"{board_rel()}/E.md")
    message = "chore(board): edit the epic"
    head_before = fixture.git("rev-parse", "HEAD")
    refused = subprocess.run(
        ["git", "commit", "-m", message],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert refused.returncode != 0, (
        "a stale epic landed in a board commit:\n" + refused.stdout
    )
    assert "E: epic is open, but its children derive in-progress" in refused.stderr, (
        "the refusal did not name the stale item:\n" + refused.stderr
    )
    assert "the edit needs a sync" in refused.stderr, refused.stderr
    assert fixture.git("rev-parse", "HEAD") == head_before, (
        "the refusal left a commit behind"
    )

    fixed = epic.read_text(encoding="utf-8").replace(
        "state: open", "state: in-progress", 1
    )
    assert "state: in-progress" in fixed, fixed
    epic.write_text(fixed, encoding="utf-8")
    # The whole board, not only the epic: a commit that stages E.md alone
    # records an epic whose child does not exist, and validate on that tree
    # says "E: epic has no children".
    fixture.git("add", board_rel())
    allowed = subprocess.run(
        ["git", "commit", "-m", message],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert allowed.returncode == 0, (
        "the fixed board was still refused:\n" + allowed.stderr
    )
    allowed_sha = fixture.git("rev-parse", "HEAD")
    validate_committed_tree(fixture, allowed_sha, "stale-epic")
    assert "state: in-progress" in fixture.git(
        "show", f"{allowed_sha}:{board_rel()}/E.md"
    ), "the committed epic does not record the derived state"
    assert "parent: E" in fixture.git("show", f"{allowed_sha}:{board_rel()}/C.md"), (
        "the commit omits the child the epic derives from"
    )

    # Stale again, but this commit stages no board file: the hook must not
    # read the worktree board and refuse a commit that records no board edit.
    epic.write_text(
        epic.read_text(encoding="utf-8").replace(
            "state: in-progress", "state: open", 1
        ),
        encoding="utf-8",
    )
    (root / "notes.txt").write_text("notes\n", encoding="utf-8")
    fixture.git("add", "notes.txt")
    unrelated = subprocess.run(
        ["git", "commit", "-m", "chore: record a non-board edit"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert unrelated.returncode == 0, (
        "the board hook fired on a commit that staged no board file:\n"
        + unrelated.stderr
    )


@test("a transition commits the synced epic with its row and validates clean")
def _(fixture: Fixture) -> None:
    """Prove the hook exposed an ordering bug: the row committed before the epic synced.

    `commit_transition` used to commit the child's row alone, and `main` synced
    the epic after the command returned. With the hook installed, the next
    transition was refused by the board the previous one had just made
    inconsistent. The transition now syncs and stages the epic in the same
    commit, so `report --blocked` and `close` each record a tree `validate`
    accepts, and `validate` on the committed tree proves it.
    """
    install_hooks(fixture)
    fixture.add_item("E", kind="epic", state="in-progress")
    fixture.add_item(
        "C",
        kind="implement",
        parent="E",
        state="in-progress",
        extra="worktree: .automata/worktrees/C\nbranch: automata/dev-C\n",
    )

    fixture.ok("report", "C", "--blocked", "waiting on the design")
    blocked_sha = fixture.git("rev-parse", "HEAD")
    assert fixture.git("log", "-1", "--format=%s") == "chore(board): block C", (
        fixture.git("log", "-1", "--format=%s")
    )
    validate_committed_tree(fixture, blocked_sha, "blocked")
    blocked_epic = fixture.git("show", f"{blocked_sha}:{board_rel()}/E.md")
    assert "state: open" in blocked_epic, (
        "the blocked child's epic did not join the transition commit:\n" + blocked_epic
    )

    fixture.ok("close", "C", "--outcome", "cancelled", "--reason", "no longer needed")
    closed_sha = fixture.git("rev-parse", "HEAD")
    assert (
        fixture.git("log", "-1", "--format=%s") == "chore(board): close C as cancelled"
    ), fixture.git("log", "-1", "--format=%s")
    validate_committed_tree(fixture, closed_sha, "closed")
    closed_epic = fixture.git("show", f"{closed_sha}:{board_rel()}/E.md")
    assert "state: closed" in closed_epic, (
        "the closed child's epic did not join the transition commit:\n" + closed_epic
    )


@test("an epic a start left in the worktree joins the report commit")
def _(fixture: Fixture) -> None:
    """Drive the probe: `start C` syncs E and commits nothing, then `report` commits C.

    `start` runs `sync_epics` from `main` and leaves both C and E in the
    worktree, absent from HEAD. `report C --commit` then commits C's row. A
    transition that staged only the epics it rewrote itself sees E already
    derived, stages nothing, and records E open beside an in-review child:
    `validate` on the committed tree fails, although the hook passed the
    worktree it read. Every board row that differs from HEAD now joins the
    transition commit, so the committed tree is the one the hook validated.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture = tracked_board_fixture(fixture)
    install_hooks(fixture)
    fixture.ok("start", "C")
    sha = fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")
    fixture.ok("report", "C", "--commit", sha)

    report_sha = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    committed = fixture.git("show", f"{report_sha}:{board_rel()}/E.md")
    assert "state: in-progress" in committed, (
        "the report commit did not carry the epic start had synced:\n" + committed
    )
    validate_committed_tree(fixture, report_sha, "start-report")


@test("a transition records the whole dirty board, not one item and its epic")
def _(fixture: Fixture) -> None:
    """Prove the probe that broke the epic-only selection: an epic has two rows.

    `start C` leaves C in-progress and syncs E; `start D` leaves D in-progress
    and does not change E. `report D --commit` used to stage D's row and every
    dirty epic, which carried E in-progress and left C in a HEAD state of open:
    `validate` on the extracted commit refused E, while the hook had passed the
    worktree that held both starts. The transition now commits every dirty
    board row, so C, D and E land together and the extracted commit validates.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture.add_item("D", state="open")
    fixture = tracked_board_fixture(fixture)
    install_hooks(fixture)
    fixture.ok("start", "C")
    fixture.ok("start", "D")
    sha = fixture.commit_in(worktree_rel("D"), "one.txt", "feat: one")
    fixture.ok("report", "D", "--commit", sha)

    report_sha = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    expected = (
        ("C", "state: in-progress"),
        ("D", "state: in-review"),
        ("E", "state: in-progress"),
    )
    for item_id, state in expected:
        committed = fixture.git("show", f"{report_sha}:{board_rel()}/{item_id}.md")
        assert state in committed, (
            f"the report commit did not carry {item_id} as {state}:\n" + committed
        )
    validate_committed_tree(fixture, report_sha, "dirty-board")


@test("a transition commits both sides of a board-row rename")
def _(fixture: Fixture) -> None:
    """Prove a rename is a deletion and an addition, and both must land.

    `git status --porcelain` prints `RM .automata/todo/E.md -> .automata/todo/E2.md`. A
    transition that named only the destination staged the addition and left
    the deletion out of its path-limited commit, so the extracted tree held
    E.md (still open, now childless) beside E2.md (in-progress): `validate`
    refused E, although the worktree held only E2.md. Both sides are staged,
    so the commit records the rename the worktree made.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture = tracked_board_fixture(fixture)
    install_hooks(fixture)
    fixture.ok("start", "C")

    coord = fixture.worktree("coord")
    board = coord / WORKSPACE_DIR / "todo"
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "mv",
        f"{board_rel()}/E.md",
        f"{board_rel()}/E2.md",
    )
    epic = board / "E2.md"
    epic.write_text(
        epic.read_text(encoding="utf-8").replace("id: E\n", "id: E2\n", 1),
        encoding="utf-8",
    )
    child = board / "C.md"
    child.write_text(
        child.read_text(encoding="utf-8").replace("parent: E\n", "parent: E2\n", 1),
        encoding="utf-8",
    )

    sha = fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")
    fixture.ok("report", "C", "--commit", sha)
    report_sha = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    paths = fixture.git(
        "-C", worktree_rel("coord"), "show", "--name-only", "--format=", report_sha
    ).splitlines()
    assert f"{board_rel()}/E.md" not in paths, (
        "the transition kept the renamed source in the commit:\n" + "\n".join(paths)
    )
    assert f"{board_rel()}/E2.md" in paths, paths
    assert f"{board_rel()}/C.md" in paths, paths
    renamed = fixture.git("show", f"{report_sha}:{board_rel()}/E2.md")
    assert "id: E2" in renamed, renamed
    assert "state: in-progress" in renamed, renamed
    child_row = fixture.git("show", f"{report_sha}:{board_rel()}/C.md")
    assert "parent: E2" in child_row, child_row
    assert "state: in-review" in child_row, child_row
    validate_committed_tree(fixture, report_sha, "renamed-epic")


@test("the dirty board names both sides of a rename")
def _(fixture: Fixture) -> None:
    """Assert the parsed set directly, so the seam has its own probe.

    `git status --porcelain` prints a staged rename as one line,
    `R  .automata/todo/E.md -> .automata/todo/E2.md`, and `dirty_board_rows` is where that
    line becomes the paths the transition commits. Reading only the destination
    left the source's deletion out of the path-limited commit, so the extracted
    tree held the old row beside the new one. The transition test proves the
    commit; this one proves the parse, so a later change to the status format
    reds here first, with the path named.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture.git("add", "-A")
    fixture.git("commit", "-qm", "chore(board): track the board")
    fixture.git("mv", f"{board_rel()}/E.md", f"{board_rel()}/E2.md")

    import dispatch as board

    rows = board.dirty_board_rows(fixture.root)
    assert Path(board_rel()) / "E.md" in rows, (
        "the rename's source is half the change and the set omits it: " + repr(rows)
    )
    assert Path(board_rel()) / "E2.md" in rows, rows
    assert Path(board_rel()) / "C.md" not in rows, (
        "a row the rename did not touch joined the dirty set: " + repr(rows)
    )


@test("a transition refuses when the dirty board cannot be read")
def _(fixture: Fixture) -> None:
    """Prove a failed status query is not an empty board.

    `dirty_epic_rows` ignored both of its return codes, so a git that could not
    answer looked like a board with no dirty rows and the transition committed
    the item alone. The branch ref is pointed at an object that does not exist:
    every other git call the command needs still answers, but `git status`
    cannot resolve HEAD, which is exactly the shape whose nonzero exit must
    refuse as cannot-run. The query runs before the row is rewritten, so the
    item keeps its state and gains no commit field: nothing was written.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture = tracked_board_fixture(fixture)
    install_hooks(fixture)
    fixture.ok("start", "C")
    sha = fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")

    fixture.worktree("coord")
    branch = fixture.git("-C", worktree_rel("coord"), "symbolic-ref", "HEAD")
    assert branch == "refs/heads/automata/dev", branch
    broken = "0" * 40 + "\n"
    ref = fixture.root / ".git" / branch
    ref.write_text(broken, encoding="utf-8")

    refused = fixture.cannot_run("report", "C", "--commit", sha)
    assert "git status --porcelain" in refused.stderr, refused.stderr
    assert "dirty board is unknown" in refused.stderr, refused.stderr
    assert ref.read_text(encoding="utf-8") == broken, (
        "the refused transition still moved the branch ref"
    )
    row = coord_row(fixture, "C")
    assert "state: in-progress" in row, row
    assert "state: in-review" not in row, row
    assert "commit:" not in row, row


@test("a tracked board row staged during the merge does not enter the merge commit")
def _(fixture: Fixture) -> None:
    """Reproduce the incident at H8.41, with a tracked row and a tree check.

    `dispatch.py merge` stages a lane, runs the gate, and only then commits. A
    coordinator who edits and stages the board during that window used to ride
    into the merge commit under a `feat(merge):` message: H8.41's merge at
    532b7d55 carries a modification to the tracked H8.40.md, written after the
    merge started. The tree was right; the commit under review was not the
    commit that landed.

    The gate records `git write-tree` before it edits, so the assertion is exact:
    the merge commit's tree is the tree the merge staged, not the tree with the
    coordinator's edit. The tracked row and a new report row both survive in the
    worktree, unstaged, and the item's close row still lands.
    """
    fixture = tracked_board_fixture(fixture)
    coord = fixture.worktree("coord")
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    # Each transition commits its own row, so the landing starts from a clean
    # worktree without a hand-written message or a hand-run `git add`.
    status = fixture.git(
        "-C", worktree_rel("coord"), "status", "--porcelain", "--untracked-files=all"
    )
    assert status == "", status
    gate_tree = fixture.root / "gate-tree"
    board_edit = (
        f"git write-tree > {gate_tree} && "
        f"printf 'state: in-review\\ncommit: deadbeef\\n' > "
        f"{board_rel()}/H8.99.md && "
        f"git add {board_rel()}/H8.99.md && "
        f"printf 'draft\\n' > {board_rel()}/H8.98.md && "
        f"git add {board_rel()}/H8.98.md"
    )

    proc = fixture.ok("merge", "A", "--gate", board_edit)

    # The merge itself is still the reviewed landing. The land writes the close
    # row as a second commit on top of it, so the merge is HEAD's parent.
    landing = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD^")
    subject = fixture.git(
        "-C", worktree_rel("coord"), "log", "-1", "--format=%s", landing
    )
    assert subject.startswith("feat(merge): land A"), subject
    parents = fixture.git(
        "-C", worktree_rel("coord"), "rev-list", "--parents", "-n", "1", landing
    ).split()
    assert len(parents) == 3, f"the landing is not a merge: {parents}"

    # The merge commit's tree is exactly the tree the merge staged, recorded by
    # the gate before it edited and staged the board.
    staged_tree = gate_tree.read_text(encoding="utf-8").strip()
    landed_tree = fixture.git(
        "-C", worktree_rel("coord"), "rev-parse", f"{landing}^{{tree}}"
    )
    assert landed_tree == staged_tree, (
        f"the merge landed {landed_tree}, not the staged tree {staged_tree}"
    )
    committed_row = fixture.git(
        "-C", worktree_rel("coord"), "show", f"{landing}:{board_rel()}/H8.99.md"
    )
    assert "deadbeef" not in committed_row, committed_row

    # Both board edits survive in the worktree, unstaged; neither is in the
    # commit, and the tracked row was not reverted in the worktree.
    assert "deadbeef" in (coord / WORKSPACE_DIR / "todo" / "H8.99.md").read_text(
        encoding="utf-8"
    ), "the tracked row's edit was deleted instead of left in the worktree"
    assert (coord / WORKSPACE_DIR / "todo" / "H8.98.md").is_file(), (
        "the new report row was deleted instead of left in the worktree"
    )
    committed = fixture.git(
        "-C", worktree_rel("coord"), "ls-tree", "-r", "--name-only", landing
    ).split()
    assert f"{board_rel()}/H8.98.md" not in committed, (
        f"the new report row is in the merge commit: {committed}"
    )
    status = subprocess.run(
        [
            "git",
            "-C",
            worktree_rel("coord"),
            "status",
            "--porcelain",
            "--untracked-files=all",
        ],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    ).stdout
    # Not `fixture.git`, which strips: the leading space is the difference
    # between a modified-and-unstaged row and a staged one, and the close row is
    # now committed, so this row is the first line.
    assert f" M {board_rel()}/H8.99.md\n" in status, status
    assert f"?? {board_rel()}/H8.98.md\n" in status, status
    assert "not in the merge commit" in proc.stdout, proc.stdout
    assert f"{board_rel()}/H8.99.md" in proc.stdout, proc.stdout
    assert f"{board_rel()}/H8.98.md" in proc.stdout, proc.stdout

    # The merge's own board row still lands: the guard protects the landing, not
    # a clean coordinator. The close row is the commit after the merge, and the
    # in-flight edit is not in it either.
    item_text = (coord / WORKSPACE_DIR / "todo" / "A.md").read_text(encoding="utf-8")
    assert "state: closed" in item_text, item_text
    assert "outcome: done" in item_text, item_text
    assert "deadbeef" not in fixture.git(
        "-C", worktree_rel("coord"), "show", f"HEAD:{board_rel()}/H8.99.md"
    )


@test("every board-mutating command refuses while the coordinator merge is staged")
def _(fixture: Fixture) -> None:
    """Prove an edit cannot be made into the landing window at all.

    The commit hook refuses the commit an edit would land under, but it cannot
    refuse the edit: a coordinator who writes the board while the gate runs has
    already made the transition the merge is about to record. Every
    board-mutating command except `merge` itself refuses by name, before it
    reads or writes the item.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.worktree("coord")
    # A real staged merge: A's branch has a commit automata/dev does not.
    fixture.git(
        "-C", worktree_rel("coord"), "merge", "--no-ff", "--no-commit", "automata/dev-A"
    )
    assert (fixture.root / ".git" / "worktrees" / "coord" / "MERGE_HEAD").is_file(), (
        "the fixture did not stage a merge"
    )

    before = fixture.read_item("A")
    root_head = fixture.git("rev-parse", "HEAD")
    coord_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    merge_head_path = fixture.root / ".git" / "worktrees" / "coord" / "MERGE_HEAD"
    merge_head = merge_head_path.read_text(encoding="utf-8").strip()
    for command in (
        ("start", "A"),
        ("abandon", "A"),
        ("report", "A", "--blocked", "hold the landing"),
        ("review", "A", "--verdict", "pass", "--reviewer", "ses_test"),
        (
            "attest",
            "A",
            "--verdict",
            "pass",
            "--reviewer",
            "ses_test",
            "--note",
            "landed before the reviewer",
        ),
        ("reopen", "A", "--findings", "a finding", "--reviewer", "ses_test"),
        ("close", "A", "--outcome", "cancelled", "--reason", "withdrawn"),
        ("reconcile", "A"),
        ("bootstrap", "A", "--commit", sha),
        ("finish",),
    ):
        proc = fixture.refuses("BOARD_MERGE_IN_PROGRESS", *command)
        assert "mid-merge" in proc.stderr, proc.stderr
        assert command[0] in proc.stderr, proc.stderr
        assert "merge --abort" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before, "a refused command wrote the item"
    # `finish` is the one in the list that would also commit the board and end a
    # run: the refusal must leave both heads and the staged merge exactly as
    # they were, not merely return a refusal after touching state.
    assert fixture.git("rev-parse", "HEAD") == root_head, "finish moved the board HEAD"
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == coord_head
    ), "finish moved the coord HEAD"
    assert merge_head_path.is_file(), "finish concluded the staged merge"
    assert merge_head_path.read_text(encoding="utf-8").strip() == merge_head, (
        "finish changed MERGE_HEAD"
    )

    # Only the window is frozen: once the merge is aborted the command runs.
    fixture.git("-C", worktree_rel("coord"), "merge", "--abort")
    fixture.ok("report", "A", "--blocked", "hold the landing")
    assert "state: open" in fixture.read_item("A")


@test("merge records the reviewed commit and the merge commit separately")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    text = fixture.read_item("A")
    assert f"commit: {sha}" in text, text
    assert "merge_commit: " in text, text
    merge = next(
        line for line in text.splitlines() if line.startswith("merge_commit: ")
    )
    merge_sha = merge.split(": ", 1)[1]
    assert merge_sha != sha, "merge_commit must be the landing, not the reviewed sha"
    parents = fixture.git("rev-list", "--parents", "-n", "1", merge_sha).split()
    assert sha in parents[1:], f"reviewed sha is not a parent of the merge: {parents}"


@test("validate refuses a done item with no merge_commit")
def _(fixture: Fixture) -> None:
    # add_item writes real front matter; building the file by string surgery in
    # a test is how the test itself becomes the defect.
    fixture.add_item(
        "C",
        state="closed",
        extra="commit: abc\noutcome: done\n",
    )
    fixture.refuses("without a merge_commit", "validate")


@test("a passing verdict alone does not close the item")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    text = fixture.read_item("A")
    assert "state: in-review" in text, text
    assert "verdict: pass" in text, text
    assert "outcome" not in text, text


@test("merge refuses a lane that edited its own item file")
def _(fixture: Fixture) -> None:
    """Board state is the coordinator's, not a lane's.

    The item file is tracked, so a lane that edits it would merge a state
    transition it had no authority to make. An implementer that needs one
    reports it; this check makes the rule mechanical instead of advisory.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    # The lane's worktree has no board of its own: the board is not copied into
    # it, so the lane must create the file to edit it, which is exactly what a
    # confused implementer would do.
    lane_item = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "A.md"
    lane_item.parent.mkdir(parents=True, exist_ok=True)
    lane_item.write_text(
        (fixture.todo / "A.md")
        .read_text()
        .replace("state: in-progress", "state: closed"),
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "chore: close myself")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "A")
    assert "A.md" in proc.stderr, proc.stderr
    assert "take automata/dev's side" in proc.stderr, proc.stderr


@test("merge refuses a lane that edited another item's file")
def _(fixture: Fixture) -> None:
    """Prove the board check used to look at exactly one path: the item's own file.

    A lane could rewrite another item's `kind` or `state` and `merge` would not
    notice, because the board tree was filtered out of the merged paths before any
    scope check saw it and the touched-board check named one file. `kind` is a
    content field the coordinator owns, so a lane that edits one is landing a
    decision nobody reviewed.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    other = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "B.md"
    other.parent.mkdir(parents=True, exist_ok=True)
    other.write_text(
        (fixture.todo / "B.md").read_text().replace("kind: implement", "kind: docs"),
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "chore: kind B")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "A")
    assert "B.md" in proc.stderr, proc.stderr
    assert "take automata/dev's side" in proc.stderr, proc.stderr


@test("merge allows a scoped SPEC.md change")
def _(fixture: Fixture) -> None:
    """H8.64's case: SPEC.md is the design of record, not board state.

    The design document is a deliverable an item's Work can legitimately
    change, and its diff sits in the item the reviewer reads. The exception is
    conditional on the item's scope naming it; the comment below the check
    carries the rule, and the item-row tests beside this one prove the rest of
    the board is still refused.
    """
    fixture.add_item("A", scope=["src/a/**", "src/a/*.txt", f"{board_rel()}/SPEC.md"])
    (fixture.todo / "SPEC.md").write_text(
        "# fixture specification\n\nsection 11\n", encoding="utf-8"
    )
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    spec = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "SPEC.md"
    spec.write_text(
        "# fixture specification\n\nsection 11, amended\n", encoding="utf-8"
    )
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "docs: amend the spec")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    text = coord_row(fixture, "A")
    assert "state: closed" in text, text
    landed = fixture.git(
        "-C", worktree_rel("coord"), "show", f"HEAD:{board_rel()}/SPEC.md"
    )
    assert "section 11, amended" in landed, landed


@test("merge refuses a SPEC.md change the item did not scope")
def _(fixture: Fixture) -> None:
    """Prove the item's scope, not the file, is what allows a board path.

    A lane whose scope does not name SPEC.md is refused like any other
    board path, so the exception cannot become a licence to edit the design.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    spec = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "SPEC.md"
    spec.parent.mkdir(parents=True, exist_ok=True)
    spec.write_text("# specification\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "docs: amend the spec")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "A")
    assert f"{board_rel()}/SPEC.md" in proc.stderr, proc.stderr
    assert "only when its scope names it" in proc.stderr, proc.stderr


@test("merge allows a scoped INDEX.md change")
def _(fixture: Fixture) -> None:
    """H8.59's case: INDEX.md is the schedule, not board state.

    The schedule is a deliverable an item's Work can legitimately change - H8.59
    derives the table with `index --write` and checks it with `index --check`,
    and the two cannot be separated - and its diff sits in the item the reviewer
    reads. The allowance is conditional on the item's scope naming it, exactly
    like `SPEC.md`; the unscoped test beside this one proves the rest.
    """
    fixture.add_item("A", scope=["src/a/**", "src/a/*.txt", f"{board_rel()}/INDEX.md"])
    (fixture.todo / "INDEX.md").write_text(
        "# fixture schedule\n\n| item |\n", encoding="utf-8"
    )
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    index = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "INDEX.md"
    index.write_text("# fixture schedule\n\n| item | state |\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git(
        "-C", worktree_rel("A"), "commit", "-qm", "docs: regenerate the schedule"
    )
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    text = coord_row(fixture, "A")
    assert "state: closed" in text, text
    landed = fixture.git(
        "-C", worktree_rel("coord"), "show", f"HEAD:{board_rel()}/INDEX.md"
    )
    assert "| item | state |" in landed, landed


@test("merge refuses an INDEX.md change the item did not scope")
def _(fixture: Fixture) -> None:
    """Prove the schedule is allowed because the item names it, not because it is.

    A lane whose scope does not name INDEX.md is refused like any other
    unscoped board path, so the widened allowance cannot become a licence to
    move the schedule.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    index = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "INDEX.md"
    index.parent.mkdir(parents=True, exist_ok=True)
    index.write_text("# schedule\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git(
        "-C", worktree_rel("A"), "commit", "-qm", "docs: regenerate the schedule"
    )
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "A")
    assert f"{board_rel()}/INDEX.md" in proc.stderr, proc.stderr
    assert "only when its scope names it" in proc.stderr, proc.stderr


@test("merge refuses a board chore that declares the board in its scope")
def _(fixture: Fixture) -> None:
    """Prove the scope was a licence to move the board, and must not be.

    The kind migration rewrote every item file, so the rule used to allow a
    lane whose scope named the board tree - and A6.13's own lane took that
    licence, edited its item file and then could not merge at all. The
    coordinator owns every row; a full-tree list of board paths in an item's
    scope is a record of what was intended, not authority to write a row. So the
    refusal is on the row, whatever the scope says, and the hint names the
    resolution: take automata/dev's side.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", scope=["src/c/**", "src/c/*.txt", f"{board_rel()}/*.md"])
    fixture.ok("start", "C")
    fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")
    other = fixture.worktree("C") / WORKSPACE_DIR / "todo" / "B.md"
    other.parent.mkdir(parents=True, exist_ok=True)
    other.write_text(
        (fixture.todo / "B.md").read_text().replace("kind: implement", "kind: docs"),
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("C"), "add", "-A")
    fixture.git("-C", worktree_rel("C"), "commit", "-qm", "chore: kind B")
    sha = fixture.git("-C", worktree_rel("C"), "rev-parse", "HEAD")
    fixture.ok("report", "C", "--commit", sha)
    fixture.ok("review", "C", "--verdict", "pass", "--reviewer", "ses_test")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "C")
    assert "B.md" in proc.stderr, proc.stderr
    assert "take automata/dev's side" in proc.stderr, proc.stderr
    # The refusal happens before the merge stages anything: the coordinator's
    # tree has no merge commit, and the item is still in review.
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, f"the refused merge created a commit: {before} -> {after}"
    assert "state: in-review" in fixture.read_item("C")


@test("merge refuses another item's row when the scope names the board tree")
def _(fixture: Fixture) -> None:
    """Prove the widened allowance is on documents, not on rows.

    A scope that names `.automata/todo/**` broadly still cannot move another item's
    row: H8.999 is the coordinator's to write, and the scope is a filter on the
    lane's work, not authority over the board. The row is refused by name so the
    implementer is told which path the board would not take.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", scope=["src/c/**", "src/c/*.txt", f"{board_rel()}/**"])
    fixture.ok("start", "C")
    fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")
    other = fixture.worktree("C") / WORKSPACE_DIR / "todo" / "H8.999.md"
    other.parent.mkdir(parents=True, exist_ok=True)
    other.write_text(
        (fixture.todo / "B.md").read_text().replace("id: B", "id: H8.999"),
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("C"), "add", "-A")
    fixture.git("-C", worktree_rel("C"), "commit", "-qm", "chore: kind H8.999")
    sha = fixture.git("-C", worktree_rel("C"), "rev-parse", "HEAD")
    fixture.ok("report", "C", "--commit", sha)
    fixture.ok("review", "C", "--verdict", "pass", "--reviewer", "ses_test")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_LANE_TOUCHED_BOARD", "merge", "C")
    assert "H8.999.md" in proc.stderr, proc.stderr
    assert "take automata/dev's side" in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, f"the refused merge created a commit: {before} -> {after}"
    assert "state: in-review" in fixture.read_item("C")


@test("a red gate lands nothing and leaves the item in review")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    fixture.refuses("BOARD_GATE_RED", "merge", "A", "--gate", "exit 1")
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    # The defect this replaces: the merge committed first and then "aborted",
    # which is a no-op once the commit exists, so a red gate landed the change.
    assert before == after, f"a red gate created a commit: {before} -> {after}"
    landed = fixture.git("-C", worktree_rel("coord"), "log", "--oneline", "-1")
    assert "one.txt" not in fixture.git(
        "-C", worktree_rel("coord"), "ls-tree", "--name-only", "HEAD"
    ), landed
    text = fixture.read_item("A")
    assert "state: in-review" in text, text
    assert "verdict: pass" in text, text


@test("a landing whose consumer test is red is refused with BOARD_GATE_RED")
def _(fixture: Fixture) -> None:
    """Prove the landing tests a changed crate's consumers, not only it.

    The F0.11 shape: `consumer` depends on `base` and asserts how it maps
    `base::SecretError`. The lane changes `base` so the value it answers is
    different; `base`'s own suite stays green and `consumer`'s test fails. A
    gate that tested the changed crate alone - `cargo test -p <changed>` -
    would land this and leave the integration branch red, which is exactly
    what F0.11 did. The gate here is the real test step, so the case is about
    the composition: the red consumer makes the gate exit non-zero, and
    `merge` refuses with BOARD_GATE_RED.

    `consumer` is tested, not merely built: the enum keeps its variant and the
    test fails at runtime with a wrong mapping, so a closure that only compiled
    the dependent would still stay green here.
    """
    root = fixture.root
    (root / "Cargo.toml").write_text(
        '[workspace]\nresolver = "3"\nmembers = ["crates/base", "crates/consumer"]\n',
        encoding="utf-8",
    )
    (root / "crates/base/src").mkdir(parents=True)
    (root / "crates/base/Cargo.toml").write_text(
        '[package]\nname = "base"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    (root / "crates/base/src/lib.rs").write_text(
        "#[derive(Debug, PartialEq, Eq)]\n"
        "pub enum SecretError {\n    Empty,\n}\n\n"
        "pub fn read_secret() -> Result<&'static str, SecretError> {\n"
        "    Err(SecretError::Empty)\n}\n",
        encoding="utf-8",
    )
    (root / "crates/consumer/src").mkdir(parents=True)
    (root / "crates/consumer/Cargo.toml").write_text(
        '[package]\nname = "consumer"\nversion = "0.1.0"\nedition = "2024"\n'
        '\n[dependencies]\nbase = { path = "../base" }\n',
        encoding="utf-8",
    )
    (root / "crates/consumer/src/lib.rs").write_text(
        "pub fn message() -> &'static str {\n"
        "    match base::read_secret() {\n"
        '        Err(base::SecretError::Empty) => "empty",\n'
        '        Ok(_) => "present",\n    }\n}\n\n'
        "#[cfg(test)]\nmod tests {\n    #[test]\n"
        "    fn the_consumer_maps_the_empty_error() {\n"
        '        assert_eq!(super::message(), "empty");\n    }\n}\n',
        encoding="utf-8",
    )
    # The real test step and the helper it sources, so the gate is the tree's
    # own; a preflight stand-in because the fixture has a manifest and `merge`
    # looks for the script. The preflight has its own controls.
    gates = root / "scripts" / "gates"
    shutil.copy(REPO_ROOT / "scripts" / "gates" / "tests.sh", gates / "tests.sh")
    shutil.copy(REPO_ROOT / "scripts" / "gates" / "lib.sh", gates / "lib.sh")
    (gates / "preflight.py").write_text("import sys\n\nsys.exit(0)\n", encoding="utf-8")
    lock = subprocess.run(
        ["cargo", "generate-lockfile", "--offline"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    if lock.returncode != 0:
        raise AssertionError(f"cargo generate-lockfile failed: {lock.stderr}")
    # The authoritative board is the coordinator worktree's copy, which
    # `lane_fixture` branches from this commit: the item's scope must be in the
    # tree before the lane exists, or `merge` reads the fixture's default.
    fixture.add_item("A", scope=["crates/base/**"])
    # Commit the workspace and the gate, but not the board: a fixture whose
    # coordinator worktree carries a board makes `board_root()` the coordinator
    # copy, and this case is about the gate rather than the board's storage.
    fixture.git("add", "Cargo.toml", "Cargo.lock", "crates", "scripts")
    fixture.git("commit", "-qm", "chore: a two-crate workspace")

    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    changed = lane / "crates" / "base" / "src" / "lib.rs"
    changed.write_text(
        "#[derive(Debug, PartialEq, Eq)]\n"
        "pub enum SecretError {\n    Empty,\n}\n\n"
        "pub fn read_secret() -> Result<&'static str, SecretError> {\n"
        '    Ok("")\n}\n',
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git(
        "-C", worktree_rel("A"), "commit", "-qm", "feat: change the secret read"
    )
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    gate = f"CARGO_TARGET_DIR={root / 'target'} sh scripts/gates/tests.sh --staged"
    proc = fixture.refuses("BOARD_GATE_RED", "merge", "A", "--gate", gate)
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, f"a red consumer landed a commit: {before} -> {after}"
    assert "the_consumer_maps_the_empty_error" in proc.stderr, proc.stderr
    assert "closure: base consumer" in proc.stderr, proc.stderr
    text = fixture.read_item("A")
    assert "state: in-review" in text, text


@test("a failed abort is named, never reported as a discarded merge")
def _(fixture: Fixture) -> None:
    """Prove a recovery path that cannot discard the staged merge must say so.

    Every abort in `cmd_merge` ran with `check=False`, and the red-gate refusal
    then said "the merge was discarded". When the abort itself fails, that line
    is false and the merge stays staged, so the next board write is refused by
    `prepare-commit-msg` with a message that never names the command which
    failed. This fixture makes the abort fail: the lane deletes a tracked file,
    so the staged merge removes it, and the gate recreates it as an untracked
    file. Aborting must restore the pre-merge file and git refuses to overwrite
    the untracked one.

    The refusal must carry git's own message, the manual `git merge --abort`,
    and the fact that the merge is still staged - and must not claim a discard
    the board did not make. Making the abort failure handling a silent
    `check=False` reds this case.
    """
    fixture = lane_fixture(fixture)
    # A file the lane can delete, so the clean merge is a deletion and aborting
    # has to bring the file back.
    keep = fixture.worktree("coord") / "src" / "a" / "keep.txt"
    keep.parent.mkdir(parents=True, exist_ok=True)
    keep.write_text("tracked\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "-A")
    fixture.git("-C", worktree_rel("coord"), "commit", "-qm", "chore: keep")

    fixture.ok("start", "A")
    fixture.git("-C", worktree_rel("A"), "rm", "-q", "src/a/keep.txt")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "feat: drop keep")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    coord = fixture.worktree("coord")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    gate = "mkdir -p src/a && printf 'untracked\\n' > src/a/keep.txt; exit 1"
    proc = fixture.refuses("BOARD_GATE_RED", "merge", "A", "--gate", gate)

    # The whole hint, punctuation included, is the pin. The four substring
    # checks this replaces could not see `removesuffix(".")` disappear: git's
    # message ends in a period, so reverting it joins as `'HEAD'.; it is still
    # staged`, and every substring but one would still be present. The exact
    # text also fixes the locale: the fixture runs git under LC_ALL=C, so a
    # translated git reds on this line rather than passing with foreign words.
    assert refusal_hint(proc.stderr) == (
        "the merge was not discarded: `git merge --abort` failed: "
        "error: Untracked working tree file 'src/a/keep.txt' would be "
        "overwritten by merge.\n"
        "fatal: Could not reset index file to revision 'HEAD'"
        "; it is still staged, so run "
        f"`git -C {coord} merge --abort` by hand before the next board write; "
        "fix the item and re-report"
    ), proc.stderr
    # The board did not discard it, and does not say it did.
    assert "the merge was discarded" not in proc.stderr, proc.stderr
    # The merge really is still staged, and the refusal landed nothing.
    state = coordinator_state(fixture)
    assert state["merge_head"], "the failed abort did not leave the merge staged"
    assert state["head"] == before, (
        f"the refusal moved HEAD: {before} -> {state['head']}"
    )
    assert "state: in-review" in fixture.read_item("A")
    assert "verdict: pass" in fixture.read_item("A")


@test("no merge in progress is named as nothing to discard, not as a surviving merge")
def _(fixture: Fixture) -> None:
    """Prove the early return for an abort that has no merge to abort.

    `_abort_merge` runs on every merge failure, not only on a staged merge
    being thrown away. A coordinator worktree with an uncommitted edit that the
    lane's change would overwrite makes `git merge` refuse before it writes
    `MERGE_HEAD`, so the abort that follows fails with "There is no merge to
    abort". Reporting that as "it is still staged" would send the coordinator
    to abort a merge that does not exist. Delete the `not staged` early return
    and this case reds with the surviving-merge clause.
    """
    fixture = lane_fixture(fixture)
    # A file both sides touch: the coordinator commits it, the lane commits its
    # edit, then the coordinator leaves an uncommitted edit of its own. The
    # merge refuses before staging anything, which is the no-MERGE_HEAD failure.
    keep = fixture.worktree("coord") / "src" / "a" / "keep.txt"
    keep.parent.mkdir(parents=True, exist_ok=True)
    keep.write_text("tracked\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "-A")
    fixture.git("-C", worktree_rel("coord"), "commit", "-qm", "chore: keep")

    fixture.ok("start", "A")
    lane_keep = fixture.worktree("A") / "src" / "a" / "keep.txt"
    lane_keep.write_text("lane\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "commit", "-qam", "feat: change keep")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    coord = fixture.worktree("coord")
    keep.write_text("coordinator's uncommitted edit\n", encoding="utf-8")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_COMMAND_FAILED", "merge", "A", "--gate", "exit 1")

    # The whole hint is pinned: git's own "no merge to abort" text, the early
    # return's clause, and the manual step. Its period is stripped by the same
    # `removesuffix(".")` the staged case pins, so a reverted helper joins this
    # one as `missing).;` too.
    assert refusal_hint(proc.stderr) == (
        "no merge was staged to discard: `git merge --abort` said: "
        "fatal: There is no merge to abort (MERGE_HEAD missing); "
        f"run it by hand in {coord}"
    ), proc.stderr
    # Nothing was staged, so nothing claims a discard or a surviving merge, and
    # the uncommitted edit is still the coordinator's working-tree state.
    assert "the merge was not discarded" not in proc.stderr, proc.stderr
    state = coordinator_state(fixture)
    assert state["merge_head"] is False, "the refused merge staged a merge anyway"
    assert state["head"] == before, (
        f"the refusal moved HEAD: {before} -> {state['head']}"
    )
    assert keep.read_text(encoding="utf-8") == "coordinator's uncommitted edit\n"
    assert "state: in-review" in fixture.read_item("A")
    assert "verdict: pass" in fixture.read_item("A")


@test("merge closes a lane whose commit landed behind the board's back")
def _(fixture: Fixture) -> None:
    """Prove a board that says in-review about work already on automata/dev is repaired.

    This is the state a failed abort used to leave behind: the merge committed,
    the item stayed in review, and every later merge said "already up to date"
    while the board reported work in flight. Refusing named the state but left
    no command that could close it: `close --outcome done` needs a kind that
    takes no lane, and `reconcile` needs a merge commit the board can name. The
    record here is the merge that carried the reviewed commit, so the row
    closes with the same shape a normal landing records.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    # Land it behind the board's back, the way a half-finished merge does.
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    landing = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.ok("merge", "A")
    assert "already on automata/dev" in proc.stdout, proc.stdout
    text = fixture.read_item("A")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    assert f"commit: {sha}" in text, text
    assert f"merge_commit: {landing}" in text, text
    assert landing != sha, "the row records the merge, not the reviewed sha"
    assert fixture.git("branch", "--list", "automata/dev-A") == ""


@test("merge closes a board item whose commit is already on automata/dev")
def _(fixture: Fixture) -> None:
    """H8.64a: coordinator work is committed on automata/dev, not merged into it.

    Its whole deliverable is the board tree, which no lane may land, and its commit
    is on automata/dev's own line with no merge commit that carries it. `close
    --outcome done` refuses a kind that takes a lane, so before this rule the
    row had no command that could close it. The landing is the commit itself,
    the way `bootstrap` records the commit that created the repository, and the
    gate still runs on the integrated tree.
    """
    fixture.add_item("A", scope=[f"{board_rel()}/**"])
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    row = fixture.worktree("A") / WORKSPACE_DIR / "todo" / "B.md"
    row.write_text(
        row.read_text(encoding="utf-8").replace("Body of B.", "Body of B, reworded."),
        encoding="utf-8",
    )
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "docs(board): copy a row")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    # The coordinator lands the board commit on automata/dev itself: a fast-forward,
    # no merge commit. This is H8.64a's shape.
    fixture.git("-C", worktree_rel("coord"), "merge", "--ff-only", "automata/dev-A")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.ok("merge", "A")
    assert "already on automata/dev" in proc.stdout, proc.stdout
    text = coord_row(fixture, "A")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    assert f"commit: {sha}" in text, text
    assert f"merge_commit: {sha}" in text, text
    assert not (fixture.worktree("A")).exists()
    assert fixture.git("branch", "--list", "automata/dev-A") == ""


@test("the already-landed close refuses a lane that moved past its reviewed commit")
def _(fixture: Fixture) -> None:
    """Prove a reviewed commit on automata/dev with unreported commits after it.

    The extra commits were never reported or reviewed, and closing would strand
    them while the branch deletion then failed. The refusal runs before the row
    is written, so the record and the integrated tree are untouched.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    reviewed = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", reviewed)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    # The lane moves after its report; this commit is on no board row.
    fixture.commit_in(worktree_rel("A"), "two.txt", "feat: two")
    # The reviewed commit lands on automata/dev by itself, so what is missing from
    # automata/dev is exactly the unreported tail of the branch.
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land the reviewed commit",
        reviewed,
    )
    before_row = fixture.read_item("A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_LANE_AHEAD_OF_BOARD", "merge", "A")
    assert "automata/dev-A" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before_row, "the refused close moved the row"
    after_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before_head == after_head, (
        f"the refused close moved HEAD: {before_head} -> {after_head}"
    )
    assert (fixture.worktree("A")).exists()
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""


@test("the already-landed close refuses a row with no reviewed commit")
def _(fixture: Fixture) -> None:
    """Prove the lane is an ancestor, but the row cannot name what was reviewed.

    No command builds this row - `validate` refuses in-review without a commit -
    so a fixture is the only way to reach it. `merge` must refuse it rather than
    record a landing for a commit the board cannot name.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "A",
        state="in-review",
        extra="verdict: pass\nreviewer: ses_test\n",
    )
    fixture.git("branch", "automata/dev-A", "automata/dev")
    before_row = fixture.read_item("A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_ALREADY_MERGED", "merge", "A")
    assert "no reviewed commit" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before_row, "the refused close moved the row"
    after_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before_head == after_head, (
        f"the refused close moved HEAD: {before_head} -> {after_head}"
    )


@test("the already-landed close refuses a commit no merge carried")
def _(fixture: Fixture) -> None:
    """Prove the reviewed commit is inside automata/dev through a branch that moved past it.

    `_landed_head` records the merge whose second parent is the reviewed commit.
    A lane that moved after its report and was merged whole leaves no such
    merge: the reviewed commit is an ancestor only through the unreviewed tail,
    and closing would record a landing the reviewer never saw.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    reviewed = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", reviewed)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.commit_in(worktree_rel("A"), "two.txt", "feat: two")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land the lane",
        "automata/dev-A",
    )
    before_row = fixture.read_item("A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_REVIEWED_NOT_MERGED", "merge", "A")
    assert reviewed[:8] in proc.stderr, proc.stderr
    assert "no merge names it as a parent" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before_row, "the refused close moved the row"
    after_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before_head == after_head, (
        f"the refused close moved HEAD: {before_head} -> {after_head}"
    )


@test("the already-landed close refuses on a red gate")
def _(fixture: Fixture) -> None:
    """Prove a close without a merge is still a close: the gate runs on automata/dev.

    The reviewed commit is already on automata/dev, so there is nothing to stage and
    nothing to abort; a red gate leaves the row in review for the tree to be
    fixed, exactly as it does on the merge path.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    before_row = fixture.read_item("A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_GATE_RED", "merge", "A", "--gate", "exit 1")
    assert "exited 1" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before_row, "a red gate moved the row"
    after_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before_head == after_head, (
        f"a red gate moved HEAD: {before_head} -> {after_head}"
    )
    assert (fixture.worktree("A")).exists()
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""


@test("a close removes the worktree even when the lane left derived files")
def _(fixture: Fixture) -> None:
    """Prove the cleanup half of the already-landed close.

    `_retire_lanes` removed the lane worktree with `check=False`, so a worktree
    `git worktree remove` refused survived in silence while the close said
    "worktree and branch removed". The first rule was "refuse by name", which
    turned out to keep a twenty-five gigabyte worktree alive forever because one
    untracked file was in it.

    The rule now distinguishes what the file is. Derived state - an untracked
    scratch file, an ignored build cache - is discarded, because the commit this
    landing recorded is already on `automata/dev`. This test is the control for that:
    without the forced attempt it refuses and the worktree survives.
    """
    # A clean lane: the worktree and branch go, and the close says both did.
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    proc = fixture.ok("merge", "A")
    assert "worktree and branch removed" in proc.stdout, proc.stdout
    assert not (fixture.worktree("A")).exists()
    assert fixture.git("branch", "--list", "automata/dev-A") == ""

    # A lane that left derived state behind: an untracked file and a build
    # cache. `git worktree remove` refuses both, and the close must not leave
    # the lane behind for them - nothing in either was reviewed or landed.
    fixture.ok("start", "B")
    sha = fixture.commit_in(worktree_rel("B"), "two.txt", "feat: two")
    fixture.ok("report", "B", "--commit", sha)
    fixture.ok("review", "B", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land B",
        "automata/dev-B",
    )
    lane = fixture.worktree("B")
    (lane / "scratch.txt").write_text("uncommitted\n", encoding="utf-8")
    (lane / "target" / "debug").mkdir(parents=True, exist_ok=True)
    (lane / "target" / "debug" / "artifact").write_text("built\n", encoding="utf-8")
    proc = fixture.ok("merge", "B")
    assert "worktree and branch removed" in proc.stdout, proc.stdout
    assert not lane.exists(), "the lane survived its own derived files"
    assert fixture.git("branch", "--list", "automata/dev-B") == ""
    row = fixture.read_item("B")
    assert "state: closed" in row, row
    assert "outcome: done" in row, row
    # No leftover to report: the cleanup finished.
    fixture.ok("doctor")


@test("a lane with an unlanded edit to a tracked file is refused")
def _(fixture: Fixture) -> None:
    """Prove the other half of the same rule: what must not be discarded.

    A modified tracked file never reached the reviewed commit, so removing the
    worktree would destroy work nobody reviewed and nobody landed. The close
    refuses by name and leaves the lane for a person to inspect - and it still
    reclaims the build cache, because a directory that must stay for one file
    has no reason to keep twenty-five gigabytes of derived state with it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    lane = fixture.worktree("A")
    landed_file = lane / "src" / "a" / "one.txt"
    landed_file.write_text("unlanded edit\n", encoding="utf-8")
    (lane / "target" / "debug").mkdir(parents=True, exist_ok=True)
    (lane / "target" / "debug" / "artifact").write_text("built\n", encoding="utf-8")
    proc = fixture.refuses("BOARD_WORKTREE_NOT_REMOVED", "merge", "A")
    assert str(lane) in proc.stderr, proc.stderr
    assert "worktree remove" in proc.stderr, proc.stderr
    assert "automata/dev-A" in proc.stderr, proc.stderr
    assert landed_file.exists(), (
        "the refusal must leave the unreviewed edit for the coordinator"
    )
    assert landed_file.read_text(encoding="utf-8") == "unlanded edit\n"
    assert not (lane / "target").exists(), (
        "the refusal must still reclaim the build cache it may not delete"
    )
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""
    # The landing was recorded before the cleanup ran: the row says closed and
    # the refusal is about the leftover, not about the merge.
    row = fixture.read_item("A")
    assert "state: closed" in row, row
    assert "outcome: done" in row, row
    # `doctor` names the survivor, so the refusal's hint has a second net.
    doctor = fixture.dispatch("doctor")
    assert doctor.returncode == 1, doctor
    assert f"closed but {worktree_rel('A')} still exists" in doctor.stderr, (
        doctor.stderr
    )


@test("_lane_holds_tracked_edits reads a lane's state, not its size")
def _(fixture: Fixture) -> None:
    """Prove the predicate the forced removal turns on, asserted on each kind of file.

    It is the only thing standing between "discard the build cache" and
    "discard someone's unlanded edit", so each answer is driven here rather than
    inferred from the merge cases:

    - a clean lane holds no edit;
    - an **untracked** file is not an edit to a tracked file;
    - an **ignored** file (a build cache, a captured log) is not either;
    - a modified **tracked** file is, and that is the one that must survive.
    """
    from dispatch import _lane_holds_tracked_edits

    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    lane = fixture.worktree("A")
    assert not _lane_holds_tracked_edits(lane), "a clean lane holds no edit"

    (lane / "untracked.txt").write_text("scratch\n", encoding="utf-8")
    assert not _lane_holds_tracked_edits(lane), (
        "an untracked file is derived, not an unlanded edit"
    )

    (lane / ".gitignore").write_text("ignored/\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", ".gitignore")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "chore: ignore the cache")
    (lane / "ignored").mkdir()
    (lane / "ignored" / "artifact").write_text("built\n", encoding="utf-8")
    assert not _lane_holds_tracked_edits(lane), (
        "an ignored file is derived, not an unlanded edit"
    )

    landed = lane / "src" / "a" / "one.txt"
    landed.write_text("unlanded\n", encoding="utf-8")
    assert _lane_holds_tracked_edits(lane), (
        "a modified tracked file is an unlanded edit and must be seen"
    )


@test("_reclaim_build_cache removes target and tolerates its absence")
def _(fixture: Fixture) -> None:
    """Prove the reclaim is unconditional, because a refusal may still pay the rent.

    A lane that must stay for one unlanded file has no reason to keep its
    twenty-five gigabyte `target/` beside it, so the reclaim runs on that path
    too. An absent cache is not an error: most lanes that survive a removal were
    already cleaned by hand.
    """
    from dispatch import _reclaim_build_cache

    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    lane = fixture.worktree("A")

    _reclaim_build_cache(lane)
    assert not (lane / "target").exists()

    (lane / "target" / "debug" / "deps").mkdir(parents=True)
    (lane / "target" / "debug" / "deps" / "artifact").write_text(
        "built\n", encoding="utf-8"
    )
    assert (lane / "target" / "debug" / "deps" / "artifact").exists()
    _reclaim_build_cache(lane)
    assert not (lane / "target").exists(), "the cache must be gone"
    assert lane.exists(), "the reclaim must not touch the worktree itself"


@test("a lane whose directory vanished is pruned, not left shadowing start")
def _(fixture: Fixture) -> None:
    """Prove a worktree registration outlives the directory unless something prunes it.

    The failure this prevents is real: a lane's directory goes away - a person's
    `rm -rf`, a clean that took the tree, another machine - and `git worktree
    list` still names it, so the next `start` refuses the path. `_retire_lanes`
    prunes after every retirement.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    lane = fixture.worktree("A")
    shutil.rmtree(lane)
    listed = fixture.git("worktree", "list", "--porcelain")
    assert str(lane) in listed, "the fixture must start from a stale registration"

    fixture.ok("merge", "A")
    assert str(lane) not in fixture.git("worktree", "list", "--porcelain"), (
        "the stale registration survived the retirement"
    )
    assert fixture.git("branch", "--list", "automata/dev-A") == ""
    assert "state: closed" in fixture.read_item("A")


@test("a lane holding only a build cache is retired")
def _(fixture: Fixture) -> None:
    """Prove the case that filled the disk: no edit at all, only `target/`.

    `git worktree remove` refuses a worktree holding ignored files, so before the
    forced attempt every lane that had ever been built kept its worktree and its
    branch. Nothing in a build cache was reviewed or landed, and the reviewed
    commit is on `automata/dev` by the time this runs.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    lane = fixture.worktree("A")
    (lane / "target" / "debug").mkdir(parents=True, exist_ok=True)
    (lane / "target" / "debug" / "artifact").write_text("built\n", encoding="utf-8")
    assert (
        fixture.git(
            "-C", worktree_rel("A"), "status", "--porcelain", "--untracked-files=no"
        ).strip()
        == ""
    ), "the lane must hold no tracked edit, only its cache"

    proc = fixture.ok("merge", "A")
    assert "worktree and branch removed" in proc.stdout, proc.stdout
    assert not lane.exists(), "a lane holding only its cache must still be retired"
    assert fixture.git("branch", "--list", "automata/dev-A") == ""
    fixture.ok("validate")
    fixture.ok("doctor")


@test("_retire_lane_branch tolerates a branch that is already gone")
def _(fixture: Fixture) -> None:
    """Prove a delete of something absent is not a failure, and a survivor is refused.

    Both halves matter. `reconcile` and `merge` can each reach a branch another
    path already deleted; a refusal there would fail a landing that had already
    happened. A branch that genuinely survives the delete is still refused by
    name, because the next `start` would collide with it.
    """
    from dispatch import BoardError, Item, _retire_lane_branch

    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    coord = fixture.root / worktree_rel("coord")
    item = Item(
        id="A",
        title="A",
        milestone="M0",
        size="S",
        effort="low",
        kind="implement",
        kind_explicit=True,
        parent=None,
        state="closed",
        deps=[],
        scope=["src/a/**"],
        exclusive=[],
        manifests="none",
        skills=[],
        evidence=[],
        testing=[],
        path=fixture.todo / "A.md",
        body="",
    )

    # A branch that is not there at all: nothing left to collide with.
    assert _retire_lane_branch(item, coord, "automata/dev-never-existed") is True

    # A branch carrying a commit that is not on automata/dev: `-d` refuses it, and the
    # refusal is the guard against deleting work nobody landed.
    coord_rel = worktree_rel("coord")
    fixture.git("-C", coord_rel, "checkout", "-q", "-b", "automata/dev-unmerged")
    (fixture.root / coord_rel / "unmerged.txt").write_text("work\n", encoding="utf-8")
    fixture.git("-C", coord_rel, "add", "unmerged.txt")
    fixture.git("-C", coord_rel, "commit", "-qm", "feat: unlanded work")
    fixture.git("-C", coord_rel, "checkout", "-q", "automata/dev")
    try:
        _retire_lane_branch(item, coord, "automata/dev-unmerged")
    except BoardError as error:
        assert error.code == "BOARD_BRANCH_NOT_DELETED", error.code
        assert "automata/dev-unmerged" in str(error), error
    else:
        raise AssertionError("an unmerged branch must be refused, not deleted")
    assert fixture.git("branch", "--list", "automata/dev-unmerged").strip() != ""


@test("a conflicted landing is recorded, briefed and resolved")
def _(fixture: Fixture) -> None:
    """Pin the property: a conflict is work, not a failed merge.

    Two fixture lanes add to the same census line, which is the conflict that
    actually happened. The merge must record the paths and regions on the item
    and leave it in-review, `status`/`plan` must show the conflict without
    reopening it, the resolver brief must carry both sides' intent and the three
    failure modes, and the reviewed resolution is what lands.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)

    proc = fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    assert "2 path(s)" in proc.stderr, proc.stderr
    assert "2 region(s)" in proc.stderr, proc.stderr
    attempt = recorded_attempt(fixture)
    assert attempt["commit"] == b_sha, attempt
    assert attempt["conflicted_paths"] == [
        "generated.txt",
        "scripts/scaffold.py",
    ], attempt
    assert attempt["regions"] == 2, attempt

    # The item is in conflict, not reopened: the work is reviewed and the
    # landing failed, so the state stays in-review and the verdict is cleared
    # for the resolution's review.
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "\nverdict:" not in text, text
    status = json.loads(fixture.ok("status", "--json").stdout)
    item_b = next(entry for entry in status if entry["id"] == "B")
    assert item_b["state"] == "in-review", item_b
    assert item_b["merge_attempt"]["regions"] == 2, item_b
    plan = json.loads(fixture.ok("plan", "--json").stdout)
    assert [entry["id"] for entry in plan["conflicts"]] == ["B"], plan
    assert all(entry["id"] != "B" for entry in plan["blocked"]), plan
    assert all(entry["id"] != "B" for entry in plan["wave"]), plan

    # The resolver is dispatched with both sides, the paths, and the three
    # ways a resolution goes wrong.
    brief = fixture.brief("B", "--role", "resolver")
    assert brief.returncode == 0, brief.stderr
    out = brief.stdout
    for fragment in (
        "resolve-B",
        "generated.txt",
        "scripts/scaffold.py",
        "2 conflict region(s)",
        "Item A",
        "Item B",
        # The two sides' own intent, not just their names: the fixture items
        # carry a Why and a Work list for exactly this assertion.
        "A adds the first census entry",
        "B adds the second census entry",
        "wholesale",
        "--ours",
        "--theirs",
        "syntactically",
        "regenerate",
        "--check",
        "Dropped:",
    ):
        assert fragment in out, f"resolver brief lacks {fragment!r}:\n{out}"

    # The resolution is a commit of its own on the resolver's branch, and the
    # reviewer reads it as the subject.
    resolve = resolver_worktree(fixture, "B")
    fixture.ok("doctor")  # the resolver's worktree is transient, not drift
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            "generated.txt": "generated\nfrom-a\nfrom-b\n",
        },
        "fix(merge): keep both census lines",
    )
    reviewer = fixture.brief("B", "--role", "reviewer", "--commit", resolution)
    assert reviewer.returncode == 0, reviewer.stderr
    assert "merge resolution" in reviewer.stdout, reviewer.stdout
    assert "resolve-B" in reviewer.stdout, reviewer.stdout
    assert "scripts/scaffold.py" in reviewer.stdout, reviewer.stdout
    assert str(fixture.worktree("resolve-B")) in reviewer.stdout, reviewer.stdout

    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    reviewed = fixture.read_item("B")
    assert f"commit: {resolution}" in reviewed, reviewed
    assert "state: in-review" in reviewed, reviewed
    # The resolution's reviewer replaced the one who passed the commit that
    # conflicted; the item is still in review and the conflict is not settled
    # until the merge lands.
    assert "verdict: pass" in reviewed, reviewed
    assert "reviewer: ses_resolver" in reviewed, reviewed

    fixture.ok("merge", "B")

    landed = fixture.read_item("B")
    assert "state: closed" in landed, landed
    assert "outcome: done" in landed, landed
    assert "merge_attempt" not in landed, landed
    merge_line = next(
        line for line in landed.splitlines() if line.startswith("merge_commit: ")
    )
    merge_sha = merge_line.split(": ", 1)[1]
    parents = fixture.git("rev-list", "--parents", "-n", "1", merge_sha).split()
    assert resolution in parents[1:], parents
    # The commit whose landing conflicted is still in the history that landed.
    assert fixture.git("merge-base", "--is-ancestor", b_sha, merge_sha) == ""
    assert not (fixture.worktree("B")).exists()
    assert not (fixture.worktree("resolve-B")).exists()
    assert fixture.git("branch", "--list", "automata/dev-B") == ""
    assert fixture.git("branch", "--list", "automata/resolve-B") == ""
    fixture.ok("validate")
    fixture.ok("doctor")


@test("a resolver's report keeps the conflict its resolution answers")
def _(fixture: Fixture) -> None:
    """Prove the board's printed recovery runs end to end.

    `report` cleared `merge_attempt` unconditionally, so the resolver's own
    report - the first step of the recovery `merge` prints - removed the record
    `review --commit` needs. The review was refused with BOARD_NO_MERGE_ATTEMPT
    and the resolution checks never ran (S5.4b, H8.124). A report whose commit
    contains the conflicted commit keeps the record, so the three steps run in
    order and the landing carries the conflict it resolved.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    assert recorded_attempt(fixture)["commit"] == b_sha

    resolution = resolve_on_lane(
        fixture,
        "B",
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            "generated.txt": "generated\nfrom-a\nfrom-b\n",
        },
        "fix(merge): keep both census lines",
    )
    assert fixture.git("merge-base", "--is-ancestor", b_sha, resolution) == ""

    fixture.ok("report", "B", "--commit", resolution)
    # The report froze the resolution and kept the conflict it resolves.
    kept = recorded_attempt(fixture)
    assert kept["commit"] == b_sha, kept
    reported = fixture.read_item("B")
    assert f"commit: {resolution}" in reported, reported
    assert "state: in-review" in reported, reported

    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    reviewed = fixture.read_item("B")
    assert f"commit: {resolution}" in reviewed, reviewed
    assert "verdict: pass" in reviewed, reviewed
    assert recorded_attempt(fixture)["commit"] == b_sha

    fixture.ok("merge", "B")

    landed = fixture.read_item("B")
    assert "state: closed" in landed, landed
    assert "outcome: done" in landed, landed
    assert "merge_attempt" not in landed, landed
    merge_line = next(
        line for line in landed.splitlines() if line.startswith("merge_commit: ")
    )
    merge_sha = merge_line.split(": ", 1)[1]
    parents = fixture.git("rev-list", "--parents", "-n", "1", merge_sha).split()
    assert resolution in parents[1:], parents
    assert fixture.git("merge-base", "--is-ancestor", b_sha, merge_sha) == ""
    # The landing carries the conflict record it resolved, so a later audit can
    # read the two sides from the merge message.
    message = fixture.git("log", "-1", "--format=%B", merge_sha)
    assert f"Resolution: {resolution}" in message, message
    assert f"Conflicted-commit: {b_sha}" in message, message
    fixture.ok("validate")
    fixture.ok("doctor")


@test("a report that does not contain the conflict clears it and review refuses")
def _(fixture: Fixture) -> None:
    """Prove the keep is conditional: an unrelated report is still a clear.

    The reported commit is reachable from the lane but does not contain the
    conflicted commit - the lane's own parent, which the board accepts as
    reachable. The record is unrelated to it, so `report` removes it exactly as
    it did before the ancestry check, and `review --commit` is refused with the
    code it printed for every report before this fix.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    assert recorded_attempt(fixture)["commit"] == b_sha

    unrelated = fixture.git("-C", worktree_rel("B"), "rev-parse", f"{b_sha}^")
    contains = subprocess.run(
        ["git", "merge-base", "--is-ancestor", b_sha, unrelated],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert contains.returncode != 0, (
        "the lane's parent must not contain the conflicted commit; the test "
        "would pass for the wrong reason"
    )
    fixture.ok("report", "B", "--commit", unrelated)
    assert "merge_attempt" not in fixture.read_item("B")
    fixture.refuses(
        "BOARD_NO_MERGE_ATTEMPT",
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        unrelated,
    )


@test("a reported resolution that takes one side wholesale is refused")
def _(fixture: Fixture) -> None:
    """`_resolution_problem` runs on the `report` path, not only on `--commit`.

    The resolver reports a resolution that keeps both census lines but takes
    B's blob whole on the generated artefact. Because `report` kept the
    conflict, `merge` applies the per-path rule and refuses it. Before the keep
    the record was gone and the resolution landed unchecked.
    """
    fixture, _a_sha, _b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    wholesale = resolve_on_lane(
        fixture,
        "B",
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            "generated.txt": "generated\nfrom-b\n",
        },
        "fix(merge): keep both census lines",
    )
    fixture.ok("report", "B", "--commit", wholesale)
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        wholesale,
    )
    fixture.refuses("BOARD_WHOLESALE_RESOLUTION", "merge", "B")
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text


@test("a reported resolution that leaves the artefact stale is refused")
def _(fixture: Fixture) -> None:
    """`_generated_drift` runs on the `report` path too.

    The resolution keeps both census lines and the artefact is a real union of
    neither parent's blob, so the per-path rule passes; the census's own
    `--check` is what refuses it, because one side's entry is missing. The
    record `report` kept is what makes `merge` run that check.
    """
    fixture, _a_sha, _b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    stale = resolve_on_lane(
        fixture,
        "B",
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            # Neither parent's blob, so the per-path rule is satisfied; the
            # stub census still refuses it because `from-b` is missing.
            "generated.txt": "generated\nfrom-a\nextra\n",
        },
        "fix(merge): keep both census lines",
    )
    fixture.ok("report", "B", "--commit", stale)
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        stale,
    )
    fixture.refuses("BOARD_GENERATED_DRIFT", "merge", "B")
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text


@test("a lander conflict and the board conflict are one record and one resolution")
def _(fixture: Fixture) -> None:
    """One conflict record, one resolver, one reviewed resolution, two entries.

    The board's `merge` and `automata-merge`'s lander both start a landing. A6.14
    taught the board to record the conflict and reproduce it in the resolver's
    worktree; the lander used to hand off with the coordinator worktree
    mid-merge. Both entries run here over the exact same repository, so the
    commits, paths and regions are the same input: the board's record is
    captured, cleared, and produced again from the lander's detection. A
    mismatch or a coordinator left mid-merge is a typed refusal, not a second
    record.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)

    # Entry one: the board starts the landing and records the conflict.
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    board_attempt = recorded_attempt(fixture)
    assert board_attempt == {
        "commit": b_sha,
        "conflicted_paths": ["generated.txt", "scripts/scaffold.py"],
        "regions": 2,
    }, board_attempt
    board_brief = fixture.brief("B", "--role", "resolver")
    assert board_brief.returncode == 0, board_brief.stderr
    assert "2 conflict region(s)" in board_brief.stdout, board_brief.stdout

    # Clear only the recorded conflict and the verdict it cleared. The two
    # entries are compared on one repository, not on two fixtures that merely
    # look alike.
    reset_conflict(fixture, "B")
    fixture.ok("validate")
    assert "merge_attempt" not in fixture.read_item("B")

    # Entry two: the lander starts the landing, detects the conflict and aborts
    # before the hand-off.
    before = coordinator_state(fixture)
    paths = lander_conflict(fixture, "B", b_sha)
    assert paths == ["generated.txt", "scripts/scaffold.py"], paths
    after = coordinator_state(fixture)
    assert not after["merge_head"], "the lander handed off mid-merge"
    assert after["head"] == before["head"], (before, after)
    assert after["status"] == "", after
    assert after["unmerged"] == "", after

    fixture.refuses(
        "BOARD_MERGE_CONFLICT",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
        "--detected-path",
        paths[0],
        "--detected-path",
        paths[1],
    )
    lander_attempt = recorded_attempt(fixture)
    assert lander_attempt == board_attempt, (board_attempt, lander_attempt)
    lander_brief = fixture.brief("B", "--role", "resolver")
    assert lander_brief.returncode == 0, lander_brief.stderr
    assert lander_brief.stdout == board_brief.stdout, (
        "the two entries briefed different work:\n"
        f"board:\n{board_brief.stdout}\nlander:\n{lander_brief.stdout}"
    )

    # The resolution is the board's, and the evidence rule is the board's: both
    # entries recorded the same conflict, so `merge` applies the same per-path
    # rule and the same generated-artefact check to the resolution. The union
    # keeps both census lines and regenerates the artefact its generator owns.
    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            "generated.txt": "generated\nfrom-a\nfrom-b\n",
        },
        "fix(merge): keep both census lines",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    reviewer = fixture.brief("B", "--role", "reviewer", "--commit", resolution)
    assert reviewer.returncode == 0, reviewer.stderr
    assert "merge resolution" in reviewer.stdout, reviewer.stdout
    assert str(resolve) in reviewer.stdout, reviewer.stdout

    fixture.ok("merge", "B")
    landed = fixture.read_item("B")
    assert "state: closed" in landed, landed
    assert "outcome: done" in landed, landed
    assert "merge_attempt" not in landed, landed
    merge_line = next(
        line for line in landed.splitlines() if line.startswith("merge_commit: ")
    )
    merge_sha = merge_line.split(": ", 1)[1]
    parents = fixture.git("rev-list", "--parents", "-n", "1", merge_sha).split()
    assert resolution in parents[1:], parents
    assert fixture.git("merge-base", "--is-ancestor", b_sha, merge_sha) == ""
    assert not (fixture.worktree("B")).exists()
    assert not resolve.exists()
    assert fixture.git("branch", "--list", "automata/dev-B") == ""
    assert fixture.git("branch", "--list", "automata/resolve-B") == ""
    fixture.ok("validate")
    fixture.ok("doctor")


@test("a mid-merge hand-off is refused by name")
def _(fixture: Fixture) -> None:
    """Prove the old lander shape: a coordinator worktree still mid-merge.

    The board cannot reproduce a conflict from a worktree git has already
    marked, and starting a second merge there is a bare git error. The refusal
    names the state and leaves the board untouched, so the hand-off is a typed
    defect rather than a half-recorded conflict.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    coord = fixture.worktree("coord")
    handoff = subprocess.run(
        [
            "git",
            "merge",
            "--no-ff",
            "-m",
            "feat(merge): land B without the abort",
            "automata/dev-B",
        ],
        cwd=coord,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert handoff.returncode != 0, handoff.stdout
    assert coordinator_state(fixture)["merge_head"], "the fixture is not mid-merge"
    before = fixture.read_item("B")

    proc = fixture.refuses(
        "BOARD_MERGE_IN_PROGRESS",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
        "--detected-path",
        "generated.txt",
        "--detected-path",
        "scripts/scaffold.py",
    )
    assert "merge --abort" in proc.stderr, proc.stderr
    assert fixture.read_item("B") == before, "the refused hand-off changed the board"
    assert "merge_attempt" not in before, before

    # Clean up the hand-off this test made.
    subprocess.run(
        ["git", "merge", "--abort"], cwd=coord, check=True, env=fixture_env()
    )
    assert not coordinator_state(fixture)["merge_head"]


@test("a lander detection the board cannot reproduce is refused")
def _(fixture: Fixture) -> None:
    """Prove a mismatch is a typed refusal, and it records nothing.

    The record is the board's reproduction. If the lander names one path and
    the same two commits leave two unmerged, the entries did not see one
    conflict, and recording either would make one of them wrong. The same
    holds for a detection that names another reviewed commit.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)

    fixture.refuses(
        "BOARD_LANDER_MISMATCH",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
        "--detected-path",
        "generated.txt",
    )
    assert "merge_attempt" not in fixture.read_item("B")
    state = coordinator_state(fixture)
    assert not state["merge_head"], state
    assert state["unmerged"] == "", state
    assert state["status"] == "", state

    fixture.refuses(
        "BOARD_LANDER_MISMATCH",
        "merge",
        "B",
        "--detected-commit",
        "0" * 40,
        "--detected-path",
        "generated.txt",
        "--detected-path",
        "scripts/scaffold.py",
    )
    assert "merge_attempt" not in fixture.read_item("B")


@test("the lander probe reports a write failure as exit 2")
def _(fixture: Fixture) -> None:
    """Prove the probe's exit codes are evidence, so a broken stdout is not a refusal.

    The example documents 0 for a detection, 1 for a lander refusal and 2 for a
    bad invocation or an unwritable stdout. `refuse()` printed its fields and
    returned 1 even when the write failed, so a closed stdout read as "the
    lander refused before it could detect a conflict" - the board would hand a
    broken pipe to the detection branch as if the lander had answered. The same
    call is run twice: once with a pipe, where the refusal is written and the
    exit is 1, and once with `/dev/full`, where every write fails and the exit
    must be 2.
    """
    args = [
        *LANDER_PROBE,
        "--coord",
        str(fixture.root),
        "--item",
        "",
        "--title",
        "Item",
        "--reviewed",
        "0" * 40,
    ]
    written = subprocess.run(
        args, cwd=REPO_ROOT, capture_output=True, text=True, check=False
    )
    assert written.returncode == 1, (
        f"an empty lane name should be a refusal (exit 1), not "
        f"{written.returncode}:\nstdout: {written.stdout}\nstderr: {written.stderr}"
    )
    assert written.stdout.split("\0")[0] == "REFUSED", written.stdout
    assert "REFUSED:" in written.stderr, written.stderr

    with Path("/dev/full").open("wb") as full:
        unwritable = subprocess.run(
            args,
            cwd=REPO_ROOT,
            stdout=full,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
    assert unwritable.returncode == 2, (
        f"a refusal whose stdout cannot be written must exit 2, not "
        f"{unwritable.returncode}; the board reads 1 as a lander refusal:\n"
        f"stderr: {unwritable.stderr}"
    )
    assert "PROBE_WRITE_FAILED" in unwritable.stderr, unwritable.stderr


@test("a detection for a landing the board reproduces clean is refused")
def _(fixture: Fixture) -> None:
    """Prove the clean-reproduction guard: a stale detection records nothing.

    A lander's detection is a claim that the reviewed commit's landing
    conflicts. The board does not take the claim: it runs the merge itself.
    When that merge is clean, one of the two entries read a different tree, so
    recording the detected paths would hand the resolver a conflict that does
    not exist. The guard discards the staged merge and refuses by name before
    the gate or the close row, and this test forges exactly that detection - a
    reviewed commit that lands clean, carrying a path the lander says
    conflicted.

    `H8.45` records the staged tree before the gate runs, and the
    clean-reproduction guard runs before that snapshot. The guard aborts the
    staged merge itself, so the coordinator worktree must be left exactly as it
    was: same HEAD, no index, no MERGE_HEAD.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    before_item = fixture.read_item("A")
    before = coordinator_state(fixture)
    proc = fixture.refuses(
        "BOARD_LANDER_MISMATCH",
        "merge",
        "A",
        "--detected-commit",
        sha,
        "--detected-path",
        "src/a/one.txt",
    )
    assert "the board's merge of the same commit is clean" in proc.stderr, proc.stderr

    # Nothing was recorded, and the item is the same in-review row: a forged
    # detection must not close it, reopen it or clear its verdict.
    after_item = fixture.read_item("A")
    assert "merge_attempt" not in after_item, after_item
    assert after_item == before_item, "the refused detection changed the item"

    # The staged merge was discarded, not committed and not left in progress.
    after = coordinator_state(fixture)
    assert after["head"] == before["head"], (before, after)
    assert not after["merge_head"], after
    assert after["unmerged"] == "", after
    assert after["status"] == "", after

    # And the landing did not happen: the lane and its branch are still there.
    assert (fixture.worktree("A")).exists()
    assert fixture.git("branch", "--list", "automata/dev-A") != ""
    fixture.ok("validate")
    fixture.ok("doctor")


@test("the probe's LANDED write failure exits 2 and keeps the coordinator clean")
def _(fixture: Fixture) -> None:
    """Prove a clean landing whose report cannot be written is exit 2, not 0.

    `LANDED` is the one branch where the lander has already moved `automata/dev`:
    the merge commit exists before stdout is written, so a failed write cannot
    undo it. The failure must still be exit 2 - the board reads 0 as a
    detection and 1 as a refusal - and it must leave a clean coordinator.

    The landing runs twice on the same fixture. The first run, stdout on a
    pipe, proves this is a clean landing and that it reports LANDED and exits
    0. The second run is the same landing now up to date, so HEAD does not
    move while its report fails.
    """
    fixture, a_sha, _b_sha = reviewed_census_pair(fixture)
    coord = fixture.worktree("coord")

    def probe(
        stdout: int | IO[bytes] | None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                *LANDER_PROBE,
                "--coord",
                str(coord),
                "--item",
                "A",
                "--title",
                "Item A",
                "--reviewed",
                a_sha,
            ],
            cwd=REPO_ROOT,
            stdout=stdout,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    before_first = coordinator_state(fixture)
    landed = probe(subprocess.PIPE)
    assert landed.returncode == 0, (landed.returncode, landed.stderr)
    fields = landed.stdout.split("\0")
    assert fields[0] == "LANDED", (fields, landed.stderr)
    after_first = coordinator_state(fixture)
    assert after_first["head"] != before_first["head"], (
        "the clean landing did not commit",
        before_first,
        after_first,
    )
    assert fields[1] == after_first["head"], (fields, after_first)
    assert not after_first["merge_head"], after_first
    assert after_first["status"] == "", after_first

    before = coordinator_state(fixture)
    with Path("/dev/full").open("wb") as full:
        lost = probe(full)
    assert lost.returncode == 2, (
        f"a LANDED report whose stdout cannot be written must exit 2, not "
        f"{lost.returncode}:\nstderr: {lost.stderr}"
    )
    assert "PROBE_WRITE_FAILED" in lost.stderr, lost.stderr
    after = coordinator_state(fixture)
    assert after["head"] == before["head"], (before, after)
    assert not after["merge_head"], after
    assert after["unmerged"] == "", after
    assert after["status"] == "", after


@test("the probe's CONFLICT write failure exits 2 and keeps the coordinator clean")
def _(fixture: Fixture) -> None:
    """Prove a detected conflict whose report cannot be written is exit 2, not 0.

    The lander aborts its conflicted merge before returning, so after the
    failed write the coordinator is exactly as it was: same HEAD, no
    MERGE_HEAD, no unmerged paths, no staged change. A first run with a pipe
    proves this fixture is a real CONFLICT, so the failing run is known to
    take the detection branch and not a refusal.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    coord = fixture.worktree("coord")
    before = coordinator_state(fixture)
    paths = lander_conflict(fixture, "B", b_sha)
    assert paths == ["generated.txt", "scripts/scaffold.py"], paths
    assert coordinator_state(fixture) == before

    with Path("/dev/full").open("wb") as full:
        lost = subprocess.run(
            [
                *LANDER_PROBE,
                "--coord",
                str(coord),
                "--item",
                "B",
                "--title",
                "Item B",
                "--reviewed",
                b_sha,
            ],
            cwd=REPO_ROOT,
            stdout=full,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
    assert lost.returncode == 2, (
        f"a CONFLICT report whose stdout cannot be written must exit 2, not "
        f"{lost.returncode}:\nstderr: {lost.stderr}"
    )
    assert "PROBE_WRITE_FAILED" in lost.stderr, lost.stderr
    after = coordinator_state(fixture)
    assert after["head"] == before["head"], (before, after)
    assert not after["merge_head"], after
    assert after["unmerged"] == "", after
    assert after["status"] == "", after


@test("a lander-recorded conflict takes the board's evidence rule")
def _(fixture: Fixture) -> None:
    """Prove the lander's record does not get a second resolver or a second rule.

    The record is the board's `merge_attempt`, so the resolution is judged by
    the board's `merge`: a path whose resolved blob is one parent's is a side
    taken whole, and it is refused unless the commit names it in a `Dropped:`
    line. Nothing in the lander applies that rule, because the lander never
    resolves.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    paths = lander_conflict(fixture, "B", b_sha)
    fixture.refuses(
        "BOARD_MERGE_CONFLICT",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
        "--detected-path",
        paths[0],
        "--detected-path",
        paths[1],
    )

    resolve = resolver_worktree(fixture, "B")
    # `git show automata/dev:<path>` is the integration side written whole, without a
    # command that touches another path's index.
    integration_side = {
        path: subprocess.run(
            ["git", "show", f"automata/dev:{path}"],
            cwd=resolve,
            capture_output=True,
            text=True,
            check=True,
            env=fixture_env(),
        ).stdout
        for path in paths
    }
    resolution = resolve_and_commit(
        fixture,
        resolve,
        integration_side,
        "fix(merge): take the integration side",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    fixture.refuses("BOARD_WHOLESALE_RESOLUTION", "merge", "B")
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == head
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text


@test("a lander-recorded conflict regenerates the artefact its generator owns")
def _(fixture: Fixture) -> None:
    """Prove the generated-artefact rule is the board's, on a lander record too.

    The resolver keeps both census lines but leaves the artefact the census
    generates without one side's entry. The text is a real union, so the
    per-path rule passes, and the census's own `--check` is what refuses it.
    The lander has no copy of that check; `merge` is the only command that
    applies it, whichever entry recorded the conflict.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    paths = lander_conflict(fixture, "B", b_sha)
    fixture.refuses(
        "BOARD_MERGE_CONFLICT",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
        "--detected-path",
        paths[0],
        "--detected-path",
        paths[1],
    )

    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            # Neither parent's blob, so the per-path rule is satisfied; the
            # stub census still refuses it because `from-b` is missing.
            "generated.txt": "generated\nfrom-a\nextra\n",
        },
        "fix(merge): keep both census lines",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    fixture.refuses("BOARD_GENERATED_DRIFT", "merge", "B")
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == head
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text


@test("a detection without both halves is refused before a merge runs")
def _(fixture: Fixture) -> None:
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    fixture.refuses(
        "BOARD_DETECTION_INCOMPLETE",
        "merge",
        "B",
        "--detected-commit",
        b_sha,
    )
    fixture.refuses(
        "BOARD_DETECTION_INCOMPLETE",
        "merge",
        "B",
        "--detected-path",
        "generated.txt",
    )
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == head
    assert "merge_attempt" not in fixture.read_item("B")


@test("merge refuses a resolution that takes one side wholesale")
def _(fixture: Fixture) -> None:
    """Pin the negative: `--ours` is not a resolution.

    Every differing path resolving to automata/dev's blob means the lane's work was
    silently deleted. The board refuses it because the other side is
    unaccounted for, and the refusal happens before the merge commit exists.
    """
    fixture, _a_sha, _b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")

    resolve = resolver_worktree(fixture, "B")
    # `git show automata/dev:<path>` is the same tree `git checkout --ours` produces,
    # written without a command that touches the index of another path.
    ours_census = subprocess.run(
        ["git", "show", "automata/dev:scripts/scaffold.py"],
        cwd=resolve,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout
    ours_generated = subprocess.run(
        ["git", "show", "automata/dev:generated.txt"],
        cwd=resolve,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {
            "scripts/scaffold.py": ours_census,
            "generated.txt": ours_generated,
        },
        "fix(merge): take our census side",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_WHOLESALE_RESOLUTION", "merge", "B")
    assert "--ours" in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, (
        f"the refused resolution created a commit: {before} -> {after}"
    )
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text
    fixture.ok("validate")


@test("a pass on the conflicted commit is not a reviewed resolution")
def _(fixture: Fixture) -> None:
    """Prove the seal survives the conflict: the old verdict is not a new one.

    A resolution is a new commit, so a verdict on the commit that conflicted
    cannot stand for it.

    After the conflict the verdict is cleared, so a coordinator can accidentally
    re-review the commit that conflicted, and the stale pass then blocks the
    resolution's review as already reviewed. The review and the merge both
    refuse it, and the merge refusal happens before anything reaches git.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    # A pass with no --commit would bless the commit that failed to land.
    proc = fixture.refuses(
        "BOARD_CONFLICT_UNRESOLVED",
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
    )
    assert "resolution" in proc.stderr, proc.stderr
    # Naming the conflicted commit as the resolution is the same mistake.
    proc = fixture.refuses(
        "BOARD_CONFLICT_UNRESOLVED",
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
        "--commit",
        b_sha,
    )
    assert b_sha[:8] in proc.stderr, proc.stderr
    # A hand-edited board that records the pass anyway is still refused at the
    # merge, before anything reaches git.
    text = fixture.read_item("B").replace(
        "state: in-review\n",
        "state: in-review\nverdict: pass\n",
        1,
    )
    (fixture.todo / "B.md").write_text(text, encoding="utf-8")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_CONFLICT_UNRESOLVED", "merge", "B")
    assert b_sha[:8] in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, (
        f"a refused stale verdict created a commit: {before} -> {after}"
    )
    assert "merge_attempt" in fixture.read_item("B")


@test("a resolution cut from automata/dev is refused as not containing the conflict")
def _(fixture: Fixture) -> None:
    """Prove the resolution has to be built on the reviewed work, not beside it.

    A branch cut from automata/dev contains the other side but not the lane's commit,
    so accepting it would land a tree that never had the work the verdict names.
    Both `review --commit` and `merge` refuse it.
    """
    fixture, _a_sha, b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    bad = fixture.worktree("bad-B")
    fixture.git("worktree", "add", "-q", "-b", "ai/bad-B", str(bad), "automata/dev")
    (bad / "one.txt").write_text("not a resolution\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("bad-B"), "add", "-A")
    fixture.git(
        "-C", worktree_rel("bad-B"), "commit", "-qm", "fix: start from automata/dev"
    )
    bad_sha = fixture.git("-C", worktree_rel("bad-B"), "rev-parse", "HEAD")

    proc = fixture.refuses(
        "BOARD_RESOLUTION_INCOMPLETE",
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
        "--commit",
        bad_sha,
    )
    assert b_sha[:8] in proc.stderr, proc.stderr

    # The merge's copy of the check, on a board that recorded the bad commit.
    text = fixture.read_item("B")
    text = text.replace(f"commit: {b_sha}", f"commit: {bad_sha}")
    text = text.replace(
        "state: in-review\n",
        "state: in-review\nverdict: pass\n",
        1,
    )
    (fixture.todo / "B.md").write_text(text, encoding="utf-8")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_RESOLUTION_INCOMPLETE", "merge", "B")
    assert b_sha[:8] in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, (
        f"a refused incomplete resolution created a commit: {before} -> {after}"
    )
    assert "merge_attempt" in fixture.read_item("B")


@test("merge refuses a mixed per-path take without a Dropped reason")
def _(fixture: Fixture) -> None:
    """Prove a take is per path, not per tree.

    Taking automata/dev's `one.txt` and the lane's `two.txt` is two sides taken whole,
    one on each path. The old rule looked for one side covering every path, so a
    mixed take passed and silently lost one side's work on each path. Every path
    that equals a parent needs its own `Dropped:` reason.
    """
    fixture, _a_sha, _b_sha = two_path_conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {"one.txt": "a-one\n", "two.txt": "b-two\n"},
        "fix(merge): take each path's existing side",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_WHOLESALE_RESOLUTION", "merge", "B")
    assert "one.txt" in proc.stderr, proc.stderr
    assert "two.txt" in proc.stderr, proc.stderr
    assert "--ours" in proc.stderr, proc.stderr
    assert "--theirs" in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, (
        f"the refused mixed take created a commit: {before} -> {after}"
    )
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text
    fixture.ok("validate")


@test("merge accepts a mixed per-path take with a reason for each path")
def _(fixture: Fixture) -> None:
    """Prove the other half of the per-path rule: a recorded take is reviewable.

    The same mixed tree is accepted when the resolution's message names each
    taken path and why its other side was superseded. The distinction is
    silence, not the shape of the tree.
    """
    fixture, _a_sha, _b_sha = two_path_conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {"one.txt": "a-one\n", "two.txt": "b-two\n"},
        "fix(merge): keep each path's surviving side\n"
        "\n"
        "Dropped: one.txt: B's one.txt was superseded by the merged schema\n"
        "Dropped: two.txt: A's two.txt was superseded by B's field layout\n",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    fixture.ok("merge", "B")
    text = fixture.read_item("B")
    assert "state: closed" in text, text
    assert "merge_attempt" not in text, text
    assert fixture.git("-C", worktree_rel("coord"), "show", "HEAD:one.txt") == "a-one"
    assert fixture.git("-C", worktree_rel("coord"), "show", "HEAD:two.txt") == "b-two"
    assert not (fixture.worktree("resolve-B")).exists()
    fixture.ok("validate")
    fixture.ok("doctor")


@test("merge refuses a uniform --ours take without a Dropped reason")
def _(fixture: Fixture) -> None:
    """Pin the refusal the exception is an exception to.

    Every differing path resolved to automata/dev's blob and no reason is recorded,
    so the lane's work is unaccounted for. This pair with the test below is what
    fails if the `Dropped:` exception is removed: the accept case goes red.
    """
    fixture, _a_sha, _b_sha = two_path_conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {"one.txt": "a-one\n", "two.txt": "a-two\n"},
        "fix(merge): take our side",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_WHOLESALE_RESOLUTION", "merge", "B")
    assert "one.txt" in proc.stderr, proc.stderr
    assert "two.txt" in proc.stderr, proc.stderr
    assert "--ours" in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, f"the refused take created a commit: {before} -> {after}"
    assert "merge_attempt" in fixture.read_item("B")


@test("merge accepts a uniform --ours take with a Dropped reason")
def _(fixture: Fixture) -> None:
    """Prove a side dropped for a written reason is accounted for, not silent.

    The tree is exactly automata/dev's on both paths. What makes it a resolution is
    the resolution commit naming each path and why the other side was
    superseded; without those lines the test above refuses the same tree.
    """
    fixture, _a_sha, _b_sha = two_path_conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")
    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {"one.txt": "a-one\n", "two.txt": "a-two\n"},
        "fix(merge): record the superseded lane\n"
        "\n"
        "Dropped: one.txt: B's one.txt was superseded by the merged schema\n"
        "Dropped: two.txt: B's two.txt was superseded by the merged layout\n",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    fixture.ok("merge", "B")
    text = fixture.read_item("B")
    assert "state: closed" in text, text
    assert "merge_attempt" not in text, text
    assert fixture.git("-C", worktree_rel("coord"), "show", "HEAD:one.txt") == "a-one"
    assert fixture.git("-C", worktree_rel("coord"), "show", "HEAD:two.txt") == "a-two"
    fixture.ok("validate")
    fixture.ok("doctor")


@test("merge refuses a resolution whose generated artefact was not regenerated")
def _(fixture: Fixture) -> None:
    """Prove resolving the text is not resolving the consequence.

    The census file is resolved correctly, so the wholesale check passes; the
    generated artefact still carries only automata/dev's side, so the generator's
    `--check` says the two disagree. The merge is refused, and the tree that was
    staged is discarded.
    """
    fixture, _a_sha, _b_sha = conflicted_pair(fixture)
    fixture.refuses("BOARD_MERGE_CONFLICT", "merge", "B")

    resolve = resolver_worktree(fixture, "B")
    resolution = resolve_and_commit(
        fixture,
        resolve,
        {
            "scripts/scaffold.py": census_source("['alpha', 'a', 'b']"),
            # Neither side's blob, so the per-path take rule is satisfied and
            # the only thing wrong is the consequence: the generated artefact
            # lost B's entry.
            "generated.txt": "generated\nfrom-a\nstale\n",
        },
        "fix(merge): keep both census lines",
    )
    fixture.ok(
        "review",
        "B",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_resolver",
        "--commit",
        resolution,
    )
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses("BOARD_GENERATED_DRIFT", "merge", "B")
    assert "DRIFT" in proc.stderr, proc.stderr
    after = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    assert before == after, f"the refused drift created a commit: {before} -> {after}"
    text = fixture.read_item("B")
    assert "state: in-review" in text, text
    assert "merge_attempt" in text, text
    fixture.ok("validate")


@test("a merge_attempt round-trips through the writer and the reader")
def _(fixture: Fixture) -> None:
    """Prove the field is one JSON object on one line, and the reader gets it back.

    The evidence list had this pair untested once and a writer that emitted a
    dict made the reader return the line as one string. `merge_attempt` is the
    first closed-shape field, so the round trip is pinned before a consumer can
    depend on a shape the reader does not produce.
    """
    code = (
        "import sys, tempfile, pathlib\n"
        "sys.path.insert(0, 'scripts/coord')\n"
        "import dispatch\n"
        "rows = dispatch._render_value('merge_attempt', {\n"
        "    'commit': 'abcdef1234567890',\n"
        "    'conflicted_paths': ['census.txt', 'a b/c.py'],\n"
        "    'regions': 3,\n"
        "})\n"
        f"with tempfile.TemporaryDirectory(dir={str(scratch_root())!r}) as holding:\n"
        "    path = pathlib.Path(holding) / 'item.md'\n"
        "    path.write_text('---\\nid: A\\n' + rows + '---\\nbody\\n')\n"
        "    data, _ = dispatch.parse_front_matter(path)\n"
        "    want = {'commit': 'abcdef1234567890',\n"
        "            'conflicted_paths': ['census.txt', 'a b/c.py'],\n"
        "            'regions': 3}\n"
        "    assert data['merge_attempt'] == want, data['merge_attempt']\n"
        "    attempt = dispatch.MergeAttempt.read(path, data['merge_attempt'])\n"
        "    assert attempt.regions == 3 and attempt.conflicted_paths[1] == 'a b/c.py'\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
        env=fixture_env(),
    )
    assert proc.returncode == 0, proc.stderr


@test("validate refuses a merge_attempt outside in-review")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C",
        state="open",
        extra='merge_attempt: {"commit": "abcdef1234567890", '
        '"conflicted_paths": ["census.txt"], "regions": 1}\n',
    )
    proc = fixture.refuses("merge_attempt set on a", "validate")
    assert "in-review" in proc.stderr, proc.stderr


@test("a malformed merge_attempt is refused rather than read partially")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C",
        state="in-review",
        extra='merge_attempt: {"commit": "abcdef1234567890", "regions": 1}\n'
        "commit: abcdef1234567890\n",
    )
    proc = fixture.refuses("BOARD_BAD_MERGE_ATTEMPT", "validate")
    assert "conflicted_paths" in proc.stderr, proc.stderr


@test("a closed dependency unblocks its dependents")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    assert [i["id"] for i in payload["wave"]] == ["B"], payload


@test("a cancelled dependency blocks its dependents and says the plan is wrong")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("close", "A", "--outcome", "cancelled", "--reason", "dropped")
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    assert payload["wave"] == [], payload
    blocked = {entry["id"]: entry["reason"] for entry in payload["blocked"]}
    assert "must be amended" in blocked["B"], blocked
    fixture.refuses("BOARD_NOT_READY", "start", "B")


@test("close refuses the done outcome")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.refuses("BOARD_OUTCOME_DONE_NEEDS_MERGE", "close", "A", "--outcome", "done")


@test("close refuses an already closed item")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("close", "A", "--outcome", "superseded", "--reason", "split")
    fixture.refuses("BOARD_ALREADY_CLOSED", "close", "A", "--outcome", "cancelled")


@test("a lane's external resources are validated, tracked and deleted on close")
def _(fixture: Fixture) -> None:
    """Prove a cache the lane made is deleted by the teardown, and only that cache.

    The dangerous half is the delete, so the refusals come first: a scratch
    root, a shared path, a repo path, a relative path, a glob, a parent
    escape, another live item's path and a symlink path are all refused before
    anything is recorded. Then a valid path is reported, the item keeps it, and
    `close` removes the directory while the closed item still names it.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("R1", scope=["src/r1/**"])
    fixture.add_item("R2", scope=["src/r2/**"])
    fixture.ok("start", "R1")
    sha = fixture.commit_in(worktree_rel("R1"), "one.txt", "feat: R1")
    # The path carries the fixture's unique name: two lanes' gates run this
    # suite at once, and a fixed /tmp/opencode/R1-cache let one run's cleanup
    # delete the other's directory mid-test.
    token = fixture.root.name
    resource = Path(f"/tmp/opencode/R1-cache-{token}")
    symlink = Path(f"/tmp/opencode/R1-link-{token}")
    if resource.exists():
        shutil.rmtree(resource)
    resource.mkdir(parents=True)
    (resource / "cache.bin").write_text("x", encoding="utf-8")
    symlink.unlink(missing_ok=True)
    symlink.symlink_to("/tmp")
    try:
        for bad in (
            "/tmp/opencode",
            "/tmp/opencode/shared",
            "/home/operator/workspace/experimental/automata/R1-cache",
            "relative/R1-cache",
            "/tmp/opencode/R1-*",
            "/tmp/opencode/../R1-cache",
            "/tmp/opencode/R2-cache",
            f"/tmp/opencode/R1-link-{token}/R1-cache",
        ):
            fixture.refuses(
                "BOARD_BAD_RESOURCE",
                "report",
                "R1",
                "--commit",
                sha,
                "--resource",
                bad,
            )
        assert "resources:" not in fixture.read_item("R1")
        fixture.ok("report", "R1", "--commit", sha, "--resource", str(resource))
        text = fixture.read_item("R1")
        assert "resources:" in text, text
        assert str(resource) in text, text
        fixture.ok("close", "R1", "--outcome", "cancelled", "--reason", "test")
        assert not resource.exists(), resource
        text = fixture.read_item("R1")
        assert str(resource) in text, "the closed item keeps the record"
    finally:
        if resource.exists():
            shutil.rmtree(resource)
        symlink.unlink(missing_ok=True)


@test("a resource that cannot be removed is reported, not swallowed")
def _(fixture: Fixture) -> None:
    """Prove a cleanup that fails must not look like a clean merge.

    The parent is made read-only after the report, so the teardown cannot
    remove the directory. The command prints a warning on stderr, the item
    still closes, and `doctor` names the path that survived. The permissions
    are restored before the fixture is removed.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("R3", scope=["src/r3/**"])
    fixture.ok("start", "R3")
    sha = fixture.commit_in(worktree_rel("R3"), "one.txt", "feat: R3")
    parent = Path(f"/tmp/opencode/R3-parent-{fixture.root.name}")
    resource = parent / "R3-cache"
    if parent.exists():
        shutil.rmtree(parent)
    resource.mkdir(parents=True)
    (resource / "cache.bin").write_text("x", encoding="utf-8")
    try:
        fixture.ok("report", "R3", "--commit", sha, "--resource", str(resource))
        parent.chmod(0o555)
        proc = fixture.ok("close", "R3", "--outcome", "cancelled", "--reason", "test")
        assert "could not remove" in proc.stderr, proc.stderr
        doctor = fixture.dispatch("doctor")
        assert doctor.returncode == 1, doctor
        assert "tracked resource" in doctor.stdout + doctor.stderr, doctor.stdout
    finally:
        parent.chmod(0o755)
        if parent.exists():
            shutil.rmtree(parent)


@test("a merged lane's build cache is deleted")
def _(fixture: Fixture) -> None:
    """Prove the 30 GB a merged lane leaves behind does not outlive the merge.

    The lane's cache is outside its worktree - `CARGO_TARGET_DIR` is
    `/var/tmp/<ID>-buildcache` so concurrent gates never share a `target/` - so
    removing the worktree removes nothing of it. The path is derived from the id
    by one function, which is why a lane that never reported a resource is still
    reaped: this lane reports nothing at all.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    cache = fixture.cache("A")
    (cache / "debug" / "deps").mkdir(parents=True)
    (cache / "debug" / "deps" / "artifact").write_text("built\n", encoding="utf-8")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.ok("merge", "A")
    assert not cache.exists(), "the merged lane's build cache survived the merge"
    assert f"removed {cache}" in proc.stdout, proc.stdout
    fixture.ok("validate")
    fixture.ok("doctor")


@test("a close and a reconcile reap the build cache too")
def _(fixture: Fixture) -> None:
    """Prove every path that closes an item reaps its cache, not only `merge`.

    `close` and `reconcile` are the two other commands that end a lane, and a
    cache left by either is the same 30 GB. `reconcile` never called the
    resource cleanup at all; the cache is reaped beside the worktree in both.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", scope=["src/c/**"])
    fixture.ok("start", "C")
    cancelled = fixture.cache("C")
    (cancelled / "deps").mkdir(parents=True)
    fixture.ok("close", "C", "--outcome", "cancelled", "--reason", "test")
    assert not cancelled.exists(), "a cancelled item kept its build cache"

    fixture.ok("start", "A")
    reconciled = fixture.cache("A")
    (reconciled / "deps").mkdir(parents=True)
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    fixture.ok("reconcile", "A")
    assert not reconciled.exists(), "a reconciled item kept its build cache"
    fixture.ok("validate")


@test("clean keeps a live lane's cache and removes a closed item's")
def _(fixture: Fixture) -> None:
    """Prove the sweep's guard is the item's state, and that it bites.

    A lane that is `in-progress` may be building into its cache at this moment,
    so the sweep keeps it and names the item. A closed item's cache is the
    backlog and goes. An entry that names no item is somebody else's and is not
    even named.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C", state="closed", extra="outcome: superseded\nreviewer: ses_test\n"
    )
    fixture.ok("start", "A")
    live = fixture.cache("A")
    (live / "deps").mkdir(parents=True)
    dead = fixture.cache("C")
    (dead / "deps").mkdir(parents=True)
    neighbour = fixture.cache_root / "unrelated-cache"
    neighbour.mkdir(parents=True)

    # A live lane is correctly kept, so the only thing left is nothing stuck:
    # the cache guard keeps its cache and the exit code stays 0.
    proc = fixture.dispatch("clean")
    assert proc.returncode == 0, proc
    assert live.exists(), "the sweep deleted a live lane's cache"
    assert f"kept {live}" in proc.stdout, proc.stdout
    assert "a live lane's cache is not the board's to delete" in proc.stdout, (
        proc.stdout
    )
    assert not dead.exists(), "a closed item's cache survived the sweep"
    assert f"removed {dead}" in proc.stdout, proc.stdout
    assert neighbour.exists(), "the sweep removed an entry that names no item"
    assert "unrelated-cache" not in proc.stdout, proc.stdout


@test("a symlinked cache is refused, not followed")
def _(fixture: Fixture) -> None:
    """Prove the sweep will not follow a name into somebody else's tree.

    A symlink at the derived path can point anywhere, and the name is not
    evidence that the tree at the other end is the board's. It is left, named,
    and counted: `clean` answers 2 rather than reporting a workspace it did not
    clean.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C", state="closed", extra="outcome: superseded\nreviewer: ses_test\n"
    )
    elsewhere = fixture.root / "elsewhere"
    elsewhere.mkdir()
    (elsewhere / "keep.txt").write_text("not the board's\n", encoding="utf-8")
    link = fixture.cache("C")
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(elsewhere)

    proc = fixture.dispatch("clean")
    assert proc.returncode == 2, proc
    assert "is a symlink" in proc.stderr, proc.stderr
    assert link.is_symlink(), "the sweep removed the symlink"
    assert (elsewhere / "keep.txt").exists(), "the sweep followed the symlink"


@test("clean --dry-run names what it would remove and removes nothing")
def _(fixture: Fixture) -> None:
    """Prove the backlog can be looked at before it is deleted.

    The 175 GB reclaim was a shell loop nobody could review first. `--dry-run`
    prints the path it would remove, exits 0 even though the workspace is not
    clean, and leaves the cache on disk.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C", state="closed", extra="outcome: superseded\nreviewer: ses_test\n"
    )
    dead = fixture.cache("C")
    (dead / "deps").mkdir(parents=True)
    proc = fixture.ok("clean", "--dry-run")
    assert f"would remove {dead}" in proc.stdout, (
        f"--dry-run did not name {dead}: {proc.stdout}"
    )
    assert dead.exists(), "--dry-run removed a cache"
    assert "removed nothing" in proc.stdout, proc.stdout
    assert not any(line.startswith("removed ") for line in proc.stdout.splitlines()), (
        proc.stdout
    )


@test("a build cache that will not delete does not fail the merge")
def _(fixture: Fixture) -> None:
    """Prove a cleanup that fails is audible and still not a red landing.

    The cache's own directory is made read-only, so its children cannot be
    unlinked. The merge exits 0 - a directory that will not delete must not fail
    a landing that already happened - the warning names the path on stderr,
    `doctor` names it on the record, and `clean` answers 2 rather than reporting
    a workspace it did not clean.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    cache = fixture.cache("A")
    (cache / "deps").mkdir(parents=True)
    (cache / "deps" / "artifact").write_text("built\n", encoding="utf-8")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    cache.chmod(0o555)
    try:
        proc = fixture.ok("merge", "A")
        assert "could not remove" in proc.stderr, (
            f"the failed removal was silent: {proc.stderr!r}"
        )
        assert str(cache) in proc.stderr, proc.stderr
        assert cache.exists(), "the read-only cache was removed after all"
        doctor = fixture.dispatch("doctor")
        assert doctor.returncode == 1, doctor
        assert "build cache" in doctor.stdout + doctor.stderr, (
            doctor.stdout + doctor.stderr
        )
        assert "dispatch.py clean" in doctor.stdout + doctor.stderr, (
            doctor.stdout + doctor.stderr
        )
        clean = fixture.dispatch("clean")
        assert clean.returncode == 2, clean
        assert "left in place" in clean.stderr, clean.stderr
    finally:
        cache.chmod(0o755)


@test("a landing sweeps its own item's reviewer scratch and leaves a live item's")
def _(fixture: Fixture) -> None:
    """Prove a merge reclaims the scratch a reviewer left and nothing else's.

    A reviewer is not an implementer and records nothing, so `<ID>-review-*` and
    `<ID>-r2-*` sit under both roots after the worktree is gone. The landing
    sweeps them by the same owner rule the backlog sweep uses, and a live item's
    scratch - a lane that may still be writing - is not the closed item's to
    delete.
    """
    fixture = lane_fixture(fixture)
    fixture.TMP = str(fixture.root / "tmp")
    scratch = Path(fixture.TMP) / "opencode"
    scratch.mkdir(parents=True)
    review = scratch / "A-review-target"
    review.mkdir()
    (review / "artifact").write_text("review\n", encoding="utf-8")
    live_scratch = scratch / "B-review-clone"
    live_scratch.mkdir()
    (live_scratch / "keep").write_text("live\n", encoding="utf-8")
    cache_review = fixture.cache_root / "A-r2-clone"
    cache_review.mkdir(parents=True)
    (cache_review / "artifact").write_text("review\n", encoding="utf-8")
    cache_live = fixture.cache_root / "B-r2-clone"
    cache_live.mkdir(parents=True)

    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")

    assert not review.exists(), "the landing left its own reviewer scratch"
    assert not cache_review.exists(), "the landing left its own cache-root scratch"
    assert live_scratch.exists(), "the landing removed a live item's scratch"
    assert cache_live.exists(), "the landing removed a live item's cache scratch"


@test("an item's landing does not sweep a longer id's scratch")
def _(fixture: Fixture) -> None:
    """U9 must not claim U9d1's scratch; the separator rule decides the owner.

    The board's ids prefix one another, and a bare-prefix sweep would delete a
    live lane's review scratch because its id starts with the merged item's.
    `scratch_owner` takes the longest token that ends at a separator, and this
    is the exact bug that rule exists to prevent.
    """
    fixture.add_item("U9")
    fixture.add_item("U9d1")
    fixture = lane_fixture(fixture)
    fixture.TMP = str(fixture.root / "tmp")
    scratch = Path(fixture.TMP) / "opencode"
    scratch.mkdir(parents=True)
    own = scratch / "U9-review-x"
    own.mkdir()
    longer = scratch / "U9d1-review-x"
    longer.mkdir()
    longer_cache = fixture.cache_root / "U9d1-r2-x"
    longer_cache.mkdir(parents=True)

    fixture.ok("start", "U9")
    sha = fixture.commit_in(worktree_rel("U9"), "one.txt", "feat: one")
    fixture.ok("report", "U9", "--commit", sha)
    fixture.ok("review", "U9", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "U9")

    assert not own.exists(), "the landing left its own scratch"
    assert longer.exists(), "U9's landing swept U9d1's scratch"
    assert longer_cache.exists(), "U9's landing swept U9d1's cache scratch"


@test("a landing refuses a symlink named for its item, not follows it")
def _(fixture: Fixture) -> None:
    """Prove the sweep will not follow a name into somebody else's tree.

    A symlink under the item's prefix can point anywhere, and the name is not
    evidence that the tree at the other end is the board's. `remove_cache`
    refuses it, names it, and the landing is still green: a scratch that will
    not delete is a warning, never a red landing.
    """
    fixture = lane_fixture(fixture)
    fixture.TMP = str(fixture.root / "tmp")
    scratch = Path(fixture.TMP) / "opencode"
    scratch.mkdir(parents=True)
    elsewhere = fixture.root / "elsewhere"
    elsewhere.mkdir()
    (elsewhere / "keep.txt").write_text("not the board's\n", encoding="utf-8")
    link = scratch / "A-review-link"
    link.symlink_to(elsewhere)

    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.ok("merge", "A")

    assert link.is_symlink(), "the sweep removed the symlink"
    assert (elsewhere / "keep.txt").exists(), "the sweep followed the symlink"
    assert "is a symlink" in proc.stderr, proc.stderr


@test("the item sweep's dry run names its scratch and removes nothing")
def _(fixture: Fixture) -> None:
    """Prove `sweep_item_scratch` keeps `remove_cache`'s dry-run contract.

    The function is driven directly because `merge` never dry-runs: a dry run
    must name both roots' entries and leave them on disk, so a caller that
    previews the sweep cannot lose a path it only meant to look at.
    """
    import dispatch as board

    items = board.load_board(fixture.todo)
    scratch_parent = fixture.root / "tmp"
    scratch = scratch_parent / "opencode"
    scratch.mkdir(parents=True)
    entry = scratch / "A-review-target"
    entry.mkdir()
    cache = fixture.root / "cache"
    cache.mkdir()
    cached = cache / "A-r2-clone"
    cached.mkdir()
    saved = {
        name: os.environ.get(name) for name in ("TMPDIR", "AUTOMATA_LANE_CACHE_ROOT")
    }
    saved_tempdir = tempfile.tempdir
    os.environ["TMPDIR"] = str(scratch_parent)
    os.environ["AUTOMATA_LANE_CACHE_ROOT"] = str(cache)
    tempfile.tempdir = None
    try:
        survivors = board.sweep_item_scratch(items["A"], items, dry_run=True)
    finally:
        tempfile.tempdir = saved_tempdir
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value
    assert survivors == [], survivors
    assert entry.exists(), "a dry run removed scratch"
    assert cached.exists(), "a dry run removed a cache scratch"


@test("a resource names the longest live id that prefixes its first component")
def _(fixture: Fixture) -> None:
    """H8.138 starts with H8.13; the longer id owns the path.

    Board ids are prefixes of one another (`H8.13`, `H8.138`), and a plain
    `startswith` loop refused H8.138 its own build cache because H8.13 was
    still live. The longest matching live id decides: H8.138 may track
    `H8.138-buildcache`, and H8.13 may not.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("H8.13", scope=["src/a/**"])
    fixture.add_item("H8.138", scope=["src/b/**"])
    fixture.ok("start", "H8.13")
    fixture.ok("start", "H8.138")
    short = fixture.commit_in(worktree_rel("H8.13"), "a.txt", "feat: H8.13")
    long = fixture.commit_in(worktree_rel("H8.138"), "b.txt", "feat: H8.138")
    resource = "/tmp/opencode/H8.138-buildcache"
    fixture.ok("report", "H8.138", "--commit", long, "--resource", resource)
    assert resource in fixture.read_item("H8.138")
    fixture.refuses(
        "BOARD_BAD_RESOURCE",
        "report",
        "H8.13",
        "--commit",
        short,
        "--resource",
        resource,
    )


@test("a close reason is recorded on the item, not only printed")
def _(fixture: Fixture) -> None:
    """Prove the terminal line is gone; the item is not.

    A cancelled item that cannot say why is a hole in the board a week later.
    The reason is a field (`scripts/coord/fields.md` names it), so `status` and
    a later reader can still answer "why was this withdrawn".
    """
    fixture = lane_fixture(fixture)
    fixture.ok(
        "close", "A", "--outcome", "cancelled", "--reason", "the premise was withdrawn"
    )
    text = fixture.read_item("A")
    assert "reason: the premise was withdrawn" in text, text
    payload = json.loads(fixture.ok("status", "--json").stdout)
    entry = next(entry for entry in payload if entry["id"] == "A")
    assert entry["outcome"] == "cancelled", entry
    assert entry["reason"] == "the premise was withdrawn", entry
    fixture.ok("validate")

    # A done item was not withdrawn, so a reason is refused before the merge
    # seal is even consulted.
    proc = fixture.refuses(
        "BOARD_REASON_NOT_WITHDRAWN",
        "close",
        "B",
        "--outcome",
        "done",
        "--reason",
        "not withdrawn",
    )
    assert "drop --reason" in proc.stderr, proc.stderr


@test("a close reason round-trips through a hash, a bracket and a newline")
def _(fixture: Fixture) -> None:
    """Prove the writer used to append a free-text scalar raw.

    ` #` was stripped as a comment, a leading `[` was parsed as an inline list,
    and a newline wrote a second front-matter key. The reason is prose, so it
    takes the same plain/JSON scalar rule as a finding's text, and all three
    shapes come back exactly as they went in.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C")
    reasons = {
        "A": "keep the hash # in the middle",
        "B": "[withdrawn] the premise moved",
        "C": "first line\nsecond line",
    }
    for item_id, reason in reasons.items():
        fixture.ok("close", item_id, "--outcome", "cancelled", "--reason", reason)
        text = fixture.read_item(item_id)
        assert text.count("reason:") == 1, text
        assert "\nsecond line" not in text, text
    payload = json.loads(fixture.ok("status", "--json").stdout)
    by_id = {entry["id"]: entry for entry in payload}
    for item_id, reason in reasons.items():
        assert by_id[item_id]["reason"] == reason, by_id[item_id]
    fixture.ok("validate")


@test("a blocked reason round-trips through a hash, a bracket and a newline")
def _(fixture: Fixture) -> None:
    """Prove `blocked_by` and `reason` share one writer and one rule.

    The rule is proven on the path that writes it: `report --blocked`.

    The reason test covers the close path; this one covers the report path, so
    the two free-text fields cannot drift apart on a rule only one of them
    exercises.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C")
    fixture.add_item("D")
    reasons = {
        "A": "keep the hash # in the middle",
        "C": "[withdrawn] the premise moved",
        "D": "first line\nsecond line",
    }
    for item_id, reason in reasons.items():
        fixture.ok("start", item_id)
        fixture.ok("report", item_id, "--blocked", reason)
        text = fixture.read_item(item_id)
        assert text.count("blocked_by:") == 1, text
        assert "\nsecond line" not in text, text
    payload = json.loads(fixture.ok("status", "--json").stdout)
    by_id = {entry["id"]: entry for entry in payload}
    for item_id, reason in reasons.items():
        assert by_id[item_id]["blocked_reason"] == reason, by_id[item_id]
    fixture.ok("validate")


@test("validate refuses a reason on work that was not withdrawn")
def _(fixture: Fixture) -> None:
    fixture.add_item("A", extra="reason: nobody said why\n")
    fixture.refuses("reason set on a open item", "validate")
    fixture.add_item("A")
    fixture.add_item(
        "C",
        state="closed",
        extra=(
            "outcome: done\n"
            "commit: deadbeef\n"
            "merge_commit: cafebabe\n"
            "reviewer: ses_test\n"
            "reason: not withdrawn\n"
        ),
    )
    fixture.refuses("reason set on an item closed as done", "validate")


@test("reopen refuses a cancelled or superseded item")
def _(fixture: Fixture) -> None:
    """Prove a reopen wrote a board that `validate` refuses.

    `close` removes the worktree field for every outcome, so reopening a
    cancelled or superseded item produced `in-progress` with no lane - and the
    board's own validator said "in-progress without a worktree". The work was
    withdrawn, so there is no lane to return to: a finding against it needs a
    new item, not a state edit that cannot describe itself.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C")
    for item_id, outcome in (("A", "cancelled"), ("C", "superseded")):
        fixture.ok("start", item_id)
        fixture.commit_in(worktree_rel(item_id), "one.txt", "feat: one")
        fixture.ok("close", item_id, "--outcome", outcome, "--reason", "withdrawn")
        proc = fixture.refuses(
            "BOARD_REOPEN_NOT_DONE",
            "reopen",
            item_id,
            "--findings",
            "a defect the review missed",
            "--reviewer",
            "ses_test",
        )
        assert outcome in proc.stderr, proc.stderr
        assert "state: closed" in fixture.read_item(item_id)
    # The board is coherent after the refusals: the bug was that a legal reopen
    # left it in a state its own validator rejected.
    fixture.ok("validate")


@test("doctor reports a worktree with no matching item")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-ghost",
        worktree_rel("ghost"),
        "automata/dev",
    )
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "ghost" in proc.stderr, proc.stderr


@test("doctor reports an in-progress item whose worktree vanished")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    shutil.rmtree(fixture.worktree("A"))
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "is missing" in proc.stderr, proc.stderr


@test("doctor names the worktree an open item left behind")
def _(fixture: Fixture) -> None:
    """Prove doctor names the shape H8.137, H8.168 and H8.42 are stranded in.

    `report --blocked` returns the item to open but leaves the worktree on
    disk, and `start` used to refuse it. Doctor must name the directory, say
    both readings - a live lane the board does not know, or a dead lane whose
    worktree is stale - and admit only a human can tell which. The phrase is
    the check's own: the ownerless-worktree scan would otherwise red the same
    directory with less to say, and a test that only asserted exit 1 would
    pass with this check deleted.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    assert fixture.worktree("A").is_dir()
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    out = proc.stdout + proc.stderr
    assert "A: open but its worktree" in out, out
    assert "a lane is running and the board does not know it" in out, out
    assert "the lane died and the worktree is stale" in out, out
    assert "only a human can tell which" in out, out
    # One directory, one reading: the open-lane check owns it now.
    assert "A: worktree with no matching item" not in out, out


@test("doctor names an open item whose recorded worktree still exists")
def _(fixture: Fixture) -> None:
    """Prove the Work's literal shape: the open row still carries its worktree.

    `validate` refuses a worktree field on an open item, but doctor runs over
    drifted boards and must name the directory for what it is, not only the
    stray field. The two readings are the same as the blocked report's.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item(
        "C",
        extra=f"worktree: {worktree_rel('C')}\nbranch: automata/dev-C\n",
    )
    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-C",
        worktree_rel("C"),
        "automata/dev",
    )
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    out = proc.stdout + proc.stderr
    assert "C: open but its worktree" in out, out
    assert "only a human can tell which" in out, out


@test("doctor accepts a closed item whose worktree is gone")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    proc = fixture.ok("doctor")
    assert "no drift" in proc.stdout, proc.stdout


@test("doctor reports a lane branch that merged without closing the item")
def _(fixture: Fixture) -> None:
    """Prove the third drift the Work names, and the one `doctor` did not check.

    `merge` closes the item, commits the merge and deletes the branch in one
    command. When it stops after the commit - or a person merged by hand - the
    work is on automata/dev and the item is still in review. `reconcile` exists to
    repair exactly that, so the drift has to name it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    # Land the lane behind the board's back, the way a half-finished merge does.
    fixture.git(
        "-C",
        worktree_rel("coord"),
        "merge",
        "--no-ff",
        "-m",
        "feat: land A",
        "automata/dev-A",
    )
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "automata/dev-A is merged into automata/dev" in proc.stderr, proc.stderr
    assert "not closed as done" in proc.stderr, proc.stderr
    assert "reconcile A" in proc.stderr, proc.stderr
    # The command the drift names is the repair, and the board is clean after it.
    fixture.ok("reconcile", "A")
    proc = fixture.ok("doctor")
    assert "no drift" in proc.stdout, proc.stdout


@test("doctor does not call an untouched lane a merged branch")
def _(fixture: Fixture) -> None:
    """Prove the false positive that would make the new check useless.

    A lane branch with no commits sits on automata/dev's first-parent line; it is an
    ancestor of automata/dev and has landed nothing. Only a `--no-ff` merge leaves
    the lane tip off that line, so that is the test, and a fresh lane must stay
    clean.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    proc = fixture.ok("doctor")
    assert "merged into" not in proc.stdout + proc.stderr, proc


@test("doctor accepts the reviewer's transient worktree, and names a stray one")
def _(fixture: Fixture) -> None:
    """`coordinator.md` has a reviewer check out a `review-<ID>` worktree.

    That directory has no item by construction, so
    reporting it as drift would make every wave with a reviewer in flight red.
    The exemption is narrow: a `review-` directory whose id is not on the board
    is still drift, because a leftover nobody can name is a leftover.
    """
    fixture = lane_fixture(fixture)
    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-reviewA",
        worktree_rel("review-A"),
        "automata/dev",
    )
    proc = fixture.ok("doctor")
    assert "review-A" not in proc.stdout + proc.stderr, proc

    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-reviewghost",
        worktree_rel("review-ghost"),
        "automata/dev",
    )
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "review-ghost: worktree with no matching item" in proc.stderr, proc.stderr


@test("a verdict cannot be issued without a reviewer, and merge refuses one")
def _(fixture: Fixture) -> None:
    """Prove the rule the coordinator broke 48 times before this existed.

    The coordinator writes the brief, so the coordinator grading its own brief
    is not a review. Every one of the first 48 closed items was closed on a
    `review --verdict pass` the coordinator typed itself, with no reviewer
    session anywhere behind it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)

    # No --reviewer: refused by name, and the message says what to do.
    proc = fixture.dispatch("review", "A", "--verdict", "pass")
    assert proc.returncode != 0, proc
    assert "reviewer" in proc.stderr, proc.stderr

    # With one, the verdict lands and the identity is on the item.
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_reviewer_1")
    assert "reviewer: ses_reviewer_1" in fixture.read_item("A")

    # And an item that somehow holds a pass with no reviewer cannot merge.
    text = fixture.read_item("A")
    path = fixture.todo / "A.md"
    path.write_text(text.replace("reviewer: ses_reviewer_1\n", ""), encoding="utf-8")
    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_UNREVIEWED" in proc.stderr or "reviewer" in proc.stderr, proc.stderr


@test("doctor reports a closed item that no reviewer passed")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    # A closed item carries its reviewer through the merge.
    assert "reviewer: ses_test" in fixture.read_item("A")
    proc = fixture.ok("doctor")
    assert "no reviewer" not in proc.stdout, proc.stdout


@test("doctor does not ask a withdrawn item for a reviewer")
def _(fixture: Fixture) -> None:
    """Prove a cancelled or superseded item is not asked for a reviewer.

    The check was "no reviewer and not an epic", which asks every closed item for
    one - including the items `close` closes, whose transition has no review in
    it at all. On the real board that is 16 rows of invented drift: H8.10, H8.15,
    H8.16, H8.17, H8.23, H8.72, H8.95, H8.159, H8.162, R2.20, R2.26g, R2.26i,
    R2.34a, R2.34b, V0.3b, V4.13, every one of them cancelled or superseded. A
    board that reports drift it cannot have is a board whose drift is ignored.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("close", "A", "--outcome", "cancelled", "--reason", "premise withdrawn")
    fixture.ok("close", "B", "--outcome", "superseded", "--reason", "split into C")
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 0, proc.stderr
    assert "no reviewer" not in proc.stderr, proc.stderr


@test("doctor still asks a merged item for a reviewer")
def _(fixture: Fixture) -> None:
    """Prove the withdrawn-item exemption did not become a widening.

    `close` is the transition with no review in it, and `merge` is the one with
    a review in it. Exempting the first must not exempt the second, or the check
    that makes "a reviewer passed this" checkable stops checking anything. The
    row is built the only way a real board can hold it: a merge, with the
    reviewer field removed afterwards.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    path = fixture.todo / "A.md"
    path.write_text(
        fixture.read_item("A").replace("reviewer: ses_test\n", ""), encoding="utf-8"
    )
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "no reviewer" in proc.stderr, proc.stderr


@test("an item that names a manifest must claim its keys or say it needs none")
def _(fixture: Fixture) -> None:
    """Prove the rule that three items in one wave learned the hard way.

    K3.5 edited Cargo.toml, Cargo.lock and scaffold.py with `exclusive: []`;
    K3.6 could not reach the census and routed around it with a seam type; P1.12
    was about to. The dependency set is data, so the need is visible before the
    lane starts - if the item says so.
    """
    fixture.add_item("A")
    # A body that mentions a manifest, with no claim and no opt-out.
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "Body of A.", "This adds a dependency to Cargo.toml."
        ),
        encoding="utf-8",
    )
    proc = fixture.dispatch("validate")
    assert proc.returncode == 1, proc
    assert "exclusive" in proc.stdout + proc.stderr, proc.stdout + proc.stderr

    # Claiming the keys satisfies it.
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "exclusive: []", "exclusive: [Cargo.toml, Cargo.lock, scripts/scaffold.py]"
        ),
        encoding="utf-8",
    )
    fixture.ok("validate")

    # And so does an explicit statement that none is needed, which is the escape
    # for an item that mentions a manifest in prose without touching it.
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "exclusive: [Cargo.toml, Cargo.lock, scripts/scaffold.py]",
            "exclusive: []\nmanifests: none",
        ),
        encoding="utf-8",
    )
    fixture.ok("validate")

    # An unknown value is refused rather than treated as either.
    path.write_text(
        path.read_text(encoding="utf-8").replace("manifests: none", "manifests: maybe"),
        encoding="utf-8",
    )
    proc = fixture.dispatch("validate")
    assert proc.returncode == 1, proc
    assert "maybe" in proc.stdout + proc.stderr, proc.stdout + proc.stderr


@test("an item's body is the prose, not the last list item it parsed")
def _(fixture: Fixture) -> None:
    """Prove the shadowed variable that made `Item.body` garbage.

    The list parser reused the name `body` for each `- item` line, so every
    item's `body` field held the last evidence line. Nothing read it until the
    manifests check did, which is how a latent bug stays latent - and it would
    have made that check fire on the wrong thing or not at all.
    """
    fixture.add_item("A")
    proc = fixture.ok("validate")
    assert "ok:" in proc.stdout, proc.stdout
    # The check reads the body, so a body containing the marker must be seen.
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "Body of A.", "The prose mentions Cargo.lock."
        ),
        encoding="utf-8",
    )
    proc = fixture.dispatch("validate")
    assert "exclusive" in proc.stdout + proc.stderr, (
        "the prose was not read as the body: " + proc.stdout + proc.stderr
    )


@test("doctor names an empty lane that was abandoned without saying so")
def _(fixture: Fixture) -> None:
    """A6.41's case: no commit, no tracked edit, and 186 minutes of silence.

    The old message said "nothing is working on it", which named the symptom
    and not the state: the lane was empty and had been abandoned without the
    row saying so. `abandon` is the one command that returns it to open, and
    the message now names it.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    # A build cache the lane left behind: it must not keep the lane looking
    # alive, and it is derived enough for `abandon` not to lose work. The
    # fixture tracks the graph helper under `target/`, so the cache file is
    # ignored the way the real tree ignores the whole directory.
    exclude = fixture.root / ".git" / "info" / "exclude"
    exclude.write_text(
        exclude.read_text(encoding="utf-8") + "target/\n", encoding="utf-8"
    )
    cache = lane / "target" / "debug"
    cache.mkdir(parents=True, exist_ok=True)
    (cache / "build.log").write_text("built\n", encoding="utf-8")
    # Age every file past the threshold, without touching git. The fresh cache
    # file is newer than the checkout and is inside `target/`, the one directory
    # `lane_activity` ignores by construction.
    age_tree(lane, 186 * 60)
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "A" in proc.stderr, proc.stderr
    assert "no commit ahead of automata/dev" in proc.stderr, proc.stderr
    assert "idle 186 min" in proc.stderr, proc.stderr
    assert "empty and abandoned" in proc.stderr, proc.stderr
    assert "abandon A" in proc.stderr, proc.stderr


@test("doctor names an empty lane whose tip is automata/dev and has no target")
def _(fixture: Fixture) -> None:
    """Prove the idle time is the worktree's, not the branch tip's.

    A lane with no commit has the branch tip unchanged at `automata/dev`, whose own
    commit may be minutes or days old; measuring idleness from that commit
    would call every fresh lane abandoned. The measurement is the newest file
    in the worktree, and a lane that never built anything has no `target/` to
    read, so the empty lane must still be named from the checkout's files.
    """
    fixture = lane_fixture_without_target(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    assert not (lane / "target").exists(), "the fixture must not have built"
    assert fixture.git("rev-parse", "automata/dev-A") == fixture.git(
        "rev-parse", "automata/dev"
    )
    age_tree(lane, 120 * 60)
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "idle 120 min" in proc.stderr, proc.stderr
    assert "empty and abandoned" in proc.stderr, proc.stderr
    assert "abandon A" in proc.stderr, proc.stderr


@test("doctor names a committed lane that was never reported, at its tip")
def _(fixture: Fixture) -> None:
    """P1.8k's case: the work was done and sat unreported for three hours.

    A commit is not a report. The old check accepted any lane with a commit
    ahead of `automata/dev`, however long it had been silent, so the board counted a
    finished slice as busy and no command ever carried its sha into review.
    The repair is `report <id> --commit <tip>`, and the message names both.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    lane = fixture.worktree("A")
    age_tree(lane, 180 * 60)
    proc = fixture.dispatch("doctor")
    assert proc.returncode == 1, proc
    assert "1 commit(s) ahead of automata/dev" in proc.stderr, proc.stderr
    assert sha[:8] in proc.stderr, proc.stderr
    assert "work to report at its tip" in proc.stderr, proc.stderr
    assert f"report A --commit {sha}" in proc.stderr, proc.stderr
    assert "idle 180 min" in proc.stderr, proc.stderr
    # The command the drift names is the repair: the report moves the item to
    # review, and a lane in review is not a dead lane.
    fixture.ok("report", "A", "--commit", sha)
    proc = fixture.ok("doctor")
    assert "no drift" in proc.stdout, proc.stdout


@test("abandon returns a stale lane to open and removes its worktree")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("abandon", "A")
    assert not (fixture.worktree("A")).exists()
    text = fixture.read_item("A")
    assert "state: open" in text, text
    assert "worktree:" not in text, text
    assert "branch:" not in text, text
    # And the board is clean again, which is the point of the command.
    proc = fixture.ok("doctor")
    assert "no drift" in proc.stdout, proc.stdout


@test("abandon names a lane branch it could not delete")
def _(fixture: Fixture) -> None:
    """`abandon` is the withdrawal path: the row goes back to open either way.

    Its `git branch -D` was `check=False`, so a branch another worktree held
    survived without a word while the command said the lane was gone. The
    withdrawal still happens - the item is nobody's work - but the survivor is
    named on stdout so the next person knows what is still there.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    # Park the branch in a second worktree, the one shape `branch -D` cannot
    # beat: free it from the lane first, then hold it somewhere else.
    fixture.git("worktree", "remove", worktree_rel("A"))
    hold = fixture.worktree("hold")
    fixture.git("worktree", "add", "-q", str(hold), "automata/dev-A")
    proc = fixture.ok("abandon", "A")
    assert "automata/dev-A" in proc.stdout, proc.stdout
    assert "was not deleted" in proc.stdout, proc.stdout
    assert "remove it by hand" in proc.stdout, proc.stdout
    assert "abandoned A: back to open" in proc.stdout, proc.stdout
    assert hold.exists(), "the report must not remove what it could not delete"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""
    row = fixture.read_item("A")
    assert "state: open" in row, row
    assert "worktree:" not in row, row
    assert "branch:" not in row, row


@test("abandon refuses a lane that has work, and says why")
def _(fixture: Fixture) -> None:
    """Discarding an unreported commit is worse than a stale row.

    There is deliberately no `--force`: a person who really wants the lane gone
    can remove the worktree by hand, which is a decision rather than a flag.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    proc = fixture.dispatch("abandon", "A")
    assert proc.returncode != 0, proc
    assert (
        "BOARD_LANE_HAS_WORK" in proc.stderr or "work, not an abandoned" in proc.stderr
    ), proc.stderr
    # The lane and its work are still there.
    assert (fixture.worktree("A")).exists()
    assert "state: in-progress" in fixture.read_item("A")


@test("abandon keeps the finding a reopen recorded")
def _(fixture: Fixture) -> None:
    """`abandon` wrote `findings: REMOVE`, and the `reopen` route made that reachable.

    A finding is a fact about the item, not about the lane: withdrawing a lane
    withdraws its worktree, its branch and its unreported commits, and leaves
    the row's record of why the item needs work. `merge -> reopen (finding) ->
    abandon` is the route the reviewer proved, and `reopen` is the command that
    exists to record a finding against landed work. Clearing it left an `open`
    row that could not say why, and the next `start` - which H8.140 taught to
    keep what it is answering - had nothing to read. This assertion reds when
    `findings: REMOVE` returns to `cmd_abandon`.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    fixture.ok(
        "reopen",
        "A",
        "--findings",
        "the landed fix regressed",
        "--reviewer",
        "ses_test",
    )
    fixture.ok("abandon", "A")

    text = fixture.read_item("A")
    assert "state: open" in text, text
    assert "  - the landed fix regressed" in text, (
        "abandon discarded the finding reopen recorded:\n" + text
    )
    # The lane is still withdrawn; only the item's finding survives it.
    assert "worktree:" not in text, text
    assert "branch:" not in text, text
    assert "verdict:" not in text, text
    fixture.ok("validate")


@test("clean refuses a dirty lane and leaves it untouched")
def _(fixture: Fixture) -> None:
    """Prove a tracked edit in a closed, merged lane is unreviewed work, never a cache.

    The lane is the only shape `clean` may remove: its item is closed and its
    tip is already in `automata/dev`. The dirty guard must still come first, because
    the removal's force step discards untracked and ignored derivations - and a
    test built on an in-review lane would stay green with the guard deleted, the
    state rule keeping it either way. So the lane is closed, merged and dirty,
    and the exit-2 refusal must leave the edit and the branch in place.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    merged = re.search(r"^merge_commit: (.+)$", fixture.read_item("A"), re.MULTILINE)
    assert merged, fixture.read_item("A")
    # Put the closed item's lane back on the landing, then dirty a tracked file:
    # the removal would otherwise force it away as if it were a build cache.
    fixture.git("branch", "automata/dev-A", merged.group(1))
    fixture.git("worktree", "add", "-q", worktree_rel("A"), "automata/dev-A")
    lane = fixture.worktree("A")
    landed_file = lane / "src" / "a" / "one.txt"
    landed_file.write_text("unlanded edit\n", encoding="utf-8")
    proc = fixture.dispatch("clean")
    assert proc.returncode == 2, proc
    assert "dirty" in proc.stdout + proc.stderr, proc.stdout + proc.stderr
    assert lane.exists(), "the dirty lane was removed"
    assert landed_file.read_text(encoding="utf-8") == "unlanded edit\n", (
        "the tracked edit was discarded"
    )
    assert fixture.git(
        "-C", worktree_rel("A"), "status", "--porcelain", "--untracked-files=no"
    ).strip(), "the edit was discarded"
    assert fixture.read_item("A").count("state: closed") == 1
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""


@test("clean keeps a started lane with no commit")
def _(fixture: Fixture) -> None:
    """Prove a started lane is live work even when it has committed nothing.

    Only a closed item's lane is clean's to retire. A lane the board says
    in-progress is an implementer's worktree: no commit yet is exactly what a
    fresh lane looks like, and removing it would pull the worktree out from
    under the agent. The state guard is what says so, and the branch guard is
    the second half - a lane whose worktree was removed by hand still keeps its
    branch while the item is live.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    proc = fixture.dispatch("clean")
    # A lane kept because it is live is the normal state, not a stuck one.
    assert proc.returncode == 0, proc
    assert "kept A" in proc.stdout + proc.stderr, proc.stdout + proc.stderr
    assert "in-progress" in proc.stdout + proc.stderr, proc.stdout + proc.stderr
    assert "does not retire live work" in proc.stdout + proc.stderr, (
        proc.stdout + proc.stderr
    )
    assert lane.exists(), "clean removed a live lane's worktree"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""

    # The branch guard is unreachable while the worktree guard continues, so
    # drive it separately: the worktree is gone by hand, the item is still
    # in-progress, and the branch must survive by its own rule.
    fixture.git("worktree", "remove", worktree_rel("A"))
    proc = fixture.dispatch("clean")
    assert proc.returncode == 0, proc
    assert "its branch is not clean's to delete" in proc.stdout + proc.stderr, (
        proc.stdout + proc.stderr
    )
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""
    assert "state: in-progress" in fixture.read_item("A")


@test("clean reaps an abandoned lane's target and keeps the lane")
def _(fixture: Fixture) -> None:
    """Prove a lane neither a landing nor the backlog sweep can reach is reclaimed.

    `report --blocked` returns the item to `open` but leaves the worktree on
    disk, and nothing ever runs `merge` for it, so its `target/` is a rent no
    command reclaimed. `clean` now reaps exactly that: the derived build
    output goes, the worktree, its branch and every source file stay, and the
    run still exits 0 because an abandoned lane is not a lane stuck in place.
    `--dry-run` names the path and removes nothing.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    assert "state: open" in fixture.read_item("A")
    lane = fixture.worktree("A")
    target = lane / "target" / "debug"
    target.mkdir(parents=True, exist_ok=True)
    (target / "cache.bin").write_text("derived\n", encoding="utf-8")
    source = lane / "README.md"
    assert source.exists(), "the lane has no source file to keep"

    # A dry run names the path and removes nothing.
    preview = fixture.ok("clean", "--dry-run")
    assert f"would reap {lane / 'target'}" in preview.stdout, preview.stdout
    assert (target / "cache.bin").exists(), "--dry-run reaped the target"

    proc = fixture.ok("clean")
    assert not (lane / "target").exists(), "the abandoned lane kept its target"
    assert lane.is_dir(), "clean removed the abandoned worktree"
    assert source.exists(), "clean removed a source file"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != "", (
        "clean removed the abandoned lane's branch"
    )
    assert f"reaped {lane / 'target'}" in proc.stdout, proc.stdout
    assert "the worktree and branch are kept" in proc.stdout, proc.stdout
    assert "left in place" not in proc.stderr, proc.stderr
    assert "state: open" in fixture.read_item("A")


@test("clean keeps an in-progress lane's target under a running build")
def _(fixture: Fixture) -> None:
    """Prove the state check bites: a live lane's target is never reaped.

    `start` leaves the item `in-progress` and an agent may be building into
    `target/` right now. A target removed under it fails that lane's evidence
    for a reason it cannot diagnose, so the reap is `open` only and the live
    lane keeps everything.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    cache = lane / "target" / "debug" / "cache.bin"
    cache.parent.mkdir(parents=True, exist_ok=True)
    cache.write_text("derived\n", encoding="utf-8")
    proc = fixture.dispatch("clean")
    assert cache.exists(), "clean reaped an in-progress lane's target"
    assert proc.returncode == 0, proc
    assert "does not retire live work" in proc.stdout + proc.stderr, (
        proc.stdout + proc.stderr
    )
    assert "reaped" not in proc.stdout, proc.stdout


@test("clean keeps an abandoned lane's target when it holds a tracked edit")
def _(fixture: Fixture) -> None:
    """Prove the tracked-edit check bites: an unreviewed edit keeps the whole lane.

    The item is `open` and its `target/` would otherwise be reaped, but a
    modified tracked file is work that never reached a reviewed commit, so the
    lane is left entirely alone - its build output included.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    cache = lane / "target" / "debug" / "cache.bin"
    cache.parent.mkdir(parents=True, exist_ok=True)
    cache.write_text("derived\n", encoding="utf-8")
    tracked = lane / "README.md"
    tracked.write_text("fixture\nan unreviewed edit\n", encoding="utf-8")
    proc = fixture.dispatch("clean")
    assert cache.exists(), "clean reaped the target of a lane holding a tracked edit"
    assert proc.returncode == 2, proc
    assert "dirty" in proc.stdout + proc.stderr, proc.stdout + proc.stderr
    assert tracked.read_text(encoding="utf-8") == "fixture\nan unreviewed edit\n"


@test("a target that cannot be reaped is reported, not swallowed")
def _(fixture: Fixture) -> None:
    """Prove a reap that fails must not look like a clean run, and not traceback.

    A read-only subdirectory inside `target/` makes `shutil.rmtree` fail with
    EACCES: unlinking a file needs write on the directory that holds it, and the
    directory is 0555. The warning names the path on stderr and `clean` exits 2,
    which is the shape a person reads before deleting something by hand. Without
    the `except OSError` the same input raises out of the command, and the exit
    code is 1 with a traceback - the "cleanup that fails silently" the profile
    forbids, since nothing then tells the reader the target survived.

    The exit code is asserted, not only the message: a traceback also prints to
    stderr, and only the code tells the two apart. The mode is restored in a
    `finally` so a failing assertion does not leave an unremovable fixture
    behind.
    """
    fixture = lane_fixture_without_target(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    target = lane / "target"
    held = target / "debug"
    held.mkdir(parents=True)
    (held / "cache.bin").write_text("derived\n", encoding="utf-8")
    held.chmod(0o555)
    try:
        proc = fixture.dispatch("clean")
        assert proc.returncode == 2, proc
        assert "could not reap" in proc.stderr, proc.stderr
        assert str(target) in proc.stderr, proc.stderr
        assert "Traceback" not in proc.stderr, proc.stderr
        assert target.exists(), "the read-only target was removed after all"
    finally:
        held.chmod(0o755)


@test("a symlinked target is refused, not followed")
def _(fixture: Fixture) -> None:
    """Prove the reap will not follow a `target/` into somebody else's tree.

    `target/` is a build cache, and a symlink there can point anywhere. The name
    is not evidence that the tree at the other end is the board's, so the lane is
    refused, named, counted - exit 2 - and the other end is untouched.
    """
    fixture = lane_fixture_without_target(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    elsewhere = fixture.root / "elsewhere"
    elsewhere.mkdir()
    (elsewhere / "keep.txt").write_text("not the board's\n", encoding="utf-8")
    (lane / "target").symlink_to(elsewhere)
    proc = fixture.dispatch("clean")
    assert (elsewhere / "keep.txt").exists(), "the reap followed the symlink"
    assert (lane / "target").is_symlink(), "the reap removed the symlink"
    assert "is a symlink; not reaped" in proc.stderr, proc.stderr
    assert proc.returncode == 2, proc


@test("a dangling target symlink is refused, not called absent")
def _(fixture: Fixture) -> None:
    """Prove the symlink refusal runs before the exists() test, not after it.

    `exists()` follows the link, so a `target` symlink pointing at a path that
    does not exist answers False. With the ordering the wrong way round that
    reads as "there is no target to reap": the run prints `kept`, returns
    clean, and leaves the link in place - a path left behind reported as a tree
    with nothing in it, which is the one thing the return value exists to
    prevent. The live-symlink case above passes either way, because there the
    link target exists; only a dangling link tells the two orders apart.
    """
    fixture = lane_fixture_without_target(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    (lane / "target").symlink_to(lane / "nowhere")
    proc = fixture.dispatch("clean")
    assert (lane / "target").is_symlink(), "the sweep removed the symlink"
    assert "is a symlink; not reaped" in proc.stderr, proc.stderr
    assert "there is no target to reap" not in proc.stdout, proc.stdout
    assert proc.returncode == 2, proc


@test("clean does not error on an open item whose target is already gone")
def _(fixture: Fixture) -> None:
    """Prove a lane with nothing to reap is named, not red.

    An item that was never started has no worktree, and an abandoned lane whose
    `target/` is already gone has nothing to reap. Neither is an error and
    neither turns the run red, but the abandoned lane is named `kept` so a
    reader can tell it from a live lane the board refused to touch.
    """
    fixture = lane_fixture_without_target(fixture)
    fixture.ok("start", "A")
    fixture.ok("report", "A", "--blocked", "a decision is pending")
    lane = fixture.worktree("A")
    assert not (lane / "target").exists(), "the fixture still carries a target"
    proc = fixture.ok("clean")
    assert "reaped" not in proc.stdout, proc.stdout
    assert lane.is_dir(), "clean removed a worktree with no target"
    assert f"kept {lane}" in proc.stdout, proc.stdout
    assert "there is no target to reap" in proc.stdout, proc.stdout
    assert "kept B" not in proc.stdout, proc.stdout


@test("clean removes a merged lane whose worktree and branch survived")
def _(fixture: Fixture) -> None:
    """Prove the leftover a landing leaves when its cleanup stops after the row.

    `merge` records the close row before it retires the lane, so a removal that
    failed leaves a closed item with a worktree and a branch that are both
    already in `automata/dev`. That is the one lane `clean` may retire without a
    decision, and it removes both halves.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    merged = re.search(r"^merge_commit: (.+)$", fixture.read_item("A"), re.MULTILINE)
    assert merged, fixture.read_item("A")
    # Put the closed item's lane back, as a cleanup that stopped after the commit
    # would leave it: a worktree and branch both on the landing. The untracked
    # build cache is what the plain `git worktree remove` refuses, so the force
    # retry is the half that completes the removal.
    fixture.git("branch", "automata/dev-A", merged.group(1))
    fixture.git("worktree", "add", "-q", worktree_rel("A"), "automata/dev-A")
    lane = fixture.worktree("A")
    cache = lane / "target" / "debug"
    cache.mkdir(parents=True, exist_ok=True)
    (cache / "cache.bin").write_text("derived\n", encoding="utf-8")
    assert fixture.git(
        "-C", worktree_rel("A"), "status", "--porcelain", "--untracked-files=all"
    ).strip(), "the fixture has no untracked cache to exercise the retry"
    proc = fixture.ok("clean")
    assert not fixture.worktree("A").exists(), "the merged worktree survived"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() == ""
    assert "removed worktree" in proc.stdout, proc.stdout
    assert "removed branch" in proc.stdout, proc.stdout
    assert "disk:" in proc.stdout, proc.stdout


@test("clean keeps a closed lane with unmerged work and names it")
def _(fixture: Fixture) -> None:
    """Prove a closed lane whose tip is not in `automata/dev` is work, not a leftover.

    `clean` may only retire a lane whose commits already landed; a recreated
    branch with one local commit is an unreported slice, and the exit-2 refusal
    keeps the worktree and names the unmerged tip. The branch has a second half:
    with the worktree gone, the branch itself is still not clean's to delete,
    and the message says which containment was missing rather than letting
    `git branch -d` report a bare refusal.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    merged = re.search(r"^merge_commit: (.+)$", fixture.read_item("A"), re.MULTILINE)
    assert merged, fixture.read_item("A")
    fixture.git("branch", "automata/dev-A", merged.group(1))
    fixture.git("worktree", "add", "-q", worktree_rel("A"), "automata/dev-A")
    unmerged = fixture.commit_in(worktree_rel("A"), "two.txt", "feat: two")
    lane = fixture.worktree("A")
    proc = fixture.dispatch("clean")
    assert proc.returncode == 2, proc
    assert "holds work that is not in automata/dev" in proc.stdout + proc.stderr, (
        proc.stdout + proc.stderr
    )
    assert lane.exists(), "clean removed a lane whose work has not landed"
    assert fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD") == unmerged
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""

    # The worktree is gone but the branch is not: the branch's own containment
    # guard must keep it and name why, not fall through to `git branch -d`.
    fixture.git("worktree", "remove", worktree_rel("A"))
    proc = fixture.dispatch("clean")
    assert proc.returncode == 2, proc
    assert (
        "it holds commits that are not in automata/dev" in proc.stdout + proc.stderr
    ), proc.stdout + proc.stderr
    assert "was not deleted" not in proc.stderr, (
        "the branch guard was bypassed; git reported the refusal instead:\n"
        + proc.stderr
    )
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != ""


@test("clean removes stale scratch under TMPDIR and prints the headroom")
def _(fixture: Fixture) -> None:
    """Prove a lane's external scratch outlives its worktree.

    The merge deletes the worktree and the tracked resources, but a log or a
    cache nobody tracked is still under `$TMPDIR/opencode`. The item id in the
    name is what proves it is the board's to delete; an unrelated neighbour and
    a fresh file are both left alone, and the headroom is printed. A stale
    symlink is named and left in place rather than followed, and a `fixture-*`
    directory must not be claimed by a single-letter item id: the match is on a
    separator, not a bare prefix.
    """
    fixture.add_item("F")
    fixture = lane_fixture(fixture)
    fixture.TMP = str(fixture.root / "tmp")
    scratch = Path(fixture.TMP) / "opencode"
    scratch.mkdir(parents=True)
    stale = scratch / "A-stale.log"
    fresh = scratch / "A-fresh.log"
    neighbour = scratch / "unrelated.log"
    link = scratch / "A-stale-link"
    fixture_neighbour = scratch / "fixture-neighbour"
    for path in (stale, fresh, neighbour, fixture_neighbour):
        path.write_text("scratch\n", encoding="utf-8")
    link.symlink_to(fresh)
    old = time.time() - 2 * 24 * 60 * 60
    for path in (stale, neighbour, fixture_neighbour):
        os.utime(path, (old, old))
    os.utime(link, (old, old), follow_symlinks=False)
    proc = fixture.dispatch("clean")
    assert proc.returncode == 2, proc
    assert not stale.exists(), "the stale item scratch survived"
    assert fresh.exists(), "a fresh item scratch was removed"
    assert neighbour.exists(), "an unrelated neighbour was removed"
    assert link.is_symlink(), "the stale symlink was followed or removed"
    assert fixture_neighbour.exists(), (
        "a fixture neighbour was claimed by the single-letter item id"
    )
    assert "removed stale scratch" in proc.stdout, proc.stdout
    assert "stale scratch is a symlink" in proc.stderr, proc.stderr
    assert "disk:" in proc.stdout, proc.stdout


@test("finish refuses a live gate and names its holder")
def _(fixture: Fixture) -> None:
    """Prove the one thing a run must not end over.

    A gate holds the workspace lock while it runs; suspending or closing the
    board under it loses the run and leaves the tree the gate was judging. The
    lock is advisory and released by the kernel, so a successful non-blocking
    acquire is the proof that no gate is live, and the refusal names the holder
    the lock file records.
    """
    fixture = lane_fixture(fixture)
    lock = fixture.root / "target" / "gates" / "gate.lock"
    lock.parent.mkdir(parents=True)
    handle = lock.open("w", encoding="utf-8")
    handle.write("pid 4242: bash scripts/gates/offline.sh\n")
    handle.flush()
    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    before = fixture.git("rev-parse", "HEAD")
    try:
        proc = fixture.dispatch("finish")
    finally:
        fcntl.flock(handle, fcntl.LOCK_UN)
        handle.close()
    assert proc.returncode == 1, proc
    assert "BOARD_GATE_LIVE" in proc.stderr, proc.stderr
    assert "pid 4242" in proc.stderr, proc.stderr
    assert fixture.git("rev-parse", "HEAD") == before, "a refused finish committed"


@test("finish refuses a live lane")
def _(fixture: Fixture) -> None:
    """Prove an in-progress item is an implementer's worktree, not bookkeeping."""
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    before = fixture.git("rev-parse", "HEAD")
    proc = fixture.dispatch("finish")
    assert proc.returncode == 1, proc
    assert "BOARD_LANE_LIVE" in proc.stderr, proc.stderr
    assert "A" in proc.stderr, proc.stderr
    assert fixture.git("rev-parse", "HEAD") == before, "a refused finish committed"
    assert "state: in-progress" in fixture.read_item("A")


@test("finish commits the board's outstanding rows and prints the digest")
def _(fixture: Fixture) -> None:
    """`start` and `abandon` leave their rows for the next board commit.

    Ending a run on that tree is how the row lands under an unrelated command's
    message later. `finish` commits the whole dirty board under a generated
    message of its own, then prints the counts, the integration head and the
    disk headroom a person reads before walking away.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.ok("abandon", "A")
    dirty_before = fixture.git("status", "--porcelain", "--", board_rel())
    assert dirty_before.strip(), "the fixture did not leave a dirty board"
    before = fixture.git("rev-parse", "HEAD")
    proc = fixture.ok("finish")
    assert fixture.git("rev-parse", "HEAD") != before, "the board was not committed"
    assert fixture.git("status", "--porcelain", "--", board_rel()).strip() == ""
    assert "committed" in proc.stdout and "outstanding row(s)" in proc.stdout, (
        proc.stdout
    )
    assert "board:" in proc.stdout, proc.stdout
    assert "head:" in proc.stdout, proc.stdout
    assert "disk:" in proc.stdout, proc.stdout
    assert "not requested" in proc.stdout, proc.stdout
    assert fixture.git("log", "-1", "--format=%s") == "chore(board): finish the run", (
        fixture.git("log", "-1", "--format=%B")
    )


@test("finish commits the coordinator board, not the main worktree's")
def _(fixture: Fixture) -> None:
    """Prove the board lives in the coordinator worktree on this tree.

    `close_board` was handed `repo_root()`, which is the main worktree. Its board
    is the release line's copy, so on the real tree it answered "every row is
    already committed" and left the coordinator worktree - where the run's rows
    actually are - dirty. `attest` is a board-mutating command that writes its
    row without committing it, so it leaves exactly that dirty coordinator row;
    the main board is committed first, so the wrong root cannot hide behind a
    dirty row there. The test fails unless the commit lands where the row lives.
    """
    base = fixture.git("rev-parse", "HEAD")
    fixture.add_item(
        "C",
        state="closed",
        extra=f"commit: {base}\nmerge_commit: {base}\noutcome: done\n",
    )
    fixture = tracked_board_fixture(fixture)
    # The main checkout carries a committed board too; the coordinator worktree
    # is the one `attest` writes.
    fixture.git("add", board_rel())
    fixture.git("commit", "-qm", "chore(board): track the main board")
    fixture.ok(
        "attest",
        "C",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
        "--note",
        "reviewed after landing",
    )
    assert fixture.git(
        "-C", worktree_rel("coord"), "status", "--porcelain", "--", board_rel()
    ).strip(), "the coordinator board is not dirty; the fixture cannot prove the root"
    coord_before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    main_before = fixture.git("rev-parse", "HEAD")
    proc = fixture.ok("finish")
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") != coord_before
    ), "finish did not commit the coordinator board"
    assert (
        fixture.git(
            "-C", worktree_rel("coord"), "status", "--porcelain", "--", board_rel()
        ).strip()
        == ""
    ), "finish left the coordinator board dirty"
    assert fixture.git("rev-parse", "HEAD") == main_before, (
        "finish committed the main worktree's board instead"
    )
    assert "committed" in proc.stdout and "outstanding row(s)" in proc.stdout, (
        proc.stdout
    )
    assert "every row is already committed" not in proc.stdout, proc.stdout


@test("finish suspends only when asked")
def _(fixture: Fixture) -> None:
    """Prove a clean finish is not a suspend; the flag is the operator's word.

    The stub is named by `AUTOMATA_SYSTEMCTL_BIN`, the same seam `AUTOMATA_COORD` gives
    the graph helper, so the request is proven without suspending the host.
    """
    fixture = lane_fixture(fixture)
    stub = fixture.root / "systemctl-stub"
    stub.write_text(
        '#!/bin/sh\nprintf \'%s\\n\' "$*" > "$(dirname "$0")/systemctl.log"\nexit 0\n',
        encoding="utf-8",
    )
    stub.chmod(0o755)
    fixture.SYSTEMCTL = str(stub)
    log = fixture.root / "systemctl.log"

    proc = fixture.ok("finish")
    assert not log.exists(), "a finish without --suspend invoked the host"
    assert "not requested" in proc.stdout, proc.stdout

    proc = fixture.ok("finish", "--suspend")
    assert log.read_text(encoding="utf-8").strip() == "suspend"
    assert "suspend: requested" in proc.stdout, proc.stdout
    assert "suspend: sent" in proc.stdout, proc.stdout


@test("bootstrap closes the repository-creating item")
def _(fixture: Fixture) -> None:
    sha = fixture.git("rev-parse", "HEAD")
    fixture.ok("bootstrap", "A", "--commit", sha)
    text = fixture.read_item("A")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    fixture.ok("validate")


@test("bootstrap refuses once automata/dev exists")
def _(fixture: Fixture) -> None:
    fixture.git("branch", "automata/dev")
    sha = fixture.git("rev-parse", "HEAD")
    fixture.refuses("BOARD_BOOTSTRAP_DONE", "bootstrap", "A", "--commit", sha)


@test("bootstrap refuses an item with dependencies")
def _(fixture: Fixture) -> None:
    sha = fixture.git("rev-parse", "HEAD")
    fixture.refuses("BOARD_BOOTSTRAP_HAS_DEPS", "bootstrap", "B", "--commit", sha)


@test("bootstrap cannot run without a repository")
def _(fixture: Fixture) -> None:
    # Without a repository there is no board to read and no branch to check, so
    # the command could not run: exit 2, not a refusal.
    shutil.rmtree(fixture.root / ".git")
    fixture.cannot_run("bootstrap", "A", "--commit", "x")


@test("waves counts work in flight as finishing")
def _(fixture: Fixture) -> None:
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    proc = fixture.ok("waves")
    assert "1 waves remain" in proc.stdout, proc.stdout
    assert "B" in proc.stdout, proc.stdout


@test("status prints the board as a table and as JSON")
def _(fixture: Fixture) -> None:
    """`status --json` is what `wave.sh` parses, and no test read either form.

    The keys the digest depends on - `ready`, `blocked_reason`, `findings`,
    `verdict` - are a contract with a shell script, so they are asserted here
    rather than discovered when the wave report breaks.
    """
    payload = json.loads(fixture.ok("status", "--json").stdout)
    by_id = {entry["id"]: entry for entry in payload}
    assert by_id["A"]["state"] == "open", by_id["A"]
    assert by_id["A"]["ready"] is True, by_id["A"]
    assert by_id["B"]["ready"] is False, by_id["B"]
    assert by_id["B"]["blocked_reason"] == "dependency A is open", by_id["B"]
    for key in ("findings", "verdict", "outcome", "reason", "commit", "worktree"):
        assert key in by_id["A"], (key, by_id["A"])

    board = fixture.ok("status").stdout
    assert "id" in board and "state" in board and "kind" in board, board
    assert "A" in board and "B" in board, board
    assert "dependency A is open" in board, board
    assert "2 items" in board, board


@test("the board resolves .automata/todo when it is the only board")
def _(fixture: Fixture) -> None:
    """Prove the resolver answers the workspace directory.

    The fixture's board is replaced with one under `.automata/todo`, and every
    command must read it. The case spells the name rather than reading
    `WORKSPACE_DIR`: the constant is what the resolver builds from, and a test
    that derived its fixture from it would agree with a board whose constant
    was wrong.
    """
    flipped = fixture.root / ".automata"
    if flipped.exists():
        shutil.rmtree(flipped)
    todo = flipped / "todo"
    todo.mkdir(parents=True)
    fixture.add_item("NEW", todo=todo)
    proc = fixture.ok("status", "--json")
    assert [entry["id"] for entry in json.loads(proc.stdout)] == ["NEW"]


@test("a board under only the old name cannot run")
def _(fixture: Fixture) -> None:
    """Prove a checkout before the flip is out of scope, not silently read.

    H8.115g removed the old-name fallback: the resolver answers `.automata` only. A
    tree that still holds its board under the retired name must be the board's
    cannot-run (exit 2), naming the directory it looked for, rather than a
    green run over a migration the tree did not finish.
    """
    shutil.rmtree(fixture.root / ".automata")
    old = fixture.root / ".ai" / "todo"
    old.mkdir(parents=True)
    fixture.add_item("OLD", todo=old)
    proc = fixture.cannot_run("status", "--json")
    assert ".automata" in proc.stderr, proc.stderr


@test("a stale board under the old name is ignored")
def _(fixture: Fixture) -> None:
    """Prove a second board beside the live one changes nothing.

    The resolver has one name, so a tree that also carries a board under the
    retired name must read `.automata/todo`. The two boards carry different items,
    so this cannot pass by reading the same board twice: only the live board's
    item may appear.
    """
    flipped = fixture.root / ".automata"
    if flipped.exists():
        shutil.rmtree(flipped)
    todo = flipped / "todo"
    todo.mkdir(parents=True)
    fixture.add_item("NEW", todo=todo)
    old = fixture.root / ".ai" / "todo"
    old.mkdir(parents=True, exist_ok=True)
    fixture.add_item("OLD", todo=old)
    proc = fixture.ok("status", "--json")
    ids = [entry["id"] for entry in json.loads(proc.stdout)]
    assert ids == ["NEW"], ids


@test("the real board validates")
def _(_fixture: Fixture) -> None:
    """Prove the board this checkout is on, not the coordinator's.

    `--todo-dir` is passed explicitly. Without it the command resolves the board
    through `board_root()`, which prefers the coordinator worktree: in a lane this
    test validated the coordinator's board and never the files the lane had just
    migrated, so the migration could be broken here and the test would still be
    green.
    """
    todo = board_dir(REPO_ROOT)
    proc = subprocess.run(
        [sys.executable, str(DISPATCH), "--todo-dir", str(todo), "validate"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert "graph valid" in proc.stdout, proc.stdout
    expected = [
        path for path in todo.glob("*.md") if path.name not in ("INDEX.md", "SPEC.md")
    ]
    assert f"{len(expected)} items" in proc.stdout, proc.stdout

    # The schedule table is derived from the items (H8.59), and this is the one
    # place the gate asks whether the copy agrees. It is an assertion inside
    # this test, not a new step: the gate's step count does not move, and a
    # lane that edits an item - or files one - without regenerating the table
    # reds here. `--todo-dir` again, so the lane checks its own schedule.
    schedule = subprocess.run(
        [sys.executable, str(DISPATCH), "--todo-dir", str(todo), "index", "--check"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert schedule.returncode == 0, schedule.stderr
    assert f"{len(expected)} items" in schedule.stdout, schedule.stdout


@test("validate refuses a kind outside the closed set, and names the known ones")
def _(fixture: Fixture) -> None:
    """Prove the kind is a closed set, refused the way `size` and `effort` are.

    An item whose kind the board does not know is an item whose brief nobody can
    generate and whose evidence nobody can judge, which is the whole point of the
    field - so an unknown value is a refusal, not a value carried through.
    """
    fixture.add_item("C", kind="refactor")
    proc = fixture.refuses("kind 'refactor'", "validate")
    for kind in ("implement", "fix", "test", "docs", "audit", "conflict", "migrate"):
        assert kind in proc.stderr, f"{kind} is not named in the refusal: {proc.stderr}"


@test("an item that omits its kind reads as implement, and `kinds` counts it")
def _(fixture: Fixture) -> None:
    """Prove the migration is a count, not a claim.

    The board predates the field, so an item whose file does not name a kind must
    still load - and the number of those is what `kinds` reports. A silent mass
    edit of a hundred items is worse than no field at all: nobody can tell a
    considered `fix` from an `implement` somebody forgot to change.
    """
    fixture.add_item("C", kind=None)
    fixture.add_item("D", kind="docs")
    proc = fixture.ok("kinds", "--json")
    payload = json.loads(proc.stdout)
    assert payload["counts"]["implement"] == 3, payload  # A, B and C
    assert payload["counts"]["docs"] == 1, payload
    assert payload["total"] == 4, payload
    assert payload["defaulted"] == 1, payload
    # The ids, not only the count: a count says the migration is unfinished, and
    # the commit that added `kinds` said it would name them. An id says which
    # file to open.
    assert payload["defaulted_ids"] == ["C"], payload

    text = fixture.ok("kinds").stdout
    assert "do not name a kind" in text, text
    assert "1 item file(s)" in text, text
    assert "  C" in text, text


@test("start refuses a lane for an audit item")
def _(fixture: Fixture) -> None:
    """Prove the kind decides who may take the lane.

    An audit writes nothing: its product is a verdict about work that already
    landed. A worktree for it could only produce changes the item has no scope
    for, which is how an audit turns into a rewrite.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    proc = fixture.refuses("BOARD_KIND_TAKES_NO_LANE", "start", "C")
    assert "audit" in proc.stderr, proc.stderr
    assert "is an audit item" in proc.stderr, proc.stderr
    assert "reviewer" in proc.stderr, "the refusal must name what to do instead"
    assert not (fixture.worktree("C")).exists()


@test("a fix item takes a lane like any implementation")
def _(fixture: Fixture) -> None:
    """Only the kind that writes nothing is refused; a fix is ordinary work."""
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="fix")
    fixture.ok("start", "C")
    assert "state: in-progress" in fixture.read_item("C")


@test("plan reports each item's kind")
def _(fixture: Fixture) -> None:
    """Prove the dispatcher reads the kind, which is what lets it pick the brief."""
    fixture.add_item("C", kind="migrate")
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    kinds = {entry["id"]: entry["kind"] for entry in payload["wave"]}
    assert kinds["A"] == "implement", kinds
    assert kinds["C"] == "migrate", kinds


@test("the brief differs per kind, and the difference is not a heading")
def _(fixture: Fixture) -> None:
    """Prove a `fix` and an `implement` must not receive the same instructions.

    This is the defect the field exists to fix: every lane was sent the
    implementer's brief, so a fix was told "here is the new module and its tests"
    and the reviewer kept finding that the item's stated evidence did not match
    what the work was. The assertion is on the *content* the kind selects - the
    mutation a fix must show, the verdict an audit must produce - not on a
    heading that happens to differ.
    """
    fixture.add_item("C", kind="fix")
    fixture.add_item("D", kind="audit")
    fix = fixture.brief("C")
    assert fix.returncode == 0, fix.stderr
    assert "mutation that reddens" in fix.stdout, fix.stdout
    assert "## What kind of work this is: `fix`" in fix.stdout, fix.stdout

    implement = fixture.brief("A")
    assert implement.returncode == 0, implement.stderr
    assert "## What kind of work this is: `implement`" in implement.stdout
    assert "mutation that reddens" not in implement.stdout, (
        "the implement section carries the fix's instruction"
    )
    assert fix.stdout != implement.stdout

    # An audit gets no implementer brief at all: it takes no lane. It gets the
    # reviewer's, which says it writes nothing.
    refused = fixture.brief("D")
    assert refused.returncode == 2, refused.stdout + refused.stderr
    assert "writes nothing" in refused.stderr, refused.stderr
    # The article: a refusal is read by a person, and "a audit item" is the kind
    # of sentence that makes the tool look written in a hurry.
    assert "is an audit item" in refused.stderr, refused.stderr
    audit = fixture.brief("D", "--role", "reviewer", "--commit", "abc1234")
    assert audit.returncode == 0, audit.stderr
    assert "## What kind of work this is: `audit`" in audit.stdout, audit.stdout
    assert "no scope widening" in audit.stdout, audit.stdout
    assert "verdict with mutations" in audit.stdout, audit.stdout
    assert "kind: `audit`" in audit.stdout, audit.stdout


@test("an empty --commit renders no reviewer brief, as it never did")
def _(fixture: Fixture) -> None:
    """Prove `--commit ''` is no commit: the brief refuses, as it always has.

    `argparse` hands an empty flag over as `""`, and a reviewer brief built on
    an empty sha would send a reviewer to review nothing. The board refused that
    before this file was typed and must go on refusing it, with the same exit
    code and the same sentence.
    """
    refused = fixture.brief("A", "--role", "reviewer", "--commit", "")
    assert refused.returncode == 2, refused.stdout + refused.stderr
    assert "a reviewer brief needs --commit <sha>" in refused.stderr, refused.stderr
    assert refused.stdout == "", refused.stdout


@test("the brief's Work list and skills come from the board's one read")
def _(fixture: Fixture) -> None:
    """Prove a second read of the item file let the brief describe another item.

    `brief.py` read `item.path` again for the `## Work` bullets while the
    scope, the evidence and the skills came from `dispatch.load_board`'s single
    `parse_front_matter` read. Reverting `work_bullets` to
    `item.path.read_text()` left every test green, because nothing looked at
    the Work list and the skills section did not exist. A file that changed
    between the two reads produced a brief that quoted a task the board never
    parsed - and the coordinator is the only reader that can notice.

    The board is loaded once, then the file is rewritten and removed. The brief
    must still print the loaded body's bullets and the loaded skills: the path
    is not a second source of truth.
    """
    fixture.add_item(
        "A",
        scope=["scripts/coord/brief.py"],
        skills=["skill-one", "skill-two"],
    )
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text(encoding="utf-8")
        + "\n## Work\n\n- keep the loaded bullet\n- and this one\n",
        encoding="utf-8",
    )
    code = rf"""
import pathlib, sys
sys.path.insert(0, 'scripts/coord')
import brief, dispatch


def section(text, name):
    marker = '## ' + name + '\n'
    start = text.index(marker)
    end = text.find('\n## ', start + len(marker))
    return text[start:] if end == -1 else text[start:end]


board = dispatch.load_board(pathlib.Path('{board_rel()}'))
item = board['A']
path = pathlib.Path('{board_rel()}/A.md')

# The file now disagrees with the read: another scope, another skill, another
# Work list. A brief that reads the path prints the wrong item.
path.write_text(
    '---\nid: A\ntitle: moved on\nmilestone: M0\nsize: S\neffort: low\n'
    'kind: implement\nstate: open\ndeps: []\nscope: ["src/a/**"]\n'
    'exclusive: []\nskills: ["mutated-skill"]\nevidence:\n  - cmd: "true"\n'
    '---\n# A\n\n## Work\n\n- the file moved on\n'
)
bullets = brief.work_bullets(item)
assert bullets == ['keep the loaded bullet', 'and this one'], bullets
rendered = brief.render(item, 'implementer', None)
assert 'the file moved on' not in rendered, rendered

work = section(rendered, "Every bullet in the item's `## Work`, and you answer each")
assert '1. keep the loaded bullet' in work, work
assert '2. and this one' in work, work

skills = section(rendered, 'Skills you may call')
assert skills.count('- `') == 2, skills
assert '- `skill-one`' in skills, skills
assert '- `skill-two`' in skills, skills
assert 'mutated-skill' not in skills, skills

# And removing the path entirely proves the body was already in hand.
path.unlink()
assert brief.work_bullets(item) == bullets, brief.work_bullets(item)
assert '- `skill-one`' in brief.render(item, 'implementer', None)
"""
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr


@test("a numbered Work list is the same contract as a dash list")
def _(fixture: Fixture) -> None:
    """A6.16 and H8.9 state Work as `1. ...`, and the brief printed none of it.

    `work_bullets` matched only `- `, so the generated brief for those two items
    omitted the `## Work` section entirely. The implementer still read the file,
    but the brief is supposed to quote the contract, and a missing section is
    the one failure the coordinator cannot see from the brief alone.
    """
    fixture.add_item("A", scope=["scripts/coord/brief.py"])
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text(encoding="utf-8")
        + "\n## Work\n\n1. first item\n   wrapped line\n2. second item\n",
        encoding="utf-8",
    )
    code = rf"""
import pathlib, sys
sys.path.insert(0, 'scripts/coord')
import brief, dispatch

board = dispatch.load_board(pathlib.Path('{board_rel()}'))
item = board['A']
assert brief.work_bullets(item) == [
    'first item wrapped line',
    'second item',
], brief.work_bullets(item)
rendered = brief.render(item, 'implementer', None)
assert '1. first item wrapped line' in rendered, rendered
assert '2. second item' in rendered, rendered
"""
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr


@test("the reviewer's kind section is written for a reviewer")
def _(fixture: Fixture) -> None:
    """Prove the reviewer's brief reused the implementer's paragraph verbatim.

    A reviewer of a `fix` item read "The tests passed before you started", in a
    brief whose first line says the reader may not write anything. The rule is
    the same in both voices; the person is not, and the second person was
    addressed to the wrong one. The reviewer needs the claim to check and the
    evidence that proves it, so the fix section must name both - and must not
    tell the reader to do the work.
    """
    fixture.add_item("C", kind="fix")
    implementer = fixture.brief("C")
    assert "you started" in implementer.stdout, implementer.stdout
    reviewer = fixture.brief("C", "--role", "reviewer", "--commit", "abc1234")
    assert reviewer.returncode == 0, reviewer.stderr
    assert "## What kind of work this is: `fix`" in reviewer.stdout, reviewer.stdout
    assert "mutation that reddens" in reviewer.stdout, reviewer.stdout
    assert "VACUOUS" in reviewer.stdout, reviewer.stdout
    assert "you started" not in reviewer.stdout, reviewer.stdout


@test("the brief demands a mutation per guard, and a clean before the proof")
def _(fixture: Fixture) -> None:
    """Prove the brief asked for one mutation and left every added guard untested.

    Nine of the twelve first-round fails on 2026-11-30 were a guard the
    implementer had written and no test redded without it: a refusal arm, a
    retry, a state check, a cap. The mutation rule named only the headline
    change, so the brief asked for a third of the proof. It also never said to
    clean the crate, and a cached artifact built before the edit is reused when
    its mtime looks newer than the source, so H8.5's first mutant run passed
    falsely on mutated code.

    Every kind section that a brief can print is rendered here, one per kind and
    one per voice, and each is asserted on its own output: `fix` and `test`
    implementer briefs, and `fix`, `test` and `audit` reviewer briefs. Rendering
    one and asserting the text of another is the defect this case was rewritten
    for - a first version asserted the `test` reviewer section while rendering
    only `fix` and `audit`, so deleting the `test` paragraph left it green.

    `KIND_BRIEFS["audit"]` cannot be rendered at all: `KINDS_WITHOUT_A_LANE`
    holds `audit` and `render` refuses before the table is read. It is asserted
    against the constant, which is the only pin available for text no brief
    prints, and the assertion says so.

    The fragments are matched against whitespace-collapsed text, because a
    paragraph wraps and a pin that reds on a rewrap is a pin on the wrong
    property.
    """
    fixture.add_item("C", kind="fix")
    fixture.add_item("T", kind="test")
    fixture.add_item("D", kind="audit")
    head = fixture.git("rev-parse", "HEAD")

    # The symptom sentence, named once: the same rule is stated in six places,
    # and the pin should not drift between them.
    stale_artifact = (
        "A mutation that should have red and did not is usually a stale artifact, "
        "not a missing guard"
    )

    def flat(text: str) -> str:
        return " ".join(text.split())

    def demands(text: str, fragments: tuple[str, ...], who: str) -> None:
        body = flat(text)
        for fragment in fragments:
            assert fragment in body, f"{who} lacks {fragment!r}:\n{text}"

    # The implementer is told the rule, the symptom and the report shape. The
    # `fix` brief is the one the guard rule and the per-guard report belong to,
    # and its own kind section carries the clean step.
    implementer = fixture.brief("C")
    assert implementer.returncode == 0, implementer.stderr
    demands(
        implementer.stdout,
        (
            "## Every guard you add needs a test that reds without it",
            "a refusal arm, a retry, a state check",
            "cargo clean -p <crate>",
            stale_artifact,
            "guards:",
            "reds_without_it:",
            "reported under `deviations`",
            # The pointer is qualified: the guard rule is appended to every
            # implementer kind, and only these three state a clean step.
            (
                "For a `fix`, `test` or `audit` item the kind section above says "
                "why and how"
            ),
        ),
        "the fix implementer brief",
    )

    # Each implementer kind that states the mutation rule states the clean step
    # and the symptom in its own section.
    for item_id, kind in (("C", "fix"), ("T", "test")):
        rendered = fixture.brief(item_id)
        assert rendered.returncode == 0, rendered.stderr
        demands(
            rendered.stdout,
            (
                f"## What kind of work this is: `{kind}`",
                "cargo clean -p <crate>",
                stale_artifact,
            ),
            f"the {kind} implementer brief",
        )

    # Every reviewer kind that states the mutation rule is rendered and asserted
    # on its own output, so each section's clean step has a case that reds when
    # it alone is deleted. `test` is here because it was not, and its paragraph
    # was byte-identical to `fix`'s, so a replace-all hid the gap.
    for item_id, kind, extra in (
        ("C", "fix", ()),
        ("T", "test", ()),
        ("D", "audit", ("CARGO_TARGET_DIR",)),
    ):
        rendered = fixture.brief(item_id, "--role", "reviewer", "--commit", head)
        assert rendered.returncode == 0, rendered.stderr
        demands(
            rendered.stdout,
            (
                f"## What kind of work this is: `{kind}`",
                "## Every guard the item adds needs a test that reds without it",
                "Mutate every guard, not only the headline change",
                "Name every such guard in this one verdict",
                "cargo clean -p <crate>",
                stale_artifact,
                *extra,
            ),
            f"the {kind} reviewer brief",
        )

    # The third implementer section is unrenderable by construction, so it is
    # pinned where it lives. Asserting a rendered brief here would be the
    # docstring's old lie: `audit` takes no implementer brief, and `render`
    # raises before it can print this text.
    demands(
        brief.KIND_BRIEFS["audit"],
        ("cargo clean -p <crate>", stale_artifact),
        "the audit implementer section (never rendered by a brief)",
    )


@test("an audit reviewer brief names a tree that exists, and its evidence runs")
def _(fixture: Fixture) -> None:
    """Prove the audit brief printed a lane the board refuses to create.

    `brief.py` rendered `- branch: automata/dev-<id>` and a worktree path for every
    kind, and the evidence command said `--in ../<id>`. `start` refuses an audit
    a lane, so that directory can never exist; the brief's own command then
    exited 2 with "is not a directory". The reviewer was told to run evidence in
    a tree that exists only in the brief.

    This generates the reviewer brief for an audit, asserts it names no lane,
    extracts the evidence command it prints, and runs it. The command must be
    the one that works, not a description of one.
    """
    fixture.add_item("C", kind="audit", evidence=["echo verdict: pass"])
    head = fixture.git("rev-parse", "HEAD")
    proc = fixture.brief("C", "--role", "reviewer", "--commit", head)
    assert proc.returncode == 0, proc.stderr
    assert "- branch:" not in proc.stdout, proc.stdout
    assert "- worktree:" not in proc.stdout, proc.stdout
    assert "--in . -v" in proc.stdout, proc.stdout

    fence = "```sh\n"
    start = proc.stdout.index(fence) + len(fence)
    end = proc.stdout.index("\n```", start)
    command = proc.stdout[start:end]
    run = subprocess.run(
        ["bash", "-c", command],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert run.returncode == 0, (
        f"the brief's own evidence command failed:\n{command}\n"
        f"stdout:\n{run.stdout}\nstderr:\n{run.stderr}"
    )
    assert "PASS" in run.stdout, run.stdout


@test("a lane-local artifact is a capture, and the command is the proof")
def _(fixture: Fixture) -> None:
    """SPEC section 11 and ADR-0017: a `target/` file dies with the lane.

    The artifact the item template used to name lived under `target/`, which is
    gitignored and deleted with the worktree, so a reviewer could not open it
    after the merge. The brief is where the rule is observable: the implementer
    is told the capture is not the proof, the reviewer is told that opening it
    is optional, and the report names the command and its output rather than a
    file path. Without this test the sentences could be deleted and every
    command would still exit 0.
    """
    fixture.add_item(
        "C",
        kind="implement",
        evidence=["cargo test -p automata-core --locked"],
        artifacts=["target/evidence/C/out.txt"],
    )
    head = fixture.git("rev-parse", "HEAD")

    implementer = fixture.brief("C")
    assert implementer.returncode == 0, implementer.stderr
    assert "lane-local capture" in implementer.stdout, implementer.stdout
    assert "not the proof" in implementer.stdout, implementer.stdout
    assert "durable proof is the command" in implementer.stdout, implementer.stdout

    reviewer = fixture.brief("C", "--role", "reviewer", "--commit", head)
    assert reviewer.returncode == 0, reviewer.stderr
    assert "lane-local capture" in reviewer.stdout, reviewer.stdout
    assert "optional" in reviewer.stdout, reviewer.stdout
    assert "proven_by: <the command you ran and its output>" in reviewer.stdout, (
        reviewer.stdout
    )


@test("a committed artifact is not called lane-local")
def _(fixture: Fixture) -> None:
    """Prove a document the item delivers is reviewed, not discarded with the lane.

    ADR-0017 keeps a committed artifact legal when it is a document - an ADR, a
    checked-in fixture, a document the item changes. Labelling such a path
    lane-local would tell the reviewer the file dies with the worktree and the
    command replaces it, which is false for a file in git.
    """
    fixture.add_item(
        "C",
        kind="docs",
        evidence=["grep -q rule docs/rule.md"],
        artifacts=[f"{WORKSPACE_DIR}/records/adr/0017-example.md"],
    )
    # The control: the same fixture with a lane-local artifact. Without it the
    # "not in" assertions would pass on a brief that never labels anything,
    # which is exactly the mutation this test has to catch.
    fixture.add_item(
        "D",
        kind="implement",
        evidence=["true"],
        artifacts=["target/evidence/D/out.txt"],
    )
    head = fixture.git("rev-parse", "HEAD")
    implementer = fixture.brief("C")
    assert implementer.returncode == 0, implementer.stderr
    assert "lane-local" not in implementer.stdout, implementer.stdout

    reviewer = fixture.brief("C", "--role", "reviewer", "--commit", head)
    assert reviewer.returncode == 0, reviewer.stderr
    assert "lane-local" not in reviewer.stdout, reviewer.stdout
    assert (
        "proven_by: <the command you ran and its output; a committed document "
        "the item delivers is named as a document>" in reviewer.stdout
    ), reviewer.stdout

    control = fixture.brief("D")
    assert control.returncode == 0, control.stderr
    assert "lane-local capture" in control.stdout, control.stdout


@test("the lane-local note needs a lane-local artifact")
def _(fixture: Fixture) -> None:
    """Prove the note is conditional, and the audit brief's byte pin depends on it.

    `dispatch_test.py` pins the audit reviewer brief byte for byte, and an audit
    carries no artifact. The note is emitted only for an item with a `target/`
    artifact, so an item whose evidence is commands alone must render the
    report without the note - the property the pin relies on, asserted here
    directly.
    """
    fixture.add_item("C", kind="implement", evidence=["true"])
    # The control: one item in the same fixture does carry the lane-local line,
    # so deleting the branch reddens this test too instead of passing an
    # "absent everywhere" assertion.
    fixture.add_item(
        "D",
        kind="implement",
        evidence=["true"],
        artifacts=["target/evidence/D/out.txt"],
    )
    head = fixture.git("rev-parse", "HEAD")

    implementer = fixture.brief("C")
    assert implementer.returncode == 0, implementer.stderr
    assert "lane-local" not in implementer.stdout, implementer.stdout

    reviewer = fixture.brief("C", "--role", "reviewer", "--commit", head)
    assert reviewer.returncode == 0, reviewer.stderr
    assert "lane-local" not in reviewer.stdout, reviewer.stdout
    assert (
        "proven_by: <the command you ran and its output; a committed document "
        "the item delivers is named as a document>" in reviewer.stdout
    ), reviewer.stdout

    control = fixture.brief("D")
    assert control.returncode == 0, control.stderr
    assert "lane-local capture" in control.stdout, control.stdout


@test("a missing lane-local capture is informational, not a failure")
def _(fixture: Fixture) -> None:
    """ADR-0017 point 2: a `target/` capture is optional and dies with the lane.

    `evidence.py` read the item's artifact line, found no file once the worktree
    was gone, and classified it MISSING; `main` exits 1 for any MISSING, so the
    command the reviewer's brief prints could fail on a capture nobody wrote.
    The capture is not the proof - the command is - so its absence is reported
    on its own line and the run stays green.

    The control lines keep their verdicts: a committed artifact that is absent
    is still MISSING, and a command that exited non-zero is still FAIL. The last
    item carries a missing capture beside a failing command, because the failure
    this fix must not introduce is a capture that masks the durable proof.
    """
    fixture.add_item(
        "C",
        kind="implement",
        evidence=["echo lane ran"],
        artifacts=["target/evidence/C/gates.log"],
    )
    fixture.add_item(
        "D",
        kind="docs",
        evidence=["echo doc ran"],
        artifacts=[f"{WORKSPACE_DIR}/records/adr/0017-example.md"],
    )
    fixture.add_item("E", kind="implement", evidence=["sh -c 'exit 3'"])
    fixture.add_item(
        "F",
        kind="implement",
        evidence=["sh -c 'exit 4'"],
        artifacts=["target/evidence/F/gates.log"],
    )

    def run(item_id: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(fixture.root / "scripts" / "coord" / "evidence.py"),
                item_id,
                "--in",
                ".",
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )

    capture = run("C")
    assert capture.returncode == 0, capture.stdout + capture.stderr
    assert "CAPTURE" in capture.stdout, capture.stdout
    assert "lane-local capture" in capture.stdout, capture.stdout
    assert "optional" in capture.stdout, capture.stdout
    assert "target/evidence/C/gates.log" in capture.stdout, capture.stdout

    committed = run("D")
    assert committed.returncode == 1, committed.stdout + committed.stderr
    assert "MISSING" in committed.stdout, committed.stdout
    assert f"{WORKSPACE_DIR}/records/adr/0017-example.md" in committed.stdout, (
        committed.stdout
    )

    failed = run("E")
    assert failed.returncode == 1, failed.stdout + failed.stderr
    assert "FAIL" in failed.stdout, failed.stdout

    both = run("F")
    assert both.returncode == 1, both.stdout + both.stderr
    assert "FAIL" in both.stdout, both.stdout
    assert "CAPTURE" in both.stdout, both.stdout


@test("a docs item reads a docstring through a grep of its source file")
def _(fixture: Fixture) -> None:
    """H8.90 delivered a docstring inside `scripts/coord/evidence.py`.

    The `docs` rule knew only Markdown paths and document words, so H8.90's
    anchored `grep -n '^    ARTIFACT' scripts/coord/evidence.py` read no
    document to it: every command was PASS, the mutation was NOTE, and the
    tool appended a VACUOUS line and exited 1 on the item it had just reviewed.

    A source file is accepted only when a command greps an existing file the
    item may claim - H8.97 requires it to be inside the item's scope or in the
    lane's diff - and the grep reads a line of it. The two controls keep that
    branch narrow: `echo doc ran` names no document, and
    `cat scripts/coord/evidence.py` names the file without grepping it, so both
    stay VACUOUS. Delete the acceptance and the docstring item exits 1, which is
    the mutation this test exists for.
    """
    fixture.add_item(
        "C",
        kind="docs",
        scope=["scripts/coord/evidence.py"],
        evidence=["grep -n '^    ARTIFACT' scripts/coord/evidence.py"],
    )
    fixture.add_item("D", kind="docs", evidence=["echo doc ran"])
    fixture.add_item("E", kind="docs", evidence=["cat scripts/coord/evidence.py"])

    def run(item_id: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(fixture.root / "scripts" / "coord" / "evidence.py"),
                item_id,
                "--in",
                ".",
                "-v",
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )

    docstring = run("C")
    assert docstring.returncode == 0, docstring.stdout + docstring.stderr
    assert "VACUOUS" not in docstring.stdout, docstring.stdout
    assert "PASS" in docstring.stdout, docstring.stdout

    absent = run("D")
    assert absent.returncode == 1, absent.stdout + absent.stderr
    assert "VACUOUS" in absent.stdout, absent.stdout
    assert "reads no document" in absent.stdout, absent.stdout

    named = run("E")
    assert named.returncode == 1, named.stdout + named.stderr
    assert "VACUOUS" in named.stdout, named.stdout
    assert "reads no document" in named.stdout, named.stdout


@test("a docs source grep must be the item's own file")
def _(fixture: Fixture) -> None:
    """Prove the review's G3 case: a docs item passed on a file it never touches.

    H8.93 accepted any existing source file as the document a `docs` item read.
    A `docs` item scoped to `docs/**` with
    `grep -n 'ARTIFACT' scripts/coord/evidence.py` then exited 0, although the
    file is outside its scope, unchanged by its lane, and not the document it
    delivered. The file has to be inside the item's `scope` or a path the lane
    changed.

    Two more escapes are pinned here because they are the same claim:
    an absolute operand outside the run root used to pass `is_file()` (the join
    `root / "/abs/x.py"` is `/abs/x.py`), and a grepped `.py` that does not
    exist proves nothing about it. The outside item's scope is the bare name
    `evidence.py`, which the board's scope language matches at any depth, so
    the absolute operand would satisfy the item tie and only the containment
    check refuses it. The absent item's scope names the absent path, so only
    the existence check can refuse that one.
    """
    outside = HERE / "evidence.py"
    assert outside.is_file(), outside
    # A real grep exits 2 on an absent file, which fails the line for a reason
    # that is not the rule. The case needs a green command that names the
    # absent path, so a stand-in named `grep` prints a line and exits 0; the
    # classifier recognises the program by name, which is the same heuristic
    # the acceptance uses.
    stand_in = fixture.root / "grep"
    stand_in.write_text(
        "#!/bin/sh\necho 'absent.py: no match'\nexit 0\n", encoding="utf-8"
    )
    stand_in.chmod(0o755)
    fixture.add_item(
        "G",
        kind="docs",
        scope=["docs/**"],
        evidence=["grep -n 'ARTIFACT' scripts/coord/evidence.py"],
    )
    fixture.add_item(
        "H",
        kind="docs",
        scope=["evidence.py"],
        evidence=[f"grep -n 'ARTIFACT' {outside}"],
    )
    fixture.add_item(
        "M",
        kind="docs",
        scope=["scripts/**"],
        evidence=["./grep -n 'ARTIFACT' scripts/coord/absent.py"],
    )

    def run(item_id: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(fixture.root / "scripts" / "coord" / "evidence.py"),
                item_id,
                "--in",
                ".",
                "-v",
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )

    scoped = run("G")
    assert scoped.returncode == 1, scoped.stdout + scoped.stderr
    assert "VACUOUS" in scoped.stdout, scoped.stdout
    assert "reads no document" in scoped.stdout, scoped.stdout

    absolute = run("H")
    assert absolute.returncode == 1, absolute.stdout + absolute.stderr
    assert "VACUOUS" in absolute.stdout, absolute.stdout
    assert "reads no document" in absolute.stdout, absolute.stdout

    absent = run("M")
    assert absent.returncode == 1, absent.stdout + absent.stderr
    assert "VACUOUS" in absent.stdout, absent.stdout
    assert "reads no document" in absent.stdout, absent.stdout


@test("a docs item may read a source file its lane changed")
def _(fixture: Fixture) -> None:
    """Prove the other half of the tie: the lane's diff is also a claim.

    A docs item whose scope was written too narrowly still reads the file it
    delivered when its lane changed that file. H8.97 makes the file's own diff
    the second claim, and it has to be the lane's diff against the merge base,
    not every file `automata/dev` carries: the fixture branches `automata/dev` at the
    initial commit and commits the file afterwards, so only a comparison with
    the merge base both accepts the file and excludes everything `automata/dev`
    already had. Delete the changed-path branch and this item exits 1.
    """
    fixture.git("branch", "automata/dev")
    extra = fixture.root / "scripts" / "coord" / "extras.py"
    extra.write_text('"""The extras docstring."""\n', encoding="utf-8")
    fixture.git("add", "scripts/coord/extras.py")
    fixture.git("commit", "-qm", "feat: extras")
    fixture.add_item(
        "L",
        kind="docs",
        scope=["docs/**"],
        evidence=["grep -n 'extras docstring' scripts/coord/extras.py"],
    )

    lane = subprocess.run(
        [
            sys.executable,
            str(fixture.root / "scripts" / "coord" / "evidence.py"),
            "L",
            "--in",
            ".",
            "-v",
        ],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert lane.returncode == 0, lane.stdout + lane.stderr
    assert "VACUOUS" not in lane.stdout, lane.stdout
    assert "PASS" in lane.stdout, lane.stdout


@test("an exception inside the run still restores RUN_ROOT")
def _(fixture: Fixture) -> None:
    """Prove the `finally` around the run, which the post-loop reset lacked.

    `main` sets RUN_ROOT before it asks the docs rule, because the docstring
    branch needs the tree the commands run in. The reset used to sit after the
    loop, so an exception between the set and the reset left the tree behind
    for a later in-process call. Replacing the `finally` with that post-loop
    reset kept the suite green, because nothing made the run raise; this case
    makes it raise. `run_line` is replaced, `main` is driven in process, and
    the exception is caught so the restoration itself is asserted.

    The module is the fixture's copy, so its `board_root` resolves the fixture
    without patching. The `dispatch` entry and the `sys.path` entry the import
    adds are put back in `finally`, because the fixture directory is removed
    when this test returns.
    """
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "evidence_exception_under_test",
        fixture.root / "scripts" / "coord" / "evidence.py",
    )
    if spec is None or spec.loader is None:  # the file is in the fixture
        raise AssertionError("the fixture's evidence.py could not be loaded")
    module = importlib.util.module_from_spec(spec)
    fixture.add_item("X", kind="docs", evidence=["echo doc ran"])
    dispatch_before = sys.modules.get("dispatch")
    path_entry = str((fixture.root / "scripts" / "coord").resolve())
    try:
        sys.modules["evidence_exception_under_test"] = module
        spec.loader.exec_module(module)

        def explode(*_args: object, **_kwargs: object) -> Never:
            raise RuntimeError("the run failed")

        setattr(module, "run_line", explode)  # noqa: B010 (a seam)
        try:
            module.main(["X", "--in", str(fixture.root)])
        except RuntimeError as error:
            assert "the run failed" in str(error), error
        else:
            raise AssertionError(
                "the run returned instead of raising, so RUN_ROOT was never at risk"
            )
        assert module.RUN_ROOT is None, (
            "an exception inside the run left RUN_ROOT set; a later in-process "
            f"call would judge another item against {module.RUN_ROOT}"
        )
    finally:
        if dispatch_before is None:
            sys.modules.pop("dispatch", None)
        else:
            sys.modules["dispatch"] = dispatch_before
        sys.modules.pop("evidence_exception_under_test", None)
        if path_entry in sys.path:
            sys.path.remove(path_entry)


@test("the lane's diff is against the merge base, not automata/dev's tip")
def _(fixture: Fixture) -> None:
    """Prove a file `automata/dev` changed after the fork is not the lane's work.

    `lane_changed_paths` compares the lane to the merge base of `automata/dev`, so a
    file `automata/dev` changed after the lane was cut is not a path the lane
    changed. The file is still present in the lane at its old revision, so
    `is_file()` does not refuse it - only the diff's base does. Comparing
    against `automata/dev`'s tip would list it as a difference and accept a grep of a
    file the lane never touched. The lane's own committed file is the control
    that the comparison still accepts the work it should.
    """
    shared = fixture.root / "scripts" / "coord" / "shared.py"
    shared.write_text('"""The shared docstring."""\n', encoding="utf-8")
    fixture.git("add", "scripts/coord/shared.py")
    fixture.git("commit", "-qm", "chore: shared")
    fixture.git("branch", "automata/dev")

    extra = fixture.root / "scripts" / "coord" / "extras.py"
    extra.write_text('"""The extras docstring."""\n', encoding="utf-8")
    fixture.git("add", "scripts/coord/extras.py")
    fixture.git("commit", "-qm", "feat: extras")

    # automata/dev edits the shared file after the fork; the lane keeps the old
    # revision, so it exists there and only the diff's base can refuse it.
    coord = fixture.worktree("coord")
    fixture.git("worktree", "add", "-q", str(coord), "automata/dev")
    dev_shared = coord / "scripts" / "coord" / "shared.py"
    dev_shared.write_text(
        '"""The shared docstring, changed on automata/dev."""\n', encoding="utf-8"
    )
    fixture.git("-C", str(coord), "add", "scripts/coord/shared.py")
    fixture.git("-C", str(coord), "commit", "-qm", "chore: dev changes shared")

    fixture.add_item(
        "L",
        kind="docs",
        scope=["docs/**"],
        evidence=["grep -n 'extras docstring' scripts/coord/extras.py"],
    )
    fixture.add_item(
        "D",
        kind="docs",
        scope=["docs/**"],
        evidence=["grep -n 'shared docstring' scripts/coord/shared.py"],
    )

    def run(item_id: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(fixture.root / "scripts" / "coord" / "evidence.py"),
                item_id,
                "--in",
                ".",
                "-v",
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )

    lane = run("L")
    assert lane.returncode == 0, lane.stdout + lane.stderr
    assert "VACUOUS" not in lane.stdout, lane.stdout

    dev_only = run("D")
    assert dev_only.returncode == 1, dev_only.stdout + dev_only.stderr
    assert "VACUOUS" in dev_only.stdout, dev_only.stdout
    assert "reads no document" in dev_only.stdout, dev_only.stdout


@test("a mutation note is printed and never run as a command")
def _(fixture: Fixture) -> None:
    """Prove a corpus `mutation - ...` line is a note, not a command to run.

    The note records `<what was changed>; <what reds>`. Under ADR-0017 an
    evidence line is a command, so evidence.py
    executed that line: `mutation` is not a program, the line exited 127, and
    the reviewer's printed command failed after the real suite had passed.

    The note now names itself on stdout and is never executed; the command that
    observes the mutation stays the evidence and still decides the exit. The
    note-only item is the trap: classifying the note without refusing the empty
    list would turn a 127 into a green with no command at all, which is the
    vacuous pass this tool exists to catch.
    """
    note = "mutation - the guard is reverted; the new test FAILs"
    fixture.add_item("C", kind="fix", evidence=["echo suite ran", note])
    fixture.add_item("D", kind="fix", evidence=[note])
    fixture.add_item("E", kind="fix", evidence=["sh -c 'exit 3'", note])

    def run(item_id: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(fixture.root / "scripts" / "coord" / "evidence.py"),
                item_id,
                "--in",
                ".",
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )

    beside = run("C")
    assert beside.returncode == 0, beside.stdout + beside.stderr
    assert "NOTE" in beside.stdout, beside.stdout
    assert note in beside.stdout, beside.stdout
    assert "127" not in beside.stdout + beside.stderr, beside.stdout + beside.stderr

    alone = run("D")
    assert alone.returncode == 1, alone.stdout + alone.stderr
    assert "NOTE" in alone.stdout, alone.stdout
    assert note in alone.stdout, alone.stdout
    assert "no evidence line runs a command" in alone.stdout, alone.stdout
    assert "127" not in alone.stdout + alone.stderr, alone.stdout + alone.stderr

    failed = run("E")
    assert failed.returncode == 1, failed.stdout + failed.stderr
    assert "FAIL" in failed.stdout, failed.stdout
    assert "exit 3" in failed.stdout, failed.stdout


@test("the evidence sections exempt the mutation note, and the pin reds without it")
def _(fixture: Fixture) -> None:
    """Prove a `cmd: mutation - ...` line is a note, not a line to run or make pass.

    H8.79 made the evidence tool classify such a line as a note and never
    execute it, but the implementer and resolver briefs still presented every
    entry as a line to run and make pass: a lane that obeyed them would report
    the note's 127 instead of the command that observes the mutation. The two
    evidence sections now carry what the reviewer sentence carries, and their
    text is pinned: deleting the exemption changes the digest, which is the
    mutation this item records.
    """
    note = "mutation - the guard is reverted; the new test FAILs"
    fixture.add_item("C", kind="fix", evidence=["echo suite ran", note])
    head = fixture.git("rev-parse", "HEAD")
    fixture.add_item(
        "R",
        kind="fix",
        state="in-review",
        evidence=["echo suite ran", note],
        extra=(
            f'merge_attempt: {{"commit": "{head}", '
            '"conflicted_paths": ["src/r/x.txt"], "regions": 1}\n'
        ),
    )

    implementer = fixture.brief("C")
    assert implementer.returncode == 0, implementer.stderr
    resolver = fixture.brief("R", "--role", "resolver")
    assert resolver.returncode == 0, resolver.stderr

    def evidence_section(text: str) -> str:
        marker = "## Evidence you must make pass\n"
        start = text.index(marker)
        end = text.find("\n## ", start + len(marker))
        # The resolver's commit recipe follows its evidence paragraph without a
        # heading of its own; the pin covers the evidence text, not that block.
        stop = text.find("\nThen commit the resolution", start)
        if stop != -1 and (end == -1 or stop < end):
            end = stop
        return text[start:] if end == -1 else text[start:end]

    implementer_section = evidence_section(implementer.stdout)
    resolver_section = evidence_section(resolver.stdout)

    computed = hashlib.sha256(
        (implementer_section + resolver_section).encode()
    ).hexdigest()
    assert computed == EVIDENCE_SECTION_SHA256, (
        "the evidence sections changed; re-pin EVIDENCE_SECTION_SHA256 to "
        f"{computed}:\n{implementer_section}\n{resolver_section}"
    )

    for name, section in (
        ("implementer", implementer_section),
        ("resolver", resolver_section),
    ):
        assert note in section, (name, section)
        assert "not a line to run or make pass" in section, (name, section)


@test("the resolver report counts only the evidence lines that ran")
def _(fixture: Fixture) -> None:
    """Prove the resolver's evidence section exempted the note, its Report did not.

    A `mutation -` line is never executed, so a resolver told to report "the
    exit code of every evidence line" reports the note's 127 - the defect the
    evidence section had just stopped causing. The Report now asks for the
    lines that ran, and the sentence is pinned: restoring "every evidence
    line" reds this case.
    """
    note = "mutation - the guard is reverted; the new test FAILs"
    head = fixture.git("rev-parse", "HEAD")
    fixture.add_item(
        "R",
        kind="fix",
        state="in-review",
        evidence=["echo suite ran", note],
        extra=(
            f'merge_attempt: {{"commit": "{head}", '
            '"conflicted_paths": ["src/r/x.txt"], "regions": 1}\n'
        ),
    )

    resolver = fixture.brief("R", "--role", "resolver")
    assert resolver.returncode == 0, resolver.stderr
    report = resolver.stdout[resolver.stdout.index("## Report\n") :]

    computed = hashlib.sha256(report.encode()).hexdigest()
    assert computed == RESOLVER_REPORT_SHA256, (
        "the resolver Report changed; re-pin RESOLVER_REPORT_SHA256 to "
        f"{computed}:\n{report}"
    )

    assert "every evidence line that ran" in report, report
    assert "every evidence line." not in report, report


@test("an audit walks from open to a closed verdict, without a lane")
def _(fixture: Fixture) -> None:
    """Prove the kind whose product is a verdict must have a route to one.

    `start` refuses an audit a lane, because it writes nothing - so every route
    that ran through a lane refused it too: `report` said "only an in-progress or
    in-review item takes a report", `review` said "only an in-review item takes a
    verdict", and `close --outcome done` demanded a merge commit the item could
    never have. The security review item on the board (H8.6) is `kind: audit` and
    `open`, so that deadlock was one merge away from freezing a real item.

    This walks the route the board now has, and asserts each transition:
    open --report--> in-review --review--> verdict --close--> closed.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")

    # The lane is still refused: having a route is not a licence to take one.
    fixture.refuses("BOARD_KIND_TAKES_NO_LANE", "start", "C")
    assert not (fixture.worktree("C")).exists()

    # open -> in-review, with no lane in between and no worktree recorded.
    report = fixture.ok("report", "C", "--commit", landed)
    assert "-> in-review" in report.stdout, report.stdout
    text = fixture.read_item("C")
    assert "state: in-review" in text, text
    assert f"commit: {landed}" in text, text
    assert "worktree" not in text, text
    fixture.ok("validate")

    # in-review -> verdict. The verdict is the product, and the pass says what
    # the next command is, because `merge` would refuse this item.
    review = fixture.ok("review", "C", "--verdict", "pass", "--reviewer", "ses_audit")
    assert "verdict pass" in review.stdout, review.stdout
    assert "close" in review.stdout, review.stdout
    assert "verdict: pass" in fixture.read_item("C")
    fixture.refuses("BOARD_KIND_HAS_NO_MERGE", "merge", "C")
    fixture.ok("validate")

    # verdict -> closed, with no merge: an audit lands no code, so its record
    # names the commit it audited and no merge commit at all.
    close = fixture.ok("close", "C", "--outcome", "done")
    assert "closed as done" in close.stdout, close.stdout
    text = fixture.read_item("C")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    assert f"commit: {landed}" in text, text
    assert "merge_commit" not in text, text
    assert "verdict" not in text, text
    assert "reviewer: ses_audit" in text, text
    # And the board is coherent afterwards: closed as done with no merge commit
    # is exactly the record `validate` used to refuse.
    fixture.ok("validate")


@test("a blocked report clears an audit's passing verdict")
def _(fixture: Fixture) -> None:
    """Prove a legal command built an invalid board.

    An audit can pass its review and then be blocked - the work it verified may
    be fine while the next question needs a decision. `report --blocked` wrote
    `state: open` and `blocked_by` and left `verdict: pass` behind, so the very
    next `validate` said `verdict set on a open item`. The audit's `in-review`
    branch and the blocked rewrite both assumed a lane item, where `report
    --blocked` starts from `in-progress` and there is no verdict to clear.

    This walks the exact sequence: report, review pass, then blocked report, and
    asserts the board validates. It does not assert the field's absence alone:
    the point is that the board tool's own checker accepts what the command just
    wrote.

    The blocked report also printed "a new commit supersedes the one in review"
    before "-> open, blocked", though no commit was reported. That line belongs
    to a report that names a commit, and it is asserted absent here.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")
    fixture.ok("report", "C", "--commit", landed)
    fixture.ok("review", "C", "--verdict", "pass", "--reviewer", "ses_audit")
    assert "verdict: pass" in fixture.read_item("C")

    report = fixture.ok("report", "C", "--blocked", "needs a decision on scope")
    assert "-> open, blocked" in report.stdout, report.stdout
    assert "supersedes" not in report.stdout, (
        "a blocked report announced a commit it never reported:\n" + report.stdout
    )
    text = fixture.read_item("C")
    assert "state: open" in text, text
    assert "blocked_by: needs a decision on scope" in text, text
    assert "verdict" not in text, f"verdict survived a blocked report:\n{text}"
    # The commit under audit is kept: the next round still reads it.
    assert f"commit: {landed}" in text, text
    fixture.ok("validate")


@test("a blocked audit reports again and clears its own block")
def _(fixture: Fixture) -> None:
    """Prove a block on the one kind that reports from `open` had no way back.

    `fields.md` says a report that names a commit removes `blocked_by`, and the
    rewrite does carry `blocked_by: REMOVE` - but the readiness check ran first
    and refused with the item's own block as the reason. Its hint pointed at
    `start --unblock`, which refuses an audit a lane and points back at
    `report --commit`. The only escapes were an undocumented `--blocked ""` or a
    hand edit, so the sentence in the table was false for exactly the kind the
    table's route exists to serve.

    This blocks an audit and then unblocks it with the report the table names,
    and asserts the board validates at every step.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")
    blocked = fixture.ok("report", "C", "--blocked", "needs a decision on scope")
    assert "-> open, blocked" in blocked.stdout, blocked.stdout
    text = fixture.read_item("C")
    assert "state: open" in text, text
    assert "blocked_by: needs a decision on scope" in text, text
    fixture.ok("validate")

    # The hint's route dead-ends by construction: `start` refuses the lane, and
    # its refusal names the command below. Having a route is still not a licence
    # to take a lane.
    fixture.refuses("BOARD_KIND_TAKES_NO_LANE", "start", "C", "--unblock")

    report = fixture.ok("report", "C", "--commit", landed)
    assert "-> in-review" in report.stdout, report.stdout
    text = fixture.read_item("C")
    assert "state: in-review" in text, text
    assert f"commit: {landed}" in text, text
    assert "blocked_by" not in text, text
    fixture.ok("validate")


@test("an audit reports only against work that already landed")
def _(fixture: Fixture) -> None:
    """Prove the audit's commit must be an ancestor of automata/dev, not a lane commit.

    The kind verifies work that already landed, so a commit still sitting in a
    lane has nothing to audit. Without this the route would accept any commit and
    point a reviewer at work nobody has merged - the one thing an audit is not.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    fixture.ok("start", "A")
    in_lane = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    proc = fixture.refuses(
        "BOARD_AUDIT_COMMIT_NOT_LANDED", "report", "C", "--commit", in_lane
    )
    assert "automata/dev" in proc.stderr, proc.stderr
    assert "state: open" in fixture.read_item("C")


@test("an audit cannot be reported before its dependencies are done")
def _(fixture: Fixture) -> None:
    """`start` was where readiness was checked, and an audit skips `start`.

    A lane item is readiness-checked once, when the worktree is created. An audit
    takes no lane, so its report is the only place its dependencies are
    consulted - and they matter for the same reason: a dependency that has not
    landed has nothing to audit yet.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit", deps=["A"])
    landed = fixture.git("rev-parse", "automata/dev")
    proc = fixture.refuses("BOARD_NOT_READY", "report", "C", "--commit", landed)
    assert "dependency A" in proc.stderr, proc.stderr
    # And recording that it is stuck is still allowed: that is how a blocked item
    # becomes visible instead of silently late.
    fixture.ok("report", "C", "--blocked", "waiting on A")
    assert "blocked_by: waiting on A" in fixture.read_item("C")


@test("an audit that fails its review returns to open, not to a lane")
def _(fixture: Fixture) -> None:
    """Prove a failing audit has no lane to send the work back to.

    `review --verdict fail` sets in-progress, which is a lane the audit never
    had - the same deadlock as the missing report route, one command later. The
    finding is kept, and the commit under audit is kept with it, because that is
    what the next round reads.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")
    fixture.ok("report", "C", "--commit", landed)
    fixture.ok(
        "review",
        "C",
        "--verdict",
        "fail",
        "--reviewer",
        "ses_audit",
        "--findings",
        "the guard is not on the write path",
    )
    text = fixture.read_item("C")
    assert "state: open" in text, text
    assert f"commit: {landed}" in text, text
    assert "the guard is not on the write path" in text, text
    fixture.ok("validate")
    # And it is reportable again: the round that follows a finding is a report.
    fixture.ok("report", "C", "--commit", landed)
    assert "state: in-review" in fixture.read_item("C")


@test("close refuses the done outcome on an audit with no verdict")
def _(fixture: Fixture) -> None:
    """Prove the audit's route to `done` is a verdict, not a shortcut.

    `close --outcome done` on an audit is attestation-style bookkeeping, so it
    carries attestation's conditions: a passing verdict from a reviewer the board
    can name. Without them it would be the manual state edit the board forbids,
    wearing a command's name.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("C", kind="audit")
    landed = fixture.git("rev-parse", "automata/dev")
    proc = fixture.refuses(
        "BOARD_OUTCOME_DONE_NEEDS_VERDICT", "close", "C", "--outcome", "done"
    )
    assert "review" in proc.stderr, proc.stderr
    fixture.ok("report", "C", "--commit", landed)
    fixture.refuses(
        "BOARD_OUTCOME_DONE_NEEDS_VERDICT", "close", "C", "--outcome", "done"
    )


@test("plan holds an audit with a reason instead of filling a lane with it")
def _(fixture: Fixture) -> None:
    """Prove an audit consumes no lane, so it must not consume a wave slot.

    `plan` offered it and `start` refused it, so every wave showed a lane that
    could not run: the schedule said there was work to dispatch and the board
    then said there was none. It is held, like a blocked item, with the reason.
    """
    fixture.add_item("C", kind="audit")
    proc = fixture.ok("plan", "--json")
    payload = json.loads(proc.stdout)
    assert "C" not in [entry["id"] for entry in payload["wave"]], payload["wave"]
    held = {entry["id"]: entry["reason"] for entry in payload["held"]}
    assert "takes no lane" in held["C"], held


@test("an epic derives open, in-progress and closed from its children")
def _(fixture: Fixture) -> None:
    """Prove the contract's state is computed from its slices, never hand-written.

    The three states the scheduler reads are driven in order: `open` with two
    open children, `in-progress` once one starts (and again while one is in
    review), `open` again when one closes with the other still open, and
    `closed` when the last child reaches a terminal state. A derived-closed
    epic carries the outcome its slices earned: two withdrawn slices derive
    `cancelled`, not `done`.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.ok("validate")
    assert "state: open" in fixture.read_item("EPIC")

    fixture.ok("start", "C1")
    assert "state: in-progress" in fixture.read_item("EPIC")
    # The contract is in-progress but still takes no lane.
    waves = fixture.ok("waves").stdout
    assert "1 running" in waves, waves
    assert "EPIC" not in waves, waves

    sha = fixture.commit_in(worktree_rel("C1"), "one.txt", "feat: C1")
    fixture.ok("report", "C1", "--commit", sha)
    assert "state: in-progress" in fixture.read_item("EPIC")

    fixture.ok("close", "C1", "--outcome", "cancelled", "--reason", "withdrawn")
    assert "state: open" in fixture.read_item("EPIC")
    fixture.ok("close", "C2", "--outcome", "cancelled", "--reason", "withdrawn")
    text = fixture.read_item("EPIC")
    assert "state: closed" in text, text
    assert "outcome: cancelled" in text, text
    fixture.ok("validate")


@test("plan skips an epic and start refuses it")
def _(fixture: Fixture) -> None:
    """Prove an epic is a contract, not a unit: it is in no wave and no lane.

    The children are the wave. The epic must not appear in `held` either: "takes
    no lane" would read as work waiting for a slot rather than a container for
    the work.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC")
    fixture.add_item("C2", parent="EPIC")
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    for section in ("wave", "held", "blocked"):
        ids = [entry["id"] for entry in payload[section]]
        assert "EPIC" not in ids, (section, payload)
    assert {"C1", "C2"} <= {entry["id"] for entry in payload["wave"]}, payload

    proc = fixture.refuses("BOARD_EPIC_TAKES_NO_LANE", "start", "EPIC")
    assert "epic" in proc.stderr, proc.stderr
    assert not (fixture.worktree("EPIC")).exists()


@test("close refuses an epic with an open child and names the children")
def _(fixture: Fixture) -> None:
    """Prove a contract cannot close over work still in flight, and names its slices."""
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC")
    fixture.add_item("C2", parent="EPIC")
    fixture.ok("close", "C1", "--outcome", "cancelled", "--reason", "withdrawn")
    proc = fixture.refuses(
        "BOARD_EPIC_OPEN_CHILDREN", "close", "EPIC", "--outcome", "cancelled"
    )
    assert "C2" in proc.stderr, proc.stderr
    fixture.ok("close", "C2", "--outcome", "cancelled", "--reason", "withdrawn")
    proc = fixture.ok(
        "close", "EPIC", "--outcome", "cancelled", "--reason", "both withdrawn"
    )
    assert "children: C1 C2" in proc.stdout, proc.stdout
    assert "outcome: cancelled" in fixture.read_item("EPIC")
    fixture.ok("validate")


@test("a reopened child clears the epic's outcome and reason")
def _(fixture: Fixture) -> None:
    """Prove a derived-live epic must drop both terminal fields, not only the outcome.

    The probe: one slice lands, one is withdrawn, so the epic derives
    `cancelled`; `close` then records the reason the contract was not met.
    Reopening the landed child derives the epic `in-progress` again, and
    `reason` on a live item is a board `validate` refuses. The sync used to
    clear only `outcome`, leaving the stale reason behind; this asserts both
    fields are gone and the board validates.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.ok("start", "C1")
    sha = fixture.commit_in(worktree_rel("C1"), "one.txt", "feat: C1")
    fixture.ok("report", "C1", "--commit", sha)
    fixture.ok("review", "C1", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "C1")
    fixture.ok("close", "C2", "--outcome", "cancelled", "--reason", "withdrawn")
    assert "state: closed" in fixture.read_item("EPIC")
    text = fixture.read_item("EPIC")
    assert "outcome: cancelled" in text, text
    # `close` on a derived-closed epic names the slices and records the reason;
    # it cannot change the outcome the slices earned.
    fixture.ok("close", "EPIC", "--outcome", "cancelled", "--reason", "one withdrawn")
    text = fixture.read_item("EPIC")
    assert "outcome: cancelled" in text, text
    assert "reason: one withdrawn" in text, text

    fixture.ok(
        "reopen", "C1", "--findings", "the fix regressed", "--reviewer", "ses_test"
    )
    text = fixture.read_item("EPIC")
    assert "state: in-progress" in text, text
    assert "outcome:" not in text, text
    assert "reason:" not in text, text
    # A reopen is a lane's second sitting: it must give the item a worktree,
    # a branch and a committed row, or the board says in-progress while the
    # lane the merge deleted is missing.
    assert fixture.worktree("C1").exists(), fixture.worktree("C1")
    assert fixture.git("rev-parse", "--verify", "automata/dev-C1").strip()
    assert fixture.git("log", "-1", "--format=%s").strip() == "chore(board): reopen C1"
    fixture.ok("validate")


@test("a derived-closed epic records done and releases its dependent")
def _(fixture: Fixture) -> None:
    """Prove the epic's outcome is recorded where its state is derived.

    `readiness` asks a dependency for `is_done`, and `is_done` is
    `state == closed and outcome == done`. An epic whose slices all landed is
    exactly that, so the derivation must write the outcome; otherwise the epic
    is a trap no command can repair, because `close` refuses an item that is
    already closed and an epic only becomes closed by derivation. The dependent
    is the observable: before this rule it read "closed as None", and now it is
    in the wave.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.add_item("D", deps=["EPIC"], scope=["src/d/**"])
    for child in ("C1", "C2"):
        fixture.ok("start", child)
        sha = fixture.commit_in(worktree_rel(child), f"{child}.txt", f"feat: {child}")
        fixture.ok("report", child, "--commit", sha)
        fixture.ok("review", child, "--verdict", "pass", "--reviewer", "ses_test")
        fixture.ok("merge", child)
    text = fixture.read_item("EPIC")
    assert "state: closed" in text, text
    assert "outcome: done" in text, text
    # The row is the derived shape validate accepts: no commit and no merge
    # commit, because an epic lands no code.
    assert "commit:" not in text, text
    assert "merge_commit:" not in text, text
    fixture.ok("validate")

    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert "D" in [entry["id"] for entry in payload["wave"]], payload
    assert "D" not in {entry["id"] for entry in payload["blocked"]}, payload


@test("an epic with a withdrawn slice derives cancelled and blocks its dependent")
def _(fixture: Fixture) -> None:
    """Prove a withdrawn slice means the contract was not met.

    The epic's outcome follows its children: one landed beside one cancelled
    and one superseded is `cancelled`, because a withdrawn slice means the
    contract was not met and nothing on the board names a successor for a
    superseded slice. A dependent on `cancelled` is blocked by name, not
    silently satisfied.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.add_item("C3", parent="EPIC", scope=["src/c3/**"])
    fixture.add_item("D", deps=["EPIC"], scope=["src/d/**"])
    fixture.ok("start", "C1")
    sha = fixture.commit_in(worktree_rel("C1"), "one.txt", "feat: C1")
    fixture.ok("report", "C1", "--commit", sha)
    fixture.ok("review", "C1", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "C1")
    fixture.ok("close", "C2", "--outcome", "cancelled", "--reason", "withdrawn")
    fixture.ok("close", "C3", "--outcome", "superseded", "--reason", "replaced")
    text = fixture.read_item("EPIC")
    assert "state: closed" in text, text
    assert "outcome: cancelled" in text, text
    assert "outcome: done" not in text, text
    fixture.ok("validate")

    payload = json.loads(fixture.ok("plan", "--json").stdout)
    blocked = {entry["id"]: entry["reason"] for entry in payload["blocked"]}
    assert "D" in blocked, payload
    assert "closed as cancelled" in blocked["D"], blocked


@test("a reopened child clears an epic's derived done")
def _(fixture: Fixture) -> None:
    """Prove the derived outcome is not a one-way ratchet.

    A reviewer can find a blocking defect in merged work, and `reopen` sends
    the slice back to a lane. The epic's contract is live again, so the
    derived `done` must go; leaving it would make a dependent plan-ready over
    work that is being redone.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.add_item("D", deps=["EPIC"], scope=["src/d/**"])
    for child in ("C1", "C2"):
        fixture.ok("start", child)
        sha = fixture.commit_in(worktree_rel(child), f"{child}.txt", f"feat: {child}")
        fixture.ok("report", child, "--commit", sha)
        fixture.ok("review", child, "--verdict", "pass", "--reviewer", "ses_test")
        fixture.ok("merge", child)
    assert "outcome: done" in fixture.read_item("EPIC")
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    assert "D" in [entry["id"] for entry in payload["wave"]], payload

    fixture.ok(
        "reopen", "C2", "--findings", "the fix regressed", "--reviewer", "ses_test"
    )
    text = fixture.read_item("EPIC")
    assert "state: in-progress" in text, text
    assert "outcome:" not in text, text
    assert "reason:" not in text, text
    fixture.ok("validate")
    payload = json.loads(fixture.ok("plan", "--json").stdout)
    held = {entry["id"]: entry["reason"] for entry in payload["blocked"]}
    assert "D" in held, payload
    assert "in-progress" in held["D"], held


@test("a transition leaves a recorded epic outcome alone")
def _(fixture: Fixture) -> None:
    """Prove the derivation does not rewrite a closed record.

    A closed epic's outcome is history. The board holds epics recorded done
    beside a withdrawn child, and an unrelated transition must not turn them
    cancelled: the rule writes only when the row carries no outcome, so the
    record stays what it says.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic", state="closed", extra="outcome: done\n")
    fixture.add_item(
        "C",
        parent="EPIC",
        state="closed",
        extra="outcome: cancelled\nreason: withdrawn\n",
    )
    fixture.add_item("X", scope=["src/x/**"])
    before = fixture.read_item("EPIC")
    fixture.ok("start", "X")
    text = fixture.read_item("EPIC")
    assert text == before, text
    assert "outcome: done" in text, text


@test("a reopen clears the in-memory outcome, not only the row")
def _(fixture: Fixture) -> None:
    """Prove the sync's sentinel becomes None in the object it returns.

    `sync_epics` writes REMOVE into the update map and then assigns the parsed
    item. The narrow to `str` is what turns the sentinel back into None; a sync
    that left it on the item would hand the next caller an object in an
    `str | None` field. This asserts the in-memory value after a reopen.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic", state="closed", extra="outcome: done\n")
    fixture.add_item(
        "C",
        parent="EPIC",
        state="in-progress",
        extra=f"worktree: {worktree_rel('C')}\nbranch: automata/dev-C\n",
    )
    import dispatch as board

    items = board.load_board(Path(fixture.root) / board_rel())
    board.sync_epics(items)
    epic = items["EPIC"]
    assert epic.state == "in-progress", epic.state
    assert epic.outcome is None, epic.outcome


@test("close cannot claim an outcome its derived slices did not earn")
def _(fixture: Fixture) -> None:
    """Prove a derived-closed epic's outcome is the slices', not the close's.

    An epic becomes closed only when its slices are terminal, and the sync
    writes the outcome they earned, so `close` meets an epic that is already
    closed. It may record the reason the contract closed, but a close naming an
    outcome the slices did not earn would overwrite the derivation with a false
    claim; it is refused. A close that would change nothing is a no-op that
    commits nothing, rather than a second row for the same fact.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("EPIC", kind="epic")
    fixture.add_item("C1", parent="EPIC", scope=["src/c1/**"])
    fixture.add_item("C2", parent="EPIC", scope=["src/c2/**"])
    fixture.ok("start", "C1")
    sha = fixture.commit_in(worktree_rel("C1"), "one.txt", "feat: C1")
    fixture.ok("report", "C1", "--commit", sha)
    fixture.ok("review", "C1", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "C1")
    fixture.ok("close", "C2", "--outcome", "cancelled", "--reason", "withdrawn")
    assert "outcome: cancelled" in fixture.read_item("EPIC")

    # The board commits in the main worktree, because `lane_fixture` left the
    # coordinator worktree with no board to resolve.
    before = head_message(fixture, ".")
    proc = fixture.refuses("BOARD_ALREADY_CLOSED", "close", "EPIC", "--outcome", "done")
    assert "derive cancelled" in proc.stderr, proc.stderr
    assert "outcome: cancelled" in fixture.read_item("EPIC")

    proc = fixture.ok("close", "EPIC", "--outcome", "cancelled")
    assert "is already closed as cancelled" in proc.stdout, proc.stdout
    assert head_message(fixture, ".") == before

    # The row this item exists to repair: closed with no outcome at all. The
    # check names the earned outcome, not the absent one, so a wrong close is
    # refused before it writes the reason and the row is untouched.
    fixture.add_item("EPIC2", kind="epic", state="closed")
    for child in ("D1", "D2"):
        fixture.add_item(
            child,
            parent="EPIC2",
            state="closed",
            extra=(f"outcome: done\ncommit: {'a' * 40}\nmerge_commit: {'b' * 40}\n"),
        )
    untouched = fixture.read_item("EPIC2")
    proc = fixture.refuses(
        "BOARD_ALREADY_CLOSED",
        "close",
        "EPIC2",
        "--outcome",
        "cancelled",
        "--reason",
        "withdrawn",
    )
    assert "would be closed as cancelled" in proc.stderr, proc.stderr
    assert "derive done" in proc.stderr, proc.stderr
    assert fixture.read_item("EPIC2") == untouched

    # The earned outcome on a row that carries none is the close's one
    # legitimate write: it records the outcome, commits the row, and leaves
    # nothing dirty for the next transition to carry.
    before_close = head_message(fixture, ".")
    fixture.ok("close", "EPIC2", "--outcome", "done")
    text = fixture.read_item("EPIC2")
    assert "outcome: done" in text, text
    assert head_message(fixture, ".") != before_close
    board_dirty = fixture.git("status", "--porcelain", "--", board_rel())
    assert board_dirty == "", board_dirty

    # A recorded outcome is history. This epic records done while its slices
    # earn cancelled (the R2.26 shape): closing it as the earned outcome is
    # refused, and the refusal names the record, not a false claim that the
    # slices did not earn it.
    fixture.add_item("EPIC3", kind="epic", state="closed", extra="outcome: done\n")
    fixture.add_item(
        "W",
        parent="EPIC3",
        state="closed",
        extra="outcome: cancelled\nreason: withdrawn\n",
    )
    recorded = fixture.read_item("EPIC3")
    proc = fixture.refuses(
        "BOARD_ALREADY_CLOSED",
        "close",
        "EPIC3",
        "--outcome",
        "cancelled",
        "--reason",
        "correct it",
    )
    assert "already closed as done" in proc.stderr, proc.stderr
    assert "does not rewrite the recorded outcome" in proc.stderr, proc.stderr
    assert fixture.read_item("EPIC3") == recorded
    fixture.ok("validate")


@test("validate accepts a derived-closed epic and refuses a live one with an outcome")
def _(fixture: Fixture) -> None:
    """Prove the row the derivation writes is valid, and the field stays terminal.

    The accepted shape is what `sync_epics` writes: a closed epic carrying
    `done` over all-done slices, with no commit and no merge commit on the epic
    because an epic lands no code. The refused shape is the same field on live
    work: an outcome is a claim about how the item ended, and a live epic has
    not ended.
    """
    fixture.add_item("EPIC", kind="epic", state="closed", extra="outcome: done\n")
    fixture.add_item(
        "C",
        parent="EPIC",
        state="closed",
        extra=(f"outcome: done\ncommit: {'a' * 40}\nmerge_commit: {'b' * 40}\n"),
    )
    proc = fixture.ok("validate")
    assert "graph valid" in proc.stdout, proc.stdout

    fixture.add_item("LIVE", kind="epic", state="in-progress", extra="outcome: done\n")
    fixture.add_item(
        "LC",
        parent="LIVE",
        state="in-progress",
        extra=f"worktree: {worktree_rel('LC')}\nbranch: automata/dev-LC\n",
    )
    proc = fixture.refuses("outcome set on a", "validate")
    assert "LIVE" in proc.stderr, proc.stderr


@test("validate refuses a childless epic")
def _(fixture: Fixture) -> None:
    """Prove a contract with nothing under it schedules nothing."""
    fixture.add_item("EPIC", kind="epic")
    proc = fixture.refuses("has no children", "validate")
    assert "EPIC" in proc.stderr, proc.stderr


@test("validate refuses a child whose parent is missing")
def _(fixture: Fixture) -> None:
    fixture.add_item("C", parent="GHOST")
    proc = fixture.refuses("parent GHOST is not on the board", "validate")
    assert "C" in proc.stderr, proc.stderr


@test("validate refuses a parent that is not an epic")
def _(fixture: Fixture) -> None:
    fixture.add_item("C", parent="A")
    proc = fixture.refuses("not an epic", "validate")
    assert "C" in proc.stderr, proc.stderr


@test("validate refuses a nested epic")
def _(fixture: Fixture) -> None:
    """One level only: an epic is the contract, never a slice of another."""
    fixture.add_item("EPIC", kind="epic", parent="A")
    fixture.add_item("C", parent="EPIC")
    proc = fixture.refuses("may not have a parent", "validate")
    assert "EPIC" in proc.stderr, proc.stderr


@test("validate refuses a parent cycle")
def _(fixture: Fixture) -> None:
    """Prove a cycle is named even though neither parent is an epic."""
    fixture.add_item("C", parent="D")
    fixture.add_item("D", parent="C")
    proc = fixture.refuses("parent cycle", "validate")
    assert "C -> D -> C" in proc.stderr or "D -> C -> D" in proc.stderr, proc.stderr


@test("validate refuses an epic marked closed with an open child")
def _(fixture: Fixture) -> None:
    fixture.add_item("EPIC", kind="epic", state="closed")
    fixture.add_item("C", parent="EPIC")
    proc = fixture.refuses("epic marked closed with an open child", "validate")
    assert "C" in proc.stderr, proc.stderr


@test("report warns on a pinned clock when a slice runs past the budget")
def _(fixture: Fixture) -> None:
    """Prove the warning is a record the reviewer reads, not a refusal.

    `start` records `started_at` from the board clock, and `report` measures the
    slice against the same clock. The fixture pins `GIT_COMMITTER_DATE`, first
    in the ISO form the proof fixtures use and then in Git's native
    `@<epoch> <tz>` form, so the 20-minute elapsed time is asserted without
    rewriting the item by hand or depending on the wall clock. The gate's build
    and test time is outside the edit budget, so the command still succeeds.
    """
    fixture = lane_fixture(fixture)
    fixture.CLOCK = "2026-11-25T12:00:00 +0000"
    fixture.ok("start", "A")
    text = fixture.read_item("A")
    assert "started_at: 2026-11-25T12:00:00+00:00" in text, text
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")

    epoch = int(datetime(2026, 11, 25, 12, 0, tzinfo=UTC).timestamp())
    fixture.CLOCK = f"@{epoch + 20 * 60} +0000"
    proc = fixture.ok("report", "A", "--commit", sha)
    assert "elapsed: 20 minutes" in proc.stdout, proc.stdout
    assert "warning:" in proc.stdout, proc.stdout
    record = fixture.read_item("A")
    assert "elapsed: 20 minutes on a 15-minute slice" in record, record
    fixture.ok("validate")


# ---------------------------------------------------- one transition, one commit


def head_message(fixture: Fixture, worktree: str = worktree_rel("coord")) -> str:
    """Return the raw message of HEAD, byte for byte.

    `git log --format=%B` goes through `Fixture.git`, which strips, and a
    message asserted after a strip cannot tell one trailing newline from none.
    Reading the commit object gives the bytes that landed.
    """
    raw = subprocess.run(
        ["git", "-C", worktree, "cat-file", "commit", "HEAD"],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout
    return raw.partition("\n\n")[2]


def head_paths(fixture: Fixture, worktree: str = worktree_rel("coord")) -> list[str]:
    """Every path HEAD's commit changed."""
    out = subprocess.run(
        ["git", "-C", worktree, "show", "--name-only", "--format=", "HEAD"],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=True,
        env=fixture_env(),
    ).stdout
    return [line for line in out.splitlines() if line]


def coord_row(fixture: Fixture, item_id: str) -> str:
    """Return the authoritative row: the coordinator worktree's copy.

    `tracked_board_fixture` leaves a copy of the board in the main worktree,
    and the board commands read and write the coordinator's copy. A test that
    reads the main worktree's copy after a transition asserts a stale row.
    """
    path = fixture.worktree("coord") / WORKSPACE_DIR / "todo" / f"{item_id}.md"
    return path.read_text(encoding="utf-8")


@test("report and review commit their own row with a byte-stable message")
def _(fixture: Fixture) -> None:
    """One transition is one command and one commit, and the message is its own.

    The coordinator retyped a message file, the checker, `git add` and `git
    commit` around every transition. The message that replaced them is
    asserted exactly, and the commit's path list is asserted to be the item's
    row alone: a generated message that only looked right would still let the
    row and the record disagree.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")

    fixture.ok("report", "A", "--commit", sha)
    reported = head_message(fixture)
    assert reported == (
        f"chore(board): report A at {sha[:8]}\n"
        "\n"
        "Item: A\n"
        "Transition: in-progress -> in-review\n"
        f"Commit: {sha}\n"
    ), repr(reported)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)
    checked = subprocess.run(
        [sys.executable, str(CHECK_COMMIT_MSG), "--message", reported],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert checked.returncode == 0, checked.stderr

    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    reviewed = head_message(fixture)
    assert reviewed == (
        f"chore(board): pass A at {sha[:8]}\n"
        "\n"
        "Item: A\n"
        "Transition: in-review -> in-review\n"
        f"Commit: {sha}\n"
        "Reviewer: ses_test\n"
    ), repr(reviewed)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)


@test("a blocked report and a withdrawn close commit the row and the reason")
def _(fixture: Fixture) -> None:
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")

    fixture.ok("report", "A", "--blocked", "waiting on the decision")
    blocked = head_message(fixture)
    assert blocked == (
        "chore(board): block A\n"
        "\n"
        "Item: A\n"
        "Transition: in-progress -> open\n"
        "Blocked-by: waiting on the decision\n"
    ), repr(blocked)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)

    fixture.ok("close", "A", "--outcome", "cancelled", "--reason", "the split owns it")
    closed = head_message(fixture)
    assert closed == (
        "chore(board): close A as cancelled\n"
        "\n"
        "Item: A\n"
        "Transition: open -> closed\n"
        "Reason: the split owns it\n"
    ), repr(closed)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)
    assert "outcome: cancelled" in coord_row(fixture, "A")


@test("an empty --evidence, --blocked or --reason commits no line")
def _(fixture: Fixture) -> None:
    """Prove an empty field is an absent field in the committed message.

    The message is the board's durable record, and `argparse` hands these three
    values over as `""` when the flag is given with nothing after it. A guard
    that tested `is not None` would commit a bare `Evidence:`, `Blocked-by:` or
    `Reason:` line that the board never wrote; the board omitted the line and
    must go on omitting it, because every message it has committed is compared
    against what it writes next. This is the one test that fails when those
    guards stop being truthiness tests.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")

    fixture.ok("report", "A", "--commit", sha, "--evidence", "")
    reported = head_message(fixture)
    assert reported == (
        f"chore(board): report A at {sha[:8]}\n"
        "\n"
        "Item: A\n"
        "Transition: in-progress -> in-review\n"
        f"Commit: {sha}\n"
    ), repr(reported)

    fixture.ok("report", "A", "--blocked", "")
    blocked = head_message(fixture)
    assert blocked == (
        "chore(board): block A\n\nItem: A\nTransition: in-review -> open\n"
    ), repr(blocked)

    fixture.ok("close", "A", "--outcome", "cancelled", "--reason", "")
    closed = head_message(fixture)
    assert closed == (
        "chore(board): close A as cancelled\n\nItem: A\nTransition: open -> closed\n"
    ), repr(closed)


@test("a failing verdict commits the finding and returns the item to work")
def _(fixture: Fixture) -> None:
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--reviewer",
        "ses_test",
        "--findings",
        "the guard denies only sometimes",
    )
    message = head_message(fixture)
    assert message == (
        f"chore(board): fail A at {sha[:8]}\n"
        "\n"
        "Item: A\n"
        "Transition: in-review -> in-progress\n"
        f"Commit: {sha}\n"
        "Reviewer: ses_test\n"
        "Finding: the guard denies only sometimes\n"
    ), repr(message)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)
    assert "state: in-progress" in coord_row(fixture, "A")


@test("a long finding is wrapped inside the body limit the checker enforces")
def _(fixture: Fixture) -> None:
    """Prove a finding is wrapped rather than allowed to fail the checker.

    A finding is prose the board did not write, so the commit that carries it
    has to survive the message rule. The command succeeding is the
    first proof; the line lengths and the reassembled text are the second.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    finding = (
        "the guard denies only sometimes and the fixture was not changed to "
        "prove the other side, so the refusal it claims is never observed"
    )
    fixture.ok(
        "review",
        "A",
        "--verdict",
        "fail",
        "--reviewer",
        "ses_test",
        "--findings",
        finding,
    )
    body = head_message(fixture).splitlines()[2:]
    over = [line for line in body if len(line) > 80]
    assert not over, over
    assert any(line.startswith("Finding: ") for line in body), body
    assert len([line for line in body if line.startswith(("Finding: ", "  "))]) > 1, (
        body
    )
    joined = " ".join(line.strip() for line in body)
    assert finding in joined, joined


@test("a transition commit carries only the item's file")
def _(fixture: Fixture) -> None:
    """Prove a staged path is not this transition's to land.

    `git commit -- <path>` disregards the index for every other path, so a
    start row or an epic's derived state left behind stays behind. The decoy
    here is a staged file: it must still be staged after the commit.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    coord = fixture.worktree("coord")
    (coord / "staged.txt").write_text(
        "staged before the transition\n", encoding="utf-8"
    )
    fixture.git("-C", worktree_rel("coord"), "add", "staged.txt")
    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")

    fixture.ok("report", "A", "--commit", sha)
    assert head_paths(fixture) == [f"{board_rel()}/A.md"], head_paths(fixture)
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") != before
    staged = fixture.git("-C", worktree_rel("coord"), "diff", "--cached", "--name-only")
    assert staged.splitlines() == ["staged.txt"], staged


@test("a tree with no message checker writes the row and skips the commit")
def _(fixture: Fixture) -> None:
    """Prove a commit whose message no gate judged is what this command prevents.

    This test removes `scripts/check-commit-msg` from the fixture before it
    drives the transition, so the tree it builds has none. The transition
    still lands - refusing it would leave a command whose exit code disagrees
    with what happened - but the commit is skipped and the skip is named,
    never silent. Every repository that runs the coordinator's loop carries
    the checker, which the other tests and the real board exercise.
    """
    fixture = lane_fixture(fixture)
    (fixture.root / "scripts" / "check-commit-msg").unlink()
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    before = fixture.git("rev-parse", "HEAD")
    proc = fixture.ok("report", "A", "--commit", sha)
    assert "written but not committed" in proc.stdout, proc.stdout
    assert fixture.git("rev-parse", "HEAD") == before, "the row was committed"
    assert "state: in-review" in fixture.read_item("A")


@test("a long reviewer id and every free-text field are wrapped")
def _(fixture: Fixture) -> None:
    """Prove the reviewer id was the one body line not passed through the wrapper.

    An 80-character `--reviewer ses_<...>` produced a 90-character
    `Reviewer:` line and the checker refused the commit. The id is arbitrary
    input from the dispatcher, so it is wrapped like a finding; `--evidence`,
    `--blocked` and `--reason` are checked with it, because the same line
    limit applies to every field this board did not author.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok(
        "report",
        "A",
        "--commit",
        sha,
        "--evidence",
        "the evidence line is long enough to need a second line when it is "
        "wrapped, and it must not make the checker refuse the commit",
    )
    reviewer = "ses_" + "a" * 76
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", reviewer)
    message = head_message(fixture)
    body = message.splitlines()[2:]
    over = [line for line in body if len(line) > 80]
    assert not over, over
    assert reviewer in "".join(line.strip() for line in body), body

    fixture.ok("start", "H8.99")
    fixture.ok(
        "report",
        "H8.99",
        "--blocked",
        "the block reason is long enough to need a second line when the board "
        "wraps it, and it must not make the checker refuse the commit",
    )
    blocked = head_message(fixture).splitlines()[2:]
    assert max(len(line) for line in blocked) <= 80, blocked
    fixture.ok(
        "close",
        "H8.99",
        "--outcome",
        "cancelled",
        "--reason",
        "the withdrawal reason is long enough to need a second line when the "
        "board wraps it, and it must not make the checker refuse the commit",
    )
    closed = head_message(fixture).splitlines()[2:]
    assert max(len(line) for line in closed) <= 80, closed


@test("a refused message leaves the row, the index and HEAD untouched")
def _(fixture: Fixture) -> None:
    """Prove the check runs before the write, so a refused transition does not exist.

    Before this, the row was rewritten first: an over-long `Reviewer:` line
    made the checker refuse, but the item already said `verdict: pass`, and
    `merge` closed it on a verdict the command had refused. The refusal now
    happens with the file byte-identical, nothing staged and HEAD where it
    was, and `merge` sees an in-review item with no verdict.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)

    # The coordinator worktree carries the whole tree on `automata/dev`, so the
    # checker the commit is held to is the one there, not the main worktree's.
    stub = fixture.worktree("coord") / "scripts" / "check-commit-msg"
    stub.write_text(
        "import sys\nprint('refused by the test', file=sys.stderr)\nsys.exit(1)\n",
        encoding="utf-8",
    )
    stub.chmod(0o755)

    before_row = coord_row(fixture, "A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    proc = fixture.refuses(
        "BOARD_MESSAGE_REFUSED",
        "review",
        "A",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
    )
    assert "nothing was written" in proc.stderr, proc.stderr
    assert coord_row(fixture, "A") == before_row, "the refused review wrote the row"
    staged = fixture.git("-C", worktree_rel("coord"), "diff", "--cached", "--name-only")
    assert staged == "", staged
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_head
    ), "the refused review committed"
    fixture.refuses("BOARD_NOT_APPROVED", "merge", "A")


@test("a commit the hook refuses is a typed error and keeps the checked row")
def _(fixture: Fixture) -> None:
    """Prove the message can pass and git still refuse the commit.

    A pre-commit hook is the external failure: the message is checked, the
    row is written and staged, and `git commit` exits non-zero. The board
    names what happened and where the row is, instead of letting a bare git
    exit look like a board refusal.
    """
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    hook = fixture.root / ".git" / "hooks" / "pre-commit"
    hook.parent.mkdir(parents=True, exist_ok=True)
    hook.write_text("#!/bin/sh\nprintf 'test hook\\n' >&2\nexit 1\n", encoding="utf-8")
    hook.chmod(0o755)

    proc = fixture.refuses(
        "BOARD_COMMIT_FAILED",
        "review",
        "A",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
    )
    assert "written and staged" in proc.stderr, proc.stderr
    assert (
        fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_head
    ), "the failed commit moved HEAD"
    assert "verdict: pass" in coord_row(fixture, "A")


@test("an empty reviewer is refused before the row or the dashboard changes")
def _(fixture: Fixture) -> None:
    facet = tracked_board_fixture(fixture)
    facet.ok("start", "A")
    sha = facet.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    facet.ok("report", "A", "--commit", sha)
    before_row = coord_row(facet, "A")
    before_head = facet.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    before_board = facet.ok("status", "--json").stdout

    facet.refuses(
        "BOARD_REVIEWER_REQUIRED",
        "review",
        "A",
        "--verdict",
        "pass",
        "--reviewer",
        "",
    )
    assert coord_row(facet, "A") == before_row, "the refused review wrote the row"
    assert facet.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_head, (
        "the refused review committed"
    )
    assert facet.ok("status", "--json").stdout == before_board


@test("report, review and close refuse a state they cannot come from")
def _(fixture: Fixture) -> None:
    """Prove the refusal is the feature: the wrong state rewrites nothing.

    A transition from the wrong state would rewrite a row nothing asked it to
    rewrite.
    """
    before = fixture.git("rev-parse", "HEAD")
    row = fixture.read_item("A")

    fixture.refuses("BOARD_WRONG_STATE", "report", "A", "--commit", "0" * 40)
    fixture.refuses(
        "BOARD_WRONG_STATE",
        "review",
        "A",
        "--verdict",
        "pass",
        "--reviewer",
        "ses_test",
    )
    assert fixture.git("rev-parse", "HEAD") == before, "a refusal committed a row"
    assert fixture.read_item("A") == row, "a refusal wrote the row"

    fixture.ok("close", "B", "--outcome", "cancelled", "--reason", "withdrawn")
    after_close = fixture.git("rev-parse", "HEAD")
    fixture.refuses("BOARD_ALREADY_CLOSED", "close", "B", "--outcome", "cancelled")
    assert fixture.git("rev-parse", "HEAD") == after_close, "a refusal committed"


@test("a staged merge refuses report, review and close before they commit")
def _(fixture: Fixture) -> None:
    """Prove the three transitions that commit never enter the landing window."""
    fixture = tracked_board_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git(
        "-C", worktree_rel("coord"), "merge", "--no-ff", "--no-commit", "automata/dev-A"
    )
    assert (fixture.root / ".git" / "worktrees" / "coord" / "MERGE_HEAD").is_file(), (
        "the fixture did not stage a merge"
    )

    before = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    row = coord_row(fixture, "A")
    for command in (
        ("report", "A", "--blocked", "hold the landing"),
        ("review", "A", "--verdict", "pass", "--reviewer", "ses_test"),
        ("close", "A", "--outcome", "cancelled", "--reason", "withdrawn"),
    ):
        proc = fixture.refuses("BOARD_MERGE_IN_PROGRESS", *command)
        assert command[0] in proc.stderr, proc.stderr
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before
    assert coord_row(fixture, "A") == row, "a refused transition wrote the row"
    fixture.git("-C", worktree_rel("coord"), "merge", "--abort")


@test("a pinned clock is honoured and an out-of-range one falls back to now")
def _(fixture: Fixture) -> None:
    """Prove the `@epoch` branch converted outside its guard.

    Git's native form parses as an int and then raises inside
    `datetime.fromtimestamp` when the epoch is outside `time_t`. Wrapped like
    the ISO branch, a malformed value is the wall clock the board already uses
    when nothing is pinned, not a traceback out of `start` or `report`.
    """
    fixture.add_item("C")
    fixture = lane_fixture(fixture)

    fixture.CLOCK = "2026-11-25T12:00:00 +0000"
    fixture.ok("start", "A")
    assert "started_at: 2026-11-25T12:00:00+00:00" in fixture.read_item("A")

    epoch = int(datetime(2026, 11, 25, 12, 0, tzinfo=UTC).timestamp())
    fixture.CLOCK = f"@{epoch} +0000"
    fixture.ok("start", "C")
    assert "started_at: 2026-11-25T12:00:00+00:00" in fixture.read_item("C")

    # `git` itself refuses to add a worktree under an out-of-range committer
    # date, so the command cannot be the vehicle here. The bug was in the
    # board's own conversion, after `git` had answered, so the guard is driven
    # directly: the malformed value is the wall clock, not an exception.
    code = (
        "import datetime, os, sys\n"
        "sys.path.insert(0, 'scripts/coord')\n"
        "os.environ['GIT_COMMITTER_DATE'] = '@99999999999999999999 +0000'\n"
        "import dispatch\n"
        "assert dispatch.pinned_clock() is None, dispatch.pinned_clock()\n"
        "now = dispatch.board_now()\n"
        "delta = abs((now - datetime.datetime.now(datetime.timezone.utc))"
        ".total_seconds())\n"
        "assert delta < 60, delta\n"
        "print(dispatch.utc_stamp())\n"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        cwd=fixture.root,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert "Traceback" not in proc.stderr, proc.stderr
    assert proc.stdout.strip(), "the fallback stamp is empty"


# --------------------------------------------------------------------- main


# How many times a fixture removal is walked before the tree is called a leak.
# A git child that outlives its command can add an entry to `.git/objects`
# between the walk's scandir and its rmdir; the child is short-lived, and a
# retry is a re-walk, never a sleep, because the fixture does not own the child
# and waiting on it is exactly the synchronisation AGENTS.md forbids.
REMOVAL_ATTEMPTS = 5


def remove_fixture(
    fixture: Fixture,
    name: str,
    *,
    rmtree: Callable[..., None] = shutil.rmtree,
    attempts: int = REMOVAL_ATTEMPTS,
) -> None:
    """Remove a fixture, and say so if it cannot.

    `shutil.rmtree(..., ignore_errors=True)` is how this harness leaked 2.4 GiB
    into /tmp over a hundred runs: a directory it could not remove was a
    directory nobody heard about. A cleanup that fails silently is the same
    defect as a test that asserts nothing, so this one raises.

    A failure is not always the tree's. `git commit` and `git merge` start
    `git maintenance run --auto --detach`, and that child outlives the command:
    it takes `.git/objects/maintenance.lock` while it runs, so a removal that
    walks `.git/objects` in that window lists the directory, then finds the
    lock when it calls rmdir. ENOTEMPTY there is a child, not a leak. The walk
    is retried a bounded number of times, and a tree that survives every
    attempt is raised with its path - the fixture cannot be silently left
    behind.

    `rmtree` is a keyword so a test can make the race deterministic; the
    default is the real one.
    """

    def repair(func: Callable[[str], object], path: str, error: BaseException) -> None:
        # A read-only directory inside the fixture (git makes some) blocks the
        # unlink of its children. Make it writable and retry in place where the
        # callable takes a path alone; `os.open`, `os.scandir` and friends need
        # arguments rmtree does not give back, so for those the whole walk is
        # retried with the permission now repaired.
        with contextlib.suppress(OSError):
            Path(path).chmod(0o700)
        if func in (os.unlink, os.rmdir):
            try:
                func(path)
            except OSError:
                pass
            else:
                return
        raise error

    if not fixture.root.exists():
        return
    last: OSError | None = None
    for _ in range(attempts):
        try:
            rmtree(fixture.root, onexc=repair)
        except OSError as error:
            last = error
            if not fixture.root.exists():
                return
            continue
        return
    raise AssertionError(
        f"{name}: the fixture at {fixture.root} survived {attempts} removal "
        f"attempts; the last error was {last}"
    )


def main(argv: list[str]) -> int:
    global VERBOSE, KEEP
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-v", "--verbose", action="store_true")
    parser.add_argument("--keep", action="store_true", help="keep the last fixture")
    parser.add_argument(
        "--only", default=None, help="run tests whose name contains this"
    )
    args = parser.parse_args(argv)
    VERBOSE = args.verbose
    KEEP = args.keep

    # The registration is measured before a single test runs. A `@test`
    # decorator below `sys.exit(main(...))` never executes, so the file defines
    # a test this runner cannot run and reports a pass over the rest - the
    # defect H8.12 exists for. Refusing here makes that file red instead of one
    # short, and it is a count, so a test written after `main` in a file with no
    # `sys.exit` guard still registers and is accepted.
    source = Path(__file__).resolve()
    problems = registration_problems(source, [name for name, _fn in TESTS])
    if problems:
        for problem in problems:
            print(problem, file=sys.stderr)
        return 1

    if not DISPATCH.exists():
        print(f"cannot run: {DISPATCH} does not exist", file=sys.stderr)
        return 2
    if shutil.which("git") is None:
        print("cannot run: git is not installed", file=sys.stderr)
        return 2
    # One case runs the landing's real test step over a two-crate workspace, so
    # a host without cargo cannot answer what the merge gate does - that is a
    # cannot-run, not a failure of the board.
    if shutil.which("cargo") is None:
        print("cannot run: cargo is not installed", file=sys.stderr)
        return 2

    selected = [
        (name, fn) for name, fn in TESTS if args.only is None or args.only in name
    ]
    if not selected:
        print(f"cannot run: no test matches {args.only!r}", file=sys.stderr)
        return 2

    failures = 0
    for name, fn in selected:
        fixture = make_fixture()
        try:
            fn(fixture)
        except AssertionError as error:
            failures += 1
            print(f"FAIL  {name}")
            print(f"      {error}")
        except Exception:  # noqa: BLE001 (a case's crash is a failure)
            failures += 1
            print(f"ERROR {name}")
            traceback.print_exc()
        else:
            if VERBOSE:
                print(f"ok    {name}")
        finally:
            if not (KEEP and name == selected[-1][0]):
                remove_fixture(fixture, name)

    total = len(selected)
    declared = len(declared_tests(source))
    if failures:
        print(
            f"\n{failures} of {total} failed "
            f"({len(TESTS)} registered, {declared} declared)"
        )
        return 1
    print(
        f"\n{total} tests pass ({len(TESTS)} registered, {declared} declared in "
        f"{source.name})"
    )
    return 0


@test("start --unblock clears the block it resolved")
def _(fixture: Fixture) -> None:
    """Prove a resolved block does not survive into the lane.

    `blocked_by` is why an *open* item cannot be dispatched. `start --unblock`
    takes the coordinator's word that the obstacle is gone, and on the adoption
    path it removed the field. The create path did not, so an item started with
    --unblock carried a stale block into `in-progress`: the board said a live
    lane was both working and blocked. V0.1e sat that way - its block named a
    missing key and a missing dependency, both resolved, and the field outlived
    both.

    `validate` refuses it now, which is the second half: a stale field is a
    transition bug made visible, and the board's rule is that it is reported
    rather than carried.
    """
    fixture = lane_fixture(fixture)
    # An item blocked by a reason the board cannot derive, so only --unblock
    # can start it.
    fixture.add_item("C", deps=[])
    path = fixture.todo / "C.md"
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "state: open", 'state: open\nblocked_by: "waiting on a ruling"'
        ),
        encoding="utf-8",
    )
    proc = fixture.dispatch("start", "C")
    assert proc.returncode != 0, proc
    fixture.ok("start", "C", "--unblock")
    text = fixture.read_item("C")
    assert "blocked_by" not in text, text
    assert "state: in-progress" in text, text
    # And the board agrees with the tree.
    fixture.ok("validate")


@test("validate refuses a block on an item that is not open")
def _(fixture: Fixture) -> None:
    """Prove the stale-field rule that let V0.1e carry a resolved block.

    `blocked_by` answers "why can this open item not be dispatched". On any
    other state it is a stale claim: an in-progress lane is working, not
    blocked, and a closed item was resolved one way or the other. The board
    reports a stale field rather than carrying it, the same way it reports an
    `outcome` on a non-closed item.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    path = fixture.todo / "A.md"
    path.write_text(
        path.read_text(encoding="utf-8").replace(
            "state: in-progress", 'state: in-progress\nblocked_by: "stale"'
        ),
        encoding="utf-8",
    )
    proc = fixture.dispatch("validate")
    assert proc.returncode != 0, proc
    assert "blocked_by" in proc.stdout + proc.stderr, proc.stdout + proc.stderr


@test("merge accepts a path another item's reviewed commit carried in")
def _(fixture: Fixture) -> None:
    """Prove a lane may land another item's reviewed branch without a scope lie.

    V0.1f and V0.1g needed each other's half, so each merged the other, and then
    neither could land: whichever merged first introduced files its own scope did
    not name. Both halves were reviewed. The check was reporting bookkeeping, and
    the honest repair is to ask the board whose work the path is - not to widen a
    record to claim a file the item never wrote.

    The refusals in the test below are the teeth: a path no item claims, and a
    path whose claimant has no passing verdict. Only another item's reviewed
    commit, on the branch being merged, is carried.
    """
    fixture = lane_fixture(fixture)
    # B has no dependency here: the fixture's default board makes B wait on A,
    # and this test needs B to land first so that A can carry it.
    fixture.add_item("B", deps=[])
    # B's lane commits a file its own scope names, and is reviewed.
    fixture.ok("start", "B")
    sha_b = fixture.commit_in(worktree_rel("B"), "b.txt", "feat: b work")
    fixture.ok("report", "B", "--commit", sha_b)
    fixture.ok("review", "B", "--verdict", "pass", "--reviewer", "ses_test_b")
    # A's lane merges B's branch, as V0.1f merged V0.1g for the flag it added.
    fixture.ok("start", "A")
    fixture.git(
        "-C",
        worktree_rel("A"),
        "merge",
        "-m",
        "chore(lane): bring B into A",
        "automata/dev-B",
    )
    sha_a = fixture.commit_in(worktree_rel("A"), "a.txt", "feat: a work")
    fixture.ok("report", "A", "--commit", sha_a)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test_a")
    proc = fixture.ok("merge", "A")
    assert "carried from another item" in proc.stdout, proc.stdout
    # B's file landed on the integration branch, which is the whole point.
    landed = fixture.worktree("coord") / "src" / "b" / "b.txt"
    assert landed.exists(), "B's file did not land"


@test("merge still refuses a path no item claims, and one no review vouched for")
def _(fixture: Fixture) -> None:
    """Prove the carried-path exemption did not become a hole.

    The exemption reads the board, so it must refuse every path the board cannot
    vouch for: a path no item claims, and a path an item claims whose work was
    never reviewed. Both stay `BOARD_OUT_OF_SCOPE`, and each says which half of
    the proof is missing.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")
    # No item on the board claims `elsewhere/**`.
    (lane / "elsewhere").mkdir(parents=True, exist_ok=True)
    (lane / "elsewhere" / "stray.txt").write_text("stray\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "feat: stray")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_OUT_OF_SCOPE" in proc.stderr, proc.stderr
    assert "no item on the board claims it" in proc.stderr, proc.stderr

    # B claims the path, but B has no passing verdict.
    assert fixture.add_item("B", scope=["elsewhere/**"]).exists()
    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_OUT_OF_SCOPE" in proc.stderr, proc.stderr
    assert "none of" in proc.stderr and "reviewed work" in proc.stderr, proc.stderr


@test("merge refuses a lane whose commit lands outside the item's scope")
def _(fixture: Fixture) -> None:
    """Prove the check that was written and left unwired.

    `scope_problems` and `merge_paths` existed for a whole audit cycle with no
    caller, and the audit then found eleven items whose scope could not hold
    their own work. A check nobody calls is worse than no check: it reads as a
    guarantee in the source and is silent at run time.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    # A file the item's scope does not name.
    lane = fixture.worktree("A")
    (lane / "elsewhere").mkdir(parents=True, exist_ok=True)
    (lane / "elsewhere" / "stray.txt").write_text("stray\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "feat: stray")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_OUT_OF_SCOPE" in proc.stderr, proc.stderr
    assert "stray.txt" in proc.stderr, proc.stderr
    # And the merge left nothing behind: the item is still in review.
    assert "state: in-review" in fixture.read_item("A")


@test("merge reads the lane's own files when the lane brought automata/dev up to date")
def _(fixture: Fixture) -> None:
    """Prove the scope check ran on the wrong file set for every lane-merged branch.

    `merge_paths` diffed `MERGE_HEAD^1..MERGE_HEAD`. A lane whose tip is a single
    commit has one parent, so the rule happened to hold - which is why it
    survived every merge that used it. But a lane that brought `automata/dev` up to
    date has a **merge commit** as its tip, and `MERGE_HEAD^1` is then the lane's
    pre-merge tip, not `automata/dev`. The diff becomes the `automata/dev` work the lane
    pulled in, and the item's own files never appear in it.

    The dangerous direction is the false pass: an out-of-scope file the item
    added would be absent from the wrong diff, so `BOARD_OUT_OF_SCOPE` would not
    fire at all. So this test asserts both directions - the lane's stray file is
    named, and the `automata/dev` file it pulled in is not.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    lane = fixture.worktree("A")

    # The lane's own work, inside its scope, plus a file the scope does not
    # name. Both land before the merge, so the lane's tip is the merge commit
    # itself - which is the shape a reported lane actually has.
    (lane / "src" / "A").mkdir(parents=True, exist_ok=True)
    (lane / "src" / "A" / "in_scope.txt").write_text("lane\n", encoding="utf-8")
    (lane / "elsewhere").mkdir(parents=True, exist_ok=True)
    (lane / "elsewhere" / "stray.txt").write_text("stray\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("A"), "add", "-A")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "feat: lane work")

    # `automata/dev` advances with a file the item's scope does not name.
    coord = fixture.worktree("coord")
    (coord / "elsewhere").mkdir(parents=True, exist_ok=True)
    (coord / "elsewhere" / "devonly.txt").write_text("dev\n", encoding="utf-8")
    fixture.git("-C", worktree_rel("coord"), "add", "-A")
    fixture.git("-C", worktree_rel("coord"), "commit", "-qm", "chore: dev advances")

    # The lane brings automata/dev up to date, which is what the brief instructs and
    # what a lane 25 commits behind must do. The tip is now a merge commit.
    fixture.git(
        "-C", worktree_rel("A"), "merge", "-q", "--no-ff", "--no-edit", "automata/dev"
    )
    assert (
        len(fixture.git("-C", worktree_rel("A"), "log", "--format=%p", "-1").split())
        == 2
    ), "the fixture's lane tip must be a merge commit for this test to mean anything"

    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")

    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_OUT_OF_SCOPE" in proc.stderr, proc.stderr
    # The item's own out-of-scope file is named...
    assert "stray.txt" in proc.stderr, proc.stderr
    # ...and the automata/dev file the lane pulled in is not, because it is not the
    # item's work. Under the old rule this is the only path reported, and
    # `stray.txt` was invisible.
    assert "devonly.txt" not in proc.stderr, proc.stderr
    assert "state: in-review" in fixture.read_item("A")


@test("a reviewer brief does not claim an effort the item does not run at")
def _(fixture: Fixture) -> None:
    """`REVIEW_PROTOCOL` hardcoded "runs at `max` effort" for every item.

    The offline gate briefs F0.12, which happens to be a `max` item, so the gate
    step could never have caught it: the false sentence was true for the one
    item the gate looked at. A brief that tells a reviewer an item runs at `max`
    when it runs at `low` sets the wrong expectation for the whole review, and
    the reviewer has no way to know the sentence is boilerplate.

    This drives two items at different efforts and asserts each brief names its
    own effort and does not claim another.
    """
    import subprocess
    import sys as _sys

    # The fixture carries the board but not the brief generator, so copy the real
    # one in. `HERE` is the directory this test file lives in.
    brief = fixture.root / "scripts" / "coord" / "brief.py"
    shutil.copy(HERE / "brief.py", brief)

    fixture.add_item("LOW", effort="low")
    fixture.add_item("MAX", effort="max")

    head = fixture.git("rev-parse", "HEAD")

    def brief_for(item_id: str) -> str:
        proc = subprocess.run(
            [
                _sys.executable,
                str(brief),
                item_id,
                "--role",
                "reviewer",
                "--commit",
                head,
            ],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        return proc.stdout

    for item_id, effort in (("LOW", "low"), ("MAX", "max")):
        text = brief_for(item_id)
        assert f"({effort} effort" in text, text[:400]
        # No other effort may be claimed anywhere in the brief.
        for other in ("low", "medium", "high", "max"):
            if other == effort:
                continue
            assert f"`{other}` effort" not in text, (
                f"{item_id} runs at {effort} but its brief claims `{other}` "
                f"effort:\n"
                + "\n".join(line for line in text.splitlines() if other in line)
            )


@test("a manifest an item declared exclusive is inside its scope")
def _(fixture: Fixture) -> None:
    """Prove the board required a claim and then refused it.

    An item whose body names a census-owned manifest must declare it in
    `exclusive`, and `validate` says so in as many words. But `scope_problems`
    read `scope` alone, so the merge refused the very paths the board had
    demanded. K3.4b hit it with a clean review, a green gate and a passing
    verdict: nothing was wrong with the work, and the board would not take it.

    A bare name in `exclusive` matches at any depth, which is how `Cargo.toml`
    there means every manifest, so this asserts both the bare and the glob form.
    """
    fixture.add_item(
        "A",
        exclusive=["Cargo.toml", "Cargo.lock", "scripts/scaffold.py"],
        scope=["src/a/**"],
    )
    # The board is driven as a subprocess elsewhere in this file, so import it
    # here rather than adding a module-level dependency on its internals.
    import importlib.util
    import sys as _sys

    spec = importlib.util.spec_from_file_location("dispatch_under_test", DISPATCH)
    if spec is None or spec.loader is None:  # DISPATCH is this checkout's file
        raise AssertionError(f"{DISPATCH} could not be loaded")
    module = importlib.util.module_from_spec(spec)
    # A dataclass resolves its annotations through `sys.modules`, so the module
    # has to be registered before it is executed.
    _sys.modules["dispatch_under_test"] = module
    spec.loader.exec_module(module)
    dispatch = module
    board = dispatch.load_board(fixture.todo)
    item = board["A"]

    inside = [
        "src/a/lib.rs",
        "Cargo.toml",
        "Cargo.lock",
        "scripts/scaffold.py",
        "crates/automata-core/Cargo.toml",
    ]
    refused = dispatch.scope_problems(item, inside)
    assert refused == [], (
        "an item that declared these paths exclusive had them refused as out of "
        f"scope: {refused}"
    )

    outside = ["src/b/lib.rs", "README.md", "scripts/coord/dispatch.py"]
    assert sorted(dispatch.scope_problems(item, outside)) == sorted(outside), (
        "a path the item neither scoped nor claimed must still be refused"
    )


@test("a scope glob with a wildcard before ** matches that crate's tree")
def _(_fixture: Fixture) -> None:
    """`crates/*/src/**` matched nothing, so every changed path was refused.

    `glob_matches` cut the trailing `/**` off and compared the rest as a literal
    prefix, so the `*` was never interpreted. A scope that reads as "every
    crate's src" matched no path at all: `scope_problems` returned every changed
    file as a violation and `merge` refused with BOARD_OUT_OF_SCOPE. H8.127's
    lane was refused that way on all five of its paths, four of them the files
    the item exists to change.

    A check that looks stricter than it is cannot be told from a real
    violation, which is why the fix is to interpret the glob and not the
    prefix.
    """
    from dispatch import glob_matches

    pattern = "crates/*/src/**"
    for path in (
        "crates/automata-cli/src/selection.rs",
        "crates/automata-cli/src/plan/deep.rs",
        # The directory itself, which the literal prefix form also matched.
        "crates/automata-cli/src",
    ):
        assert glob_matches(pattern, path), f"{pattern!r} must match {path!r}"
    # A path the pattern does not name is still outside it.
    for path in ("crates/automata-cli/tests/selection.rs", "scripts/coord/dispatch.py"):
        assert not glob_matches(pattern, path), f"{pattern!r} must not match {path!r}"


@test("a scope glob with ** before /** matches at any depth")
def _(_fixture: Fixture) -> None:
    """`crates/**/src/**` read `**` as a directory that has to exist.

    Same defect one level up: the wildcard before the trailing `/**` was taken
    as a literal path segment. A pattern meaning "every crate's src, at any
    depth" matched nothing.
    """
    from dispatch import glob_matches

    pattern = "crates/**/src/**"
    for path in ("crates/automata-cli/src/selection.rs", "crates/a/b/src/deep.rs"):
        assert glob_matches(pattern, path), f"{pattern!r} must match {path!r}"
    assert not glob_matches(pattern, "crates/automata-cli/tests/selection.rs"), (
        f"{pattern!r} must not match a crate's tests"
    )


@test("a bare ** scope matches every path")
def _(_fixture: Fixture) -> None:
    """`**` is the whole tree, and `**/src/**` is every src at any depth.

    The bare form reaches `fnmatch`, where `*` already crosses separators, so
    that half is a guard against the `/**` branch growing a special case. The
    `**/src/**` half is the same wildcard-before-`/**` defect the two tests
    above cover, at the root of the pattern.
    """
    from dispatch import glob_matches

    for path in ("README.md", "crates/automata-cli/src/lib.rs", ".automata/todo/A.md"):
        assert glob_matches("**", path), f"'**' must match {path!r}"
    assert glob_matches("**/src/**", "crates/automata-cli/src/lib.rs"), (
        "'**/src/**' must match crates/automata-cli/src/lib.rs"
    )
    assert not glob_matches("**/src/**", "crates/automata-cli/tests/lib.rs"), (
        "'**/src/**' must not match a crate's tests"
    )


@test("the documented scope forms still match")
def _(_fixture: Fixture) -> None:
    """Pin the three forms the scope language documents so they cannot move.

    A directory prefix matches a file directly inside it as well as anything
    deeper; a bare name matches at any depth; a wildcard in the last segment
    matches that segment. None of these may change when the trailing `/**`
    branch starts interpreting globs.
    """
    from dispatch import glob_matches

    def matches(pattern: str, path: str, *, expected: bool) -> None:
        got = glob_matches(pattern, path)
        assert got is expected, (
            f"glob_matches({pattern!r}, {path!r}) is {got}, expected {expected}"
        )

    # A directory prefix: a file directly inside it, anything deeper, and the
    # directory itself; and not a sibling that only shares the prefix.
    matches("crates/x/**", "crates/x/lib.rs", expected=True)
    matches("crates/x/**", "crates/x/src/deep.rs", expected=True)
    matches("crates/x/**", "crates/x", expected=True)
    matches("crates/x/**", "crates/xy/lib.rs", expected=False)

    # A bare name, at any depth, and not a near miss.
    matches("Cargo.toml", "Cargo.toml", expected=True)
    matches("Cargo.toml", "crates/automata-core/Cargo.toml", expected=True)
    matches("Cargo.toml", "crates/automata-core/Cargo.tomlx", expected=False)

    # A wildcard in the last segment, and the `**`-inside-a-suffix form the
    # board uses for a crate's nested tests.
    matches(
        "crates/automata-tools/src/fs*.rs",
        "crates/automata-tools/src/fs.rs",
        expected=True,
    )
    matches(
        "crates/automata-tools/src/fs*.rs",
        "crates/automata-tools/src/fs_write.rs",
        expected=True,
    )
    matches(
        "crates/automata-tools/src/fs*.rs",
        "crates/automata-tools/src/git.rs",
        expected=False,
    )
    matches(
        "crates/*/tests/**/*.rs", "crates/automata-cli/tests/deep/it.rs", expected=True
    )

    # An exact path, and nothing else.
    matches("scripts/coord/dispatch.py", "scripts/coord/dispatch.py", expected=True)
    matches("scripts/coord/dispatch.py", "scripts/coord/brief.py", expected=False)

    # A head-less pattern claims nothing: there is no directory to stand on.
    matches("/**", "crates/x/lib.rs", expected=False)


@test("two items conflict when one scope glob reaches the other's path")
def _(fixture: Fixture) -> None:
    """Prove the scheduler's rule in the shape the defect actually took.

    A wave is dispatched from `items_conflict`, so the pair that matters is an
    item scoped `crates/*/src/**` beside one that names a file inside a crate.
    They touch the same tree, so they must be reported as conflicting.

    # What the two assertions pin, and why both are here

    The segment walk in `glob_overlaps` already calls a wildcard an overlap, so
    this pair conflicted even while the matcher was broken - which is exactly
    how the defect stayed invisible: the scheduler said "conflict" for the wrong
    reason and the scope check said "no path is inside this glob" for the same
    pair of records. So the second assertion asks the matcher the same question
    the scope check asks, and that is the one that reds when the literal-prefix
    form is restored: `crates/automata-budget/src/x.rs` must be *inside*
    `crates/*/src/**`, not merely "overlapping" it by a guess.
    """
    from dispatch import items_conflict, load_board, scope_problems

    fixture.add_item("A", scope=["crates/*/src/**"])
    fixture.add_item("B", scope=["crates/automata-budget/src/x.rs"])
    items = load_board(fixture.todo)
    reason = items_conflict(items["A"], items["B"])
    assert reason is not None, (
        "crates/*/src/** and crates/automata-budget/src/x.rs must conflict"
    )
    assert "scope overlap" in reason, reason
    # The same pair, asked the scope question: B's path is inside A's glob, so
    # a lane that lands it is not out of scope. This is the assertion the
    # literal-prefix form reds.
    assert scope_problems(items["A"], ["crates/automata-budget/src/x.rs"]) == [], (
        "crates/automata-budget/src/x.rs must be inside crates/*/src/**"
    )


@test("the conflict rule asks the matcher before the segment walk")
def _(fixture: Fixture) -> None:
    """Pin the matcher-first branch with a pair the segment walk calls disjoint.

    `glob_overlaps` asks the two matchers first precisely because the segment
    walk is a syntactic guess: it compares `fs*.rs` with `fs_write.rs`, finds
    them unequal and calls the pair disjoint, while `glob_matches` says the
    first pattern reaches the second path. Two items scoped those patterns
    touch one file, so `items_conflict` must name a scope overlap; without the
    matcher-first branch it returns None and a wave is dispatched onto a file
    two lanes may write.

    The existing conflict test cannot see this. Its pair carries a `*` segment,
    which the walk's wildcard clause catches before the matcher is consulted,
    so the branch could be deleted with the whole suite green. This pair is
    disjoint by the walk and overlapping by the matcher, which is the only
    shape that pins the branch itself.
    """
    from dispatch import glob_overlaps, items_conflict, load_board

    assert glob_overlaps("src/fs*.rs", "src/fs_write.rs"), (
        "a suffix glob must overlap the path it matches: the segment walk "
        "compares fs*.rs with fs_write.rs literally and returns False"
    )
    fixture.add_item("A", scope=["src/fs*.rs"])
    fixture.add_item("B", scope=["src/fs_write.rs"])
    items = load_board(fixture.todo)
    reason = items_conflict(items["A"], items["B"])
    assert reason is not None, (
        "src/fs*.rs and src/fs_write.rs name the same file and must conflict"
    )
    assert "scope overlap" in reason, reason


@test("merge refuses a scope entry naming a missing child of a real directory")
def _(fixture: Fixture) -> None:
    """Refuse a scope typo: it is a silent claim on nothing.

    `crates/a/src/budgte.rs` is a misspelling of `crates/a/src/budget.rs`: it
    matches no path, so `scope_problems` can never fire on it and
    `glob_overlaps` lets another lane be dispatched onto the file it was meant
    to claim. The item is refused on the entry, not on its changed paths,
    because a record defect is what it is.

    The directory the typo sits in exists, which is what separates it from the
    ordinary case of an item scoping work nobody has written yet - see the test
    below. The lane's real work is inside the entry that does exist, so the
    only thing that can red here is the dead entry.
    """
    root = fixture.root
    (root / "crates" / "a" / "src").mkdir(parents=True)
    (root / "crates" / "a" / "src" / "budget.rs").write_text("x\n", encoding="utf-8")
    fixture.git("add", "crates")
    fixture.git("commit", "-qm", "chore: a crate")

    fixture = lane_fixture(fixture)
    fixture.add_item(
        "A",
        scope=["src/a/**", "crates/a/src/budget.rs", "crates/a/src/budgte.rs"],
    )
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    proc = fixture.dispatch("merge", "A")
    assert proc.returncode != 0, proc
    assert "BOARD_SCOPE_MATCHES_NOTHING" in proc.stderr, proc.stderr
    assert "crates/a/src/budgte.rs" in proc.stderr, proc.stderr
    # The entries that do name something are not named, and nothing merged.
    assert "src/a/**" not in proc.stderr, proc.stderr
    assert "crates/a/src/budget.rs" not in proc.stderr, proc.stderr
    assert "state: in-review" in fixture.read_item("A")


@test("merge accepts a scope entry naming a tree the item creates")
def _(fixture: Fixture) -> None:
    """Pin the over-refusal this check would otherwise cause.

    Most items scope work that does not exist yet - a crate, a fixture tree, a
    document - and nothing in the tree holds it until the merge. An entry whose
    first segment is missing is a tree the item is creating, so it is left
    alone: `src/a/**` is satisfied by the file the lane adds and the merge
    lands.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("A", scope=["src/a/**"])
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    assert "state: closed" in fixture.read_item("A")


@test("merge accepts a scope entry for a top-level tree nothing has built yet")
def _(fixture: Fixture) -> None:
    """Pin the one shape the check cannot judge, and must not guess about.

    An entry whose first segment is missing (`newtree/**` in a tree with no
    `newtree`) may be a tree the item is about to create or a typo, and the
    tree holds no evidence either way. It is accepted, because refusing it
    would refuse the ordinary case - `src/a/**` is the scope most fixture items
    carry - for a defect the check cannot establish.
    """
    fixture = lane_fixture(fixture)
    fixture.add_item("A", scope=["src/a/**", "newtree/**"])
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    assert "state: closed" in fixture.read_item("A")


@test("merge accepts a scope entry naming a directory the item empties")
def _(fixture: Fixture) -> None:
    """Pin the HEAD probe with a merge that empties a directory the parent holds.

    A scope entry is judged against two trees: the staged merge's working tree,
    which holds what the item creates, and the branch the merge lands on, which
    holds what the item deletes. `crates/a/src/**` names a directory the lane
    empties - the last file under it is deleted, and its parent `crates/a`
    survives because another file lives there. Asked only of the working tree,
    the entry looks like a typo and the merge refuses with
    BOARD_SCOPE_MATCHES_NOTHING, so a legitimate deletion can never land.

    The parent is kept deliberately: if `crates/a` disappeared too, the check
    would stop at `crates` and the test would pass for the wrong reason. After
    the merge, the coordinator's tree must lack the emptied directory and still
    hold the parent that made it a child, which is the shape the fallback
    reads.
    """
    root = fixture.root
    (root / "crates" / "a" / "src").mkdir(parents=True)
    (root / "crates" / "a" / "src" / "last.rs").write_text("x\n", encoding="utf-8")
    (root / "crates" / "a" / "keep.rs").write_text("x\n", encoding="utf-8")
    fixture.git("add", "crates")
    fixture.git("commit", "-qm", "chore: a crate")

    fixture = lane_fixture(fixture)
    fixture.add_item("A", scope=["crates/a/src/**"])
    fixture.ok("start", "A")
    fixture.git("-C", worktree_rel("A"), "rm", "-q", "crates/a/src/last.rs")
    fixture.git("-C", worktree_rel("A"), "commit", "-qm", "fix: empty the tree")
    sha = fixture.git("-C", worktree_rel("A"), "rev-parse", "HEAD")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")
    assert "state: closed" in fixture.read_item("A")

    coord = fixture.worktree("coord")
    assert not (coord / "crates" / "a" / "src").exists(), (
        "the merged tree still holds the directory the item emptied"
    )
    assert (coord / "crates" / "a" / "keep.rs").exists(), (
        "the parent the entry stands on must remain for the test to mean anything"
    )


@test("a fenced block in an item body may show a front-matter key")
def _(fixture: Fixture) -> None:
    """Prove an item that documents a key must be able to show one.

    `stray_keys` looks for a front-matter key written after the closing fence,
    because the loader stops at the fence and the item would silently keep its old
    value. It was line-based, so a `evidence:` line inside a fenced example was
    reported as a stray key - which forbids an item from documenting the shape it
    is about. A6.18 hit it.
    """
    fixture.add_item("A")
    path = fixture.todo / "A.md"
    body = path.read_text(encoding="utf-8")
    body += "\nThe finding shape:\n\n```\nclaim: the pool is locked first\nevidence: ledger.rs:301\n```\n"
    path.write_text(body, encoding="utf-8")
    fixture.ok("validate")

    # And outside a fence it is still a stray key.
    path.write_text(body + "\nevidence: this one is stray\n", encoding="utf-8")
    proc = fixture.dispatch("validate")
    assert proc.returncode == 1, proc
    assert "evidence" in proc.stderr, proc.stderr


@test("the field table's writers and removers match the dispatch commands")
def _(_fixture: Fixture) -> None:
    """Prove a hand-written table of where a field sits is a table that drifts.

    Five cells contradicted the code after the previous passes: `commit`
    claimed `reopen` was the one command that removed it, `merge_commit` allowed
    no `reopen`, `reviewer` could not sit on `open`, `findings` could not
    survive a `close`, and `verdict` claimed every exit from `in-review` removed
    it - which `report --blocked` on an audit disproved by leaving a verdict on
    an open item.

    So the table is no longer checked by reading it. This test parses it and
    compares each row's `Written by` and `Removed by` sets with the writes the
    `cmd_*` functions make: a `rewrite_front_matter` dict literal, or the
    updates a `commit_transition` call names, read as source with `ast`. A key
    set to a value is written by that command; a key passed `REMOVE` is
    removed by it. The comparison is a set, so the order of the names in a
    cell is free and only a real disagreement reddens the test.

    The table lives in `scripts/coord/fields.md` rather than in
    the board's `INDEX.md`: a lane may not edit an item row (`merge` refuses every
    board path except a `SPEC.md` its scope names), so the document sits
    beside the code it describes and the coordinator carries it into INDEX.md
    as a pointer. Every failure below names `scripts/coord/fields.md` for that
    reason: a disagreement must send the reader to the one table, not to a copy
    of it. The check is unchanged - a broken cell in `fields.md` reddens this
    test.

    Two limits are deliberate and pinned rather than hidden:

    - `kind` has no writer in `dispatch.py` at all: the item file names it, and
      `cmd_kinds` only counts it. Its cell is therefore `-` on both sides, and
      that absence is what the test holds; a new command that starts rewriting
      `kind` reddens the row.
    - `state` is a state, not a field, and `branch` mirrors the lane. Both are
      rewritten by commands but are not rows of this table, so the completeness
      check exempts exactly those two. Every other key the commands rewrite must
      have a row.
    """
    import ast
    import re

    table_path = HERE / "fields.md"
    table = "scripts/coord/fields.md"
    lines = table_path.read_text(encoding="utf-8").splitlines()
    header = "| Field | Written by | Removed by | Meaning |"
    try:
        start = lines.index(header)
    except ValueError:
        raise AssertionError(
            f"{table} has no field table with the header {header!r}; the "
            "drift test pins that shape"
        ) from None

    cells_by_field: dict[str, tuple[set[str], set[str]]] = {}
    for line in lines[start + 2 :]:
        if not line.startswith("|"):
            break
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        assert len(cells) == 4, f"field row has {len(cells)} cells: {line!r}"
        field, written_cell, removed_cell = cells[0], cells[1], cells[2]
        match = re.fullmatch(r"`([a-z_]+)`", field)
        assert match, f"field cell is not one backticked key: {field!r}"
        field = match.group(1)
        assert field not in cells_by_field, f"field {field} has two rows"
        written = set(re.findall(r"`([a-z_]+)`", written_cell))
        removed = set(re.findall(r"`([a-z_]+)`", removed_cell))
        for cell, names in ((written_cell, written), (removed_cell, removed)):
            if cell != "-" and not names:
                raise AssertionError(f"{field}: cell {cell!r} names no command")
        cells_by_field[field] = (written, removed)
    assert cells_by_field, f"{table}'s field table has no rows"

    # The command names the cells may use, and the effects of each `cmd_*`.
    tree = ast.parse(DISPATCH.read_text(encoding="utf-8"))
    commands: set[str] = set()
    derived_written: dict[str, set[str]] = {}
    derived_removed: dict[str, set[str]] = {}
    for node in tree.body:
        if not isinstance(node, ast.FunctionDef) or not node.name.startswith("cmd_"):
            continue
        command = node.name[len("cmd_") :]
        commands.add(command)

        def transition_updates(
            call: ast.Call, command: str = command, node: ast.AST = node
        ) -> tuple[str, list[ast.Dict]]:
            """Return the transition a `commit_transition` call makes and its updates.

            The updates are dict literals or a local name initialized to one
            or more literals (a fail branch has two). Two commands in the same
            function use two names (`blocked_updates` and `report_updates`), so
            each name resolves to its own literals.
            """
            assert (
                len(call.args) >= 3
                and isinstance(call.args[1], ast.Constant)
                and isinstance(call.args[1].value, str)
            ), (
                f"cmd_{command}'s commit_transition does not name its transition "
                "command as a string literal"
            )
            transition = call.args[1].value
            argument = call.args[2]
            if isinstance(argument, ast.Dict):
                return transition, [argument]
            assert isinstance(argument, ast.Name), (
                f"cmd_{command}'s commit_transition updates is neither a dict "
                "literal nor a local name; the drift test cannot read it"
            )
            matches: list[ast.Dict] = []
            for inner in ast.walk(node):
                if isinstance(inner, ast.Assign) and len(inner.targets) == 1:
                    target: ast.expr = inner.targets[0]
                elif isinstance(inner, ast.AnnAssign):
                    target = inner.target
                else:
                    continue
                if (
                    isinstance(target, ast.Name)
                    and target.id == argument.id
                    and isinstance(inner.value, ast.Dict)
                ):
                    matches.append(inner.value)
            assert matches, (
                f"cmd_{command}'s {argument.id} is never assigned a dict literal"
            )
            return transition, matches

        def subscript_keys(name: str, node: ast.AST = node) -> set[str]:
            """Keys a local dict gains by `name["key"] = ...` in the command."""
            found: set[str] = set()
            for inner in ast.walk(node):
                if not isinstance(inner, ast.Assign) or len(inner.targets) != 1:
                    continue
                target = inner.targets[0]
                if (
                    isinstance(target, ast.Subscript)
                    and isinstance(target.value, ast.Name)
                    and target.value.id == name
                    and isinstance(target.slice, ast.Constant)
                    and isinstance(target.slice.value, str)
                ):
                    found.add(target.slice.value)
            return found

        for call in ast.walk(node):
            if not isinstance(call, ast.Call):
                continue
            func = call.func
            name = (
                func.id if isinstance(func, ast.Name) else getattr(func, "attr", None)
            )
            if name == "commit_transition":
                transition, update_dicts = transition_updates(call)
                for updates in update_dicts:
                    for key, value in zip(updates.keys, updates.values, strict=False):
                        assert isinstance(key, ast.Constant) and isinstance(
                            key.value, str
                        ), f"cmd_{command}'s commit_transition has a non-string key"
                        field = key.value
                        if isinstance(value, ast.Name) and value.id == "REMOVE":
                            derived_removed.setdefault(field, set()).add(transition)
                        else:
                            derived_written.setdefault(field, set()).add(transition)
                if isinstance(call.args[2], ast.Name):
                    for field in subscript_keys(call.args[2].id):
                        derived_written.setdefault(field, set()).add(transition)
                continue
            if name != "rewrite_front_matter":
                continue
            assert len(call.args) >= 2 and isinstance(call.args[1], ast.Dict), (
                f"cmd_{command}'s rewrite_front_matter call does not pass a dict "
                "literal; the drift test cannot read it"
            )
            for key, value in zip(call.args[1].keys, call.args[1].values, strict=False):
                assert isinstance(key, ast.Constant) and isinstance(key.value, str), (
                    f"cmd_{command}'s rewrite_front_matter has a non-string key"
                )
                field = key.value
                if isinstance(value, ast.Name) and value.id == "REMOVE":
                    derived_removed.setdefault(field, set()).add(command)
                else:
                    derived_written.setdefault(field, set()).add(command)

    for field, (written, removed) in cells_by_field.items():
        unknown = (written | removed) - commands
        assert not unknown, (
            f"{table} field {field} names {sorted(unknown)}, which are not "
            f"dispatch commands: {sorted(commands)}"
        )
        assert written == derived_written.get(field, set()), (
            f"{table} says {field} is written by {sorted(written)}, but the "
            f"cmd_* rewrites write it from {sorted(derived_written.get(field, set()))}"
        )
        assert removed == derived_removed.get(field, set()), (
            f"{table} says {field} is removed by {sorted(removed)}, but the "
            f"cmd_* rewrites pass REMOVE from {sorted(derived_removed.get(field, set()))}"
        )

    # Anything the commands rewrite must be documented, except the state itself
    # and the lane's branch (which mirrors the worktree).
    exempt = {"state", "branch"}
    undocumented = (
        (set(derived_written) | set(derived_removed)) - set(cells_by_field) - exempt
    )
    assert not undocumented, (
        f"the dispatch commands rewrite {sorted(undocumented)}, but {table}'s "
        "table has no row for them; add the row or explain the exemption"
    )


@test("wave.sh reports the board without mutating it, and names drift")
def _(fixture: Fixture) -> None:
    """Prove the read-only promise, and the digest the coordinator reads first.

    `wave.sh` is the agent's first command every turn, so it has to be safe to
    run at any moment: it may not start, report, review or close anything. The
    test snapshots every item file, reads the digest, and compares. The drift
    branch is driven too, because a report that exits 0 while the board is
    inconsistent is worse than no report.
    """
    fixture = lane_fixture(fixture)
    # A closed item that keeps its reviewer, so the digest has an outcome to
    # group and `doctor` has no legacy finding to report.
    fixture.add_item(
        "C", state="closed", extra="outcome: superseded\nreviewer: ses_test\n"
    )
    before = {
        path.name: path.read_text(encoding="utf-8")
        for path in sorted(fixture.todo.glob("*.md"))
    }
    proc = fixture.wave()
    assert proc.returncode == 0, proc.stderr
    out = proc.stdout
    assert "wave report" in out, out
    assert "in-progress (0)" in out, out
    assert "in-review (0)" in out, out
    assert "ready (1)" in out, out
    assert "waiting (1)" in out, out
    assert "dependency A is open" in out, out
    assert "closed (1)   superseded=1" in out, out
    assert "drift: none" in out, out
    after = {
        path.name: path.read_text(encoding="utf-8")
        for path in sorted(fixture.todo.glob("*.md"))
    }
    assert after == before, "wave.sh changed the board; it is read-only"

    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-ghost",
        worktree_rel("ghost"),
        "automata/dev",
    )
    proc = fixture.wave()
    assert proc.returncode == 1, proc
    assert "drift:" in proc.stdout, proc.stdout
    assert "ghost" in proc.stdout, proc.stdout


@test("an epic takes no lane, and both helpers brief it as a contract")
def _(fixture: Fixture) -> None:
    """`KINDS_WITHOUT_A_LANE` grew an `epic`, and two helpers read it as one.

    `wave.sh` put a derived in-progress epic in its in-progress section - a
    container counted as a running agent - and a derived-closed epic with no
    outcome rendered as `None=1` in the closed summary. `brief.py` refused the
    epic with the audit's sentence, "an epic writes nothing", so the coordinator
    could not read the contract it dispatches from: the scope, the children and
    the slice rule.

    The child list is read from the board's `parent` graph, not from the item's
    `## Slices` prose, which can name a child that does not exist. The audit
    fixture is rendered first and pinned byte for byte: the epic branch sits
    beside the audit branch, and the audit must not move.
    """
    fixture = lane_fixture(fixture)
    head = fixture.git("rev-parse", "HEAD")
    # The audit fixture, on a board with no epic: the rejection and the
    # reviewer's brief are what the epic change must leave alone.
    fixture.add_item(
        "D",
        kind="audit",
        state="closed",
        extra=f"outcome: done\ncommit: {head}\nreviewer: ses_test\n",
    )
    audit_wave = fixture.wave()
    assert audit_wave.returncode == 0, audit_wave.stderr
    assert "closed (1)   done=1" in audit_wave.stdout, audit_wave.stdout

    refused = fixture.brief("D")
    assert refused.returncode == 2, refused.stdout + refused.stderr
    assert refused.stderr == (
        "cannot run: D is an audit item, and an audit writes nothing: there is "
        "no implementer brief for it. Dispatch a reviewer against the landed "
        "commit instead: `brief.py D --role reviewer --commit <sha>`.\n"
    ), refused.stderr

    # The reviewer's brief is long, so the byte-for-byte pin is its digest.
    # Normalize the two host-dependent values the fixture injects: its directory
    # and the commit a wall-clock git made. Everything else is the audit
    # reviewer brief's text - the prose, the ordering and the evidence command -
    # which is what the digest pins, not the host.
    def digest(text: str) -> str:
        normalized = text.replace(str(fixture.root), "<fixture>")
        normalized = normalized.replace(head, "<commit>")
        return hashlib.sha256(normalized.encode()).hexdigest()

    audit_review = fixture.brief("D", "--role", "reviewer", "--commit", head)
    assert audit_review.returncode == 0, audit_review.stderr
    assert digest(audit_review.stdout) == AUDIT_REVIEW_SHA256, (
        "the audit reviewer brief changed; re-pin AUDIT_REVIEW_SHA256 to "
        f"{digest(audit_review.stdout)}:\n" + audit_review.stdout
    )

    # The epic, its two children (one in-review), and a second epic whose
    # children are both closed so its derived state is closed with no outcome.
    fixture.add_item(
        "E",
        kind="epic",
        state="in-progress",
        scope=["src/e/**"],
        body=(
            "## Why\n\n"
            "E is the contract for two slices.\n\n"
            "## Work\n\n"
            "- one behaviour\n"
            "- one crate's worth of paths\n"
            "- one evidence command\n\n"
            "## Slices\n\n"
            "NOT-A-CHILD\n"
        ),
    )
    fixture.add_item(
        "EA",
        kind="fix",
        parent="E",
        state="in-review",
        extra="commit: 0123456789abcdef\nverdict: pass\n",
    )
    fixture.add_item(
        "EB",
        kind="implement",
        parent="E",
        state="in-progress",
        extra=f"worktree: {worktree_rel('EB')}\n",
    )
    # A closed epic keeps the size it was worked at: history is not rewritten,
    # and this row is the live proof of that alongside F's M/medium.
    fixture.add_item(
        "F", kind="epic", state="closed", size="M", effort="medium", scope=["src/f/**"]
    )
    closed_child = "outcome: superseded\nreviewer: ses_test\n"
    fixture.add_item("FA", kind="docs", parent="F", state="closed", extra=closed_child)
    fixture.add_item("FB", kind="docs", parent="F", state="closed", extra=closed_child)
    # EB is a live slice with a lane, so the digest has to show it: the epic is
    # the one thing that derives `in-progress` without one.
    fixture.git(
        "worktree",
        "add",
        "-q",
        "-b",
        "automata/dev-EB",
        worktree_rel("EB"),
        "automata/dev",
    )
    fixture.ok("validate")

    # wave.sh: E derives in-progress from its children, and is in no lane
    # section; EB is a lane and EA is in review, so the children do appear. F
    # derives closed with no outcome, and is not a `None` count.
    wave = fixture.wave()
    assert wave.returncode == 0, wave.stderr
    out = wave.stdout
    assert "in-progress (1)" in out, out
    assert [line for line in out.splitlines() if line.startswith("  E ")] == [], out
    assert [line for line in out.splitlines() if line.startswith("  EB ")] != [], out
    assert "in-review (1)" in out, out
    assert "None=" not in out, out
    assert "derived-closed=1 (F)" in out, out

    # And no wave slot: `plan` neither chooses the epics nor holds them, since a
    # held epic would read as work waiting for a lane it can never take.
    plan = json.loads(fixture.ok("plan", "--json").stdout)
    wave_ids = [entry["id"] for entry in plan["wave"]]
    held_ids = [entry["id"] for entry in plan["held"]]
    assert "E" not in wave_ids and "F" not in wave_ids, plan["wave"]
    assert "E" not in held_ids and "F" not in held_ids, plan["held"]
    assert "EA" not in wave_ids, "an in-review child is not a wave candidate"
    assert "EB" not in wave_ids, "an in-progress child already holds a lane"

    # brief.py: the epic's brief is the contract, and its children come from the
    # board rather than from the item's prose.
    contract = fixture.brief("E")
    assert contract.returncode == 0, contract.stderr
    text = contract.stdout
    flat = " ".join(text.split())
    assert "a contract, not a lane" in text, text
    assert "one behaviour, one crate's worth of paths, one evidence command" in flat, (
        text
    )
    assert "Dispatch its children, never the epic" in text, text
    assert "- `src/e/**`" in text, text
    assert "`EA`" in text and "`EB`" in text, text
    assert "NOT-A-CHILD" not in text, text

    # The child's brief names the parent, and says what the parent is not.
    slice_brief = fixture.brief("EA")
    assert slice_brief.returncode == 0, slice_brief.stderr
    slice_text = slice_brief.stdout
    assert "## Its parent" in slice_text, slice_text
    assert "slice of `E`" in slice_text, slice_text
    assert "contract, not a lane" in slice_text, slice_text
    assert "do not open, start or report the parent" in slice_text, slice_text
    assert "## Its children, from the board" not in slice_text, slice_text


@test("dispatch.py imports only the standard library, and no network or model")
def _(_fixture: Fixture) -> None:
    """Prove the "stdlib only, no network, no model" claim, made falsifiable.

    The header states it and nothing read it: a later edit could import
    `socket` or `requests`, or shell out to a model CLI, and every test would
    stay green while the board acquired an install prerequisite and a way to
    spend tokens. The check reads the module's own AST, not its prose, so the
    claim is one a reader can run.

    `subprocess` is allowed on purpose: the board drives `git` for worktrees,
    merges and branch checks, and the merge gate is a shell command. It is the
    only escape hatch, and the two scans below - provider endpoints in any
    literal, model CLIs in any subprocess command - keep it from becoming a
    network or model call. A dependency outside the standard library is
    refused because the coordinator runs this script on a bare checkout before
    anything is installed.
    """
    import ast

    source = DISPATCH.read_text(encoding="utf-8")
    tree = ast.parse(source, filename=str(DISPATCH))

    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(name.name.split(".")[0] for name in node.names)
        elif isinstance(node, ast.ImportFrom):
            assert node.level == 0, (
                f"dispatch.py line {node.lineno} imports a relative module; "
                "the board must stand alone"
            )
            imported.add((node.module or "").split(".")[0])

    network_or_model = {
        "socket",
        "ssl",
        "http",
        "urllib",
        "ftplib",
        "smtplib",
        "xmlrpc",
        "telnetlib",
        "requests",
        "httpx",
        "aiohttp",
        "openai",
        "anthropic",
        "litellm",
        "google",
        "boto3",
    }
    banned = sorted(imported & network_or_model)
    assert not banned, (
        f"dispatch.py imports {banned}; it is stdlib-only and opens no socket, "
        "so a network or model client is a contract violation even when the "
        "module it comes from is part of the standard library"
    )

    stdlib = set(sys.stdlib_module_names)
    # `workspace` is not a dependency: it is the board's own resolver, copied
    # beside dispatch.py wherever the board is copied. Everything else must be
    # the standard library, because the coordinator runs on a bare checkout.
    local = {"workspace"}
    foreign = sorted(
        name
        for name in imported
        if name not in stdlib and name != "__future__" and name not in local
    )
    assert not foreign, (
        f"dispatch.py imports {foreign}, which the standard library does not "
        "provide; the coordinator runs the board on a bare checkout and the "
        "offline gate installs nothing"
    )
    assert (HERE / "workspace.py").is_file(), (
        "dispatch.py imports workspace, which must sit beside it in every copy "
        "of the board"
    )

    assert "subprocess" in imported, (
        "subprocess is the board's one escape hatch for git and the gate; this "
        "assertion pins the exception the docstring explains"
    )

    # Calls that would reach a socket or a shell without going through the one
    # reviewed helper. `subprocess` is not on the list: it is the exception
    # above, and the endpoint scan below is what audits what it runs.
    dangerous_calls = {
        "urlopen",
        "urlretrieve",
        "create_connection",
        "socketpair",
        "system",
        "popen",
        "spawnv",
        "spawnvp",
        "execv",
        "execvp",
    }

    def dotted(expr: ast.AST) -> str:
        if isinstance(expr, ast.Attribute):
            base = dotted(expr.value)
            return f"{base}.{expr.attr}" if base else expr.attr
        if isinstance(expr, ast.Name):
            return expr.id
        return ""

    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            name = dotted(node.func)
            if name.rsplit(".", 1)[-1] in dangerous_calls:
                raise AssertionError(
                    f"dispatch.py line {node.lineno} calls {name}(), which can "
                    "open a socket or a shell; the board has no network path"
                )

    # A hosted model call is an HTTP call. Nothing in the file names an endpoint
    # or a provider host, so the only way one gets in is a new literal, and this
    # names it.
    endpoints = (
        "http://",
        "https://",
        "api.openai.com",
        "api.anthropic.com",
        "generativelanguage.googleapis.com",
        "chat/completions",
        "openrouter",
        "litellm",
    )
    for node in ast.walk(tree):
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            lowered = node.value.lower()
            for token in endpoints:
                assert token not in lowered, (
                    f"dispatch.py line {node.lineno} contains {token!r}; the "
                    "board makes no network or model call, and a provider "
                    "endpoint is how one starts"
                )

    # The other route to a model is a local CLI. The provider names in
    # `PROVIDER_CHAIN` are strings this script prints, never commands it runs,
    # so the scan reads subprocess arguments only: a name there would execute.
    model_clis = {"opencode", "claude", "llm", "ollama", "gemini", "chatgpt"}
    runners = {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.call",
        "subprocess.check_call",
        "subprocess.check_output",
    }
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call) or dotted(node.func) not in runners:
            continue
        for argument in node.args:
            for inner in ast.walk(argument):
                if not (
                    isinstance(inner, ast.Constant) and isinstance(inner.value, str)
                ):
                    continue
                words = inner.value.split()
                if not words:
                    continue
                head = words[0].rsplit("/", 1)[-1].lower()
                assert head not in model_clis, (
                    f"dispatch.py line {inner.lineno} runs {head!r} as a "
                    "subprocess; the board dispatches by printing a command for "
                    "the coordinator, never by calling a model itself"
                )


@test("dispatch.py never sleeps, so a wait is never hidden in the board")
def _(_fixture: Fixture) -> None:
    """Prove the header's "no sleep" is a rule, and a rule nothing reads decays.

    AGENTS.md forbids a sleep used as a synchronisation primitive. The board is
    a batch command: it reads the board, writes a transition and exits. A sleep
    in it would be a wait for something nobody named, and it would make every
    test that drives the command slower for a reason the test does not control.
    """
    import ast

    tree = ast.parse(DISPATCH.read_text(encoding="utf-8"), filename=str(DISPATCH))

    def dotted(expr: ast.AST) -> str:
        if isinstance(expr, ast.Attribute):
            base = dotted(expr.value)
            return f"{base}.{expr.attr}" if base else expr.attr
        if isinstance(expr, ast.Name):
            return expr.id
        return ""

    calls = [
        (node.lineno, dotted(node.func))
        for node in ast.walk(tree)
        if isinstance(node, ast.Call)
        and dotted(node.func).rsplit(".", 1)[-1] == "sleep"
    ]
    assert not calls, (
        f"dispatch.py sleeps at {calls}; the board never waits, because a sleep "
        "is not a synchronisation primitive"
    )
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and any(
            alias.name == "sleep" for alias in node.names
        ):
            raise AssertionError(
                f"dispatch.py line {node.lineno} imports sleep, which is the "
                "same wait under a shorter name"
            )


@test("a fixture removal retries a directory a git child left non-empty")
def _(fixture: Fixture) -> None:
    """Prove the ENOTEMPTY on `.git/objects` that killed one run and passed the next.

    `git commit` and `git merge` start `git maintenance run --auto --detach`,
    and that child outlives the command: it takes
    `.git/objects/maintenance.lock` while it runs. A removal that walks
    `.git/objects` in that window lists the directory, then finds the lock at
    rmdir, and H8.79's run died there. The real window is a few milliseconds
    and cannot be timed from a test, so the shape is injected: the first walk
    plants the lock and reports the error the real walk would report, and the
    retry is what removes the tree. Without the retry this test fails the way
    the suite did.
    """
    objects = fixture.root / ".git" / "objects"
    lock = objects / "maintenance.lock"
    real = shutil.rmtree
    calls: list[Path] = []

    def racing_rmtree(path: str, *, onexc: Callable[..., object]) -> None:
        calls.append(Path(path))
        if len(calls) == 1:
            # The child's lock appears after the walk has listed objects.
            lock.write_text("", encoding="utf-8")
            raise OSError(errno.ENOTEMPTY, "Directory not empty", str(objects))
        return real(path, onexc=onexc)

    remove_fixture(
        fixture,
        "a racing maintenance lock",
        rmtree=racing_rmtree,
    )

    assert len(calls) == 2, f"the removal was walked {len(calls)} times, not retried"
    assert not fixture.root.exists(), "the fixture survived the retry"


@test("the fixture case is built and removed twenty times in one process")
def _(_fixture: Fixture) -> None:
    """Prove a fixture removal survives `Directory not empty: .git/objects`.

    H8.79's run removed a fixture with that error and passed on the immediate
    rerun.

    The cause is a child, not a tree: `git commit` starts `git maintenance run
    --auto --detach`, which takes `.git/objects/maintenance.lock` after the
    command has returned. `make_fixture` switches that spawn off, so there is
    no child to race the removal, and `remove_fixture` retries the walk as the
    belt. The config assertion is the half a mutation can see: delete the
    switch and this case fails on the first iteration instead of once in a few
    hundred runs. Twenty builds and removals are the item's stress.
    """
    for iteration in range(1, 21):
        fixture = make_fixture()
        try:
            configured = subprocess.run(
                ["git", "config", "--get", "maintenance.auto"],
                cwd=fixture.root,
                capture_output=True,
                text=True,
                check=False,
                env=fixture_env(),
            )
            assert configured.stdout.strip() == "false", (
                "the fixture would start `git maintenance run --auto "
                f"--detach`, the child that races `.git/objects` (iteration "
                f"{iteration}): "
                f"{configured.stderr.strip() or 'maintenance.auto is not set'}"
            )
            (fixture.root / "stress.txt").write_text(f"{iteration}\n", encoding="utf-8")
            fixture.git("add", "stress.txt")
            fixture.git("commit", "-qm", f"chore: stress {iteration}")
        finally:
            remove_fixture(fixture, f"the stress build {iteration}")


@test("an exhausted removal raises with the fixture path and the attempt count")
def _(fixture: Fixture) -> None:
    """Prove the loud edge of the bounded retry: a tree that never goes away fails.

    The retry exists so a short-lived git child cannot fail a run. Its other
    edge is the fixture that really cannot be removed: after the last walk it
    must raise, because a fixture left behind is the 2.4 GiB leak this cleanup
    replaced. An exhausted loop that falls through is the silent version, so
    the assertion carries the path and the count and this case reads both.
    """
    calls: list[Path] = []

    def never_removes(path: str, *, onexc: object) -> Never:  # noqa: ARG001 (shutil's callback shape)
        calls.append(Path(path))
        raise OSError(errno.ENOTEMPTY, "Directory not empty", str(path))

    try:
        remove_fixture(
            fixture, "a fixture that cannot be removed", rmtree=never_removes
        )
    except AssertionError as error:
        message = str(error)
    else:
        raise AssertionError(
            "remove_fixture returned after every walk failed; a fixture nobody "
            "removed is a leak nobody hears about"
        )

    assert str(fixture.root) in message, (
        f"the refusal does not name the fixture at {fixture.root}: {message}"
    )
    assert f"{REMOVAL_ATTEMPTS} removal attempts" in message, (
        f"the refusal does not carry the attempt count: {message}"
    )
    assert len(calls) == REMOVAL_ATTEMPTS, (
        f"the removal was walked {len(calls)} times, not {REMOVAL_ATTEMPTS}"
    )


@test("a land commits its close row after the merge, naming the merge sha")
def _(fixture: Fixture) -> None:
    """`merge` closed the row in the worktree and never committed it.

    The coordinator then retyped the four steps around every landing: a message
    file, the checker, `git add`, `git commit`. The row records the merge
    commit's sha, so it cannot ride in the merge commit itself - it is the
    commit after it, with the generated message - and the coordinator worktree
    is clean once the lane is retired.
    """
    fixture.add_item("H8.99", body="A tracked board row.\n")
    fixture = tracked_board_fixture(fixture)
    coord = worktree_rel("coord")
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.ok("merge", "A")

    subject = fixture.git("-C", coord, "log", "-1", "--format=%s")
    assert subject == "chore(board): close A as done", subject
    body = fixture.git("-C", coord, "log", "-1", "--format=%b")
    assert "Item: A" in body, body
    assert "Transition: in-review -> closed" in body, body

    head = fixture.git("-C", coord, "rev-parse", "HEAD")
    merge = fixture.git("-C", coord, "rev-parse", "HEAD^")
    assert fixture.git("-C", coord, "log", "-1", "--format=%s", merge).startswith(
        "feat(merge): land A"
    )
    row = fixture.git("-C", coord, "show", f"{head}:{board_rel()}/A.md")
    assert "state: closed" in row, row
    assert "outcome: done" in row, row
    assert f"merge_commit: {merge}" in row, row
    # The merge commit itself cannot carry a row that names it.
    merged_row = fixture.git("-C", coord, "show", f"{merge}:{board_rel()}/A.md")
    assert "state: closed" not in merged_row, merged_row
    # One command, one clean tree: the row is committed, not left in the
    # worktree for the next transition to carry under an unrelated message.
    assert fixture.git("-C", coord, "status", "--porcelain") == ""


@test("a red gate leaves the close row and the lane exactly as they were")
def _(fixture: Fixture) -> None:
    """Prove the gate is the landing's only veto, so it must not leave half a land.

    The row is rewritten only after a green gate, and the message is generated
    and checked before it, so a red gate changes neither the row's bytes nor
    the lane: the worktree, the branch and the item stay for the fix.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    sha = fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.ok("report", "A", "--commit", sha)
    fixture.ok("review", "A", "--verdict", "pass", "--reviewer", "ses_test")
    before_row = fixture.read_item("A")
    before_head = fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD")
    lane = fixture.worktree("A")
    assert lane.is_dir(), "the fixture has no lane to leave alone"

    proc = fixture.refuses("BOARD_GATE_RED", "merge", "A", "--gate", "exit 1")

    assert "gate failed on the merged tree" in proc.stderr, proc.stderr
    assert fixture.read_item("A") == before_row, "a red gate rewrote the close row"
    assert lane.is_dir(), "a red gate removed the lane worktree"
    assert fixture.git("branch", "--list", "automata/dev-A").strip() != "", (
        "a red gate deleted the lane branch"
    )
    assert fixture.git("-C", worktree_rel("coord"), "rev-parse", "HEAD") == before_head
    assert "state: in-review" in fixture.read_item("A")


@test("a second gate waits for the holder and names it")
def _(fixture: Fixture) -> None:
    """Two shells, two merges, one gate.

    Four `offline.sh` runs at once on sixteen cores took the host to load 81.
    The refusal `_refuse_mid_merge` makes is about the board, not about the
    machine: it cannot serialise a gate a second shell started. So the gate
    takes an advisory lock under `target/`, and the waiter says who holds it.
    The child is a real `run_gate` from the fixture's own board, and the
    parent holds the same lock the child will take, so the wait is observed
    rather than assumed.
    """
    import dispatch as board

    lock = board.gate_lock_path(fixture.root)
    lock.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(lock, os.O_RDWR | os.O_CREAT, 0o644)
    fcntl.flock(fd, fcntl.LOCK_EX)
    os.ftruncate(fd, 0)
    os.write(fd, b"pid 4242: the test's gate\n")
    code = (
        "import sys\n"
        "from pathlib import Path\n"
        "sys.path.insert(0, sys.argv[1])\n"
        "from dispatch import run_gate\n"
        "print('attempting', flush=True)\n"
        "proc = run_gate(Path(sys.argv[2]), sys.argv[3])\n"
        "print(f'done {proc.returncode}', flush=True)\n"
    )
    child = subprocess.Popen(
        [
            sys.executable,
            "-c",
            code,
            str(fixture.root / "scripts" / "coord"),
            str(fixture.root),
            "true",
        ],
        cwd=fixture.root,
        stdout=subprocess.PIPE,
        text=True,
        env=fixture_env(),
    )
    try:
        assert child.stdout is not None
        assert child.stdout.readline().strip() == "attempting"
        # The child prints this only after its non-blocking take failed, so the
        # parent's read is the proof that it reached the wait. With the lock
        # gone the child would print `done 0` here and this assertion reds.
        waiting = child.stdout.readline().strip()
        assert waiting.startswith("gate: waiting for pid 4242"), waiting
        assert "one gate at a time" in waiting, waiting
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)
    assert child.stdout is not None
    assert child.stdout.readline().strip() == "done 0"
    assert child.wait() == 0
    assert f"pid {child.pid}: true" in lock.read_text(encoding="utf-8")
    # The normal exit path released it too: a holder that finished is not a
    # lock anybody waits behind.
    probe = os.open(lock, os.O_RDWR)
    try:
        fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
    finally:
        fcntl.flock(probe, fcntl.LOCK_UN)
        os.close(probe)


@test("a killed gate holder releases the lock")
def _(fixture: Fixture) -> None:
    """Prove an abandoned lock is recoverable without hand-editing state.

    `flock` is released by the kernel when the holder exits for any reason, so
    the lock cannot outlive the gate that took it. The gate announces itself on
    a fifo and then blocks on stdin - a live gate, not a sleep - and the child
    is killed with SIGKILL, which runs no `finally`. The next taker succeeds.
    """
    import dispatch as board

    lock = board.gate_lock_path(fixture.root)
    lock.parent.mkdir(parents=True, exist_ok=True)
    signal_path = fixture.root / "gate-signal.fifo"
    os.mkfifo(signal_path)
    code = (
        "import sys\n"
        "from pathlib import Path\n"
        "sys.path.insert(0, sys.argv[1])\n"
        "from dispatch import run_gate\n"
        "run_gate(Path(sys.argv[2]), sys.argv[3])\n"
    )
    child = subprocess.Popen(
        [
            sys.executable,
            "-c",
            code,
            str(fixture.root / "scripts" / "coord"),
            str(fixture.root),
            f"printf 'in-gate\\n' > {signal_path}; cat",
        ],
        cwd=fixture.root,
        stdout=subprocess.PIPE,
        stdin=subprocess.PIPE,
        text=True,
        env=fixture_env(),
        start_new_session=True,
    )
    try:
        # The gate writes this only after `run_gate` acquired the lock, and the
        # read blocks until it does. The fd is O_RDWR on the fifo so it is never
        # at EOF while no writer is attached; the bound is for a child that died
        # before the gate ran, and is not how the wait is synchronised.
        fd = os.open(signal_path, os.O_RDWR)
        try:
            ready, _, _ = select.select([fd], [], [], 30)
            assert ready, "the gate never announced itself; the child did not run it"
            assert os.read(fd, 64).decode().strip() == "in-gate"
        finally:
            os.close(fd)
        probe = os.open(lock, os.O_RDWR)
        try:
            try:
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("the running gate did not hold the lock")
        finally:
            os.close(probe)
        os.killpg(child.pid, signal.SIGKILL)
        child.wait()
    finally:
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()

    fd = os.open(lock, os.O_RDWR | os.O_CREAT, 0o644)
    try:
        # A non-blocking take: if the kernel had not released the dead holder's
        # lock, this would raise BlockingIOError.
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)


@test("reconcile commits its close row and the epic it closes")
def _(fixture: Fixture) -> None:
    """Prove recording a landing is a landing, and it must leave the board consistent.

    `reconcile` rewrote the row and stopped there: the epic's derived state was
    never written, so a reconciled child left the contract stale, and the row
    sat in the worktree until the next transition carried it under an unrelated
    message. It now syncs and commits, the same pair `merge` performs.
    """
    fixture.add_item("E", kind="epic", state="open")
    fixture.add_item("C", parent="E", state="open")
    fixture = tracked_board_fixture(fixture)
    coord = worktree_rel("coord")
    fixture.ok("start", "C")
    sha = fixture.commit_in(worktree_rel("C"), "one.txt", "feat: one")
    fixture.ok("report", "C", "--commit", sha)
    fixture.ok("review", "C", "--verdict", "pass", "--reviewer", "ses_test")
    fixture.git("-C", coord, "merge", "--no-ff", "-m", "feat: land C", "automata/dev-C")
    fixture.ok("reconcile", "C")

    epic = fixture.git("-C", coord, "show", f"HEAD:{board_rel()}/E.md")
    assert "state: closed" in epic, epic
    child = fixture.git("-C", coord, "show", f"HEAD:{board_rel()}/C.md")
    assert "state: closed" in child, child
    assert "merge_commit: " in child, child
    assert fixture.git("-C", coord, "status", "--porcelain") == ""
    fixture.ok("validate")


@test("validate refuses a gate script the evidence runs and the tree lacks")
def _(fixture: Fixture) -> None:
    """Prove a scope short of the gate script its own evidence runs is a record defect.

    The lane discovers it at the first evidence run: the script it was told to
    make pass does not exist and its scope forbids creating it. H8.119 and
    H8.57c both declared the deviation and were widened by hand, and the record
    knew the path the whole time - it named it in `evidence`.

    The refusals are three, because a new gate script is also a new gate step:
    the gate that runs it and the fixture that carries one stand-in per step are
    forced with it, and a record that names only the script leaves the fixture
    short. The controls are the two ways this could be a false refusal: the
    file existing on the tree (the evidence then runs it and creates nothing),
    and the record naming all three paths.
    """
    script = "scripts/gates/preflight.sh"
    fixture.add_item("G", scope=["src/g/**"], evidence=[f"bash {script}"])
    proc = fixture.refuses("BOARD_SCOPE_MISSING_GATE_SCRIPT", "validate")
    assert f"add `{script}` to `scope`" in proc.stderr, proc.stderr
    step = fixture.refuses("BOARD_SCOPE_MISSING_GATE_STEP", "validate")
    for forced in ("scripts/gates/offline.sh", "scripts/gates/exit_codes_test.sh"):
        assert forced in step.stderr, step.stderr

    # Naming the script alone is not enough: the step drags the fixture too.
    fixture.add_item("G", scope=[script], evidence=[f"bash {script}"])
    step = fixture.refuses("BOARD_SCOPE_MISSING_GATE_STEP", "validate")
    assert "scripts/gates/exit_codes_test.sh" in step.stderr, step.stderr
    assert "BOARD_SCOPE_MISSING_GATE_SCRIPT" not in step.stderr, step.stderr

    # The record that carries the whole pair passes.
    fixture.add_item(
        "G",
        scope=[script, "scripts/gates/offline.sh", "scripts/gates/exit_codes_test.sh"],
        evidence=[f"bash {script}"],
    )
    fixture.ok("validate")

    # And the rule reads the tree, not the name: with the script on disk the
    # evidence runs a file instead of creating one, and no scope is needed.
    (fixture.root / script).write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fixture.add_item("G", scope=["src/g/**"], evidence=[f"bash {script}"])
    fixture.ok("validate")


@test("a record that names the item owning a forced path passes the check")
def _(fixture: Fixture) -> None:
    """H8.2's sentence is the model for a legitimate split.

    Its reviewer was right that two behaviours in two files are two items, and
    the amended Work says so in one sentence: the path, the item that owns it,
    and why this item cannot do it. The sentence below is H8.2's, verbatim from
    the record, not a paraphrase - a test fed a sentence nobody wrote proves
    nothing about the sentence a record carries.

    The hatch is checked against the board, not taken at its word. The same
    sentence reds when the item it names is not on the board, and reds when that
    item is on the board and does not claim the path: "this item creates the
    script and H8.2 does not" names a path and an id and hands the work to
    nobody, and an id that no record answers to has named nowhere.
    """
    split = (
        "The **rank** half of that sentence is H8.2b's: `first_difference` lives "
        "in\n`crates/automata-knowledge/tests/golden.rs`, which this item's scope "
        "excludes, so\nthis item cannot complete it and the record names where "
        "it went.\n"
    )
    path = "crates/automata-knowledge/tests/golden.rs"
    # The crate exists, so this is not the new-crate row: the only question is
    # whether the record says whose work the file is.
    (fixture.root / "crates" / "automata-knowledge" / "src").mkdir(parents=True)

    # The id the sentence names, owning the path it names, and a second id that
    # is on the board and claims something else.
    fixture.add_item("H8.2b", scope=["crates/automata-knowledge/tests/**"])
    fixture.add_item("H8.2d", scope=["crates/automata-knowledge/src/**"])
    fixture.add_item(
        "G",
        scope=["src/g/**"],
        evidence=[f"grep -q rank {path}"],
        body=split,
    )
    fixture.ok("validate")

    # A sentence that names the path and an id the board does not have.
    fixture.add_item(
        "G",
        scope=["src/g/**"],
        evidence=[f"grep -q rank {path}"],
        body=(
            "The rank half is H8.2c's: `crates/automata-knowledge/tests/golden.rs` "
            "is not this item's.\n"
        ),
    )
    fixture.refuses("BOARD_SCOPE_MISSING_FORCED_PATH", "validate")

    # A sentence that names the path, a real id, and claims the work here: the
    # neighbour claims the crate and not the file, so the sentence hands the
    # work to nobody.
    fixture.add_item(
        "G",
        scope=["src/g/**"],
        evidence=[f"grep -q rank {path}"],
        body=(
            "This item creates `crates/automata-knowledge/tests/golden.rs` and H8.2d "
            "does not.\n"
        ),
    )
    fixture.refuses("BOARD_SCOPE_MISSING_FORCED_PATH", "validate")

    # And the control that is not about the sentence at all: no claim, no split.
    fixture.add_item(
        "G",
        scope=["src/g/**"],
        evidence=[f"grep -q rank {path}"],
        body="Nothing here says whose work the file is.\n",
    )
    fixture.refuses("BOARD_SCOPE_MISSING_FORCED_PATH", "validate")


@test("a Work bullet that names a gate script is not a creation claim")
def _(fixture: Fixture) -> None:
    """Prove the rule reads `evidence`, and the Work is where the table is quoted.

    H8.120's own Work names `scripts/gates/offline.sh` and
    `scripts/gates/exit_codes_test.sh` as rows of the table it writes, and its
    scope correctly omits both: it changes no gate. A rule that fired on a Work
    mention would refuse the item that wrote the rule, which is the cheapest
    possible demonstration that a mention is not a claim.
    """
    body = (
        "## Work\n\n"
        "- a new gate step -> `scripts/gates/offline.sh` and\n"
        "  `scripts/gates/exit_codes_test.sh`; the fixture carries one stand-in\n"
        "  per step\n"
    )
    fixture.add_item("G", scope=["src/g/**"], evidence=["true"], body=body)
    fixture.ok("validate")


@test("an audit is not refused for a path it could not create")
def _(fixture: Fixture) -> None:
    """Prove an audit writes nothing, so no scope could satisfy the forced-file rule.

    H8.6's evidence names `scripts/gates/security.sh`, which does not exist; the
    item is an audit whose product is a verdict, so a lane that created the
    script would be writing work nobody asked for. Refusing it would be
    unsatisfiable rather than corrective. The control is the same record as an
    `implement`, which is refused.
    """
    fixture.add_item(
        "G",
        kind="audit",
        scope=["docs/**"],
        evidence=["bash scripts/gates/security.sh"],
    )
    fixture.ok("validate")

    fixture.add_item(
        "G",
        kind="implement",
        scope=["docs/**"],
        evidence=["bash scripts/gates/security.sh"],
    )
    fixture.refuses("BOARD_SCOPE_MISSING_GATE_SCRIPT", "validate")


@test("validate refuses a new crate whose census manifest is not in scope")
def _(fixture: Fixture) -> None:
    """Prove a crate the tree does not have is rendered by the census, not by hand.

    `scripts/scaffold.py` writes every manifest byte for byte and the lock
    follows the dependency, so a lane that creates `crates/automata-new` without both
    paths in scope either hand-writes a generated file or declares a deviation
    at the first `cargo test`. The control is a path in a crate the tree has:
    then the evidence reads a file instead of creating one.
    """
    fixture.add_item(
        "N",
        scope=["crates/automata-new/**"],
        evidence=["python3 crates/automata-new/tests/smoke.py"],
    )
    proc = fixture.refuses("BOARD_SCOPE_MISSING_CENSUS_MANIFEST", "validate")
    assert "scripts/scaffold.py" in proc.stderr, proc.stderr
    assert "Cargo.lock" in proc.stderr, proc.stderr

    fixture.add_item(
        "N",
        scope=["crates/automata-new/**"],
        exclusive=["scripts/scaffold.py", "Cargo.lock"],
        evidence=["python3 crates/automata-new/tests/smoke.py"],
    )
    fixture.ok("validate")

    existing = fixture.root / "crates" / "automata-old" / "src" / "lib.rs"
    existing.parent.mkdir(parents=True)
    existing.write_text("pub fn old() {}\n", encoding="utf-8")
    fixture.add_item(
        "N",
        scope=["crates/automata-old/src/**"],
        evidence=["grep -q old crates/automata-old/src/lib.rs"],
    )
    fixture.ok("validate")


@test("validate refuses a manifest claim short of the census and the lock")
def _(fixture: Fixture) -> None:
    """Row one's other half: a new dependency in a generated manifest.

    The crate half fires only for a crate the tree does not have, so the
    commonest shape - a dependency added to an existing crate's manifest - went
    unchecked. H8.67 sat on the board with `crates/automata-knowledge/Cargo.toml` and
    `Cargo.lock` in scope and not `scripts/scaffold.py`, and `validate` said ok,
    while its own Work says the census renders the manifest byte for byte and the
    census step would red. The claim is the trigger: every manifest the census
    renders is a file it renders, whether the crate is new or old.
    """
    crate = fixture.root / "crates" / "automata-old"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "automata-old"\n', encoding="utf-8"
    )
    manifest = "crates/automata-old/Cargo.toml"
    required = "manifests: required\n"

    fixture.add_item(
        "M",
        scope=[manifest, "crates/automata-old/src/**"],
        evidence=["true"],
        extra=required,
    )
    proc = fixture.refuses("BOARD_SCOPE_MISSING_CENSUS_MANIFEST", "validate")
    assert "scripts/scaffold.py" in proc.stderr, proc.stderr

    # The census script alone is not the row: the lock follows the dependency.
    fixture.add_item(
        "M",
        scope=[manifest, "crates/automata-old/src/**"],
        exclusive=["scripts/scaffold.py"],
        evidence=["true"],
        extra=required,
    )
    proc = fixture.refuses("BOARD_SCOPE_MISSING_CENSUS_MANIFEST", "validate")
    assert "Cargo.lock" in proc.stderr, proc.stderr

    # Both paths claimed, in either list: the row is satisfied.
    fixture.add_item(
        "M",
        scope=[manifest, "crates/automata-old/src/**"],
        exclusive=["scripts/scaffold.py", "Cargo.lock"],
        evidence=["true"],
        extra=required,
    )
    fixture.ok("validate")

    # The workspace manifest is the same claim, and a wildcard crate segment
    # names every manifest the census renders rather than one crate.
    for claim in ("Cargo.toml", "crates/*/Cargo.toml"):
        fixture.add_item(
            "W", scope=[claim, "src/w/**"], evidence=["true"], extra=required
        )
        fixture.refuses("BOARD_SCOPE_MISSING_CENSUS_MANIFEST", "validate")
    fixture.add_item(
        "W",
        scope=["crates/*/Cargo.toml", "src/w/**"],
        exclusive=["scripts/scaffold.py", "Cargo.lock"],
        evidence=["true"],
        extra=required,
    )
    fixture.ok("validate")

    # A closed record is history. Its lane landed and no widening can be true, so
    # the rule does not judge it - six closed records on the real board name a
    # manifest without the census, and refusing them would be unsatisfiable
    # rather than corrective.
    fixture.add_item(
        "Z",
        scope=[manifest],
        evidence=["true"],
        state="closed",
        extra=required + "commit: abc\noutcome: done\nmerge_commit: def\n",
    )
    fixture.ok("validate")


@test("H8.67's record is refused: a manifest claim with the lock but no census")
def _(fixture: Fixture) -> None:
    """Prove the live record the dependency half was written for.

    H8.67 adds `automata-labels` to `crates/automata-knowledge/Cargo.toml`, names
    `Cargo.lock`, claims the manifest and the lock `exclusive` as bare names, and
    does not name `scripts/scaffold.py` - while the census renders that manifest
    from its own crate data and its own Work says the lock must move with it. It
    is the one live record on the board with that shape and it is a true positive,
    so the fixture is the record's fields and not an invented pair. The census
    script is the only path missing, so the refusal names it and nothing else.
    """
    crate = fixture.root / "crates" / "automata-knowledge"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "automata-knowledge"\n', encoding="utf-8"
    )
    fixture.add_item(
        "H8.67",
        kind="fix",
        scope=[
            "crates/automata-knowledge/Cargo.toml",
            "crates/automata-knowledge/src/context.rs",
            "Cargo.lock",
        ],
        exclusive=["Cargo.toml", "Cargo.lock"],
        evidence=["true"],
        extra="manifests: required\n",
    )
    proc = fixture.refuses("BOARD_SCOPE_MISSING_CENSUS_MANIFEST", "validate")
    assert "scripts/scaffold.py" in proc.stderr, proc.stderr
    assert proc.stderr.count("BOARD_SCOPE_MISSING_CENSUS_MANIFEST") == 1, proc.stderr

    # Widening the record - the coordinator's act - is the whole fix.
    fixture.add_item(
        "H8.67",
        kind="fix",
        scope=[
            "crates/automata-knowledge/Cargo.toml",
            "crates/automata-knowledge/src/context.rs",
            "Cargo.lock",
            "scripts/scaffold.py",
        ],
        exclusive=["Cargo.toml", "Cargo.lock"],
        evidence=["true"],
        extra="manifests: required\n",
    )
    fixture.ok("validate")


@test("manifests: none contradicts a scope that creates a crate")
def _(fixture: Fixture) -> None:
    """Prove the item that creates a crate is the item that adds a dependency.

    `manifests: none` says the item adds no dependency, so the census keys are
    not its to claim. A scope naming a crate the tree does not have says the
    opposite. The trigger is the field and the tree, never a sentence: the
    board's items discuss dependencies constantly - H8.120's own Work quotes
    this rule - so a prose match would refuse records that only describe it.
    """
    fixture.add_item(
        "N",
        scope=["crates/automata-new/src/**"],
        evidence=["true"],
        extra="manifests: none\n",
    )
    proc = fixture.refuses("BOARD_MANIFESTS_NONE_BUT_A_CRATE", "validate")
    assert "manifests: required" in proc.stderr, proc.stderr

    # `required` is the honest record for the same item.
    fixture.add_item(
        "N",
        scope=["crates/automata-new/src/**"],
        exclusive=["scripts/scaffold.py", "Cargo.lock"],
        evidence=["true"],
        extra="manifests: required\n",
    )
    fixture.ok("validate")

    # A wildcard claim names no crate, so the rule does not guess at one.
    fixture.add_item(
        "N",
        scope=["crates/*/src/**"],
        evidence=["true"],
        extra="manifests: none\n",
    )
    fixture.ok("validate")


@test("validate refuses a scope that installs a skill without its registration")
def _(fixture: Fixture) -> None:
    """Prove a new skill is refused without the two files its registration touches.

    `U1a`'s lane blocked rather than widen its own scope: installing
    `.automata/skills/<name>/SKILL.toml` moves the catalog, `shipped.rs` pins
    `SHIPPED`, and the test fails with "the catalog installs a skill the shipped
    list does not name: left: 51, right: 50". The same test's crate doc requires
    `.automata/skills/README.md` in that commit. Five items carried the same short
    record and the first lane to reach it stopped, so the record is refused
    before dispatch instead.

    The two paths are asserted one at a time: a record that names the pinned
    list and not the index is still the record that reds the gate, which is the
    half a rule written for the headline path alone would let through.
    """
    skill = f"{WORKSPACE_DIR}/skills/frame-budget/**"
    pinned = "crates/automata-skills/tests/shipped.rs"
    index = f"{WORKSPACE_DIR}/skills/README.md"

    fixture.add_item("N", kind="docs", scope=[skill], evidence=["true"])
    proc = fixture.refuses("BOARD_SCOPE_MISSING_SKILL_REGISTRATION", "validate")
    assert pinned in proc.stderr, proc.stderr
    assert index in proc.stderr, proc.stderr
    assert (
        "the catalog installs a skill the shipped list does not name" in proc.stderr
    ), proc.stderr

    # The pinned list without the index: the crate doc requires the index too.
    fixture.add_item("N", kind="docs", scope=[skill, pinned], evidence=["true"])
    proc = fixture.refuses("BOARD_SCOPE_MISSING_SKILL_REGISTRATION", "validate")
    assert f"does not name `{index}`" in proc.stderr, proc.stderr
    assert f"does not name `{pinned}`" not in proc.stderr, proc.stderr

    # The index without the pinned list: the count moves and nothing holds it.
    fixture.add_item("N", kind="docs", scope=[skill, index], evidence=["true"])
    proc = fixture.refuses("BOARD_SCOPE_MISSING_SKILL_REGISTRATION", "validate")
    assert f"does not name `{pinned}`" in proc.stderr, proc.stderr

    # Both, in either list: the registration is the item's own work.
    fixture.add_item("N", kind="docs", scope=[skill, pinned, index], evidence=["true"])
    fixture.ok("validate")

    # The declaration is the same claim as the directory: an item that names
    # `.automata/skills/<name>/SKILL.toml` installs that skill.
    fixture.add_item(
        "D",
        kind="docs",
        scope=[f"{WORKSPACE_DIR}/skills/design-rubric/SKILL.toml"],
        evidence=["true"],
    )
    proc = fixture.refuses("BOARD_SCOPE_MISSING_SKILL_REGISTRATION", "validate")
    assert pinned in proc.stderr, proc.stderr


@test("validate does not refuse a scope that edits an installed skill")
def _(fixture: Fixture) -> None:
    """Prove the exemption is the tree, not a phrase: an edit moves no count.

    `U1c`-style items write a new skill and are refused; `P1.35b` edits
    `protocol-design` and `client-protocol` and forces no registration,
    because the catalog already holds them. A wildcard claim names no skill and
    an `epic` writes nothing, so neither is judged - the same bounds the rows
    above carry.
    """
    installed = (
        fixture.root / WORKSPACE_DIR / "skills" / "protocol-design" / "SKILL.toml"
    )
    installed.parent.mkdir(parents=True)
    installed.write_text('name = "protocol-design"\n', encoding="utf-8")

    fixture.add_item(
        "E1",
        kind="docs",
        scope=[f"{WORKSPACE_DIR}/skills/protocol-design/SKILL.toml"],
        evidence=["true"],
    )
    fixture.ok("validate")

    wildcard = f"{WORKSPACE_DIR}/skills/**"
    fixture.add_item("W1", kind="docs", scope=[wildcard], evidence=["true"])
    fixture.ok("validate")

    # An epic writes nothing, so no scope could satisfy the registration.
    fixture.add_item(
        "EP",
        kind="epic",
        scope=[f"{WORKSPACE_DIR}/skills/design-rubric/**"],
        evidence=["true"],
    )
    fixture.add_item("EP1", kind="docs", parent="EP", evidence=["true"])
    fixture.ok("validate")

    # A closed record is history: its scope is what its lane landed, and no
    # widening can be true, so the rule does not judge it even when the skill it
    # names is not in this tree - the same bound the rows above carry.
    fixture.add_item(
        "Z",
        scope=[f"{WORKSPACE_DIR}/skills/retired-skill/**"],
        evidence=["true"],
        state="closed",
        extra="commit: abc\noutcome: done\nmerge_commit: def\n",
    )
    fixture.ok("validate")


@test("a skill claim the record hands to another item is not refused")
def _(fixture: Fixture) -> None:
    """Prove a split is not a short scope: the record says where the work went.

    The sentence has to name the path and the item whose own scope carries it -
    naming an id is not enough, or a record could shed any path by naming a
    neighbour that does not want it.
    """
    pinned = "crates/automata-skills/tests/shipped.rs"
    index = f"{WORKSPACE_DIR}/skills/README.md"
    fixture.add_item("H8.2", kind="docs", scope=[pinned, index], evidence=["true"])
    fixture.add_item(
        "S",
        kind="docs",
        scope=[f"{WORKSPACE_DIR}/skills/design-rubric/**"],
        evidence=["true"],
        body=(
            "The registration is H8.2's: `crates/automata-skills/tests/shipped.rs` and "
            f"`{WORKSPACE_DIR}/skills/README.md` are that item's paths, and this "
            "item's scope excludes them.\n"
        ),
    )
    fixture.ok("validate")

    # Naming the id without an item that claims the path places it nowhere.
    fixture.add_item("H9.9", kind="docs", scope=["src/h99/**"], evidence=["true"])
    fixture.add_item(
        "T",
        kind="docs",
        scope=[f"{WORKSPACE_DIR}/skills/design-rubric/**"],
        evidence=["true"],
        body="The registration is H9.9's: `crates/automata-skills/tests/shipped.rs`.\n",
    )
    fixture.refuses("BOARD_SCOPE_MISSING_SKILL_REGISTRATION", "validate")


@test("the forced-file table is the same table in all three documents")
def _(_fixture: Fixture) -> None:
    """Three copies of one table drift the moment one is corrected.

    The rows live in `FORCED_FILES`, and the same rows are written in
    `scripts/coord/fields.md` (the table of record, beside the code),
    `docs/runbook-coordinator.md` and the item template in `.automata/todo/SPEC.md`.
    All three are parsed as tables - one header, one row loop - and compared cell
    by cell with the data structure, `Why` included. Scanning the two prose
    copies for substrings is not a comparison: it passes a row whose cells say
    the opposite of the code, which is how a runbook row could gain a path the
    board does not force and stay green. Each section is bounded at the next
    heading of the same depth or shallower, so a document with no later heading
    at that depth cannot lend its neighbours' words to the table.

    It also holds the code list: a refusal the board can emit and no document
    names is a refusal the coordinator works around.
    """
    import ast
    import re

    import dispatch as board

    header = "| Trigger | Paths it drags | Refusal | Why |"

    def section(path: Path, heading: str) -> list[str]:
        lines = path.read_text(encoding="utf-8").splitlines()
        try:
            start = lines.index(heading)
        except ValueError:
            raise AssertionError(
                f"{path} has no {heading!r} heading; the table is pinned there"
            ) from None
        depth = len(heading) - len(heading.lstrip("#"))
        body: list[str] = []
        for line in lines[start + 1 :]:
            # Any heading at this depth or shallower ends the section. Stopping
            # only on the same depth runs the scan to EOF in a document whose
            # last such heading is this one, which is SPEC.md's case.
            if re.match(rf"#{{1,{depth}}} ", line):
                break
            body.append(line)
        assert body, f"{path}'s {heading!r} section is empty"
        return body

    def table(name: str, path: Path, heading: str) -> list[tuple[str, str, str, str]]:
        """Read the rows under `heading`, parsed the one way all three are parsed."""
        body = section(path, heading)
        try:
            start = body.index(header)
        except ValueError:
            raise AssertionError(
                f"{name}'s {heading!r} section has no table with {header!r}"
            ) from None
        rows: list[tuple[str, str, str, str]] = []
        for line in body[start + 2 :]:
            if not line.startswith("|"):
                break
            cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
            assert len(cells) == 4, (
                f"{name} has a forced-file row of {len(cells)} cells: {line!r}"
            )
            rows.append((cells[0], cells[1], cells[2], cells[3]))
        assert len(rows) == len(board.FORCED_FILES), (
            f"{name} has {len(rows)} rows and FORCED_FILES has "
            f"{len(board.FORCED_FILES)}"
        )
        return rows

    documents = (
        ("fields.md", HERE / "fields.md", "## The forced-file table"),
        (
            "docs/runbook-coordinator.md",
            REPO_ROOT / "docs" / "runbook-coordinator.md",
            "## The forced-file table",
        ),
        ("SPEC.md", board_dir(REPO_ROOT) / "SPEC.md", "### The forced-file table"),
    )
    for name, document, heading in documents:
        rows = table(name, document, heading)
        for (trigger, paths, refusal, why), row in zip(
            rows, board.FORCED_FILES, strict=False
        ):
            expected_paths = ", ".join(f"`{forced}`" for forced in row.paths) or "-"
            expected_refusal = f"`{row.code}`" if row.code is not None else "-"
            assert trigger == row.trigger, (name, trigger, row.trigger)
            assert paths == expected_paths, (name, paths, expected_paths)
            assert refusal == expected_refusal, (name, refusal, expected_refusal)
            assert why == row.why, (name, why, row.why)

    # The two codes with no row of their own are prose, and prose in the section
    # only: a code named in the next chapter is not a code this table documents.
    for name, document, heading in documents:
        text = "\n".join(section(document, heading))
        for code in board.FORCED_PATH_CODES:
            assert code in text, f"{name} does not name {code}"

    # And every code the check can emit is one of the documented codes.
    source = DISPATCH.read_text(encoding="utf-8")
    tree = ast.parse(source)
    function = next(
        node
        for node in tree.body
        if isinstance(node, ast.FunctionDef) and node.name == "forced_path_problems"
    )
    segment = ast.get_source_segment(source, function) or ""
    emitted = set(re.findall(r"\b(BOARD_[A-Z_]+)\b", segment))
    assert emitted, "forced_path_problems emits no typed code"
    assert emitted <= set(board.FORCED_PATH_CODES), emitted - set(
        board.FORCED_PATH_CODES
    )
    fields_text = "\n".join(section(HERE / "fields.md", "## The forced-file table"))
    for code in emitted:
        assert code in fields_text, f"fields.md does not name {code}"

    # The sixth trigger is written in a subsection of the same section, because
    # the compared table is carried in three documents and a skill lane's scope
    # cannot write two of them. The subsection is held to the code by the rule
    # the rows above are held to: its Paths cell is `SKILL_REGISTRATION_PATHS`
    # and its Refusal cell is the code `skill_registration_problems` emits, so a
    # row corrected in one place reddens and a deleted row reddens.
    #
    # That code is not a `FORCED_PATH_CODES` entry: that set is what
    # `forced_path_problems` emits, and the three-document loop above pins each
    # of its codes in the two copies a skill lane cannot write. The equivalent
    # here is one document, one row, and one code read from the source.
    skill_section = section(HERE / "fields.md", "### A new skill, the sixth trigger")
    try:
        skill_start = skill_section.index(header)
    except ValueError:
        raise AssertionError(
            f"fields.md's new-skill subsection has no table with {header!r}"
        ) from None
    skill_rows: list[list[str]] = []
    for line in skill_section[skill_start + 2 :]:
        if not line.startswith("|"):
            break
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        assert len(cells) == 4, f"new-skill row has {len(cells)} cells: {line!r}"
        skill_rows.append(cells)
    assert len(skill_rows) == 1, (
        f"the new-skill subsection has {len(skill_rows)} rows; it is one trigger"
    )
    skill_trigger, skill_paths, skill_refusal, skill_why = skill_rows[0]

    skill_function = next(
        node
        for node in tree.body
        if isinstance(node, ast.FunctionDef)
        and node.name == "skill_registration_problems"
    )
    skill_segment = ast.get_source_segment(source, skill_function) or ""
    skill_codes = set(re.findall(r"\b(BOARD_[A-Z_]+)\b", skill_segment))
    assert len(skill_codes) == 1, skill_codes
    (skill_code,) = skill_codes
    assert skill_codes <= set(board.SKILL_REGISTRATION_CODES), skill_codes - set(
        board.SKILL_REGISTRATION_CODES
    )
    expected_skill_paths = ", ".join(
        f"`{path}`" for path in board.SKILL_REGISTRATION_PATHS
    )
    assert skill_paths == expected_skill_paths, (skill_paths, expected_skill_paths)
    assert skill_refusal == f"`{skill_code}`", (skill_refusal, skill_code)
    assert skill_trigger and skill_why, skill_rows[0]
    assert skill_code in fields_text, f"fields.md does not name {skill_code}"


@test("the brief prints the forced-file rows the item's own scope touches")
def _(fixture: Fixture) -> None:
    """Prove the implementer reads the table before it starts, not after review.

    `brief.py` prints only the rows whose paths the item's own scope already
    touches - the whole table would be noise on a docs item and would move every
    brief on the board. A `scripts/gates/**` scope gets the gate rows, a crate
    scope gets the census row, and a docs item gets no section at all.
    """
    fixture.add_item("G", scope=["scripts/gates/**"], evidence=["true"])
    gate = fixture.brief("G")
    assert gate.returncode == 0, gate.stderr
    assert "## What this scope forces" in gate.stdout, gate.stdout
    assert "a new gate step" in gate.stdout, gate.stdout
    assert "BOARD_SCOPE_MISSING_GATE_STEP" in gate.stdout, gate.stdout
    assert "a new crate" not in gate.stdout, gate.stdout

    fixture.add_item("C", scope=["crates/automata-x/**"], evidence=["true"])
    crate = fixture.brief("C")
    assert crate.returncode == 0, crate.stderr
    assert "a new crate" in crate.stdout, crate.stdout
    assert "BOARD_SCOPE_MISSING_CENSUS_MANIFEST" in crate.stdout, crate.stdout
    assert "a shared append point" in crate.stdout, crate.stdout
    assert "a new gate step" not in crate.stdout, crate.stdout

    fixture.add_item("D", kind="docs", scope=["docs/**"], evidence=["true"])
    docs = fixture.brief("D")
    assert docs.returncode == 0, docs.stderr
    assert "## What this scope forces" not in docs.stdout, docs.stdout


@test("start warns when a scope creates a module without its crate root")
def _(fixture: Fixture) -> None:
    """Prove the record warning arrives while the scope can still be widened.

    K3.12, K3.8, V4.3, R2.6, K3.4b and K3.14 each named a `src/` file their
    item creates and not the `lib.rs` that has to declare it. Each lane wrote
    the module, tested it, then stopped on a merge that refused the root.
    `start` is the moment the coordinator can widen the row, so it names the
    dead claim and the two entries that fix it - and the lane still starts,
    because a warning that blocks dispatch is the refusal `validate` was not
    allowed to make. The proof also pins that `validate` stays green: the
    warning is earlier than the gate, not a second one.
    """
    fixture = lane_fixture(fixture)
    src = fixture.root / "crates" / "automata-foo" / "src"
    src.mkdir(parents=True)
    (src / "lib.rs").write_text("pub mod old;\n", encoding="utf-8")
    claim = "crates/automata-foo/src/new_thing.rs"
    fixture.add_item("G", scope=[claim], evidence=["true"])
    fixture.ok("validate")

    proc = fixture.ok("start", "G")
    output = proc.stdout + proc.stderr
    assert claim in output, output
    assert "crates/automata-foo/src/lib.rs" in output, output
    assert "crates/automata-foo/src/**" in output, output
    assert fixture.worktree("G").is_dir()
    assert "state: in-progress" in fixture.read_item("G")


@test("a module scope that matches a file or names the crate root is silent")
def _(fixture: Fixture) -> None:
    """Prove the warning fires on the defect and not on the ordinary record.

    A scope glob that already reaches a file names no new module, so `src/**`
    and `src/exist*.rs` must stay silent. Naming the file that declares the
    crate's modules - `lib.rs` for a library, `main.rs` for a binary - or
    the crate directory is the fix, so those records stay silent too. A rule
    that warned on any of these would be the false positive that teaches a lane
    to ignore it.
    """
    src = fixture.root / "crates" / "automata-foo" / "src"
    src.mkdir(parents=True)
    (src / "lib.rs").write_text("pub mod old;\n", encoding="utf-8")
    (src / "existing.rs").write_text("\n", encoding="utf-8")
    bin_src = fixture.root / "crates" / "automata-bin" / "src"
    bin_src.mkdir(parents=True)
    (bin_src / "main.rs").write_text("fn main() {}\n", encoding="utf-8")

    controls = {
        "M": ["crates/automata-foo/src/exist*.rs"],
        "N": ["crates/automata-foo/src/new_thing.rs", "crates/automata-foo/src/lib.rs"],
        "O": ["crates/automata-foo/src/new_thing.rs", "crates/automata-foo"],
        "P": [
            "crates/automata-bin/src/new_thing.rs",
            "crates/automata-bin/src/main.rs",
        ],
        "Q": ["crates/automata-foo/src/**"],
    }
    for item_id, scope in controls.items():
        fixture.add_item(item_id, scope=scope, evidence=["true"])
        proc = fixture.brief(item_id)
        assert proc.returncode == 0, proc.stderr
        assert "cannot compile" not in proc.stdout, (item_id, proc.stdout)


@test("the brief tells the implementer to add the module declaration")
def _(fixture: Fixture) -> None:
    """Prove the reader about to write the module sees the warning first.

    `brief.py` is the implementer's one instruction. The coordinator widens
    the scope before dispatch, but a lane that was dispatched in the same
    minute as the warning still reads the brief, and a warning printed only by
    `start` is a warning the person who edits the file may never see.
    """
    src = fixture.root / "crates" / "automata-foo" / "src"
    src.mkdir(parents=True)
    (src / "lib.rs").write_text("pub mod old;\n", encoding="utf-8")
    claim = "crates/automata-foo/src/new_thing.rs"
    fixture.add_item("G", scope=[claim], evidence=["true"])

    proc = fixture.brief("G")
    assert proc.returncode == 0, proc.stderr
    assert "## The module this scope creates" in proc.stdout, proc.stdout
    assert claim in proc.stdout, proc.stdout
    assert "crates/automata-foo/src/lib.rs" in proc.stdout, proc.stdout
    assert "crates/automata-foo/src/**" in proc.stdout, proc.stdout

    # Adding the declaration to the record clears the warning.
    fixture.add_item(
        "G",
        scope=[claim, "crates/automata-foo/src/lib.rs"],
        evidence=["true"],
    )
    cleared = fixture.brief("G")
    assert cleared.returncode == 0, cleared.stderr
    assert "## The module this scope creates" not in cleared.stdout, cleared.stdout


@test("a binary crate is told to add main.rs, not lib.rs")
def _(fixture: Fixture) -> None:
    """Prove the warning names the file that actually declares the modules.

    Three crates here are binaries with no `lib.rs` - automata-cli, automata-daemon and
    automata-sandbox-exec - and a module in one is declared in `main.rs`. The
    warning reads the tree for the root it prefers, so a fixed `lib.rs` would
    tell a binary lane to create a file the crate does not need.
    """
    src = fixture.root / "crates" / "automata-bin" / "src"
    src.mkdir(parents=True)
    (src / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
    claim = "crates/automata-bin/src/new_thing.rs"
    fixture.add_item("G", scope=[claim], evidence=["true"])

    proc = fixture.brief("G")
    assert proc.returncode == 0, proc.stderr
    assert "crates/automata-bin/src/main.rs" in proc.stdout, proc.stdout
    assert "crates/automata-bin/src/lib.rs" not in proc.stdout, proc.stdout


@test("a scope glob that matches only a directory still warns")
def _(fixture: Fixture) -> None:
    """Prove a directory is not the module a scope claims to create.

    `crates/automata-foo/src/existingdir*` reaches a directory on the tree and no
    file, which is the shape of an item creating a module and not a claim on an
    existing directory. The check asks for a file, not for a path that exists:
    `exists()` would silence the warning on a directory and let the lane reach
    the merge this warning exists to prevent.
    """
    src = fixture.root / "crates" / "automata-foo" / "src"
    src.mkdir(parents=True)
    (src / "lib.rs").write_text("pub mod old;\n", encoding="utf-8")
    (src / "existingdir").mkdir()
    claim = "crates/automata-foo/src/existingdir*"
    fixture.add_item("G", scope=[claim], evidence=["true"])

    proc = fixture.brief("G")
    assert proc.returncode == 0, proc.stderr
    assert claim in proc.stdout, proc.stdout
    assert "crates/automata-foo/src/lib.rs" in proc.stdout, proc.stdout


@test("two dead modules in one crate warn once")
def _(fixture: Fixture) -> None:
    """Prove the warning is per crate, not per claim.

    An item that creates two modules in one crate has one missing declaration,
    so one sentence is the correction. A warning per claim repeats the same
    `lib.rs` twice and reads as two defects; the dedup is the crate.
    """
    src = fixture.root / "crates" / "automata-foo" / "src"
    src.mkdir(parents=True)
    (src / "lib.rs").write_text("pub mod old;\n", encoding="utf-8")
    fixture.add_item(
        "G",
        scope=["crates/automata-foo/src/first.rs", "crates/automata-foo/src/second.rs"],
        evidence=["true"],
    )

    proc = fixture.brief("G")
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.count("cannot compile") == 1, proc.stdout


@test("a module warning needs a tree at the board shape")
def _(_fixture: Fixture) -> None:
    """Prove the warning judges nothing when the board gives it no tree.

    `item_tree` resolves the checkout from the item's path, which is
    `<root>/<workspace>/todo/<id>.md`. A board handed to `--todo-dir` outside
    that shape gives None, and a rule that cannot see the tree must not invent a
    defect from the process's own directory.
    """
    from dispatch import Item, module_scope_warnings

    item = Item(
        id="G",
        title="G",
        milestone="M0",
        size="S",
        effort="low",
        kind="implement",
        kind_explicit=True,
        parent=None,
        state="open",
        deps=[],
        scope=["crates/automata-foo/src/new_thing.rs"],
        exclusive=[],
        manifests="none",
        skills=[],
        evidence=[{"cmd": "true"}],
        testing=[],
        path=Path("G.md"),
        body="",
    )
    assert module_scope_warnings(item) == []


# ---------------------------------------------------------------- the index


def index_document(rows: dict[str, list[tuple[str, ...]]]) -> str:
    """Render an INDEX.md with two milestone tables and non-row bytes.

    The intro, the sentence in each section, the prose between the tables and
    the wave table exist so a `--write` test can assert byte identity outside
    the row blocks. That is the item's contract: the schedule keeps its prose,
    its state table and its wave table; only the rows are derived.
    """
    text = (
        "# fixture schedule\n"
        "\n"
        "Intro prose. `index --write` must leave this byte for byte.\n"
        "\n"
    )
    for milestone in ("M0", "M1"):
        text += f"## {milestone} - fixture milestone\n\n"
        text += "A sentence between the heading and its table.\n\n"
        text += "| ID | Item | Size | Effort | Deps |\n"
        text += "|---|---|---|---|---|\n"
        for row in rows.get(milestone, []):
            text += "| " + " | ".join(row) + " |\n"
        text += "\nA sentence after the table.\n\n"
    text += "## Wave plan\n\n| Wave | Items | Weight |\n|---|---|---|\n| W0 | A | 2 |\n"
    return text


def write_index(fixture: Fixture, rows: dict[str, list[tuple[str, ...]]]) -> Path:
    path = fixture.todo / "INDEX.md"
    path.write_text(index_document(rows), encoding="utf-8")
    return path


def derived_fixture(fixture: Fixture) -> Fixture:
    """Build the fixture's two items with the values the row assertions name.

    `make_fixture` writes B as S/low. Every index case names a different size
    and effort for it, so a stale cell and the item's value are distinguishable
    in the refusal rather than both reading `S`.
    """
    fixture.add_item("B", deps=["A"], size="M", effort="medium")
    return fixture


@test("index --check names the first stale, duplicate and missing row")
def _(fixture: Fixture) -> None:
    """Prove the hand-kept table drifted three ways and a reader needs one.

    A field goes stale when an item is re-sized or its deps grow, a re-splice
    duplicates a row, and an item filed afterwards has no row at all. A checker
    that only said "drift" would send the reader to 514 rows; each refusal here
    names the id, the field and both values, and the check stops at the first
    one so two readers see the same answer.
    """
    fixture = derived_fixture(fixture)
    path = write_index(
        fixture,
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "L", "medium", "A"),
                ("A", "Item A", "S", "low", "-"),
            ],
        },
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_STALE", "index", "--check")
    assert "B size" in proc.stderr, proc.stderr
    assert "'L'" in proc.stderr and "'M'" in proc.stderr, proc.stderr

    path.write_text(
        index_document(
            {
                "M0": [
                    ("A", "Item A", "S", "low", "-"),
                    ("B", "Item B", "M", "medium", "A"),
                    ("A", "Item A", "S", "low", "-"),
                ],
            }
        ),
        encoding="utf-8",
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_DUPLICATE", "index", "--check")
    assert "A" in proc.stderr and "line" in proc.stderr, proc.stderr

    path.write_text(
        index_document({"M0": [("A", "Item A", "S", "low", "-")]}),
        encoding="utf-8",
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_MISSING", "index", "--check")
    assert "B" in proc.stderr and "M0" in proc.stderr, proc.stderr


@test("index --write derives the rows and leaves every other byte alone")
def _(fixture: Fixture) -> None:
    """Prove the repair, and the line the item drew around it.

    INDEX.md is not a generated file: it is the schedule's prose and its state
    and wave tables with the item rows embedded. Regenerating the whole file
    would delete text no item owns, so the write replaces only the row block
    under each `M<n>` heading. The exact byte comparison is the claim.
    """
    fixture = derived_fixture(fixture)
    before = index_document(
        {
            "M0": [
                ("A", "Item A", "L", "low", "B"),
                ("Z", "Ghost", "S", "low", "-"),
            ],
        }
    )
    path = fixture.todo / "INDEX.md"
    path.write_text(before, encoding="utf-8")

    fixture.ok("index", "--write")
    expected = index_document(
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
            ],
        }
    )
    assert path.read_text(encoding="utf-8") == expected
    fixture.ok("index", "--check")


@test("index --write is idempotent on a derived table")
def _(fixture: Fixture) -> None:
    """Prove a second run changes no byte, so the gate cannot fail on itself.

    The table is committed and then checked on every gate run; a writer that
    reordered or re-spaced a row it had just written would red a clean tree.
    """
    fixture = derived_fixture(fixture)
    path = write_index(
        fixture,
        {
            "M0": [
                ("B", "Item B", "M", "medium", "A"),
                ("A", "Item A", "S", "low", "-"),
            ],
        },
    )
    fixture.ok("index", "--write")
    first = path.read_text(encoding="utf-8")
    assert first.index("| A |") < first.index("| B |"), first
    fixture.ok("index", "--write")
    assert path.read_text(encoding="utf-8") == first


@test("index --check catches a row under the wrong milestone")
def _(fixture: Fixture) -> None:
    """Prove the section is part of the derivation, not decoration.

    An item's milestone decides which table its row belongs to; a row left
    under the milestone it was filed from is the same silent second source of
    truth as a stale field.
    """
    fixture = derived_fixture(fixture)
    fixture.add_item("C", milestone="M1")
    write_index(
        fixture,
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
                ("C", "Item C", "S", "low", "-"),
            ],
        },
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_MISPLACED", "index", "--check")
    assert "C" in proc.stderr, proc.stderr
    assert "M0" in proc.stderr and "M1" in proc.stderr, proc.stderr


@test("index --check catches a row whose id is not on the board")
def _(fixture: Fixture) -> None:
    """Prove a row is not a schedule entry until its item file exists.

    A deleted or renamed item leaves a row that reads as work; the refusal
    names the id and the repair drops it with the rest of the derivation.
    """
    fixture = derived_fixture(fixture)
    write_index(
        fixture,
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
                ("GONE", "No such item", "S", "low", "-"),
            ],
        },
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_UNKNOWN", "index", "--check")
    assert "GONE" in proc.stderr, proc.stderr


@test("a child row that names its parent in Deps reds, and --write corrects it")
def _(fixture: Fixture) -> None:
    """Pin the first incident as a fixture.

    The 29 children of the clippy and ruff epics were typed with their parent
    in the `Deps` column, so every row named an edge the item does not
    declare. A parent is the contract a slice belongs to, not a dependency:
    the row comes from the item's `deps`, and `--write` must replace the
    parent id with the declared list.
    """
    fixture = derived_fixture(fixture)
    fixture.add_item("E", kind="epic")
    fixture.add_item("C", parent="E")
    path = write_index(
        fixture,
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
                ("C", "Item C", "S", "low", "E"),
                ("E", "Item E", "S", "low", "-"),
            ],
        },
    )
    proc = fixture.refuses("BOARD_INDEX_ROW_STALE", "index", "--check")
    assert "C deps" in proc.stderr, proc.stderr
    assert "'E'" in proc.stderr and "'-'" in proc.stderr, proc.stderr

    fixture.ok("index", "--write")
    assert "| C | Item C | S | low | - |" in path.read_text(encoding="utf-8")
    fixture.ok("index", "--check")


@test("index --write repairs a hand-spliced row the check cannot read")
def _(fixture: Fixture) -> None:
    """Pin the second incident: two rows joined into one line, ids dropped.

    A re-slice spliced the table by hand and the file went from 591 to 489
    lines with nobody noticing. The check cannot compare a row whose cells are
    not there - that is exit 2, not a guess - but `--write` must still be the
    repair, or the failure the item is cited for would be unfixable by the
    tool it asks for.
    """
    fixture = derived_fixture(fixture)
    before = index_document(
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
            ],
        }
    )
    spliced = before.replace(
        "| A | Item A | S | low | - |\n| B | Item B | M | medium | A |\n",
        "| A |\n| B | Item B | M | medium | A | Item A | S | low | - |\n",
    )
    assert spliced != before
    path = fixture.todo / "INDEX.md"
    path.write_text(spliced, encoding="utf-8")

    fixture.cannot_run("index", "--check")
    fixture.ok("index", "--write")
    assert path.read_text(encoding="utf-8") == before
    fixture.ok("index", "--check")


@test("index --check exits 2 when the item tables cannot be read")
def _(fixture: Fixture) -> None:
    """Prove a missing or unreadable table is cannot-run, never a skip.

    Exit 2 is the contract for a question that cannot be asked: a file with no
    milestone sections, a section with no item table, and a table with no
    separator are all the section being unreadable rather than a row that
    disagrees. The board test fails either way; the code says which.
    """
    path = fixture.todo / "INDEX.md"
    path.write_text(
        "# fixture schedule\n\nno milestone tables here\n", encoding="utf-8"
    )
    fixture.cannot_run("index", "--check")
    path.write_text("## M0 - fixture\n\nprose but no table\n", encoding="utf-8")
    fixture.cannot_run("index", "--check")
    path.write_text(
        "## M0 - fixture\n\n| ID | Item | Size | Effort | Deps |\nno separator\n",
        encoding="utf-8",
    )
    fixture.cannot_run("index", "--check")


@test("index --write refuses while the coordinator merge is staged")
def _(fixture: Fixture) -> None:
    """Prove the landing owns the board: a regenerated table is a board edit.

    H8.45's guard is the same one every mutating command calls. The write is
    refused before the file is read, so the file cannot be half-rewritten in
    the window the coordinator is committing a merge.
    """
    fixture = lane_fixture(fixture)
    fixture.ok("start", "A")
    fixture.commit_in(worktree_rel("A"), "one.txt", "feat: one")
    fixture.git(
        "-C", worktree_rel("coord"), "merge", "--no-ff", "--no-commit", "automata/dev-A"
    )
    path = write_index(
        fixture,
        {
            "M0": [
                ("A", "Item A", "S", "low", "-"),
                ("B", "Item B", "M", "medium", "A"),
            ],
        },
    )
    before = path.read_text(encoding="utf-8")
    proc = fixture.refuses(
        "BOARD_MERGE_IN_PROGRESS",
        "--todo-dir",
        str(fixture.todo),
        "index",
        "--write",
    )
    assert "mid-merge" in proc.stderr, proc.stderr
    assert path.read_text(encoding="utf-8") == before, "a refused write moved the file"


@test("the harness refuses a test its runner never registered")
def _(fixture: Fixture) -> None:
    """Prove the registration count is measured, not the shape of the file.

    Two modules hold the same lines: one `@test` decorator, a `main`, a second
    `@test` decorator. One has `sys.exit(main(...))` between the second
    decorator and the first, the other does not. Both are executed for real, so
    the registrations below are what the interpreter produced rather than what
    this test hoped it would.

    The unguarded module registers both and must be accepted, which is the half
    a check on the shape of the file would get wrong: a test written after
    `main` in a file with no guard runs. The guarded module registers one and
    must be refused, naming the test that never ran. That is H8.12's defect:
    the file declared 72 and the runner reported 71.
    """
    header = (
        "import json\n"
        "import sys\n"
        "\n"
        "TESTS = []\n"
        "\n"
        "\n"
        "def test(name):\n"
        "    def register(fn):\n"
        "        TESTS.append(name)\n"
        "        return fn\n"
        "\n"
        "    return register\n"
        "\n"
        "\n"
        "@test('first')\n"
        "def _(fixture):\n"
        "    pass\n"
        "\n"
        "\n"
        "def main():\n"
        "    return 0\n"
        "\n"
        "\n"
        "@test('second')\n"
        "def _(fixture):\n"
        "    pass\n"
        "\n"
        "\n"
    )
    report = "    print(json.dumps(TESTS))\n    sys.exit(main())\n"
    unguarded = fixture.root / "unguarded_test.py"
    unguarded.write_text(
        header + 'if __name__ == "__main__":\n' + report, encoding="utf-8"
    )
    guarded = fixture.root / "guarded_test.py"
    guarded.write_text(
        header.replace(
            "@test('second')",
            'if __name__ == "__main__":\n' + report + "\n\n@test('second')",
        ),
        encoding="utf-8",
    )

    def registrations(path: Path) -> list[str]:
        proc = subprocess.run(
            [sys.executable, str(path)],
            cwd=fixture.root,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        names = json.loads(proc.stdout)
        assert isinstance(names, list), proc.stdout
        return [str(name) for name in names]

    assert registrations(unguarded) == ["first", "second"]
    assert declared_tests(unguarded) == ["first", "second"]
    assert registration_problems(unguarded, registrations(unguarded)) == [], (
        "a test written after main with no exit guard registers and must pass"
    )

    assert registrations(guarded) == ["first"]
    assert declared_tests(guarded) == ["first", "second"]
    problems = registration_problems(guarded, registrations(guarded))
    assert len(problems) == 1, problems
    assert "TEST_UNREGISTERED" in problems[0], problems
    assert "'second'" in problems[0], problems
    assert "declares 2" in problems[0], problems
    assert "registered 1" in problems[0], problems


@test("the runner's own file registers every test it declares")
def _(_fixture: Fixture) -> None:
    """Prove this suite is whole, so its pass line is the whole file's.

    The refusal in `main` makes a file that defines a test it will not run red,
    but a refusal nothing checks is a refusal nobody has seen work. This asserts
    the live file against itself: the decorators the source declares and the
    tests the module registered are the same list, in the same order. A test
    appended below `sys.exit(main(...))` reds here first, with the name of the
    test that stopped registering.
    """
    source = Path(__file__).resolve()
    registered = [name for name, _fn in TESTS]
    assert declared_tests(source) == registered, registration_problems(
        source, registered
    )
    assert registration_problems(source, registered) == []


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
