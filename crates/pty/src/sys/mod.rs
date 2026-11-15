//! Platform implementations. `unix.rs` and `windows.rs` are the only files
//! in this crate allowed to use `unsafe`; each block carries a `// SAFETY:`
//! argument (AGENTS.md).
//!
//! Each platform module provides `Reader`, `Writer`, `Control`, `Child` and
//! `spawn` with the signatures in `stub.rs`. Until work package P lands, the
//! platform modules re-export the stub.

mod stub;

#[cfg(not(any(unix, windows)))]
pub(crate) use stub::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;
