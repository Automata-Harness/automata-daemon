# automata-daemon - project facts

Read `~/workspace/automata/AGENTS.md` first; global policy is
`~/.config/opencode/AGENTS.md`.

`automata` CLI, `automatad`, and the web/WASM UI. Gate runs `scripts/ci/gates.sh`, `scripts/gates/web_lint.sh`, plus Playwright web tests. Build web assets with `scripts/build-web.sh` (needs wasm target and wasm-bindgen).

Commit with Angular + DCO as in the workspace policy. Keep secrets, runtime
state, caches and built binaries out of git.
