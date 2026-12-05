//! Windows: a pane kept by a pane host process, one per pane. The host
//! starts the program on a pseudoconsole and keeps the pseudoconsole
//! alive; the process that shows the pane holds the data pipes and the
//! program's process and job handles, which the host duplicated into it,
//! and gives orders (resize, close, arm) over the host's control pipe
//! (`crate::hostwire`). Another process takes a pane with the claim the
//! holder armed the host with.
//!
//! Not built yet: every call reports "unsupported".

use std::io;
use std::os::windows::io::OwnedHandle;

use super::Control;
use crate::hostwire::HostClaim;
use crate::{Pty, PtyError, SpawnOptions};

/// What a pane is handed to another process with on Windows: a claim on
/// its host, armed for the receiver.
#[derive(Debug)]
pub struct PtyHandover {
    /// The claim.
    pub claim: HostClaim,
    /// The pane's program's process id.
    pub pid: u32,
}

/// The handles a claim gives: the pane's output and input, its program's
/// process and job.
#[derive(Debug)]
pub struct Claimed {
    /// The read end of the program's output.
    pub reader: OwnedHandle,
    /// The write end of the program's input.
    pub writer: OwnedHandle,
    /// The program's process.
    pub process: OwnedHandle,
    /// The program's job.
    pub job: OwnedHandle,
    /// The program's process id.
    pub child_pid: u32,
}

const MISSING: &str = "pane host missing";

/// Starts `options.command` in a new pane host (found beside this
/// executable only) and returns the pane as [`crate::spawn`] does.
pub fn spawn_hosted(options: &SpawnOptions) -> Result<Pty, PtyError> {
    // r6: P-win fills this
    let _ = options;
    Err(PtyError::Unsupported(MISSING))
}

/// Takes the pane of `claim` from its host: the host checks the secret and
/// duplicates the pane's handles into this process.
pub fn claim(claim: &HostClaim) -> io::Result<Claimed> {
    // r6: P-win fills this
    let _ = claim;
    Err(io::Error::new(io::ErrorKind::Unsupported, MISSING))
}

/// [`crate::handover::adopt`] on Windows.
pub(crate) fn adopt(h: PtyHandover) -> Result<Pty, PtyError> {
    // r6: P-win fills this (claim, then `winproc::register_hosted`)
    let _ = h;
    Err(PtyError::Unsupported(MISSING))
}

/// [`crate::PtyControl::handover`] on Windows: arms the pane's host and
/// returns the claim.
pub(crate) fn handover(c: &Control) -> Result<PtyHandover, PtyError> {
    // r6: P-win fills this
    let _ = c;
    Err(PtyError::Unsupported(MISSING))
}

/// [`crate::PtyControl::release`] on Windows.
pub(crate) fn release(c: &Control) {
    // r6: P-win fills this
    let _ = c;
}
