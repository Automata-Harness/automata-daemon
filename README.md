# automata-daemon

Automata's workspace daemon, `automata` command-line client, loopback web
backend and Rust/WASM web frontend for local-first agent sessions.

## Status

Pre-1.0 public source. `dev` is the default integration branch and `main` is
release-only. Feature and fix PRs target `dev` and are squash-merged; release
PRs target `main` from `dev` with a merge commit. `automata-cli` is part of
the crates.io release set. `automata-daemon`, `automata-web` and
`automata-ui-web` are experimental and not published.

## Install and build

Prerequisites are Rust 1.100, Python 3.14 and Node 22. Building the web frontend
also needs the `wasm32-unknown-unknown` target and `wasm-bindgen-cli` 0.2.130.
Full prerequisites, prefix layout and extension setup are in the umbrella
[docs/install.md](https://github.com/Automata-Harness/automata/blob/dev/docs/install.md).

From a checkout:

```sh
git clone https://github.com/Automata-Harness/automata-daemon.git
cd automata-daemon
bash scripts/bootstrap-dev.sh
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.130
bash scripts/build-web.sh
cargo build --workspace --locked --bins
```

`scripts/bootstrap-dev.sh` checks out the pinned sibling repositories from
`deps.toml` and installs the commit hook. `scripts/build-web.sh` builds
`automata-ui-web` for `wasm32-unknown-unknown`, runs `wasm-bindgen` into
`crates/automata-web/static/` and builds `automata-web`. Generated frontend
files are ignored and never committed.

## What is inside

| Crate             | Binary or target | Purpose                                      | Distribution                |
| ----------------- | ---------------- | -------------------------------------------- | --------------------------- |
| `automata-cli`    | `automata`       | Command-line client over the daemon protocol | crates.io release set       |
| `automata-daemon` | `automatad`      | Workspace daemon: one writer, one event log  | Experimental, not published |
| `automata-web`    | `automata-web`   | Loopback Rust web backend                    | Experimental, not published |
| `automata-ui-web` | WASM module      | Rust/WASM web frontend                       | Experimental, not published |

## Usage

The TUI starts or discovers the workspace daemon automatically. To serve a
workspace explicitly, run `automatad serve --root ~/project`. The CLI works
with the mock provider and needs no credentials:

```sh
automatad serve --root ~/project &
automata init --root ~/project
automata config check --root ~/project
automata run "say hi" --provider mock --root ~/project
```

Continue with the umbrella
[docs/tutorial.md](https://github.com/Automata-Harness/automata/blob/dev/docs/tutorial.md).
Set `MALLOC_ARENA_MAX=4` in the environment that launches `automatad` on glibc
systems to cap retained allocator arenas; set `AUTOMATA_MEMORY_LOG=1` to log
RSS at startup and every `AUTOMATA_MEMORY_LOG_INTERVAL_SECS` seconds (default
30).

## Tests

Run the repository gates and config checks before review:

```sh
bash scripts/ci/gates.sh
bash scripts/gates/config.sh
python3 scripts/ci/hygiene.py
```

Focused checks are `cargo test --workspace --locked`, `node tests/web/run.mjs`
and `node tests/web/daemon.mjs`. Gate exit codes are 0 clean, 1 violation and 2
cannot-run; a missing tool is never green.

## Documentation

- Umbrella architecture: [docs/architecture.md](https://github.com/Automata-Harness/automata/blob/dev/docs/architecture.md)
- Protocol and clients: [docs/protocol.md](https://github.com/Automata-Harness/automata/blob/dev/docs/protocol.md), [docs/clients.md](https://github.com/Automata-Harness/automata/blob/dev/docs/clients.md)
- Configuration and permissions: [docs/configuration.md](https://github.com/Automata-Harness/automata/blob/dev/docs/configuration.md), [docs/permissions.md](https://github.com/Automata-Harness/automata/blob/dev/docs/permissions.md)
- Getting started and support: [docs/install.md](https://github.com/Automata-Harness/automata/blob/dev/docs/install.md), [docs/tutorial.md](https://github.com/Automata-Harness/automata/blob/dev/docs/tutorial.md), [docs/troubleshooting.md](https://github.com/Automata-Harness/automata/blob/dev/docs/troubleshooting.md), [docs/faq.md](https://github.com/Automata-Harness/automata/blob/dev/docs/faq.md)
- Client and UI guides: [docs/tui.md](https://github.com/Automata-Harness/automata/blob/dev/docs/tui.md), [docs/extensions.md](https://github.com/Automata-Harness/automata/blob/dev/docs/extensions.md)
- Community: [GOVERNANCE.md](GOVERNANCE.md), [SUPPORT.md](SUPPORT.md), [MAINTAINERS.md](MAINTAINERS.md), [ROADMAP.md](ROADMAP.md), [CHANGELOG.md](CHANGELOG.md)

## Contributing

Use Angular commit messages (`type(scope): lowercase imperative description`)
with a DCO `Signed-off-by:` trailer (`git commit -s`), and open PRs against
`dev`. See [CONTRIBUTING.md](CONTRIBUTING.md), [GOVERNANCE.md](GOVERNANCE.md)
and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Install the commit hook with
`bash scripts/install-hooks.sh`.

## Security

Follow [SECURITY.md](SECURITY.md) to report vulnerabilities; do not open a
public issue for an exploitable defect.

## License

Licensed under MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE).
