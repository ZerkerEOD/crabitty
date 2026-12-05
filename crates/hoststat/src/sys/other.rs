//! Systems without a reader of their own (iOS, the BSDs, anything else):
//! free disk space through `statvfs` on Unix, no other figure. The
//! signatures every `Sys` has.

use std::path::Path;

use crate::{Battery, CpuTicks, Load, Space};

/// No state.
#[derive(Debug, Default)]
pub(crate) struct Sys;

impl Sys {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn cpu(&mut self) -> Option<CpuTicks> {
        None
    }

    pub(crate) fn load(&mut self) -> Option<Load> {
        None
    }

    pub(crate) fn memory(&mut self) -> (Option<Space>, Option<Space>) {
        (None, None)
    }

    pub(crate) fn disk(&mut self, path: &Path) -> Option<Space> {
        #[cfg(unix)]
        {
            super::statvfs_space(path)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    pub(crate) fn battery(&mut self) -> Option<Battery> {
        None
    }

    pub(crate) fn uptime(&mut self) -> Option<u64> {
        None
    }
}
