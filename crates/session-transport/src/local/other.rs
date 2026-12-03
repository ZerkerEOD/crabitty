//! Systems without a local endpoint (neither Linux, macOS nor Windows: the
//! phones among them): every operation answers
//! [`TransportError::Unsupported`]. SSH works.

use std::io;
use std::path::{Path, PathBuf};

use crabitty_config::dirs::AppDirs;

use super::Halves;
use crate::{Autostart, Endpoint, Transport, TransportError};

const WHY: &str = "the local session endpoint on this platform";

pub(crate) fn for_user(_dirs: &AppDirs) -> Result<Endpoint, TransportError> {
    Err(TransportError::Unsupported(WHY))
}

pub(crate) fn check_override(_path: PathBuf) -> Result<PathBuf, TransportError> {
    Err(TransportError::Unsupported(WHY))
}

#[derive(Debug)]
pub(crate) struct SysListener;

#[derive(Debug)]
pub(crate) struct SysStopper;

impl SysStopper {
    pub(crate) fn stop(&self) {}
}

impl SysListener {
    pub(crate) fn bind(_path: &Path) -> Result<Self, TransportError> {
        Err(TransportError::Unsupported(WHY))
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper
    }

    pub(crate) fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        Err(TransportError::Unsupported(WHY))
    }
}

pub(crate) fn connect(
    _path: &Path,
    _start: &Autostart,
) -> Result<Box<dyn Transport>, TransportError> {
    Err(TransportError::Unsupported(WHY))
}

pub(crate) fn start(
    _path: &Path,
    _session_binary: &Path,
) -> Result<(Box<dyn Transport>, crate::Started), TransportError> {
    Err(TransportError::Unsupported(WHY))
}

pub(crate) fn connect_halves(_path: &Path, _start: &Autostart) -> Result<Halves, TransportError> {
    Err(TransportError::Unsupported(WHY))
}

/// `setsid` where available.
pub fn detach() -> io::Result<()> {
    #[cfg(unix)]
    {
        rustix::process::setsid()
            .map(|_| ())
            .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}
