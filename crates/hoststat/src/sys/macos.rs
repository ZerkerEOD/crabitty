//! macOS. Allowed to use `unsafe`; every block carries a `// SAFETY:`
//! argument.
//!
//! - Processor: `host_statistics(HOST_CPU_LOAD_INFO)`, ticks of all
//!   processors together per state. The counters are 32 bits wide and wrap
//!   (on a large machine within weeks), so each is widened (`Wide`).
//! - Memory: `sysctl hw.memsize` for the size and
//!   `host_statistics64(HOST_VM_INFO64)` for what is in use, counted as
//!   Activity Monitor's "Memory Used": app memory (internal pages less the
//!   purgeable ones), wired memory and the compressor's pages.
//! - Swap: `sysctl vm.swapusage`. Uptime: `sysctl kern.boottime`. Load:
//!   `getloadavg`. Disks: `statvfs`.
//! - Battery: IOKit's power sources (`IOPSCopyPowerSourcesInfo`,
//!   `IOPSCopyPowerSourcesList`, `IOPSGetPowerSourceDescription`; the keys
//!   of `IOPSKeys.h`), internal batteries only.
//!
//! The host port is taken once for the process (`mach_host_self` adds a
//! reference to it on every call).

#![allow(unsafe_code)]

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;

use crate::parse::{self, PowerSupply};
use crate::{Battery, BatteryState, CpuTicks, Load, Space, Wide, hundredths};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    /// A snapshot of the power sources; ours to release (create rule).
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    /// The power sources of a snapshot; ours to release (create rule).
    fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFArrayRef;
    /// One source's description; owned by the snapshot (get rule).
    fn IOPSGetPowerSourceDescription(blob: CFTypeRef, ps: CFTypeRef) -> CFDictionaryRef;
}

/// This host's port, taken once; 0 (`MACH_PORT_NULL`) when the system
/// gave none.
#[allow(deprecated)] // libc points at the `mach2` crate, which is not in the graph.
fn host_port() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: `mach_host_self` takes no argument and returns a send right
    // to this host's port (or MACH_PORT_NULL); the process keeps that one
    // right for its whole life.
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// Plain data a `sysctl` may fill: every bit pattern of it is a valid
/// value.
///
/// # Safety
/// Implement only for types made of integers alone.
unsafe trait Plain: Copy {}
// SAFETY: an integer.
unsafe impl Plain for u64 {}
// SAFETY: two integers (`tv_sec`, `tv_usec`).
unsafe impl Plain for libc::timeval {}
// SAFETY: integers only (`xsu_total`, `xsu_avail`, `xsu_used`,
// `xsu_pagesize`, `xsu_encrypted`).
unsafe impl Plain for libc::xsw_usage {}

/// The `sysctl` value `name` as `T`; none when the call fails or gives
/// another size.
fn sysctl<T: Plain>(name: &CStr) -> Option<T> {
    let mut v = MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>();
    // SAFETY: `name` is a C string; `v` is writable for `len` bytes and
    // `len` is that size; no new value is set (null, 0).
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            v.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || len != size_of::<T>() {
        return None;
    }
    // SAFETY: zeroed and then written by the kernel; every bit pattern of
    // a `Plain` type is valid.
    Some(unsafe { v.assume_init() })
}

/// The host port and the widened tick counters (user, system, idle,
/// nice, in `CPU_STATE_*` order).
#[derive(Debug)]
pub(crate) struct Sys {
    host: libc::mach_port_t,
    ticks: [Wide; 4],
}

impl Sys {
    pub(crate) fn new() -> Self {
        Self {
            host: host_port(),
            ticks: [Wide::default(); 4],
        }
    }

    pub(crate) fn cpu(&mut self) -> Option<CpuTicks> {
        if self.host == 0 {
            return None;
        }
        // SAFETY: an array of integers; all zero is a valid value.
        let mut info: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: `info` is the structure of that flavour and `count` its
        // size in integers, as `HOST_CPU_LOAD_INFO_COUNT` gives it; the
        // port is this host's.
        let kr = unsafe {
            libc::host_statistics(
                self.host,
                libc::HOST_CPU_LOAD_INFO,
                (&raw mut info).cast(),
                &raw mut count,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        let raw = info.cpu_ticks;
        let mut wide = [0u64; 4];
        for (i, w) in wide.iter_mut().enumerate() {
            *w = self.ticks[i].push(raw[i]);
        }
        let at = |s: libc::c_int| wide[s as usize];
        let busy = at(libc::CPU_STATE_USER)
            .saturating_add(at(libc::CPU_STATE_SYSTEM))
            .saturating_add(at(libc::CPU_STATE_NICE));
        Some(CpuTicks::new(busy, at(libc::CPU_STATE_IDLE)))
    }

    pub(crate) fn load(&mut self) -> Option<Load> {
        let mut v = [0f64; 3];
        // SAFETY: `v` holds the three values asked for.
        let n = unsafe { libc::getloadavg(v.as_mut_ptr(), 3) };
        if n != 3 {
            return None;
        }
        Some(Load {
            one: hundredths(v[0])?,
            five: hundredths(v[1])?,
            fifteen: hundredths(v[2])?,
        })
    }

    pub(crate) fn memory(&mut self) -> (Option<Space>, Option<Space>) {
        (self.ram(), swap())
    }

    fn ram(&self) -> Option<Space> {
        let total: u64 = sysctl(c"hw.memsize")?;
        if self.host == 0 || total == 0 {
            return None;
        }
        // SAFETY: integers only; all zero is a valid value.
        let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `vm` is the structure of that flavour and `count` its
        // size in integers; a kernel with a shorter structure fills less
        // and lowers `count` (the rest stays zero). The port is this
        // host's.
        let kr = unsafe {
            libc::host_statistics64(
                self.host,
                libc::HOST_VM_INFO64,
                (&raw mut vm).cast(),
                &raw mut count,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        let (internal, purgeable) = (vm.internal_page_count, vm.purgeable_count);
        let (wired, compressed) = (vm.wire_count, vm.compressor_page_count);
        let pages = u64::from(internal)
            .saturating_sub(u64::from(purgeable))
            .saturating_add(u64::from(wired))
            .saturating_add(u64::from(compressed));
        let page = u64::try_from(rustix::param::page_size()).ok()?;
        Some(Space::new(
            total,
            total.saturating_sub(pages.saturating_mul(page)),
        ))
    }

    pub(crate) fn disk(&mut self, path: &Path) -> Option<Space> {
        super::statvfs_space(path)
    }

    pub(crate) fn battery(&mut self) -> Option<Battery> {
        parse::combine_batteries(&power_sources()?)
    }

    pub(crate) fn uptime(&mut self) -> Option<u64> {
        let boot: libc::timeval = sysctl(c"kern.boottime")?;
        let boot = u64::try_from(boot.tv_sec).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        now.checked_sub(boot)
    }
}

/// Swap from `vm.swapusage`; none without swap.
fn swap() -> Option<Space> {
    let s: libc::xsw_usage = sysctl(c"vm.swapusage")?;
    (s.xsu_total > 0).then(|| Space::new(s.xsu_total, s.xsu_avail))
}

/// The internal batteries IOKit knows, as power supplies.
fn power_sources() -> Option<Vec<PowerSupply>> {
    // SAFETY: no arguments; the result is a new reference or null.
    let raw = unsafe { IOPSCopyPowerSourcesInfo() };
    if raw.is_null() {
        return None;
    }
    // SAFETY: a non-null result of a Copy function: ours to release once
    // (create rule), which the wrapper does when dropped.
    let blob = unsafe { CFType::wrap_under_create_rule(raw) };
    // SAFETY: `blob` is the snapshot that call gave.
    let list_raw = unsafe { IOPSCopyPowerSourcesList(blob.as_CFTypeRef()) };
    if list_raw.is_null() {
        return None;
    }
    // SAFETY: a non-null result of a Copy function, an array of power
    // source references: ours to release once (create rule).
    let list: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(list_raw) };
    let mut out = Vec::new();
    for ps in list.iter() {
        // SAFETY: `blob` is the snapshot and `ps` one of its sources; the
        // result is owned by the snapshot, which outlives its use here.
        let d = unsafe { IOPSGetPowerSourceDescription(blob.as_CFTypeRef(), ps.as_CFTypeRef()) };
        if d.is_null() {
            continue;
        }
        // SAFETY: a non-null dictionary we do not own: the wrapper takes
        // its own reference (get rule) and releases it when dropped.
        let d: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(d) };
        if let Some(p) = source(&d) {
            out.push(p);
        }
    }
    Some(out)
}

/// One power source's description (`IOPSKeys.h`) as a power supply; none
/// unless it is an internal battery.
fn source(d: &CFDictionary<CFString, CFType>) -> Option<PowerSupply> {
    let get = |k: &'static str| d.find(CFString::from_static_string(k)).map(|v| v.clone());
    let text = |k| {
        get(k)
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
    };
    let number = |k| {
        get(k)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i64())
    };
    let flag = |k| {
        get(k)
            .and_then(|v| v.downcast::<CFBoolean>())
            .map(bool::from)
    };
    if text("Type").as_deref() != Some("InternalBattery") {
        return None;
    }
    let percent = match (number("Current Capacity"), number("Max Capacity")) {
        (Some(c), Some(m)) if m > 0 && c >= 0 => Some((c.saturating_mul(100) / m).min(100) as u8),
        _ => None,
    };
    let on_battery = text("Power Source State").as_deref() == Some("Battery Power");
    let status = if flag("Is Charging") == Some(true) {
        BatteryState::Charging
    } else if on_battery {
        BatteryState::Discharging
    } else if flag("Is Charged") == Some(true) || percent == Some(100) {
        BatteryState::Full
    } else {
        BatteryState::NotCharging
    };
    Some(PowerSupply {
        battery: true,
        device_scope: false,
        present: flag("Is Present"),
        status: Some(status),
        capacity: percent,
        energy: None,
        charge: None,
    })
}
