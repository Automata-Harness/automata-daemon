#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR=""
ASSETS_ONLY=0
while (($# > 0)); do
    case "$1" in
    --out-dir)
        if (($# < 2)); then
            echo "build-web: --out-dir needs a path" >&2
            exit 2
        fi
        OUT_DIR="$2"
        shift 2
        ;;
    --assets-only)
        ASSETS_ONLY=1
        shift
        ;;
    *)
        echo "usage: build-web.sh [--out-dir DIR] [--assets-only]" >&2
        exit 2
        ;;
    esac
done
OUT_DIR="${OUT_DIR:-$ROOT/crates/replen-web/static}"
cd "$ROOT"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
command -v cargo >/dev/null || {
    echo "build-web: cargo missing" >&2
    exit 2
}
command -v wasm-bindgen >/dev/null || {
    echo "build-web: wasm-bindgen missing" >&2
    exit 2
}
if command -v rustup >/dev/null; then
    installed_targets=$(rustup target list --installed 2>/dev/null || true)
    case "$installed_targets" in
    *wasm32-unknown-unknown*) ;;
    *)
        # A toolchain may carry the target directory without a rustup manifest
        # entry; let cargo decide whether the target is usable below.
        if ! cargo build -q -p replen-ui-web --target wasm32-unknown-unknown --release --locked; then
            echo "build-web: wasm32-unknown-unknown target is unavailable" >&2
            exit 2
        fi
        ;;
    esac
fi
cargo build -p replen-ui-web --target wasm32-unknown-unknown --release --locked
mkdir -p "$OUT_DIR"
wasm-bindgen --target web --out-dir "$OUT_DIR" --out-name app "$TARGET/wasm32-unknown-unknown/release/replen_ui_web.wasm"
cp crates/replen-ui-web/index.html "$OUT_DIR/index.html"
cp crates/replen-ui-web/styles.css "$OUT_DIR/styles.css"
cp crates/replen-ui-web/boot.js "$OUT_DIR/boot.js"
if ((ASSETS_ONLY)); then
    exit 0
fi
cargo build -p replen-web --locked
