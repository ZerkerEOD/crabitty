//! The per-user local endpoint (spec 4.1, 4.2, 7.1). Each platform module
//! provides `for_user`, `check_override`, `SysListener` (`bind`, `accept`,
//! `stopper`), `SysStopper` (`stop`), `connect`, `start` (connect,
//! starting the daemon, and say how), `connect_halves` (the bridge's split
//! connection) and `detach`.
//!
//! `unix.rs` serves Linux and macOS; `systemd.rs` is Linux's start
//! through the user manager, `launchd.rs` macOS's through launchd; other
//! systems, the phones among them, get `other.rs`.

use std::io::{Read, Write};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::detach;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::*;

#[cfg(target_os = "linux")]
mod systemd;
#[cfg(target_os = "linux")]
pub use systemd::transient_unit_args;

// macOS's start through launchd; its plan, property list and calls are
// plain data, so Linux compiles and tests them too. Start at login writes
// the same agent (`crate::at_login`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod launchd;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use launchd::{
    agent_file_name, agent_label, domains as launchd_domains, transient_agent_label,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::detach;
// Windows: the channel of a live upgrade.
#[cfg(windows)]
pub mod windows_handoff;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub use other::detach;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) use other::*;

/// A connection split for the bridge: a reader, a writer, and a way to end
/// both from either thread.
pub(crate) struct Halves {
    pub(crate) reader: Box<dyn Read + Send>,
    pub(crate) writer: Box<dyn Write + Send>,
    pub(crate) shutdown: crate::ShutdownHandle,
}

/// The file name of the socket (`sessiond.sock`).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) fn socket_file_name() -> String {
    format!("{}.sock", crabitty_brand::SESSION_SOCKET_NAME)
}

/// How long a starter waits for the daemon's socket (spec 4.2).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub(crate) const START_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
