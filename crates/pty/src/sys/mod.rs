//! Platform implementations. `unix.rs`, `handover.rs` (Unix: the live
//! upgrade's process watches, gated I/O and descriptor passing), `facts.rs` (Unix:
//! the system calls behind `crate::process`), `peer.rs` (Unix: who is at
//! the other end of a socket), `windows.rs` and `winproc.rs` (Windows: the
//! facts of a pane's processes and its job), `winlist.rs` (Windows: the
//! process list of `crate::proclist` and the account of a process),
//! `hosted.rs` (Windows: a pane
//! kept by a pane host process and handed between processes), `winpipe.rs`
//! (Windows: the pane host's named pipes and moving a pane's handles into
//! another process), `wingate.rs` (Windows: the pausable overlapped reads
//! and writes of a pane's pipes) and `console.rs` (Windows: the console
//! the in-terminal client runs in) are the only files in this crate
//! allowed to use `unsafe`; each block carries a `// SAFETY:` argument
//! (AGENTS.md).
//!
//! Each platform module provides `Reader`, `Writer`, `Control`, `Child` and
//! `spawn` with the signatures in `stub.rs`; other platforms get the stub,
//! whose `spawn` reports `Unsupported`.

#[cfg(not(any(unix, windows)))]
mod stub;
#[cfg(not(any(unix, windows)))]
pub(crate) use stub::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
// The macOS launcher of service plugins marks inherited descriptors with
// the same function as a pane's child.
#[cfg(unix)]
pub use unix::cloexec_from;
#[cfg(target_os = "macos")]
pub use unix::close_from;

#[cfg(unix)]
pub(crate) mod handover;

#[cfg(unix)]
pub(crate) mod facts;

#[cfg(unix)]
pub(crate) mod peer;

#[cfg(unix)]
pub(crate) mod stream;

// Safe, platform-neutral helpers for the Windows backend; also compiled for
// tests everywhere so the quoting and environment rules are checked on
// Linux too.
#[cfg(any(windows, test))]
mod winargs;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::find_program;
#[cfg(windows)]
pub(crate) use windows::*;

// Safe helpers of the Windows process facts (the foreground program, a
// command line's arguments, a current directory); also compiled for tests
// everywhere.
#[cfg(any(windows, test))]
mod wintree;

#[cfg(windows)]
pub(crate) mod winproc;

// Windows: the process list of `crate::proclist` (every process, a
// parent that is not younger than its child, the account of a process).
#[cfg(windows)]
pub(crate) mod winlist;

// Windows: a pane kept by a pane host process, the host's named pipes and
// the pausable (gated) reads and writes of a pane's pipes.
#[cfg(windows)]
pub(crate) mod hosted;
#[cfg(windows)]
pub(crate) mod wingate;
#[cfg(windows)]
pub(crate) mod winpipe;

// Windows: the console this process runs in (the in-terminal client).
#[cfg(windows)]
pub(crate) mod console;
