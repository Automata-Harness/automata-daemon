#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# CLI reachability: every daemon binary answers --help with its surface.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
check_help() {
    local binary=$1 expected=$2 output
    [ -x "$TARGET/debug/$binary" ] || {
        echo "reachability: missing binary $binary" >&2
        exit 2
    }
    output=$("$TARGET/debug/$binary" --help)
    [ -n "$output" ] || {
        echo "reachability: $binary --help printed nothing" >&2
        exit 1
    }
    case "$output" in
    *"$expected"*) ;;
    *)
        echo "reachability: $binary --help omits $expected" >&2
        exit 1
        ;;
    esac
}
check_help replen "usage: replen <verb>"
check_help replend "serve"
check_help replen-web "usage: replen-web"
echo "reachability: daemon CLI help surfaces clean"
