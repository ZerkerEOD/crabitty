//! Windows. Allowed to use `unsafe`; every block carries a `// SAFETY:`
//! argument.
//!
//! - Processor: `GetSystemTimes` (kernel time includes idle time).
//! - Memory and swap: `GlobalMemoryStatusEx` (swap is an estimate from the
//!   commit limit, `parse::windows_swap`).
//! - Disks: `GetDiskFreeSpaceExW` (the bytes this account may still use).
//! - Uptime: `GetTickCount64`. Battery: `GetSystemPowerStatus`.
//! - No load average: Windows keeps none.
//!
//! And for `tree`: a job object that ends everything in it
//! when its handle closes (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, with no
//! breakaway allowed), and the resume of a process created suspended, so
//! that the process is in the job before it runs a single instruction (the
//! `pty` crate's pattern for a pane's first program).

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows_sys::Win32::System::SystemInformation::{
    GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, GetSystemTimes, OpenThread, ResumeThread,
    THREAD_SUSPEND_RESUME,
};

/// How `tree` creates a process: suspended (it joins its job
/// before it runs) and without a console window of its own (a window
/// process has none to share).
pub(crate) const CREATION_FLAGS: u32 = CREATE_SUSPENDED | CREATE_NO_WINDOW;

use crate::parse;
use crate::{Battery, CpuTicks, Load, Space};

/// A `FILETIME` as one number (100 ns units).
fn ticks(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// No state: every figure is read fresh.
#[derive(Debug, Default)]
pub(crate) struct Sys;

impl Sys {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn cpu(&mut self) -> Option<CpuTicks> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: three writable `FILETIME`s.
        let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
        if ok == 0 {
            return None;
        }
        let (idle, kernel, user) = (ticks(idle), ticks(kernel), ticks(user));
        let busy = kernel.saturating_sub(idle).saturating_add(user);
        Some(CpuTicks::new(busy, idle))
    }

    pub(crate) fn load(&mut self) -> Option<Load> {
        None
    }

    pub(crate) fn memory(&mut self) -> (Option<Space>, Option<Space>) {
        let mut m = MEMORYSTATUSEX {
            dwLength: u32::try_from(size_of::<MEMORYSTATUSEX>()).unwrap_or(0),
            ..Default::default()
        };
        // SAFETY: a writable structure whose `dwLength` holds its size.
        if unsafe { GlobalMemoryStatusEx(&raw mut m) } == 0 || m.ullTotalPhys == 0 {
            return (None, None);
        }
        (
            Some(Space::new(m.ullTotalPhys, m.ullAvailPhys)),
            parse::windows_swap(
                m.ullTotalPhys,
                m.ullAvailPhys,
                m.ullTotalPageFile,
                m.ullAvailPageFile,
            ),
        )
    }

    pub(crate) fn disk(&mut self, path: &Path) -> Option<Space> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.is_empty() || wide.contains(&0) {
            return None;
        }
        wide.push(0);
        let (mut avail, mut total) = (0u64, 0u64);
        // SAFETY: `wide` is a NUL-terminated path; two writable counters;
        // the total free bytes are not asked for (null).
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &raw mut avail,
                &raw mut total,
                std::ptr::null_mut(),
            )
        };
        (ok != 0 && total > 0).then(|| Space::new(total, avail))
    }

    pub(crate) fn battery(&mut self) -> Option<Battery> {
        let mut s = SYSTEM_POWER_STATUS::default();
        // SAFETY: a writable structure.
        if unsafe { GetSystemPowerStatus(&raw mut s) } == 0 {
            return None;
        }
        parse::windows_power(s.ACLineStatus, s.BatteryFlag, s.BatteryLifePercent)
    }

    pub(crate) fn uptime(&mut self) -> Option<u64> {
        // SAFETY: no arguments.
        Some(unsafe { GetTickCount64() } / 1000)
    }
}

// ------------------------------------------- a program and its descendants

/// A job object whose processes end when it is terminated, or closed
/// without [`Job::let_go`].
#[derive(Debug)]
pub(crate) struct Job(OwnedHandle);

impl Job {
    /// A new unnamed job that ends everything in it when its last handle
    /// closes; none when the system refuses.
    pub(crate) fn new() -> Option<Self> {
        // SAFETY: null attributes and name: an unnamed job with default
        // security; the handle is checked and owned below.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a successful `CreateJobObjectW` returns a handle that is
        // ours to close.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        let job = Self(job);
        job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).then_some(job)
    }

    /// Sets the job's limits to `flags` alone; whether the system did.
    fn limit(&self, flags: JOB_OBJECT_LIMIT) -> bool {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = flags;
        let Ok(size) = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()) else {
            return false;
        };
        // SAFETY: the structure of that information class and its size;
        // the job handle is open.
        let ok = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast::<c_void>(),
                size,
            )
        };
        ok != 0
    }

    /// Lets what is in the job live on when its last handle closes.
    pub(crate) fn let_go(&self) {
        self.limit(0);
    }

    /// Puts `process` (a handle of a process created suspended) in the job.
    pub(crate) fn assign(&self, process: &impl AsRawHandle) -> io::Result<()> {
        // SAFETY: both handles are open; the call reads no memory of ours.
        let ok =
            unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.as_raw_handle()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process in the job.
    pub(crate) fn terminate(&self) {
        // SAFETY: the handle is open; exit code 1 for every process.
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}

/// A snapshot of the system's threads, closed when dropped.
fn thread_snapshot() -> io::Result<OwnedHandle> {
    // SAFETY: a snapshot of all threads (the process id is ignored for
    // threads); the result is checked and owned below.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid snapshot handle is ours to close.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// Resumes the threads of process `pid`, created suspended (it has one);
/// an error when none could be resumed.
pub(crate) fn resume(pid: u32) -> io::Result<()> {
    let snap = thread_snapshot()?;
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(size_of::<THREADENTRY32>()).unwrap_or(0),
        ..Default::default()
    };
    let mut resumed = 0;
    // SAFETY: an open snapshot and a writable entry whose `dwSize` holds
    // its size.
    let mut more = unsafe { Thread32First(snap.as_raw_handle(), &raw mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: a thread id from the snapshot; only the right to
            // suspend and resume is asked for; the result is checked.
            let raw = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !raw.is_null() {
                // SAFETY: a successful `OpenThread` returns a handle that
                // is ours to close.
                let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
                // SAFETY: an open thread handle with the resume right.
                if unsafe { ResumeThread(thread.as_raw_handle()) } != u32::MAX {
                    resumed += 1;
                }
            }
        }
        // SAFETY: as for `Thread32First`.
        more = unsafe { Thread32Next(snap.as_raw_handle(), &raw mut entry) } != 0;
    }
    if resumed == 0 {
        return Err(io::Error::other(
            "the command's process could not be resumed",
        ));
    }
    Ok(())
}

/// The ids of the running processes whose parent is `pid` (a test's view
/// of what a run left behind).
#[cfg(test)]
pub(crate) fn live_children(pid: u32) -> Vec<u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    // SAFETY: a snapshot of all processes; checked and owned below.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Vec::new();
    }
    // SAFETY: a valid snapshot handle is ours to close.
    let snap = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(0),
        ..Default::default()
    };
    let mut out = Vec::new();
    // SAFETY: an open snapshot and a writable entry whose `dwSize` holds
    // its size.
    let mut more = unsafe { Process32FirstW(snap.as_raw_handle(), &raw mut entry) } != 0;
    while more {
        if entry.th32ParentProcessID == pid {
            out.push(entry.th32ProcessID);
        }
        // SAFETY: as for `Process32FirstW`.
        more = unsafe { Process32NextW(snap.as_raw_handle(), &raw mut entry) } != 0;
    }
    out
}
