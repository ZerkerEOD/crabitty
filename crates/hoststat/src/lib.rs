//! Figures of a machine for the status bar, and the runner of the bar's
//! command items.
//!
//! [`Sampler::sample`] reads processor use, load averages, memory and swap,
//! free and total space for up to [`MAX_DISKS`] folders, the battery and the
//! uptime. Each figure is an `Option`: none where the system has no such
//! figure (Windows has no load average; a desktop has no battery) or where
//! the read failed. One failed figure never fails the sample.
//!
//! | System | Sources |
//! |---|---|
//! | Linux | `/proc/stat`, `/proc/loadavg`, `/proc/meminfo`, `/proc/uptime` (through pure parsers that take text, tested with fixtures on every system), `statvfs`, `/sys/class/power_supply/*/uevent` |
//! | macOS | `host_statistics` (`HOST_CPU_LOAD_INFO`), `host_statistics64` (`HOST_VM_INFO64`), `sysctl` `hw.memsize`, `vm.swapusage` and `kern.boottime`, `getloadavg`, `statvfs`, IOKit power sources |
//! | Windows | `GetSystemTimes`, `GlobalMemoryStatusEx`, `GetDiskFreeSpaceExW`, `GetTickCount64`, `GetSystemPowerStatus`; no load average |
//!
//! **Blocking.** [`Sampler::sample`] may block on `statvfs` (or
//! `GetDiskFreeSpaceExW`) of a folder on a hung network mount, for as long
//! as the system lets it. The crate starts no thread of its own: a caller
//! runs the sampler on a thread of its own, never on a thread that must
//! stay responsive (the daemon's actor, a window's event loop).
//!
//! Processor use needs two samples: the first sample of a [`Sampler`] gives
//! none, and every later one gives the use since the one before.
//!
//! The [`command`] module runs a status bar command item: argv or a shell
//! line, standard input null, the whole process group (Linux, macOS) or job
//! (Windows) killed at the timeout, and only the first line of output kept,
//! cleaned by [`command::clean`].
//!
//! The [`tree`] module holds a started program with everything it starts and
//! ends all of it at once; the command runner uses it, and so does whoever
//! runs a program with a time limit.
//!
//! The types here are the figures as this crate reads them; they know
//! nothing of the session protocol. The code that knows both converts.
//!
//! All FFI is in `src/sys/{linux,macos,windows}.rs`, the only modules that
//! may use `unsafe` (each block carries a `// SAFETY:` argument).

use std::path::PathBuf;

pub mod command;
pub mod fuzz;
mod parse;
mod sys;
pub mod tree;

/// The most folders a [`Sampler`] reports free space for; folders after
/// the fourth are ignored.
pub const MAX_DISKS: usize = 4;

/// Which figures a [`Sampler`] reads. Disks are asked for by the list of
/// folders given to [`Sampler::new`], not here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct What {
    /// Processor use ([`Sample::cpu_permille`]).
    pub cpu: bool,
    /// Load averages ([`Sample::load`]).
    pub load: bool,
    /// Memory and swap ([`Sample::memory`], [`Sample::swap`]).
    pub memory: bool,
    /// The battery ([`Sample::battery`]).
    pub battery: bool,
    /// Time since the machine started ([`Sample::uptime_secs`]).
    pub uptime: bool,
}

impl What {
    /// No figure.
    pub const NONE: Self = Self {
        cpu: false,
        load: false,
        memory: false,
        battery: false,
        uptime: false,
    };

    /// Every figure.
    pub const ALL: Self = Self {
        cpu: true,
        load: true,
        memory: true,
        battery: true,
        uptime: true,
    };

    /// Whether any figure is asked for.
    #[must_use]
    pub const fn any(self) -> bool {
        self.cpu || self.load || self.memory || self.battery || self.uptime
    }
}

/// A size and how much of it is free, in bytes. For memory, "free" is
/// what programs can still get without swapping (Linux `MemAvailable`);
/// for a disk, what an ordinary account may still write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Space {
    /// The whole size, bytes.
    pub total: u64,
    /// The free part, bytes; never more than [`Space::total`].
    pub free: u64,
}

impl Space {
    /// A space of `total` bytes with `free` free, `free` cut to `total`.
    #[must_use]
    pub const fn new(total: u64, free: u64) -> Self {
        Self {
            total,
            free: if free < total { free } else { total },
        }
    }

    /// The used part, bytes.
    #[must_use]
    pub const fn used(self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

/// Load averages over one, five and fifteen minutes, in hundredths
/// (`0.52` is 52).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Load {
    /// The last minute, hundredths.
    pub one: u32,
    /// The last five minutes, hundredths.
    pub five: u32,
    /// The last fifteen minutes, hundredths.
    pub fifteen: u32,
}

/// Whether the battery is filling, emptying or neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BatteryState {
    /// On mains power and filling.
    Charging,
    /// Running on the battery.
    Discharging,
    /// On mains power and full.
    Full,
    /// On mains power, neither full nor filling (a charge limit, or a
    /// battery the system holds back).
    NotCharging,
    /// The system does not say.
    Unknown,
}

/// The machine's battery; several batteries are reported as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Battery {
    /// Charge, 0 to 100.
    pub percent: u8,
    /// Filling, emptying or neither.
    pub state: BatteryState,
}

/// Free space of one folder's file system.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Disk {
    /// The folder as it was given to [`Sampler::new`].
    pub path: PathBuf,
    /// Its file system's size and free space; none when the folder could
    /// not be read.
    pub space: Option<Space>,
}

/// One reading of a machine's figures. A figure is none when it was not
/// asked for, when the system has no such figure, or when it could not be
/// read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sample {
    /// Processor use since the sample before, in thousandths of all
    /// processors together (0 to 1000); none in a sampler's first sample.
    pub cpu_permille: Option<u16>,
    /// Load averages; none on Windows.
    pub load: Option<Load>,
    /// Memory.
    pub memory: Option<Space>,
    /// Swap; none when the machine has none.
    pub swap: Option<Space>,
    /// One entry per folder asked for, in the order given.
    pub disks: Vec<Disk>,
    /// The battery; none when the machine has none.
    pub battery: Option<Battery>,
    /// Seconds since the machine started.
    pub uptime_secs: Option<u64>,
}

/// Processor time counters: busy and all time, in the system's own unit,
/// both growing (a narrower counter is widened first, [`Wide`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CpuTicks {
    /// Time spent working (user, nice, system, interrupts, stolen).
    pub(crate) busy: u64,
    /// All time (busy and idle).
    pub(crate) total: u64,
}

impl CpuTicks {
    /// Counters from busy and idle time.
    #[cfg_attr(
        not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            windows
        )),
        allow(dead_code)
    )]
    pub(crate) const fn new(busy: u64, idle: u64) -> Self {
        Self {
            busy,
            total: busy.saturating_add(idle),
        }
    }
}

/// Processor use between two readings, in thousandths, rounded. None when
/// no time passed or the counters went backwards (a counter reset, or the
/// one Linux counter known to step back, `iowait`, taking the total with
/// it).
pub(crate) fn permille(prev: CpuTicks, now: CpuTicks) -> Option<u16> {
    let total = now.total.checked_sub(prev.total)?;
    if total == 0 {
        return None;
    }
    let busy = now.busy.saturating_sub(prev.busy).min(total);
    let p = (u128::from(busy) * 1000 + u128::from(total) / 2) / u128::from(total);
    u16::try_from(p).ok()
}

/// A 32-bit counter (macOS processor ticks) widened to 64 bits across its
/// wraps, so that [`permille`] sees a growing counter.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wide {
    last: Option<u32>,
    value: u64,
}

impl Wide {
    /// Takes the counter's new raw value; returns the widened value. A
    /// raw value below the last one is a wrap (the counter only grows).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn push(&mut self, raw: u32) -> u64 {
        self.value = match self.last {
            None => u64::from(raw),
            Some(last) => self.value.wrapping_add(u64::from(raw.wrapping_sub(last))),
        };
        self.last = Some(raw);
        self.value
    }
}

/// `v` in hundredths, rounded; none when `v` is not a finite number from
/// 0 up to what a `u32` holds in hundredths.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn hundredths(v: f64) -> Option<u32> {
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let h = (v * 100.0).round();
    (h <= f64::from(u32::MAX)).then_some(h as u32)
}

/// Reads a machine's figures. Holds the processor counters of its last
/// sample, so keep one sampler for a stream of samples.
#[derive(Debug)]
pub struct Sampler {
    what: What,
    disks: Vec<PathBuf>,
    last_cpu: Option<CpuTicks>,
    sys: sys::Sys,
}

impl Sampler {
    /// A sampler of the figures in `what` and the free space of the first
    /// [`MAX_DISKS`] folders of `disks` (a relative folder is read from the
    /// process's own folder; a caller expands `~` first).
    #[must_use]
    pub fn new(what: What, mut disks: Vec<PathBuf>) -> Self {
        disks.truncate(MAX_DISKS);
        Self {
            what,
            disks,
            last_cpu: None,
            sys: sys::Sys::new(),
        }
    }

    /// The figures this sampler reads.
    #[must_use]
    pub fn what(&self) -> What {
        self.what
    }

    /// The folders this sampler reads free space for.
    #[must_use]
    pub fn disks(&self) -> &[PathBuf] {
        &self.disks
    }

    /// Changes what is read, keeping the processor counters while
    /// processor use stays asked for (so the next sample still has it).
    pub fn reconfigure(&mut self, what: What, mut disks: Vec<PathBuf>) {
        disks.truncate(MAX_DISKS);
        if !what.cpu {
            self.last_cpu = None;
        }
        self.what = what;
        self.disks = disks;
    }

    /// Reads the figures asked for. May block on a disk of a hung network
    /// mount (crate documentation): run it on a thread of its own.
    pub fn sample(&mut self) -> Sample {
        let mut s = Sample::default();
        if self.what.cpu {
            let now = self.sys.cpu();
            s.cpu_permille = match (self.last_cpu, now) {
                (Some(prev), Some(now)) => permille(prev, now),
                _ => None,
            };
            self.last_cpu = now;
        }
        if self.what.load {
            s.load = self.sys.load();
        }
        if self.what.memory {
            (s.memory, s.swap) = self.sys.memory();
        }
        s.disks = self
            .disks
            .iter()
            .map(|p| Disk {
                path: p.clone(),
                space: self.sys.disk(p),
            })
            .collect();
        if self.what.battery {
            s.battery = self.sys.battery();
        }
        if self.what.uptime {
            s.uptime_secs = self.sys.uptime();
        }
        s
    }
}

#[cfg(test)]
mod tests;
