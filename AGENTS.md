# replen-daemon - project facts

Read `~/workspace/replen/AGENTS.md` first; global policy is
`~/.config/opencode/AGENTS.md`.

`replen` CLI, `replend`, and the web/WASM UI. Gate runs `scripts/ci/gates.sh`, `scripts/gates/web_lint.sh`, plus Playwright web tests. Build web assets with `scripts/build-web.sh` (needs wasm target and wasm-bindgen).

Checkout `cargo run --release --bin replen` or `--bin replend` builds local
path crates and sibling `replen-sandbox-exec` automatically;
`REPLEN_NO_AUTOBUILD=1` disables this.

Commit with Angular + DCO as in the workspace policy. Keep secrets, runtime
state, caches and built binaries out of git.
