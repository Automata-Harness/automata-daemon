#!/bin/sh
# Wave report: one round of the board, as a digest.
#
# This is what the coordinator runs to answer "what is happening now" without
# reading ninety-eight files. It is read-only: it never starts, reports,
# reviews, merges or closes anything. Mutating commands stay explicit and
# separate, so a wave is never driven by accident.
#
# Exit codes
#   0  the board is consistent
#   1  drift found (doctor reports it)
#   2  the board could not be read

set -eu

CDPATH=
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$ROOT"

command -v python3 >/dev/null 2>&1 || {
    echo "CANNOT RUN  python3 is not installed" >&2
    exit 2
}

BOARD="python3 scripts/coord/dispatch.py"
$BOARD validate >/dev/null || exit 2

$BOARD status --json | python3 -c '
import json, sys

items = json.load(sys.stdin)
lanes = int(sys.argv[1])
waves = sys.argv[2]

by_state = {}
for item in items:
    by_state.setdefault(item["state"], []).append(item)

# An epic is a contract, and the board records that in its `parent` graph: the
# items that name it as their parent are its slices. Its state is derived from
# theirs, so a live epic reads `in-progress` while no lane is running - `start`
# refuses it a worktree. Counting it here would report a container as an agent,
# and the count is what `plan` derives its lane headroom from. No other kind
# can be `in-progress` without a lane (`audit` reports from `open`), so the
# graph answers the question without a second copy of the board kind table.
epic_ids = {item["parent"] for item in items if item["parent"]}


def line(item, detail):
    print("  {:<7} {:<4} {:<7} {}".format(item["id"], item["size"], item["effort"], detail))


print("wave report   {}   {} lanes".format(waves, lanes))
print("-" * 66)

active = [i for i in by_state.get("in-progress", []) if i["id"] not in epic_ids]
print("in-progress ({})".format(len(active)))
for item in active:
    detail = item["title"]
    if item["findings"]:
        detail += "   [rework: {}]".format(item["findings"][-1][:48])
    line(item, detail)
if not active:
    print("  none")

review = by_state.get("in-review", [])
print("in-review ({})".format(len(review)))
for item in review:
    detail = item["title"]
    verdict = item["verdict"] or "pending"
    detail += "   [verdict {}]".format(verdict)
    if item["commit"]:
        detail += "   " + item["commit"][:8]
    line(item, detail)
if not review:
    print("  none")

ready = [i for i in by_state.get("open", []) if i["ready"]]
print("ready ({})".format(len(ready)))
for item in ready:
    line(item, item["title"])
if not ready:
    print("  none")

waiting = [i for i in by_state.get("open", []) if not i["ready"]]
if waiting:
    print("waiting ({})".format(len(waiting)))
    seen = {}
    for item in waiting:
        seen[item["blocked_reason"]] = seen.get(item["blocked_reason"], 0) + 1
    for reason, count in sorted(seen.items(), key=lambda kv: -kv[1])[:6]:
        print("  {:<4} {}".format(count, reason))

closed = by_state.get("closed", [])
if closed:
    outcomes = {}
    derived = []
    for item in closed:
        if item["outcome"] is None:
            # A derived-closed epic carries no outcome until `close` records
            # one. That absence is not an outcome, and `None=1` in a summary of
            # outcomes was the reporter counting its own gap as a board word.
            derived.append(item["id"])
            continue
        outcomes[item["outcome"]] = outcomes.get(item["outcome"], 0) + 1
    parts = ["{}={}".format(k, v) for k, v in sorted(outcomes.items())]
    if derived:
        parts.append("derived-closed={} ({})".format(len(derived), " ".join(derived)))
    print("closed ({})   {}".format(len(closed), ", ".join(parts)))
' "$($BOARD plan --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["lanes"])')" "$($BOARD waves | head -1)"

printf '\n'
if $BOARD doctor >/dev/null 2>&1; then
    printf 'drift: none\n'
else
    printf 'drift:\n'
    $BOARD doctor 2>&1 | sed 's/^/  /'
    exit 1
fi
