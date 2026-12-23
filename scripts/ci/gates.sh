#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
sh scripts/gates/shell_lint.sh
bash scripts/gates/format.sh
bash scripts/gates/web_lint.sh
python3 scripts/gates/rust_deps.py
bash scripts/build-web.sh
command -v cargo >/dev/null || {
    echo "gates: cargo missing" >&2
    exit 2
}
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
RUSTDOCFLAGS="-Dwarnings" cargo doc --workspace --no-deps --all-features --locked
cargo build --workspace --locked --bins
if [ -f "$ROOT/../automata-base/Cargo.toml" ]; then
    (cd "$ROOT/../automata-base" && cargo build --locked -p automata-sandbox-exec)
fi
bash scripts/gates/reachability.sh
target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
export AUTOMATA_DAEMON="$target_dir/debug/automatad"
export AUTOMATA_TARGET_DIR="$target_dir"
cargo test --workspace --locked
node tests/web/run.mjs
node tests/web/daemon.mjs
