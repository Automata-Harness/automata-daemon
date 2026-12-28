#!/usr/bin/env python3
"""Delete one guard, and prove a test reds.

Every branch the coverage matrix adds is a claim about a case that must not be
confused with `covered`. A test that passes for the wrong reason is the defect
this script exists to catch: it takes the committed tree, deletes exactly one
guard, and requires the named test to fail. A mutation that survives is a test
that never proved anything.

# A nonzero exit is not a catch

The whole suite runs, and every named test has to be *listed among the
failures*. An exit code alone is satisfied by a build error or by an unrelated
test reddening while the deleted guard went unexamined, and the review that
filed this item found exactly that shape: `trigger-drift` passed while the test
it named could not tell the per-class reach rule from a global one. `trigger-reach`
is that rule's own mutation, and it is why `trigger-drift` now names two
fixtures - the drift it always tested, and the two-class one that only a
per-class reach set can pass.

The copy is built from `git archive HEAD`, never from the working tree, so the
mutation is applied to the commit under review and nothing in the checkout is
touched. `cargo clean -p automata-skills` runs before every Rust mutation because a
stale artifact can green a mutation falsely.

Usage
    python3 scripts/coord/skill_coverage_mutations.py --list
    python3 scripts/coord/skill_coverage_mutations.py <name>

Exit codes
    0  the mutation was caught: the test failed, as it must
    1  the mutation survived: the suite stayed green
    2  the mutation could not be applied, or the copy could not be built
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent

# The copy and the build cache are outside the checkout, so a mutation can
# never leave a stale artifact or a half-edited file behind.
MUT = Path("/tmp/opencode/A6.24-mut")  # noqa: S108 (the lane's approved scratch path)
CACHE = Path("/var/tmp/A6.24-mut-buildcache")  # noqa: S108 (the lane's build cache)

COVERAGE = "crates/automata-skills/src/coverage.rs"
EXPORTER = "scripts/coord/skill_coverage.py"
RUST = "rust"
PYTHON = "python"


@dataclass(frozen=True)
class Mutation:
    """One deleted guard, and the test that must notice."""

    name: str
    kind: str
    path: str
    old: str
    new: str
    tests: tuple[str, ...]


MUTATIONS: list[Mutation] = [
    Mutation(
        name="clean-room",
        kind=RUST,
        path=COVERAGE,
        old="""        let reason = if self.python && !self.clean_room.is_passed() {
            VerdictReason::NoCleanRoom
        } else if self""",
        new="""        let reason = if false {
            VerdictReason::NoCleanRoom
        } else if self""",
        tests=("a_skill_that_ships_code_needs_a_clean_room_pass",),
    ),
    Mutation(
        name="material-drift",
        kind=RUST,
        path=COVERAGE,
        old=".is_some_and(|recorded| recorded != &self.current)",
        new=".is_some_and(|_recorded| false)",
        tests=("material_changed_since_the_pass_is_stale",),
    ),
    Mutation(
        name="trigger-drift",
        kind=RUST,
        path=COVERAGE,
        old="        } else if !self.manual && !reached {",
        new="        } else if false {",
        tests=(
            "a_drifted_trigger_reds_the_covered_class",
            "a_skill_that_reaches_one_class_does_not_cover_another",
        ),
    ),
    Mutation(
        name="trigger-reach",
        kind=RUST,
        path=COVERAGE,
        old="""    let reached: BTreeSet<String> = group
        .iter()
        .flat_map(|trace| reached_skills(catalog, trace.task()))
        .collect();""",
        new="    let reached: BTreeSet<String> = named.iter().cloned().collect();",
        tests=("a_skill_that_reaches_one_class_does_not_cover_another",),
    ),
    Mutation(
        name="min-sessions",
        kind=RUST,
        path=COVERAGE,
        old="    if sessions < MIN_SESSIONS {",
        new="    if false {",
        tests=("too_few_sessions_is_unknown_and_never_a_guess",),
    ),
    Mutation(
        name="missing",
        kind=RUST,
        path=COVERAGE,
        old="    if installed.is_empty() {",
        new="    if false {",
        tests=("a_named_skill_that_is_not_installed_is_missing",),
    ),
    Mutation(
        name="orphan",
        kind=RUST,
        path=COVERAGE,
        old=".filter(|skill| !named.contains(skill.name().as_str()))",
        new=".filter(|_skill| true)",
        tests=("the_four_class_fixture_gets_one_status_each",),
    ),
    Mutation(
        name="trace-format",
        kind=RUST,
        path=COVERAGE,
        old="            Some(TRACES_FORMAT) => {}",
        new="            Some(_) => {}",
        tests=("the_trace_file_is_canonical_and_refuses_a_wrong_shape",),
    ),
    Mutation(
        name="trace-count",
        kind=RUST,
        path=COVERAGE,
        old="        if declared != Some(rows.len() as u64) {",
        new="        if false {",
        tests=("the_trace_file_is_canonical_and_refuses_a_wrong_shape",),
    ),
    Mutation(
        name="report-drift",
        kind=RUST,
        path=COVERAGE,
        old="            if actual != expected {",
        new="            if false {",
        tests=("the_committed_report_check_refuses_drift",),
    ),
    Mutation(
        name="exporter-open-items",
        kind=PYTHON,
        path=EXPORTER,
        old='    if "commit" not in front and front.get("state") != "closed":',
        new="    if False:",
        tests=("one session per recorded item",),
    ),
]


def fresh_copy() -> None:
    """Replace the mutation copy with the committed tree."""
    if MUT.exists():
        shutil.rmtree(MUT)
    MUT.mkdir(parents=True)
    archive = subprocess.run(
        ["git", "-C", str(ROOT), "archive", "HEAD"], capture_output=True, check=False
    )
    if archive.returncode != 0:
        failed = f"git archive failed: {archive.stderr.decode()}"
        raise SystemExit(failed)
    extract = subprocess.run(
        ["tar", "-x", "-C", str(MUT)],
        input=archive.stdout,
        capture_output=True,
        check=False,
    )
    if extract.returncode != 0:
        failed = f"tar failed: {extract.stderr.decode()}"
        raise SystemExit(failed)


def apply(mutation: Mutation) -> None:
    """Replace exactly one occurrence, and refuse anything else."""
    path = MUT / mutation.path
    text = path.read_text(encoding="utf-8")
    occurrences = text.count(mutation.old)
    if occurrences != 1:
        moved = (
            f"mutation `{mutation.name}`: {mutation.path} holds {occurrences} "
            f"copies of the guard, not one; the tree moved under the mutation"
        )
        raise SystemExit(moved)
    path.write_text(text.replace(mutation.old, mutation.new, 1), encoding="utf-8")


def run(mutation: Mutation) -> tuple[int, str]:
    """Run the mutated copy's suite, and return its exit code and its output.

    The whole file runs rather than one `cargo test` filter, because the
    question is which test *noticed*, and a filter would answer only whether
    one named test did. `output` is what the caller greps for the names.
    """
    if mutation.kind == RUST:
        environment = dict(os.environ, CARGO_TARGET_DIR=str(CACHE))
        clean = subprocess.run(
            ["cargo", "clean", "-p", "automata-skills"],
            cwd=MUT,
            env=environment,
            capture_output=True,
            check=False,
        )
        if clean.returncode != 0:
            failed = f"cargo clean failed: {clean.stderr.decode()}"
            raise SystemExit(failed)
        completed = subprocess.run(
            ["cargo", "test", "-p", "automata-skills", "--locked", "--lib"],
            cwd=MUT,
            env=environment,
            capture_output=True,
            check=False,
            text=True,
        )
        return completed.returncode, completed.stdout + completed.stderr
    completed = subprocess.run(
        [sys.executable, str(MUT / "scripts/coord/skill_coverage_test.py"), "-v"],
        cwd=MUT,
        capture_output=True,
        check=False,
        text=True,
    )
    return completed.returncode, completed.stdout + completed.stderr


def noticed(mutation: Mutation, output: str) -> list[str]:
    """Return the named tests that did not appear among the failures.

    A nonzero exit is not enough: the build could have failed, or an unrelated
    test could have reddened while the guard this mutation deleted went
    unexamined. Every named test has to be listed by the runner as a failure,
    which is the `failures:` block in a cargo run and the `FAIL  <name>` line
    in the exporter's own runner.
    """
    listed = set()
    for line in output.splitlines():
        stripped = line.strip()
        if line.startswith("    ") and "::" in stripped:
            listed.add(stripped.rsplit("::", 1)[-1])
        if stripped.startswith("FAIL  "):
            listed.add(stripped[len("FAIL  ") :].strip())
    return [test for test in mutation.tests if test not in listed]


def main(argv: list[str]) -> int:
    """Parse the arguments, apply one mutation and judge whether it was caught."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("name", nargs="?", help="the mutation to apply")
    parser.add_argument("--list", action="store_true", help="print the mutation names")
    options = parser.parse_args(argv[1:])
    if options.list or not options.name:
        for mutation in MUTATIONS:
            print(f"{mutation.name:22} {', '.join(mutation.tests)}")
        return 0
    chosen = [row for row in MUTATIONS if row.name == options.name]
    if not chosen:
        print(f"no mutation named `{options.name}`", file=sys.stderr)
        return 2
    mutation = chosen[0]
    fresh_copy()
    apply(mutation)
    code, output = run(mutation)
    if code == 0:
        print(
            f"MUTATION SURVIVED: `{mutation.name}` left "
            f"{', '.join(f'`{test}`' for test in mutation.tests)} green",
            file=sys.stderr,
        )
        return 1
    missing = noticed(mutation, output)
    if missing:
        print(
            f"MUTATION UNPROVEN: `{mutation.name}` reddened the suite without "
            f"{', '.join(f'`{test}`' for test in missing)} among the failures; "
            f"the exit code alone proves nothing",
            file=sys.stderr,
        )
        return 1
    print(
        f"mutation caught: `{mutation.name}` reds "
        f"{', '.join(f'`{test}`' for test in mutation.tests)} (exit {code})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
