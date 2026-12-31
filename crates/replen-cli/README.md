# replen-cli

The `replen` command.

[![crates.io](https://img.shields.io/crates/v/replen-cli.svg)](https://crates.io/crates/replen-cli)
[![docs.rs](https://docs.rs/replen-cli/badge.svg)](https://docs.rs/replen-cli)
[![CI](https://github.com/Automata-Harness/replen-daemon/actions/workflows/ci.yml/badge.svg)](https://github.com/Automata-Harness/replen-daemon/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/replen-cli.svg)](../../LICENSE-MIT)
[![MSRV](https://img.shields.io/badge/MSRV-1.100-blue.svg)](../../Cargo.toml)

## Status

Pre-1.0 (`0.x`) public source. The CLI surface and the Rust API may change
between minor releases until 1.0. `dev` is the integration branch and `main`
is release-only. `replen-cli` is part of the crates.io release set; the
sibling daemon and web crates are experimental and not published. See the
umbrella repository for the release plan
([README](https://github.com/Automata-Harness/replen/blob/dev/README.md)).

## Install

For the `replen` binary:

```sh
cargo install replen-cli --locked
```

To use the library from another crate:

```sh
cargo add replen-cli
```

The binary needs Rust 1.100 or newer to build. Daemon-backed verbs (for
example `replen run`) also need the workspace daemon `replend`, which is
installed by the umbrella `install.sh` and is not part of this crate. Local
commands such as `replen --help`, `replen init` and
`replen config check` do not need a running daemon.

## What it does

`replen-cli` provides the `replen` command line and a thin library over
the daemon protocol. A verb lives in its own module, so the daemon reaches the
same function a terminal does. The dispatcher and the help text share one
verb table, and a verb that cannot run in a build exits with status 2 and
names the missing prerequisite instead of pretending to succeed.

Verbs cover workspace setup and diagnostics, configuration and permissions,
provider authentication and model routing, headless runs, sessions, memory,
search, notifications, background tasks, delegation, automations, extensions,
skills, plugins, vault, graph, replay, cost, telemetry, backup and restore.
Run `replen --help` for the full list.

Exit codes are 0 for success, 1 for a failed check, and 2 when the command
cannot run (usage error, unimplemented verb, or missing dependency).

## Quickstart

The mock provider needs no credentials. From the umbrella
[tutorial](https://github.com/Automata-Harness/replen/blob/dev/docs/tutorial.md):

```sh
git init -q ~/project
replend serve --root ~/project &
replen init --root ~/project
replen config check --root ~/project
replen run "say hi" --provider mock --root ~/project
```

To use a real provider, add a credential with `replen auth set` (the value
comes from stdin or an environment variable, never argv). Store diagnostics
with `replen support --root ~/project --out /tmp/replen-support --json`.

## Features, MSRV and platforms

No optional Cargo features are defined. The minimum supported Rust version is
1.100 (edition 2024). The crate uses Unix process, socket and user APIs
through `nix`; run it on Unix-like systems.

## Documentation

- API reference: [docs.rs/replen-cli](https://docs.rs/replen-cli)
- Source repository: [Automata-Harness/replen-daemon](https://github.com/Automata-Harness/replen-daemon)
- Protocol and clients: [docs/protocol.md](https://github.com/Automata-Harness/replen/blob/dev/docs/protocol.md), [docs/clients.md](https://github.com/Automata-Harness/replen/blob/dev/docs/clients.md)
- Configuration and permissions: [docs/configuration.md](https://github.com/Automata-Harness/replen/blob/dev/docs/configuration.md), [docs/permissions.md](https://github.com/Automata-Harness/replen/blob/dev/docs/permissions.md)
- Install and troubleshooting: [docs/install.md](https://github.com/Automata-Harness/replen/blob/dev/docs/install.md), [docs/troubleshooting.md](https://github.com/Automata-Harness/replen/blob/dev/docs/troubleshooting.md)
- Repository README: [../../README.md](../../README.md)

## Contributing and security

Report vulnerabilities through [SECURITY.md](../../SECURITY.md); do not open a
public issue for an exploitable defect. See [CONTRIBUTING.md](../../CONTRIBUTING.md)
for Angular commits, DCO sign-off, the `dev` PR target and local gates.

## License

Licensed under MIT OR Apache-2.0. See [LICENSE-MIT](../../LICENSE-MIT) and
[LICENSE-APACHE](../../LICENSE-APACHE).
