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

## Memory footprint

`automatad` does not broadcast full snapshots on events: subscribers receive a
compact `(epoch, revision)` signal and fetch the current projection when they
wake up. Snapshots are lean and transcript-windowed, context round message
bodies live in `.automata/sessions/<session>/context/*.json` and are fetched
lazily by the System/Context view, and the protocol hub's in-memory replay log
is bounded to 4096 events or 8 MiB, whichever comes first.

Measured with a synthetic session (2 KiB prompt and answer per round):

| Workload   | Old daemon VmRSS | New daemon VmRSS | `/api/state` old -> new |
| ---------- | ---------------: | ---------------: | ----------------------- |
| 110 rounds |           7.2 GB |            95 MB | 25.7 MB -> 80 KB        |
| 300 rounds |              n/a |           239 MB | n/a -> 81 KB            |

On glibc systems the malloc arena count is the next lever: each daemon thread
can otherwise retain a freed snapshot buffer. Cap it in the environment that
launches `automatad` (the daemon inherits it from its parent):

```sh
MALLOC_ARENA_MAX=4 automatad serve --root <workspace>
```

At 110 rounds that measured 48 MB VmRSS instead of 95 MB. Set
`AUTOMATA_MEMORY_LOG=1` to log `automatad: rss_kb=<n>` from `/proc/self/status`
at startup and every `AUTOMATA_MEMORY_LOG_INTERVAL_SECS` seconds (default 30).
For a repeatable profile against a local mock provider, run:

```sh
python3 scripts/ci/mem_profile.py --prompts 110 --max-rss-kb 1048576
```

The harness prints the per-prompt RSS samples, `VmHWM`, anonymous `smaps`
chunks, and the final `/api/state` and `/api/tui/state` payload sizes; it exits
non-zero when `--max-rss-kb` is exceeded.
