//! The per-user local endpoint (spec 4.1, 4.2, 7.1). Each platform module
//! provides `for_user`, `check_override`, `SysListener` (`bind`, `accept`,
//! `stopper`), `SysStopper` (`stop`), `connect`, `start` (connect,
//! starting the daemon, and say how), `connect_halves` (the bridge's split
//! connection) and `detach`.

use std::io::{Read, Write};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(target_os = "linux")]
pub use linux::{detach, transient_unit_args};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::detach;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(not(any(target_os = "linux", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", windows)))]
pub use other::detach;
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) use other::*;

/// A connection split for the bridge: a reader, a writer, and a way to end
/// both from either thread.
pub(crate) struct Halves {
    pub(crate) reader: Box<dyn Read + Send>,
    pub(crate) writer: Box<dyn Write + Send>,
    pub(crate) shutdown: crate::ShutdownHandle,
}

/// The file name of the socket (`sessiond.sock`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn socket_file_name() -> String {
    format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)
}

/// How long a starter waits for the daemon's socket (spec 4.2).
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(crate) const START_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
