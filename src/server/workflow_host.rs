//! The daemon's name for the one production workflow host.
//!
//! H8.42 moved the host to `crates/replen-workflow-host` so the daemon and
//! `replen run` run the same type instead of two hosts beside each other. This
//! module stays because `turn.rs` names `crate::server::workflow_host::...`, and it
//! declares no type, no effect and no writer of its own: it re-exports the
//! crate, and the type the daemon builds is the type the headless entry point
//! builds.
//!
//! The dependency direction is `replen-daemon -> replen-workflow-host`. The host does
//! not link the daemon, and its own dependencies do not either, so there is no
//! cycle; `scripts/scaffold.py` is the census that declares the edge.

pub use replen_base::replen_workflow_host::*;
