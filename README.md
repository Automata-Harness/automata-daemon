# replen-daemon

Library-first daemon framework for the Replen harness. It contains:

- `embed`: the embeddable `DaemonBuilder` / `DaemonHandle` API (feature `embed`),
  with in-memory, Unix-socket and HTTP transports and extension registries.
- `cli`: the `replen` command verbs (feature `cli`).
- `web`: the loopback HTTP/SSE backend and embedded UI assets (feature `web`).
- `server`: the workspace daemon protocol and `replend` verbs (feature `server`).

The default binary `replend` and the CLI/web binaries are thin wrappers in their
own repositories. Specialized applications can depend on this crate directly
and compose a daemon without launching a separate process.
