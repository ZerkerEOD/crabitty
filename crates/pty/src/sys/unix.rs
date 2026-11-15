//! Unix PTY (work package P). Allowed to use `unsafe`.
//!
//! Plan (renderer spec section 8.2): `openpt(RDWR | NOCTTY)`, `grantpt`,
//! `unlockpt`, `ptsname`, open the slave with `O_NOCTTY | O_CLOEXEC`, set the
//! size with `tcsetwinsize`, then `std::process::Command` with a `pre_exec`
//! hook that calls `setsid`, `ioctl(TIOCSCTTY)` on fd 0, clears the signal
//! mask, restores default dispositions and closes descriptors above 2.
//! `pre_exec` is the one `unsafe` call: the closure runs between `fork` and
//! `exec` and may only use async-signal-safe operations (rustix raw
//! syscalls, no allocation, no locks).

#![allow(unsafe_code)]

pub(crate) use super::stub::{Child, Control, Reader, Writer, spawn};
