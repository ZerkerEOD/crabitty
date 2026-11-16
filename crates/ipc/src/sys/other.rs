//! Platforms without a transport yet: no single-instance mode.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::IpcError;

pub(crate) fn endpoint_from(_env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, IpcError> {
    Err(IpcError::Unsupported)
}

#[derive(Debug)]
pub(crate) struct SysListener;

#[derive(Debug)]
pub(crate) struct SysStopper;

impl SysStopper {
    pub(crate) fn stop(&self) {}
}

impl SysListener {
    pub(crate) fn bind(_path: &Path) -> Result<Self, IpcError> {
        Err(IpcError::Unsupported)
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper
    }

    pub(crate) fn stopped(&self) -> bool {
        true
    }

    pub(crate) fn accept(&mut self) -> io::Result<Option<(SysConn, Option<u32>)>> {
        Ok(None)
    }
}

#[derive(Debug)]
pub(crate) struct SysConn;

impl SysConn {
    pub(crate) fn set_deadline(&mut self, _at: Instant) {}

    pub(crate) fn server_accepted(&mut self, _pid: u32) -> Result<(), IpcError> {
        Ok(())
    }
}

impl Read for SysConn {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Write for SysConn {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn connect(_path: &Path, _deadline: Instant) -> Result<SysConn, IpcError> {
    Err(IpcError::Unsupported)
}
