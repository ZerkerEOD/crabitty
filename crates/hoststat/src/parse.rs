//! Pure parsers of the Linux texts (`/proc/stat`, `/proc/loadavg`,
//! `/proc/meminfo`, `/proc/uptime`, a power supply's `uevent`) and pure
//! conversions of what macOS and Windows report. Compiled and tested on
//! every system; each system's reader in `sys/` only fetches the text or
//! the structure and hands it here.

use crate::{Battery, BatteryState, CpuTicks, Load, Space};

/// Largest text read from one `/proc` or `/sys` file, bytes.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) const TEXT_CAP: u64 = 64 << 10;

/// A whole number of ASCII digits only (no sign, no space); none on
/// overflow.
fn digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The machine-wide `cpu` line of `/proc/stat`: user, nice, system, idle,
/// iowait, irq, softirq, steal (guest time is already in user and nice).
/// Older kernels give only the first four; the rest count as zero.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn proc_stat(text: &str) -> Option<CpuTicks> {
    let line = text
        .lines()
        .find(|l| l.split_ascii_whitespace().next() == Some("cpu"))?;
    let mut fields = line.split_ascii_whitespace().skip(1);
    let mut v = [0u64; 8];
    let mut n = 0;
    for slot in &mut v {
        let Some(f) = fields.next() else { break };
        *slot = digits(f)?;
        n += 1;
    }
    if n < 4 {
        return None;
    }
    let [user, nice, system, idle, iowait, irq, softirq, steal] = v;
    let busy = [nice, system, irq, softirq, steal]
        .into_iter()
        .fold(user, u64::saturating_add);
    Some(CpuTicks::new(busy, idle.saturating_add(iowait)))
}

/// A decimal such as `0.52` in hundredths, rounded on the third digit;
/// none for anything but digits with at most one point, or on overflow.
fn decimal_hundredths(s: &str) -> Option<u32> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty()
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut v: u32 = 0;
    for b in int.bytes() {
        v = v.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    let f = frac.as_bytes();
    let digit = |i: usize| f.get(i).map_or(0, |b| u32::from(b - b'0'));
    let round = u32::from(f.get(2).is_some_and(|&b| b >= b'5'));
    v.checked_mul(100)?
        .checked_add(digit(0) * 10 + digit(1) + round)
}

/// `/proc/loadavg`: `0.52 0.58 0.59 2/1234 5678`.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn loadavg(text: &str) -> Option<Load> {
    let mut f = text.split_ascii_whitespace();
    Some(Load {
        one: decimal_hundredths(f.next()?)?,
        five: decimal_hundredths(f.next()?)?,
        fifteen: decimal_hundredths(f.next()?)?,
    })
}

/// The value of a `/proc/meminfo` line after its colon: a number and
/// `kB`, or a bare number (a count).
fn mem_value(rest: &str) -> Option<u64> {
    let mut f = rest.split_ascii_whitespace();
    let n = digits(f.next()?)?;
    match (f.next(), f.next()) {
        (None, _) => Some(n),
        (Some("kB"), None) => n.checked_mul(1024),
        _ => None,
    }
}

/// `/proc/meminfo`: memory (`MemTotal` and `MemAvailable`, or before
/// Linux 3.14 `MemFree + Buffers + Cached`) and swap (`SwapTotal`,
/// `SwapFree`; none when the machine has no swap).
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn meminfo(text: &str) -> (Option<Space>, Option<Space>) {
    let (mut total, mut avail, mut free, mut buffers, mut cached) = (None, None, None, None, None);
    let (mut swap_total, mut swap_free) = (None, None);
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let slot = match key {
            "MemTotal" => &mut total,
            "MemAvailable" => &mut avail,
            "MemFree" => &mut free,
            "Buffers" => &mut buffers,
            "Cached" => &mut cached,
            "SwapTotal" => &mut swap_total,
            "SwapFree" => &mut swap_free,
            _ => continue,
        };
        *slot = mem_value(rest);
    }
    let memory = total.filter(|&t| t > 0).and_then(|t| {
        let available = avail.or_else(|| {
            Some(
                free?
                    .saturating_add(buffers.unwrap_or(0))
                    .saturating_add(cached.unwrap_or(0)),
            )
        })?;
        Some(Space::new(t, available))
    });
    let swap = match (swap_total, swap_free) {
        (Some(t), Some(f)) if t > 0 => Some(Space::new(t, f)),
        _ => None,
    };
    (memory, swap)
}

/// `/proc/uptime`: `12345.67 54321.00`, whole seconds of the first.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn uptime(text: &str) -> Option<u64> {
    let first = text.split_ascii_whitespace().next()?;
    let (int, frac) = first.split_once('.').unwrap_or((first, ""));
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits(int)
}

/// One power supply: what a Linux `uevent` file or a macOS power source
/// says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PowerSupply {
    /// A battery (not a mains adapter or a USB port).
    pub(crate) battery: bool,
    /// The battery of a device (a mouse, a headset), not of the machine.
    pub(crate) device_scope: bool,
    /// Whether a battery sits in its bay; none when not said.
    pub(crate) present: Option<bool>,
    /// Filling, emptying or neither.
    pub(crate) status: Option<BatteryState>,
    /// Charge, percent.
    pub(crate) capacity: Option<u8>,
    /// Energy now and when full (µWh).
    pub(crate) energy: Option<(u64, u64)>,
    /// Charge now and when full (µAh).
    pub(crate) charge: Option<(u64, u64)>,
}

/// The state words of a Linux power supply's `STATUS`.
fn status_word(v: &str) -> BatteryState {
    match v {
        "Charging" => BatteryState::Charging,
        "Discharging" => BatteryState::Discharging,
        "Full" => BatteryState::Full,
        "Not charging" => BatteryState::NotCharging,
        _ => BatteryState::Unknown,
    }
}

/// A power supply's `uevent` (`POWER_SUPPLY_TYPE=Battery` and so on).
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub(crate) fn power_uevent(text: &str) -> PowerSupply {
    let mut p = PowerSupply::default();
    let (mut en, mut ef, mut cn, mut cf) = (None, None, None, None);
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(k) = k.strip_prefix("POWER_SUPPLY_") else {
            continue;
        };
        match k {
            "TYPE" => p.battery = v == "Battery",
            "SCOPE" => p.device_scope = v == "Device",
            "PRESENT" => p.present = Some(v != "0"),
            "STATUS" => p.status = Some(status_word(v)),
            "CAPACITY" => p.capacity = digits(v).map(|c| c.min(100) as u8),
            "ENERGY_NOW" => en = digits(v),
            "ENERGY_FULL" => ef = digits(v),
            "CHARGE_NOW" => cn = digits(v),
            "CHARGE_FULL" => cf = digits(v),
            _ => {}
        }
    }
    p.energy = en.zip(ef);
    p.charge = cn.zip(cf);
    p
}

/// The machine's batteries as one: none without a battery. One battery
/// reports its own percent; several report their summed energy (or
/// charge) against their summed capacity, else the mean of their percents.
/// Filling wins over emptying, emptying over the rest; full only when all
/// are full.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn combine_batteries(list: &[PowerSupply]) -> Option<Battery> {
    let b: Vec<&PowerSupply> = list
        .iter()
        .filter(|p| p.battery && !p.device_scope && p.present != Some(false))
        .collect();
    if b.is_empty() {
        return None;
    }
    let ratio = |pairs: Option<Vec<(u64, u64)>>| -> Option<u8> {
        let pairs = pairs?;
        let now: u128 = pairs.iter().map(|&(n, _)| u128::from(n)).sum();
        let full: u128 = pairs.iter().map(|&(_, f)| u128::from(f)).sum();
        (full > 0).then(|| ((now * 100 + full / 2) / full).min(100) as u8)
    };
    let mean = || {
        let caps: Vec<u32> = b.iter().filter_map(|p| p.capacity.map(u32::from)).collect();
        let n = u32::try_from(caps.len()).ok().filter(|&n| n > 0)?;
        Some((caps.iter().sum::<u32>() / n).min(100) as u8)
    };
    let single = if b.len() == 1 { b[0].capacity } else { None };
    let percent = single
        .or_else(|| ratio(b.iter().map(|p| p.energy).collect()))
        .or_else(|| ratio(b.iter().map(|p| p.charge).collect()))
        .or_else(mean)?;
    let any = |s: BatteryState| b.iter().any(|p| p.status == Some(s));
    let state = if any(BatteryState::Charging) {
        BatteryState::Charging
    } else if any(BatteryState::Discharging) {
        BatteryState::Discharging
    } else if b.iter().all(|p| p.status == Some(BatteryState::Full)) {
        BatteryState::Full
    } else if any(BatteryState::NotCharging) || any(BatteryState::Full) {
        BatteryState::NotCharging
    } else {
        BatteryState::Unknown
    };
    Some(Battery { percent, state })
}

/// Windows' `SYSTEM_POWER_STATUS` (`ACLineStatus`, `BatteryFlag`,
/// `BatteryLifePercent`): none when the machine has no battery or the
/// charge is unknown.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_power(ac_line: u8, flag: u8, percent: u8) -> Option<Battery> {
    /// `BatteryFlag`: charging.
    const CHARGING: u8 = 8;
    /// `BatteryFlag`: no system battery.
    const NO_BATTERY: u8 = 128;
    /// `BatteryFlag` and `BatteryLifePercent`: unknown.
    const UNKNOWN: u8 = 255;
    let flag_known = flag != UNKNOWN;
    if (flag_known && flag & NO_BATTERY != 0) || percent == UNKNOWN {
        return None;
    }
    let percent = percent.min(100);
    let state = if flag_known && flag & CHARGING != 0 {
        BatteryState::Charging
    } else {
        match ac_line {
            0 => BatteryState::Discharging,
            1 if percent >= 100 => BatteryState::Full,
            1 => BatteryState::NotCharging,
            _ => BatteryState::Unknown,
        }
    };
    Some(Battery { percent, state })
}

/// Swap on Windows from `MEMORYSTATUSEX`: the page files are what the
/// commit limit holds beyond memory, and their used part is the commit
/// charge beyond the memory in use. An estimate (the system gives no
/// page-file figure directly); none without page files.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_swap(
    total_phys: u64,
    avail_phys: u64,
    total_page: u64,
    avail_page: u64,
) -> Option<Space> {
    let total = total_page.saturating_sub(total_phys);
    if total == 0 {
        return None;
    }
    let commit_used = total_page.saturating_sub(avail_page);
    let phys_used = total_phys.saturating_sub(avail_phys);
    let used = commit_used.saturating_sub(phys_used).min(total);
    Some(Space::new(total, total - used))
}
