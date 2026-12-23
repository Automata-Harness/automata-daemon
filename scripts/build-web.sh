#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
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
        if ! cargo build -q -p automata-ui-web --target wasm32-unknown-unknown --release --locked; then
            echo "build-web: wasm32-unknown-unknown target is unavailable" >&2
            exit 2
        fi
        ;;
    esac
fi
cargo build -p automata-ui-web --target wasm32-unknown-unknown --release --locked
mkdir -p crates/automata-web/static
wasm-bindgen --target web --out-dir crates/automata-web/static --out-name app "$TARGET/wasm32-unknown-unknown/release/automata_ui_web.wasm"
cp crates/automata-ui-web/index.html crates/automata-web/static/index.html
cp crates/automata-ui-web/styles.css crates/automata-web/static/styles.css
cp crates/automata-ui-web/boot.js crates/automata-web/static/boot.js
cargo build -p automata-web --locked
