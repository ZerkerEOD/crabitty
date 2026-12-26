//! Reading a git repository without changing it and without letting it run
//! programs of its own choosing.
//!
//! Two users: the plugin host (the branch state of a pane's folder) and the
//! Repositories screen. Both go through this crate for every step, so there
//! is one place that finds a repository ([`find`]), one that decides whether
//! git may be run in it at all ([`config`]), one that builds command lines
//! and environments and runs git with limits ([`run`]), and one parser per
//! output ([`status`], [`worktree`]).
//!
//! Everything read from a repository is hostile input: sizes are capped,
//! paths are never trusted to stay inside the repository, and text is given
//! back as it is (callers clean it before showing it).
//!
//! The only dependency is the workspace crate whose `tree` module ends a
//! program together with everything it started.

#![forbid(unsafe_code)]

pub mod config;
pub mod find;
pub mod run;
pub mod status;
pub mod worktree;

#[doc(hidden)]
pub mod fuzz;
