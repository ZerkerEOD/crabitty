//! The readers of each system. `linux.rs` (Linux and Android), `macos.rs`
//! and `windows.rs` are the only files of this crate allowed to use
//! `unsafe`; each block carries a `// SAFETY:` argument. Every other system
//! gets `other.rs`: free disk space through `statvfs` on Unix, no other
//! figure.
//!
//! Each provides `Sys` with `new`, `cpu`, `load`, `memory`, `disk`,
//! `battery` and `uptime`, the signatures of `other.rs`.

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::Sys;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::Sys;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Sys;
// The command runner's job object and the resume of a process created
// suspended.
#[cfg(all(windows, test))]
pub(crate) use windows::live_children;
#[cfg(windows)]
pub(crate) use windows::{CREATION_FLAGS, Job, resume};

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
mod other;
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
pub(crate) use other::Sys;

/// Free space of the file system holding `path` through `statvfs`: the
/// blocks an ordinary account may still use, and all blocks, in fragment
/// size units. May block on a hung network mount.
#[cfg(unix)]
pub(crate) fn statvfs_space(path: &std::path::Path) -> Option<crate::Space> {
    let s = loop {
        match rustix::fs::statvfs(path) {
            Ok(s) => break s,
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return None,
        }
    };
    let unit = if s.f_frsize > 0 {
        s.f_frsize
    } else {
        s.f_bsize
    };
    Some(crate::Space::new(
        s.f_blocks.checked_mul(unit)?,
        s.f_bavail.checked_mul(unit)?,
    ))
}
