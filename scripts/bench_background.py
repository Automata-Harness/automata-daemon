#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Measure background worktree tasks, peak worker RSS, disk and recovery time."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


def run(binary: Path, root: Path, args: list[str]) -> dict:
    full = list(args)
    if "--" in full:
        index = full.index("--")
        full[index:index] = ["--root", str(root)]
    else:
        full.extend(["--root", str(root)])
    result = subprocess.run(
        [str(binary), "bg", *full],
        text=True,
        capture_output=True,
    )
    if result.returncode != 0 and args[0] not in {"start"}:
        raise RuntimeError(f"automata bg {args}: {result.stderr}{result.stdout}")
    return json.loads(result.stdout) if result.stdout.strip() else {}


def git(root: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


def init_repo(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    git(root, "init", "-q")
    git(root, "config", "user.email", "bench@example.com")
    git(root, "config", "user.name", "Bench")
    (root / "README.md").write_text("benchmark fixture\n")
    git(root, "add", "README.md")
    git(root, "commit", "-q", "-m", "init")


def tree_bytes(root: Path) -> int:
    total = 0
    for directory, _dirs, files in os.walk(root):
        for name in files:
            path = Path(directory) / name
            try:
                total += path.stat().st_size
            except OSError:
                pass
    return total


def worker_rss_kib(pids: list[int]) -> int:
    total = 0
    for pid in pids:
        try:
            for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    total += int(line.split()[1])
                    break
        except OSError:
            pass
    return total


def wait_completed(
    binary: Path, root: Path, ids: list[str], timeout: float = 10.0
) -> float:
    start = time.perf_counter()
    deadline = start + timeout
    pending = set(ids)
    while pending and time.perf_counter() < deadline:
        tasks = run(binary, root, ["list"])
        for task in tasks:
            if task["id"] in pending and task["status"] in {"completed", "failed"}:
                pending.remove(task["id"])
        if pending:
            time.sleep(0.01)
    if pending:
        raise RuntimeError(f"tasks did not finish: {sorted(pending)}")
    return time.perf_counter() - start


def measure(binary: Path, count: int) -> dict:
    temp = Path(
        tempfile.mkdtemp(prefix=f"automata-bg-bench-{count}-", dir="/tmp/opencode")
    )
    root = temp / "repo"
    try:
        init_repo(root)
        run(
            binary,
            root,
            [
                "limits",
                "--max-concurrency",
                str(count),
                "--rate-limit",
                "1000",
                "--budget-total",
                str(1000 * count),
                "--budget-task",
                "1000",
            ],
        )
        ids: list[str] = []
        started = time.perf_counter()
        for index in range(count):
            script = (
                'while [ ! -s "$AUTOMATA_TASK_INBOX" ]; do :; done; '
                f"printf '%s' \"$AUTOMATA_TASK_ID\" > task-{index}.txt"
            )
            task = run(
                binary,
                root,
                [
                    "start",
                    "--title",
                    f"bench-{index}",
                    "--",
                    "/bin/sh",
                    "-c",
                    script,
                ],
            )
            ids.append(task["id"])
        start_elapsed = time.perf_counter() - started
        tasks = run(binary, root, ["list"])
        pids = [task["pid"] for task in tasks if task.get("pid")]
        rss = worker_rss_kib(pids)
        disk_active = tree_bytes(root)
        for task_id in ids:
            run(binary, root, ["steer", "--id", task_id, "--message", "go"])
        complete_elapsed = wait_completed(binary, root, ids)
        throughput = count / max(start_elapsed + complete_elapsed, 1e-6)
        cleanup_start = time.perf_counter()
        for task_id in ids:
            run(binary, root, ["cleanup", "--id", task_id, "--force"])
        cleanup_elapsed = time.perf_counter() - cleanup_start
        disk_cleaned = tree_bytes(root)
        return {
            "tasks": count,
            "start_ms": round(start_elapsed * 1000, 1),
            "complete_ms": round(complete_elapsed * 1000, 1),
            "throughput_tasks_per_sec": round(throughput, 1),
            "peak_worker_rss_kib": rss,
            "disk_active_bytes": disk_active,
            "cleanup_ms": round(cleanup_elapsed * 1000, 1),
            "disk_cleaned_bytes": disk_cleaned,
        }
    finally:
        shutil.rmtree(temp, ignore_errors=True)


def measure_recovery(binary: Path) -> dict:
    temp = Path(tempfile.mkdtemp(prefix="automata-bg-recover-", dir="/tmp/opencode"))
    root = temp / "repo"
    try:
        init_repo(root)
        run(binary, root, ["limits", "--max-concurrency", "1", "--rate-limit", "100"])
        task = run(
            binary,
            root,
            [
                "start",
                "--title",
                "orphan",
                "--",
                "/bin/sh",
                "-c",
                "while [ ! -f stop.txt ]; do :; done",
            ],
        )
        started = time.perf_counter()
        report = run(binary, root, ["recover"])
        elapsed = time.perf_counter() - started
        after = run(binary, root, ["status", "--id", task["id"]])
        return {
            "recovery_ms": round(elapsed * 1000, 1),
            "orphaned": report["orphaned"],
            "cleaned": report["cleaned"],
            "status": after["status"],
            "disk_after_recovery_bytes": tree_bytes(root),
        }
    finally:
        shutil.rmtree(temp, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--bin",
        default=str(Path(__file__).resolve().parents[1] / "target/debug/automata"),
    )
    parser.add_argument("--counts", default="1,2,4")
    args = parser.parse_args()
    binary = Path(args.bin)
    counts = [int(part) for part in args.counts.split(",")]
    results = [measure(binary, count) for count in counts]
    recovery = measure_recovery(binary)
    print(json.dumps({"parallel": results, "recovery": recovery}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
