//! Shared permission policy construction.
//!
//! The implementation lives in `replen-config` so the CLI explain verb and
//! the daemon consume the same layer-to-policy mapping. Re-exported here so the
//! daemon modules keep one import path.

pub use replen_base::replen_config::permission_policy::policies;
