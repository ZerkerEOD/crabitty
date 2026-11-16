//! Platform transports. Each module provides the same items:
//! `endpoint_from`, `SysListener` (`bind`, `accept`, `stopper`,
//! `stopped`; dropping it removes the endpoint), `SysStopper` (`stop`),
//! `SysConn` (`Read + Write`, `set_deadline`, `server_accepted`) and
//! `connect`. Only `windows.rs` uses `unsafe` (spec section 18).

#[cfg(target_os = "linux")]
mod unix;
#[cfg(target_os = "linux")]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(not(any(target_os = "linux", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) use other::*;
