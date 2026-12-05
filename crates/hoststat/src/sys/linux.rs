//! Linux (and Android, where the system lets an app read these files):
//! `/proc/stat`, `/proc/loadavg`, `/proc/meminfo`, `/proc/uptime`, each
//! read whole (at most `TEXT_CAP` bytes) and handed to the pure parsers of
//! `parse.rs`; `statvfs` for disks; `/sys/class/power_supply/*/uevent` for
//! batteries. Needs no `unsafe`: every call goes through `std` or rustix.

use std::io::Read;
use std::path::Path;

use crate::parse::{self, TEXT_CAP};
use crate::{Battery, CpuTicks, Load, Space};

/// The most power supplies looked at (a machine has a few: mains, one or
/// two batteries, USB ports).
const MAX_SUPPLIES: usize = 32;

/// A small text file, whole up to `TEXT_CAP` bytes; none when it cannot
/// be read or is not UTF-8.
fn read_text(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut s = String::new();
    f.take(TEXT_CAP).read_to_string(&mut s).ok()?;
    Some(s)
}

/// No state: every figure is read fresh.
#[derive(Debug, Default)]
pub(crate) struct Sys;

impl Sys {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn cpu(&mut self) -> Option<CpuTicks> {
        parse::proc_stat(&read_text(Path::new("/proc/stat"))?)
    }

    pub(crate) fn load(&mut self) -> Option<Load> {
        parse::loadavg(&read_text(Path::new("/proc/loadavg"))?)
    }

    pub(crate) fn memory(&mut self) -> (Option<Space>, Option<Space>) {
        read_text(Path::new("/proc/meminfo")).map_or((None, None), |t| parse::meminfo(&t))
    }

    pub(crate) fn disk(&mut self, path: &Path) -> Option<Space> {
        super::statvfs_space(path)
    }

    pub(crate) fn battery(&mut self) -> Option<Battery> {
        let dir = std::fs::read_dir("/sys/class/power_supply").ok()?;
        let supplies: Vec<parse::PowerSupply> = dir
            .take(MAX_SUPPLIES)
            .filter_map(Result::ok)
            .filter_map(|e| read_text(&e.path().join("uevent")))
            .map(|t| parse::power_uevent(&t))
            .collect();
        parse::combine_batteries(&supplies)
    }

    pub(crate) fn uptime(&mut self) -> Option<u64> {
        parse::uptime(&read_text(Path::new("/proc/uptime"))?)
    }
}
