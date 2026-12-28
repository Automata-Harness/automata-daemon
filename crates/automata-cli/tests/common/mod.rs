//! The scratch directory the `automata-cli` integration tests build their
//! workspaces in.
//!
//! The guard is [`automata_testkit::TempDir`], re-exported rather than copied: it
//! used to live here, and the three other crates that needed one had each
//! grown their own, all of them defaulting to the process temporary directory.
//! `scripts/gates/tmpdir.py` now forbids a second construction of that path, so
//! this module keeps the name the tests already use and the implementation
//! lives once, in `crates/automata-testkit/src/tempdir.rs`.
//!
//! # Why `/tmp/opencode` and not `/tmp`
//!
//! `/tmp` here is a 16 GiB quota'd tmpfs, and it has filled before: a hundred
//! runs of a suite that made a fixture per test and never removed it left
//! thousands of directories and gigabytes behind, and nothing reported it.
//! `/tmp/opencode` is the directory the environment approves for external
//! access and the one every other crate in this tree uses.
//!
//! `target/` is worse than `/tmp`, not better: it is inside a git repository,
//! so a test that asserts "this is not a repository" - which several of these
//! do, through `doctor`'s git check - would find the checkout's own `.git` by
//! walking up and pass for the wrong reason.
//!
//! # Why cleanup raises
//!
//! A cleanup that cannot fail is the same as no cleanup: the directory stays,
//! the test stays green, and the leak is discovered by whoever finds the disk
//! full. The guard removes its directory when the test ends and **panics if it
//! cannot**, so a fixture that leaks fails the test that leaked it. The one
//! exception is a drop while the thread is already panicking, where a second
//! panic would abort the process and hide the first failure.

pub use automata_testkit::TempDir;
