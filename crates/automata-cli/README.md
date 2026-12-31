# automata-cli

The `automata` command.

[![crates.io](https://img.shields.io/crates/v/automata-cli.svg)](https://crates.io/crates/automata-cli)
[![docs.rs](https://docs.rs/automata-cli/badge.svg)](https://docs.rs/automata-cli)
[![CI](https://github.com/Automata-Harness/automata-daemon/actions/workflows/ci.yml/badge.svg)](https://github.com/Automata-Harness/automata-daemon/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/automata-cli.svg)](../../LICENSE-MIT)
[![MSRV](https://img.shields.io/badge/MSRV-1.100-blue.svg)](../../Cargo.toml)

## Status

Pre-1.0 (`0.x`) public source. The CLI surface and the Rust API may change
between minor releases until 1.0. `dev` is the integration branch and `main`
is release-only. `automata-cli` is part of the crates.io release set; the
sibling daemon and web crates are experimental and not published. See the
umbrella repository for the release plan
([README](https://github.com/Automata-Harness/automata/blob/dev/README.md)).

## Install

For the `automata` binary:

```sh
cargo install automata-cli --locked
```

To use the library from another crate:

```sh
cargo add automata-cli
```

The binary needs Rust 1.100 or newer to build. Daemon-backed verbs (for
example `automata run`) also need the workspace daemon `automatad`, which is
installed by the umbrella `install.sh` and is not part of this crate. Local
commands such as `automata --help`, `automata init` and
`automata config check` do not need a running daemon.

## What it does

`automata-cli` provides the `automata` command line and a thin library over
the daemon protocol. A verb lives in its own module, so the daemon reaches the
same function a terminal does. The dispatcher and the help text share one
verb table, and a verb that cannot run in a build exits with status 2 and
names the missing prerequisite instead of pretending to succeed.

Verbs cover workspace setup and diagnostics, configuration and permissions,
provider authentication and model routing, headless runs, sessions, memory,
search, notifications, background tasks, delegation, automations, extensions,
skills, plugins, vault, graph, replay, cost, telemetry, backup and restore.
Run `automata --help` for the full list.

Exit codes are 0 for success, 1 for a failed check, and 2 when the command
cannot run (usage error, unimplemented verb, or missing dependency).

## Quickstart

The mock provider needs no credentials. From the umbrella
[tutorial](https://github.com/Automata-Harness/automata/blob/dev/docs/tutorial.md):

```sh
git init -q ~/project
automatad serve --root ~/project &
automata init --root ~/project
automata config check --root ~/project
automata run "say hi" --provider mock --root ~/project
```

To use a real provider, add a credential with `automata auth set` (the value
comes from stdin or an environment variable, never argv). Store diagnostics
with `automata support --root ~/project --out /tmp/automata-support --json`.

## Features, MSRV and platforms

No optional Cargo features are defined. The minimum supported Rust version is
1.100 (edition 2024). The crate uses Unix process, socket and user APIs
through `nix`; run it on Unix-like systems.

## Documentation

- API reference: [docs.rs/automata-cli](https://docs.rs/automata-cli)
- Source repository: [Automata-Harness/automata-daemon](https://github.com/Automata-Harness/automata-daemon)
- Protocol and clients: [docs/protocol.md](https://github.com/Automata-Harness/automata/blob/dev/docs/protocol.md), [docs/clients.md](https://github.com/Automata-Harness/automata/blob/dev/docs/clients.md)
- Configuration and permissions: [docs/configuration.md](https://github.com/Automata-Harness/automata/blob/dev/docs/configuration.md), [docs/permissions.md](https://github.com/Automata-Harness/automata/blob/dev/docs/permissions.md)
- Install and troubleshooting: [docs/install.md](https://github.com/Automata-Harness/automata/blob/dev/docs/install.md), [docs/troubleshooting.md](https://github.com/Automata-Harness/automata/blob/dev/docs/troubleshooting.md)
- Repository README: [../../README.md](../../README.md)

## Contributing and security

Report vulnerabilities through [SECURITY.md](../../SECURITY.md); do not open a
public issue for an exploitable defect. See [CONTRIBUTING.md](../../CONTRIBUTING.md)
for Angular commits, DCO sign-off, the `dev` PR target and local gates.

## License

Licensed under MIT OR Apache-2.0. See [LICENSE-MIT](../../LICENSE-MIT) and
[LICENSE-APACHE](../../LICENSE-APACHE).
