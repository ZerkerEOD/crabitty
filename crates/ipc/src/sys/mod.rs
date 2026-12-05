//! Platform transports. Each module provides the same items:
//! `endpoint_from`, `SysListener` (`bind`, `accept`, `stopper`,
//! `stopped`; dropping it removes the endpoint), `SysStopper` (`stop`),
//! `SysConn` (`Read + Write`, `set_deadline`, `server_accepted`) and
//! `connect`. Only `windows.rs` and `win_account.rs` (Windows accounts on
//! the session pipes) use `unsafe` (spec section 18).
//!
//! `unix.rs` serves Linux and macOS (macOS: written for it and
//! type-checked, not yet run on a Mac); other Unix systems, the phones
//! among them, get `other.rs`. `win_account.rs` is compiled everywhere for
//! its access-list text; its system calls are Windows only.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::*;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

pub(crate) mod win_account;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) use other::*;
