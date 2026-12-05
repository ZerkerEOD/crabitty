//! The machine's zone on Windows: `GetDynamicTimeZoneInformation`
//! (kernel32, Windows Vista and later), declared here so that the crate
//! keeps no dependency. The one module of the crate allowed to use
//! `unsafe`; each block carries a `// SAFETY:` argument.
//!
//! The structure is declared with plain integers only (the `BOOLEAN` at
//! its end as a byte), so that whatever the system writes into it is a
//! valid value.

#![allow(unsafe_code)]

use std::mem::MaybeUninit;

use crate::{WindowsDate, WindowsZone};

/// `SYSTEMTIME`. (Fields the system fills and nothing reads are kept for
/// the layout.)
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

/// `DYNAMIC_TIME_ZONE_INFORMATION`. (The names are kept for the layout.)
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct DynamicTimeZoneInformation {
    bias: i32,
    standard_name: [u16; 32],
    standard_date: SystemTime,
    standard_bias: i32,
    daylight_name: [u16; 32],
    daylight_date: SystemTime,
    daylight_bias: i32,
    time_zone_key_name: [u16; 128],
    dynamic_daylight_time_disabled: u8,
}

// The size Windows' headers give the structure (432 bytes on every
// Windows architecture).
const _: () = assert!(size_of::<DynamicTimeZoneInformation>() == 432);
const _: () = assert!(size_of::<SystemTime>() == 16);

/// What `GetDynamicTimeZoneInformation` returns on failure.
const TIME_ZONE_ID_INVALID: u32 = u32::MAX;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDynamicTimeZoneInformation(info: *mut DynamicTimeZoneInformation) -> u32;
}

impl From<SystemTime> for WindowsDate {
    fn from(t: SystemTime) -> Self {
        Self {
            year: t.year,
            month: t.month,
            day_of_week: t.day_of_week,
            day: t.day,
            hour: t.hour,
            minute: t.minute,
            second: t.second,
        }
    }
}

/// The machine's zone as Windows gives it; none when the call fails.
pub(crate) fn machine_zone() -> Option<WindowsZone> {
    let mut info = MaybeUninit::<DynamicTimeZoneInformation>::zeroed();
    // SAFETY: `info` is a writable structure of the layout the function
    // fills (checked by size above); the function reads nothing from it.
    let r = unsafe { GetDynamicTimeZoneInformation(info.as_mut_ptr()) };
    if r == TIME_ZONE_ID_INVALID {
        return None;
    }
    // SAFETY: zeroed and then written by the system; the structure holds
    // integers only, so every bit pattern is a valid value.
    let info = unsafe { info.assume_init() };
    Some(WindowsZone {
        bias: info.bias,
        standard_bias: info.standard_bias,
        daylight_bias: info.daylight_bias,
        standard_date: info.standard_date.into(),
        daylight_date: info.daylight_date.into(),
        dynamic_daylight_time_disabled: info.dynamic_daylight_time_disabled != 0,
    })
}
