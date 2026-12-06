//! Windows: the process list behind `crate::proclist` (allowed to use
//! `unsafe`).
//!
//! - Every process, its parent's id and its image name come from the
//!   Toolhelp snapshot `winproc.rs` keeps ([`super::winproc::table`]), and
//!   a process's creation time from `GetProcessTimes`
//!   ([`super::winproc::created`]).
//! - A parent id may name a process that ended and whose number was given
//!   to a newer one (Microsoft Learn, "PROCESSENTRY32W":
//!   `th32ParentProcessID`), so a parent counts only when it is not younger
//!   than its child ([`parent_of`]).
//! - Whether a process runs as this account: the user of its token
//!   (`OpenProcessToken`, `GetTokenInformation` with `TokenUser`) in its
//!   string form, compared with this process's own
//!   ([`super::winpipe::account_sid`]). A process whose token this one may
//!   not open (another account's, an elevated one) does not count.

#![allow(unsafe_code)]

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// The longest token answer taken (a `TOKEN_USER` with its SID is far
/// smaller).
const MAX_TOKEN_INFO: usize = 4096;

/// Every process of a fresh snapshot: (id, parent's id, image name).
pub(crate) fn rows() -> Option<Vec<(u32, u32, String)>> {
    let table = super::winproc::table()?;
    Some(
        table
            .iter()
            .map(|r| (r.pid, r.parent, String::from_utf16_lossy(&r.name)))
            .collect(),
    )
}

/// When process `pid` was created (100 ns since 1601), if the system says.
pub(crate) fn created(pid: u32) -> Option<u64> {
    super::winproc::created(pid)
}

/// The parent of `pid`: `Some(0)` when it has none, its parent is not
/// running, or the parent id names a process younger than `pid`; `None`
/// when `pid` is not in the snapshot.
pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    let mut table = super::winproc::table()?;
    if !table.iter().any(|r| r.pid == pid) {
        // The kept snapshot may be older than the process (a hook program
        // that started a moment ago): one new snapshot settles it.
        table = super::winproc::table_now()?;
    }
    let parent = table.iter().find(|r| r.pid == pid)?.parent;
    if parent == 0 || parent == pid || !table.iter().any(|r| r.pid == parent) {
        return Some(0);
    }
    if let (Some(p), Some(c)) = (created(parent), created(pid))
        && p > c
    {
        return Some(0);
    }
    Some(parent)
}

/// Whether the user of process `pid`'s token is this process's.
pub(crate) fn same_account(pid: u32) -> bool {
    let Ok(mine) = super::winpipe::account_sid() else {
        return false;
    };
    sid_of(pid).is_some_and(|s| s == mine)
}

/// Takes ownership of a handle a call just returned; `None` for null.
fn owned(h: HANDLE) -> Option<OwnedHandle> {
    if h.is_null() {
        return None;
    }
    // SAFETY: `h` was just returned by a successful `OpenProcess` or
    // `OpenProcessToken`, which give the caller a handle to close; nobody
    // else owns it.
    Some(unsafe { OwnedHandle::from_raw_handle(h) })
}

/// The string form (`S-1-5-…`) of the user of process `pid`'s token.
fn sid_of(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: no pointers are passed; the handle is checked and owned
    // below.
    let process = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is an open process handle with the right the call
    // needs; `token` receives a new handle on success.
    if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &raw mut token) } == 0 {
        return None;
    }
    let token = owned(token)?;
    let mut len = 0u32;
    // SAFETY: a size query: a null buffer of length 0 fails with
    // ERROR_INSUFFICIENT_BUFFER and sets `len`; `token` is open.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &raw mut len,
        )
    };
    if ok == 0
        && std::io::Error::last_os_error().raw_os_error()
            != i32::try_from(ERROR_INSUFFICIENT_BUFFER).ok()
    {
        return None;
    }
    let size = usize::try_from(len).ok()?;
    if size < size_of::<TOKEN_USER>() || size > MAX_TOKEN_INFO {
        return None;
    }
    // u64 words: aligned for the TOKEN_USER the system writes.
    let mut buf = vec![0u64; size.div_ceil(8)];
    let cap = u32::try_from(buf.len() * 8).ok()?;
    // SAFETY: `buf` is writable for `cap` bytes, aligned for the token
    // structures, and outlives the call; `token` is open.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            cap,
            &raw mut len,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `buf` holds a TOKEN_USER the call just wrote (at least
    // `size_of::<TOKEN_USER>()` bytes, checked above); its `Sid` points
    // inside the same buffer, which lives for this scope.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    if sid.is_null() {
        return None;
    }
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID (above); on success `out` is a string
    // the system allocated with LocalAlloc, freed below.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut out) } == 0 || out.is_null() {
        return None;
    }
    let mut n = 0usize;
    // SAFETY: `out` is NUL-terminated (above); reading stops at the NUL,
    // and a SID's string form is far shorter than the bound.
    while n < 512 && unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` code units from `out` were just read one by one.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
    // SAFETY: allocated by ConvertSidToStringSidW with LocalAlloc, freed
    // once.
    unsafe { LocalFree(out.cast::<core::ffi::c_void>()) };
    Some(s)
}
