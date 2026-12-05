//! Figures of the session's machine (feature `HOST_STATS`): what a status
//! bar shows about the computer a session runs on, sampled by that
//! computer's daemon. A client subscribes (`StatsSubscribe`), receives a
//! sample (`HostStats`) at the period it asked for, and stops
//! (`StatsUnsubscribe`, or by leaving). A new `StatsSubscribe` replaces the
//! connection's last one.
//!
//! A subscription names commands only by name, never a command line: the
//! daemon runs a command only when its own machine's configuration defines
//! that name, and sends back the first line of what it printed, cleaned
//! ([`command_output`]). A peer from another account is sent no disk and
//! no command ([`HostSample::strip_for_guest`]).
//!
//! Bodies are postcard with frozen structs, as in [`crate::msg`]: the order
//! of the fields and of the variants here is the wire order.

use serde::{Deserialize, Serialize};

/// `StatsSubscribe.what`: the processor's busy share.
pub const STATS_CPU: u32 = 1 << 0;
/// `StatsSubscribe.what`: the load average (not on Windows, which has
/// none).
pub const STATS_LOAD: u32 = 1 << 1;
/// `StatsSubscribe.what`: memory and swap.
pub const STATS_MEM: u32 = 1 << 2;
/// `StatsSubscribe.what`: free and total space of the disks named.
pub const STATS_DISK: u32 = 1 << 3;
/// `StatsSubscribe.what`: the battery.
pub const STATS_BATTERY: u32 = 1 << 4;
/// `StatsSubscribe.what`: the time since the machine started.
pub const STATS_UPTIME: u32 = 1 << 5;
/// Every figure there is. Other bits of `what` are ignored.
pub const STATS_ALL: u32 =
    STATS_CPU | STATS_LOAD | STATS_MEM | STATS_DISK | STATS_BATTERY | STATS_UPTIME;

/// The shortest period the daemon samples at, in milliseconds.
pub const STATS_EVERY_MIN_MS: u32 = 1000;
/// The longest period the daemon samples at, in milliseconds.
pub const STATS_EVERY_MAX_MS: u32 = 60_000;
/// Most disks of one subscription and of one sample.
pub const STATS_DISKS_MAX: usize = 4;
/// Most commands of one subscription and of one sample.
pub const STATS_COMMANDS_MAX: usize = 8;
/// Most bytes of a command's name.
pub const COMMAND_NAME_MAX: usize = 32;
/// Most bytes of what a sample carries of a command's output.
pub const COMMAND_OUTPUT_MAX: usize = 256;

/// The period the daemon uses for an asked one: `every_ms` within
/// [`STATS_EVERY_MIN_MS`] to [`STATS_EVERY_MAX_MS`]. A period outside is
/// moved to the nearest end, never refused.
#[must_use]
pub fn clamp_every(every_ms: u32) -> u32 {
    every_ms.clamp(STATS_EVERY_MIN_MS, STATS_EVERY_MAX_MS)
}

/// Whether `name` may name a command: 1 to [`COMMAND_NAME_MAX`] bytes of
/// ASCII letters, digits, `_` and `-`.
#[must_use]
pub fn command_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= COMMAND_NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `path` may name a disk in a subscription: 1 to
/// [`crate::text::PATH_MAX`] bytes without NUL.
#[must_use]
pub fn disk_path_ok(path: &str) -> bool {
    !path.is_empty() && path.len() <= crate::text::PATH_MAX && !path.contains('\0')
}

/// What a sample carries of a command's output: its first line, without
/// control and bidirectional formatting characters, cut to
/// [`COMMAND_OUTPUT_MAX`] bytes at a character boundary.
#[must_use]
pub fn command_output(raw: &str) -> String {
    let first = raw.split(['\n', '\r']).next().unwrap_or_default();
    crate::text::sanitize(first, COMMAND_OUTPUT_MAX)
}

/// A battery's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BatteryState {
    /// Charging.
    Charging,
    /// Running on the battery.
    Discharging,
    /// Full and on mains.
    Full,
    /// The system does not say.
    Unknown,
}

/// The battery of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Battery {
    /// Its charge, 0 to 100.
    pub percent: u8,
    /// Its state.
    pub state: BatteryState,
}

/// One disk of a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DiskStat {
    /// The disk's place in the subscription's `disks` (below
    /// [`STATS_DISKS_MAX`]).
    pub index: u8,
    /// Bytes free for an ordinary account; `None` when it could not be
    /// read.
    pub free: Option<u64>,
    /// Bytes in all; `None` as `free`.
    pub total: Option<u64>,
}

/// One sample of the machine's figures. A figure that was not asked for,
/// that the system does not have, or that could not be read is `None` (or
/// left out of its list).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HostSample {
    /// When it was taken, daemon wall clock in milliseconds since the Unix
    /// epoch.
    pub at_ms: u64,
    /// The processor's busy share since the sample before, 0 to 1000 (the
    /// first sample has none).
    pub cpu_permille: Option<u16>,
    /// The load average over 1, 5 and 15 minutes, times 100 (never on
    /// Windows).
    pub load_x100: Option<[u32; 3]>,
    /// Memory in all, in bytes.
    pub mem_total: Option<u64>,
    /// Memory available to programs, in bytes.
    pub mem_avail: Option<u64>,
    /// Swap in all, in bytes.
    pub swap_total: Option<u64>,
    /// Swap free, in bytes.
    pub swap_free: Option<u64>,
    /// The disks asked for that could be named (at most
    /// [`STATS_DISKS_MAX`]); none for a peer from another account.
    pub disks: Vec<DiskStat>,
    /// The battery; `None` without one.
    pub battery: Option<Battery>,
    /// Seconds since the machine started.
    pub uptime_s: Option<u64>,
    /// Each command asked for that the daemon's machine defines, by name,
    /// with the first line of its last output (at most
    /// [`STATS_COMMANDS_MAX`]; names as [`command_name_ok`], outputs at
    /// most [`COMMAND_OUTPUT_MAX`] bytes); none for a peer from another
    /// account.
    pub commands: Vec<(String, String)>,
}

impl HostSample {
    /// The sample as a peer from another account is sent it: no disk (the
    /// free space of the owner's folders is the owner's to know) and no
    /// command.
    pub fn strip_for_guest(&mut self) {
        self.disks.clear();
        self.commands.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a period outside one second to one minute used
    /// as asked (a client could make the daemon sample a thousand times a
    /// second).
    #[test]
    fn periods_are_clamped_not_refused() {
        assert_eq!(clamp_every(0), STATS_EVERY_MIN_MS);
        assert_eq!(clamp_every(999), 1000);
        assert_eq!(clamp_every(2000), 2000);
        assert_eq!(clamp_every(60_001), STATS_EVERY_MAX_MS);
        assert_eq!(clamp_every(u32::MAX), 60_000);
    }

    /// Broken, this shows a command line, a path or an empty or long name
    /// taken as a command's name.
    #[test]
    fn command_names_are_short_identifiers() {
        assert!(command_name_ok("weather"));
        assert!(command_name_ok("git_branch-2"));
        assert!(command_name_ok(&"n".repeat(COMMAND_NAME_MAX)));
        for bad in [
            String::new(),
            "n".repeat(COMMAND_NAME_MAX + 1),
            "rm -rf".into(),
            "a;b".into(),
            "../x".into(),
            "a.b".into(),
            "wé".into(),
        ] {
            assert!(!command_name_ok(&bad), "{bad:?}");
        }
    }

    /// Broken, this shows an empty disk path, one with NUL or one over the
    /// path limit taken.
    #[test]
    fn disk_paths_are_within_the_path_limit() {
        assert!(disk_path_ok("/"));
        assert!(disk_path_ok("C:\\"));
        assert!(disk_path_ok(&"p".repeat(crate::text::PATH_MAX)));
        assert!(!disk_path_ok(""));
        assert!(!disk_path_ok("/a\0b"));
        assert!(!disk_path_ok(&"p".repeat(crate::text::PATH_MAX + 1)));
    }

    /// Broken, this shows a second line, an escape sequence, a
    /// direction-changing character or more than 256 bytes of a command's
    /// output passed to a status bar.
    #[test]
    fn command_output_is_one_clean_short_line() {
        assert_eq!(command_output("sunny 21°C\nsecond"), "sunny 21°C");
        assert_eq!(command_output("a\r\nb"), "a");
        assert_eq!(command_output("\x1b[31mred\x1b[0m\u{202E}x"), "[31mred[0mx");
        assert_eq!(command_output(""), "");
        let long = "é".repeat(200);
        let out = command_output(&long);
        assert!(out.len() <= COMMAND_OUTPUT_MAX);
        assert_eq!(out.len(), 256);
        assert_eq!(command_output(&"x".repeat(300)).len(), 256);
    }

    /// Broken, this shows a peer from another account sent the free space
    /// of the owner's disks or the output of the owner's commands.
    #[test]
    fn a_guest_sample_has_no_disk_and_no_command() {
        let mut s = HostSample {
            at_ms: 1,
            cpu_permille: Some(10),
            load_x100: Some([1, 2, 3]),
            mem_total: Some(4),
            mem_avail: Some(3),
            swap_total: None,
            swap_free: None,
            disks: vec![DiskStat {
                index: 0,
                free: Some(1),
                total: Some(2),
            }],
            battery: None,
            uptime_s: Some(9),
            commands: vec![("weather".into(), "sunny".into())],
        };
        s.strip_for_guest();
        assert!(s.disks.is_empty() && s.commands.is_empty());
        assert_eq!(s.cpu_permille, Some(10));
        assert_eq!(s.uptime_s, Some(9));
    }

    /// Broken, this shows a battery state moved: a full battery read as
    /// discharging by an older peer.
    #[test]
    fn battery_states_have_their_wire_indices() {
        for (i, st) in [
            BatteryState::Charging,
            BatteryState::Discharging,
            BatteryState::Full,
            BatteryState::Unknown,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(postcard::to_stdvec(&st).unwrap(), [i as u8]);
        }
        assert_eq!(STATS_ALL, 63);
    }
}
