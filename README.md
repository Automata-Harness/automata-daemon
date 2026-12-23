# automata-daemon

Private repository. Workspace daemon, `automata` CLI, loopback web backend and Rust/WASM web frontend.

- Pre-production active/default branch: `main` (direct pushes allowed; single squashed `chore: init v0.1` history). Production branch and release policy activates later.
- Commits: Angular format with DCO sign-off; PR title checked with the same checker.
- Required check: `ci-required` (fail-closed aggregate). Local gate: `bash scripts/ci/gates.sh`; hygiene: `python3 scripts/ci/hygiene.py`; commits: `python3 scripts/ci/check_commits.py`.
- All repositories remain private. No crates.io/PyPI/npm/Pages/public release while private; publishing checks are dry-run only.
- Package/module layout and configuration contract: see `docs/` in the umbrella repository and the root plan in `~/.opencode/plan/automata-private-multirepo-todolist.md`.

## Building the web frontend

`scripts/build-web.sh` compiles `automata-ui-web` for `wasm32-unknown-unknown`, runs
`wasm-bindgen` into `crates/automata-web/static/`, and builds the Rust web server.
The generated frontend files are ignored and are never committed; run
`rustup target add wasm32-unknown-unknown` and install `wasm-bindgen-cli` at the
locked `wasm-bindgen` version first.
