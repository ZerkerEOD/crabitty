//! What a process of the product must check because it may run as root.
//!
//! - [`uid`]: the uid rule. A process whose real and effective user ids
//!   differ is refused, and "our uid" is the effective one afterwards.
//! - [`chain`] (Unix): the chain check. Every component of a path, from
//!   the root folder down, must be owned by root (or, for the live
//!   upgrade's executable, by us), must not be a symbolic link, and must
//!   not be writable by group or others. A root process applies it to
//!   every file and folder that steers it before it uses them.
//!
//! This crate depends on rustix only, so the config loader, the socket
//! code, the session service and every executable can use it without a
//! dependency cycle.

#![forbid(unsafe_code)]

#[cfg(unix)]
pub mod chain;
pub mod uid;
