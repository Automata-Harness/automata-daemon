//! Shared permission policy construction.
//!
//! The implementation lives in `automata-config` so the CLI explain verb and
//! the daemon consume the same layer-to-policy mapping. Re-exported here so the
//! daemon modules keep one import path.

pub use automata_config::permission_policy::policies;
