//! Library-first daemon framework for the Replen harness.
//!
//! The crate is split into feature-gated layers:
//!
//! - [`DaemonBuilder`] (feature `embed`): builders and registries for embedding
//!   a specialized daemon in another binary without launching a child process.
//! - [`cli`] (feature `cli`): the `replen` command implementation.
//! - [`web`] (feature `web`): the loopback HTTP/SSE backend and UI asset server.
//! - [`server`] (feature `server`): the workspace daemon protocol (`replend`).
//!
//! The binary repositories are thin wrappers around these modules.

#[cfg(feature = "embed")]
mod builder;
#[cfg(feature = "embed")]
mod extensions;
#[cfg(feature = "embed")]
mod transport;

#[cfg(feature = "embed")]
pub use builder::{Daemon, DaemonBuilder, DaemonConfig, DaemonHandle};
#[cfg(feature = "embed")]
pub use extensions::{
    ActionHandler, ActionResult, AutomationHandler, DaemonError, DaemonEvent, EventHandler,
    HttpRequest, HttpResponse, HttpRouteHandler,
};
#[cfg(feature = "embed")]
pub use transport::{Transport, TransportEndpoint};

#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "web")]
pub mod web;
