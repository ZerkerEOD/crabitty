//! Placeholder handles with the signatures every platform module provides.
//! Until a platform's implementation lands, `spawn` returns
//! [`PtyError::Unsupported`] and no handle value can exist.

use std::io;

use crate::{ExitStatus, PtyBackend, PtyError, SpawnOptions, WinSize};

/// No value of this type exists; every handle method below is therefore
/// unreachable.
#[derive(Debug)]
pub(crate) enum Never {}

#[derive(Debug)]
pub(crate) struct Reader(Never);

impl Reader {
    pub(crate) fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        match self.0 {}
    }
}

#[derive(Debug)]
pub(crate) struct Writer(Never);

impl Writer {
    pub(crate) fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        match self.0 {}
    }

    pub(crate) fn echo_modes(&self) -> Option<crate::EchoModes> {
        match self.0 {}
    }

    pub(crate) fn unread_output(&self) -> Option<u32> {
        match self.0 {}
    }
}

#[derive(Debug)]
pub(crate) struct Control(Never);

impl Control {
    pub(crate) fn resize(&self, _size: WinSize) -> Result<(), PtyError> {
        match self.0 {}
    }

    pub(crate) fn terminate(&self) {
        match self.0 {}
    }

    pub(crate) fn backend(&self) -> PtyBackend {
        match self.0 {}
    }
}

#[derive(Debug)]
pub(crate) struct Child(Never);

impl Child {
    pub(crate) fn id(&self) -> u32 {
        match self.0 {}
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus, PtyError> {
        match self.0 {}
    }
}

pub(crate) fn spawn(options: &SpawnOptions) -> Result<crate::Pty, PtyError> {
    let _ = options;
    Err(PtyError::Unsupported("pseudoterminals on this platform"))
}
