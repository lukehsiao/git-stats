//! Internal library crate for the `git-stats` binary and its integration tests.
//!
//! `git-stats` aggregates per-Author commit statistics from a git repository or jj workspace. The
//! crate exposes its modules only for the binary and integration tests. It does not provide a
//! stable public Rust library interface.
//!
//! The crate follows an A-Frame architecture: pure `logic` and gix-backed `repo` infrastructure
//! are peers, coordinated by the thin `app` layer. Both sides communicate through the plain value
//! objects in `model`.

#[doc(hidden)]
pub mod app;
#[doc(hidden)]
pub mod cli;
#[doc(hidden)]
pub mod error;
#[doc(hidden)]
pub mod logic;
#[doc(hidden)]
pub mod model;
#[doc(hidden)]
pub mod repo;

#[doc(hidden)]
pub use error::Error;
