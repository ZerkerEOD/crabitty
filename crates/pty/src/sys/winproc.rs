//! Windows: facts about the processes of a pane, and the job object that
//! holds them (allowed to use `unsafe`).
//!
//! - The foreground program (`wintree.rs` defines it): a Toolhelp process
//!   snapshot (Microsoft Learn, "CreateToolhelp32Snapshot",
//!   "PROCESSENTRY32W"), kept for [`TABLE_FRESH`] so a listing of many
//!   panes takes one snapshot, and each descendant's creation time
//!   (`GetProcessTimes`).
//! - A process's command line: `NtQueryInformationProcess` with
//!   `ProcessCommandLineInformation` (Windows 8.1 and later), which copies
//!   the text into our own buffer; where it points inside that buffer is
//!   checked before it is read.
//! - A process's current directory: its process parameters
//!   (`RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath`), found
//!   through `NtQueryInformationProcess` (`ProcessBasicInformation`: the
//!   address of its PEB) and read with `ReadProcessMemory`. The offsets are
//!   those of a 64-bit process (`PEB.ProcessParameters` at 0x20,
//!   `CurrentDirectory` at 0x38; the layout `winternl.h` and the public
//!   symbols give); a 32-bit process under WOW64 keeps another copy, so it
//!   is not read. The length read from the other process is a 16-bit count
//!   checked against its own maximum, and the header is read again after
//!   the text: a text changed meanwhile is read once more, then given up.
//!   None of these calls waits for the other process.
//! - The job of a pane ([`register`]): every pane's first program is
//!   created suspended, put in a job object of its own and only then
//!   resumed, so every process it starts is in that job, unless it leaves
//!   on purpose (`CREATE_BREAKAWAY_FROM_JOB`, which the job allows). A
//!   close with a grace ends what is left in the job
//!   (`TerminateJobObject`). The registry is keyed by the first program's
//!   process id, and each entry keeps a handle of that program, so the id
//!   names no other process while the entry exists (Windows reuses an id
//!   only once every handle of the process is closed). Lookups by the id
//!   are for panes that still live, whose own handle of the program keeps
//!   the id theirs. Whoever looks at or ends a job after its pane is gone
//!   (a close with a grace) holds a [`Token`] made while the pane lived:
//!   handles of the program and of its job, so the id cannot be given to a
//!   newer process meanwhile and the job looked at is the pane's own. An
//!   entry whose processes all ended is therefore dropped at the next
//!   registration. An entry is forgotten on a hand-over only when the
//!   handle offered is of the same process ([`forget`]).
//! - This machine's name (`GetComputerNameW`), which shells write in their
//!   folder reports.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, CompareObjectHandles, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, FILETIME,
    INVALID_HANDLE_VALUE, NTSTATUS, UNICODE_STRING, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, IsWow64Process, OpenProcess, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_VM_READ, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::GetComputerNameW;

use super::wintree::{self, Row};

/// How long a process snapshot is used again.
pub(crate) const TABLE_FRESH: Duration = Duration::from_millis(100);

/// The longest command line taken, in bytes of UTF-16 (the longest
/// `CreateProcessW` accepts is 32 767 code units).
const COMMAND_LINE_MAX: usize = 64 * 1024;

/// `STATUS_INFO_LENGTH_MISMATCH`, `STATUS_BUFFER_TOO_SMALL`,
/// `STATUS_BUFFER_OVERFLOW` (ntstatus.h): the buffer was too small and the
/// returned length says how large it must be.
const TOO_SMALL: [u32; 3] = [0xC000_0004, 0xC000_0023, 0x8000_0005];

/// Offsets in a 64-bit process (module docs).
#[cfg(target_pointer_width = "64")]
const PEB_PROCESS_PARAMETERS: usize = 0x20;
#[cfg(target_pointer_width = "64")]
const PARAMETERS_CURRENT_DIRECTORY: usize = 0x38;

/// The exit code of the processes a close with a grace ends.
pub(crate) const ENDED_AFTER_GRACE: u32 = 1;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A handle of process `pid` with `access`.
fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    if pid == 0 {
        return None;
    }
    // SAFETY: no pointers are passed; the handle is checked and owned
    // below.
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() {
        return None;
    }
    // SAFETY: a successful `OpenProcess` returns a handle that is ours to
    // close.
    Some(unsafe { OwnedHandle::from_raw_handle(h) })
}

/// Whether the process of `h` has not ended.
fn alive(h: &OwnedHandle) -> bool {
    // SAFETY: `h` is an open process handle; a zero wait never blocks.
    unsafe { WaitForSingleObject(h.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// A watch on another process, to wait for its end: a handle of the
/// process, which names that process and no later one with the same id.
#[derive(Debug)]
pub struct ProcessEnd(OwnedHandle);

impl ProcessEnd {
    /// A watch on process `pid`.
    ///
    /// # Errors
    /// `NotFound`: no such process runs (it has ended). Anything else as
    /// the system gave it (a process of another account).
    pub fn watch(pid: u32) -> io::Result<Self> {
        // SAFETY: no pointers are passed; the handle is checked and owned
        // below.
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if h.is_null() {
            let e = io::Error::last_os_error();
            // "The parameter is incorrect": no process has this id.
            let none = i32::try_from(ERROR_INVALID_PARAMETER).ok();
            return Err(if pid == 0 || e.raw_os_error() == none {
                io::Error::new(io::ErrorKind::NotFound, "the process has ended")
            } else {
                e
            });
        }
        // SAFETY: a successful `OpenProcess` returns a handle that is ours
        // to close.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(h) }))
    }

    /// Waits until the process has ended, at most `limit`; whether it has.
    #[must_use]
    pub fn wait(&self, limit: Duration) -> bool {
        // Below `INFINITE` (0xFFFFFFFF), which would wait for ever.
        let ms = u32::try_from(limit.as_millis()).map_or(u32::MAX - 1, |m| m.min(u32::MAX - 1));
        // SAFETY: an open process handle with the right to wait on it.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) == WAIT_OBJECT_0 }
    }
}

// ------------------------------------------------------------ snapshot

/// Every process with its parent's id and its image name; `None` when the
/// snapshot fails.
fn snapshot() -> Option<Vec<Row>> {
    // SAFETY: no pointers are passed; the handle is checked and closed
    // below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return None;
    }
    let mut rows = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX),
        ..PROCESSENTRY32W::default()
    };
    // SAFETY: `snap` is a live snapshot handle and `entry` a writable
    // PROCESSENTRY32W with `dwSize` set, as the API requires.
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) } != 0;
    while ok {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        rows.push(Row {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: entry.szExeFile[..len].to_vec(),
        });
        // SAFETY: as for `Process32FirstW`.
        ok = unsafe { Process32NextW(snap, &mut entry) } != 0;
    }
    // SAFETY: `snap` is ours and closed once.
    unsafe { CloseHandle(snap) };
    (!rows.is_empty()).then_some(rows)
}

/// The last snapshot and when it was taken.
static TABLE: Mutex<Option<(Instant, Arc<Vec<Row>>)>> = Mutex::new(None);

/// A snapshot at most [`TABLE_FRESH`] old.
pub(crate) fn table() -> Option<Arc<Vec<Row>>> {
    let mut t = lock(&TABLE);
    if let Some((at, rows)) = t.as_ref()
        && at.elapsed() < TABLE_FRESH
    {
        return Some(Arc::clone(rows));
    }
    let rows = Arc::new(snapshot()?);
    *t = Some((Instant::now(), Arc::clone(&rows)));
    Some(rows)
}

/// A snapshot taken now, kept as the last one: for a process that the
/// kept snapshot does not hold because it started after it was taken.
pub(crate) fn table_now() -> Option<Arc<Vec<Row>>> {
    let rows = Arc::new(snapshot()?);
    *lock(&TABLE) = Some((Instant::now(), Arc::clone(&rows)));
    Some(rows)
}

/// When process `pid` was created (100 ns since 1601), if the system says.
pub(crate) fn created(pid: u32) -> Option<u64> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: `h` is an open process handle; the four out pointers are
    // valid FILETIMEs of ours.
    if unsafe { GetProcessTimes(h.as_raw_handle(), &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    Some((u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime))
}

/// A pane's foreground program (`wintree.rs` defines it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground {
    /// Its process id: the pane's own program's when nothing else runs.
    pub pid: u32,
    /// The name of its image file (`ping.exe`), without control
    /// characters, at most 256 characters; `None` when empty. The program
    /// chose it: untrusted.
    pub name: Option<String>,
}

/// The foreground program of the pane whose first program is `pid`;
/// `None` when `pid` is not running (or the snapshot fails).
pub fn foreground(pid: u32) -> Option<Foreground> {
    let rows = table()?;
    if !rows.iter().any(|r| r.pid == pid) {
        return None;
    }
    let times: RefCell<HashMap<u32, Option<u64>>> = RefCell::new(HashMap::new());
    let born = |p: u32| -> Option<u64> {
        if let Some(t) = times.borrow().get(&p) {
            return *t;
        }
        let t = created(p);
        times.borrow_mut().insert(p, t);
        t
    };
    let fg = wintree::foreground(&rows, pid, &born);
    let name = rows
        .iter()
        .find(|r| r.pid == fg)
        .and_then(|r| shown_name(&r.name));
    Some(Foreground { pid: fg, name })
}

/// The image name of process `pid` (`cmd.exe`), as [`Foreground::name`]
/// shapes it; `None` when `pid` is not running.
pub fn image_name(pid: u32) -> Option<String> {
    let rows = table()?;
    rows.iter()
        .find(|r| r.pid == pid)
        .and_then(|r| shown_name(&r.name))
}

/// A name for showing: no control characters, at most 256 characters,
/// `None` when empty.
fn shown_name(name: &[u16]) -> Option<String> {
    let s: String = String::from_utf16_lossy(name)
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect();
    (!s.is_empty()).then_some(s)
}

// -------------------------------------------------------- command line

/// The arguments of process `pid`'s command line (the program first), as
/// the C runtime splits them, lossy UTF-8; `None` when the system does not
/// tell it.
pub fn command_line(pid: u32) -> Option<Vec<String>> {
    let wide = command_line_wide(pid)?;
    Some(
        wintree::split_command_line(&wide)
            .iter()
            .map(|a| String::from_utf16_lossy(a))
            .collect(),
    )
}

fn command_line_wide(pid: u32) -> Option<Vec<u16>> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let header = size_of::<UNICODE_STRING>();
    let mut want = header + 4096;
    for _ in 0..2 {
        // u64 words: the buffer is aligned for the UNICODE_STRING the
        // system writes at its start.
        let mut buf = vec![0u64; want.div_ceil(8)];
        let len = buf.len() * 8;
        let mut needed = 0u32;
        // SAFETY: `buf` is a writable buffer of `len` bytes, aligned for a
        // UNICODE_STRING; `needed` is a valid out pointer; `h` is open.
        let status: NTSTATUS = unsafe {
            NtQueryInformationProcess(
                h.as_raw_handle(),
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast::<c_void>(),
                u32::try_from(len).ok()?,
                &mut needed,
            )
        };
        if status >= 0 {
            let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).collect();
            return text_in(&bytes, buf.as_ptr() as usize);
        }
        let needed = usize::try_from(needed).ok()?;
        if TOO_SMALL.contains(&status.cast_unsigned())
            && needed > len
            && needed <= header + COMMAND_LINE_MAX
        {
            want = needed;
            continue;
        }
        return None;
    }
    None
}

/// The text of the UNICODE_STRING at the start of `bytes`, a copy of a
/// buffer that lived at address `base`: only when its pointer lies inside
/// that buffer, after the header, and its length fits.
fn text_in(bytes: &[u8], base: usize) -> Option<Vec<u16>> {
    let header = size_of::<UNICODE_STRING>();
    if bytes.len() < header {
        return None;
    }
    let len = usize::from(u16::from_ne_bytes([bytes[0], bytes[1]]));
    let at = offset_of!(UNICODE_STRING, Buffer);
    let ptr = usize::from_ne_bytes(bytes[at..at + size_of::<usize>()].try_into().ok()?);
    if !len.is_multiple_of(2) || ptr < base {
        return None;
    }
    let start = ptr - base;
    let end = start.checked_add(len)?;
    if start < header || end > bytes.len() || !start.is_multiple_of(2) {
        return None;
    }
    Some(
        bytes[start..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_ne_bytes(*c))
            .collect(),
    )
}

// ---------------------------------------------------- current directory

/// Copies `buf.len()` bytes at `addr` of the process of `h`.
fn read(h: &OwnedHandle, addr: usize, buf: &mut [u8]) -> Option<()> {
    let mut n = 0usize;
    // SAFETY: `buf` is a writable buffer of `buf.len()` bytes of ours;
    // `addr` is an address in the other process, which the system checks
    // (a bad one fails the call and writes nothing of ours beyond `buf`).
    let ok = unsafe {
        ReadProcessMemory(
            h.as_raw_handle(),
            addr as *const c_void,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len(),
            &mut n,
        )
    };
    (ok != 0 && n == buf.len()).then_some(())
}

/// The length, the maximum and the address of a UNICODE_STRING at `addr`
/// of the process of `h`.
fn read_unicode_string(h: &OwnedHandle, addr: usize) -> Option<(usize, usize, usize)> {
    let mut b = [0u8; size_of::<UNICODE_STRING>()];
    read(h, addr, &mut b)?;
    let len = usize::from(u16::from_ne_bytes([b[0], b[1]]));
    let max = usize::from(u16::from_ne_bytes([b[2], b[3]]));
    let at = offset_of!(UNICODE_STRING, Buffer);
    let ptr = usize::from_ne_bytes(b[at..at + size_of::<usize>()].try_into().ok()?);
    Some((len, max, ptr))
}

/// The folder process `pid` is in now (its current directory), as Windows
/// writes folders; `None` when the system does not tell it (another
/// account's process, a 32-bit process, a process that ended).
#[cfg(target_pointer_width = "64")]
pub fn current_folder(pid: u32) -> Option<PathBuf> {
    let h = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
        .or_else(|| open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ))?;
    let mut wow = 0;
    // SAFETY: `h` is open; `wow` is a valid out pointer.
    if unsafe { IsWow64Process(h.as_raw_handle(), &mut wow) } == 0 || wow != 0 {
        return None;
    }
    let mut info = PROCESS_BASIC_INFORMATION::default();
    let mut got = 0u32;
    // SAFETY: `info` is a PROCESS_BASIC_INFORMATION of ours and its size
    // is passed; `got` is a valid out pointer; `h` is open.
    let status = unsafe {
        NtQueryInformationProcess(
            h.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut info).cast::<c_void>(),
            u32::try_from(size_of::<PROCESS_BASIC_INFORMATION>()).ok()?,
            &mut got,
        )
    };
    if status < 0 || info.PebBaseAddress.is_null() {
        return None;
    }
    let peb = info.PebBaseAddress as usize;
    let mut p = [0u8; size_of::<usize>()];
    read(&h, peb.checked_add(PEB_PROCESS_PARAMETERS)?, &mut p)?;
    let params = usize::from_ne_bytes(p);
    if params == 0 {
        return None;
    }
    let at = params.checked_add(PARAMETERS_CURRENT_DIRECTORY)?;
    for _ in 0..2 {
        let head = read_unicode_string(&h, at)?;
        let (len, max, ptr) = head;
        if len == 0 || !len.is_multiple_of(2) || len > max || ptr == 0 {
            return None;
        }
        let mut text = vec![0u8; len];
        read(&h, ptr, &mut text)?;
        if read_unicode_string(&h, at)? != head {
            // Changed while it was read: once more.
            continue;
        }
        let wide: Vec<u16> = text
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_ne_bytes(*c))
            .collect();
        let folder = wintree::folder(&wide)?;
        return Some(PathBuf::from(OsString::from_wide(&folder)));
    }
    None
}

/// Not read in a 32-bit build (module docs).
#[cfg(not(target_pointer_width = "64"))]
pub fn current_folder(pid: u32) -> Option<PathBuf> {
    let _ = pid;
    None
}

// ---------------------------------------------------------- machine name

/// This machine's name as `GetComputerNameW` gives it (the NetBIOS name,
/// which PowerShell's `[Environment]::MachineName` also gives); `None`
/// when the call fails.
pub fn machine_name() -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is writable for `len` code units; `len` is updated to
    // the count written, without the NUL.
    if unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let n = usize::try_from(len).ok()?.min(buf.len());
    let s = String::from_utf16(&buf[..n]).ok()?;
    (!s.is_empty()).then_some(s)
}

// ------------------------------------------------------------------ jobs

/// A pane's first program and its job.
#[derive(Debug)]
struct Entry {
    pid: u32,
    /// A handle of the first program: its id is not reused meanwhile.
    process: OwnedHandle,
    /// `None` when the program could not be put in a job.
    job: Option<OwnedHandle>,
}

impl Entry {
    /// Whether every process of the entry has ended: its job has no active
    /// process (a job the system says nothing of is taken as running), or,
    /// without a job, the first program has ended.
    fn ended(&self) -> bool {
        match &self.job {
            Some(j) => active(j) == Some(0),
            None => !alive(&self.process),
        }
    }
}

/// The panes' first programs started by this process, with their jobs.
static JOBS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Drops the entries whose processes all ended (module docs).
fn sweep(jobs: &mut Vec<Entry>) {
    jobs.retain(|e| !e.ended());
}

/// Whether `a` and `b` are handles of the same process.
fn same_process(a: &OwnedHandle, b: &OwnedHandle) -> bool {
    // SAFETY: both handles are open and ours; the call only compares the
    // kernel objects they refer to and reads no memory of ours
    // (`CompareObjectHandles`, Windows 10 1607 and later; a pseudoconsole
    // needs 1809).
    unsafe { CompareObjectHandles(a.as_raw_handle(), b.as_raw_handle()) != 0 }
}

/// A new job whose processes may leave it on purpose.
fn new_job() -> Option<OwnedHandle> {
    // SAFETY: null attributes and name: an unnamed job with default
    // security; the handle is checked and owned below.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: a successful `CreateJobObjectW` returns a handle that is ours
    // to close.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: the structure of that information class and its size; `job`
    // is open.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).ok()?,
        )
    };
    (ok != 0).then_some(job)
}

/// How many processes of `job` are active; `None` when the system does
/// not say.
fn active(job: &OwnedHandle) -> Option<u32> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the structure of that information class and its size; `job`
    // is open; no return length is asked for.
    let ok = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast::<c_void>(),
            u32::try_from(size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>()).ok()?,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(info.ActiveProcesses)
}

/// The ids of the active processes of `job`, ascending.
fn members(job: &OwnedHandle) -> io::Result<Vec<u32>> {
    let word = size_of::<usize>();
    let header = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
    let skip = header.div_ceil(word);
    let mut room = 64usize;
    for _ in 0..4 {
        let mut buf = vec![0usize; skip + room];
        let len = buf.len() * word;
        // SAFETY: `buf` is a writable buffer of `len` bytes, aligned for
        // the structure (its largest member is a usize); `job` is open; no
        // return length is asked for.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast::<c_void>(),
                u32::try_from(len).map_err(|_| io::Error::other("a list too long"))?,
                std::ptr::null_mut(),
            )
        };
        let err = io::Error::last_os_error();
        let head: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).take(8).collect();
        let assigned = usize::try_from(u32::from_ne_bytes([head[0], head[1], head[2], head[3]]))
            .unwrap_or(usize::MAX);
        let listed = usize::try_from(u32::from_ne_bytes([head[4], head[5], head[6], head[7]]))
            .unwrap_or(usize::MAX);
        if ok != 0 {
            let mut ids: Vec<u32> = buf[skip..skip + listed.min(room)]
                .iter()
                .filter_map(|&p| u32::try_from(p).ok())
                .filter(|&p| p != 0)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            return Ok(ids);
        }
        if err.raw_os_error() == i32::try_from(ERROR_MORE_DATA).ok()
            && assigned > room
            && assigned <= 65_536
        {
            room = assigned + 16;
            continue;
        }
        return Err(err);
    }
    Err(io::Error::other("the job's processes kept growing"))
}

/// Puts the pane's first program `pid` (created suspended; `process` is
/// its handle) in a job of its own and remembers it. When no job can be
/// made or joined, it is remembered without one: a close with a grace then
/// says that it cannot end what is left. Remembered entries whose
/// processes all ended are dropped here.
pub(crate) fn register(pid: u32, process: &OwnedHandle) {
    let job = new_job().filter(|job| {
        // SAFETY: both handles are open; the process has not run yet.
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) != 0 }
    });
    let Ok(own) = process.try_clone() else {
        return;
    };
    remember(Entry {
        pid,
        process: own,
        job,
    });
}

/// Sweeps the registry and adds `entry`, in place of an entry with the
/// same process id: every entry keeps a handle of its process, so an entry
/// with that id is of the same process (a pane claimed again).
fn remember(entry: Entry) {
    let mut jobs = lock(&JOBS);
    sweep(&mut jobs);
    jobs.retain(|e| e.pid != entry.pid);
    jobs.push(entry);
}

/// Remembers a pane whose program a pane host started (or that was
/// claimed from its host): `process` and `job` are handles the host
/// duplicated into this process, so a close with a grace and the process
/// facts work as for a program started here. The program's parent is the
/// host, not this process; nothing here depends on that, everything is
/// keyed on the program's own process id. `job` is `None` when the host
/// could not put the program in a job.
pub(crate) fn register_hosted(pid: u32, process: OwnedHandle, job: Option<OwnedHandle>) {
    remember(Entry { pid, process, job });
}

/// Forgets the pane whose first program is `pid`, of which `process` is a
/// handle: it was handed to another process, so a close with a grace here
/// must never end what is now that process's. An entry of another process
/// with the same id (the id was given again after the entry of the handed
/// program was dropped) is kept.
pub(crate) fn forget(pid: u32, process: &OwnedHandle) {
    lock(&JOBS).retain(|e| !(e.pid == pid && same_process(&e.process, process)));
}

/// A new handle of the job of the pane whose first program is `pid`, if
/// this process started it in one (the pane host hands it on).
pub(crate) fn job_of(pid: u32) -> Option<OwnedHandle> {
    let jobs = lock(&JOBS);
    jobs.iter()
        .find(|e| e.pid == pid)
        .and_then(|e| e.job.as_ref())
        .and_then(|j| j.try_clone().ok())
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, crate::groups::NOT_AVAILABLE)
}

/// The ids of the processes still in `job` (the first program's handle
/// `process` when there is none), never this process: an error when there
/// is no job and the program still runs (nothing can tell what it
/// started).
fn job_groups(process: &OwnedHandle, job: Option<&OwnedHandle>) -> io::Result<Vec<u32>> {
    let me = std::process::id();
    match job {
        Some(job) => Ok(members(job)?.into_iter().filter(|&p| p != me).collect()),
        None if alive(process) => Err(unsupported()),
        None => Ok(Vec::new()),
    }
}

/// Ends every process of `job`; how many there were (as [`job_groups`]
/// without a job).
fn end_job(process: &OwnedHandle, job: Option<&OwnedHandle>) -> io::Result<usize> {
    let Some(job) = job else {
        return if alive(process) {
            Err(unsupported())
        } else {
            Ok(0)
        };
    };
    let n = members(job)?.len();
    if n == 0 {
        return Ok(0);
    }
    // SAFETY: `job` is open; every process in it ends.
    if unsafe { TerminateJobObject(job.as_raw_handle(), ENDED_AFTER_GRACE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n)
}

/// `crate::session_groups` on Windows: the ids of the processes still in
/// the job of the pane whose first program is `session`, never this
/// process. Nothing for a program this process did not start, or whose
/// job is empty. For a pane that still lives (module docs).
pub(crate) fn session_groups(session: u32) -> io::Result<Vec<u32>> {
    let jobs = lock(&JOBS);
    match jobs.iter().find(|e| e.pid == session) {
        Some(e) => job_groups(&e.process, e.job.as_ref()),
        None => Ok(Vec::new()),
    }
}

/// `crate::terminate_groups` on Windows: ends every process of the job of
/// the pane whose first program is `session`; how many there were.
pub(crate) fn terminate_groups(session: u32) -> io::Result<usize> {
    if session <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a pane's program",
        ));
    }
    let jobs = lock(&JOBS);
    match jobs.iter().find(|e| e.pid == session) {
        Some(e) => end_job(&e.process, e.job.as_ref()),
        None => Ok(0),
    }
}

/// `crate::SessionToken` on Windows: handles of a pane's first program and
/// of its job, taken from the registry while the program ran (module
/// docs).
#[derive(Debug)]
pub(crate) struct Token {
    process: OwnedHandle,
    job: Option<OwnedHandle>,
}

impl Token {
    /// As [`session_groups`], for the job held.
    pub(crate) fn groups(&self) -> io::Result<Vec<u32>> {
        job_groups(&self.process, self.job.as_ref())
    }

    /// As [`terminate_groups`], for the job held.
    pub(crate) fn terminate(&self) -> io::Result<usize> {
        end_job(&self.process, self.job.as_ref())
    }
}

/// `crate::session_token` on Windows: a [`Token`] of the pane whose first
/// program is `pid`, when this process started or claimed it and it still
/// runs.
pub(crate) fn token(pid: u32) -> io::Result<Option<Token>> {
    let jobs = lock(&JOBS);
    let Some(e) = jobs.iter().find(|e| e.pid == pid && alive(&e.process)) else {
        return Ok(None);
    };
    Ok(Some(Token {
        process: e.process.try_clone()?,
        job: e.job.as_ref().map(OwnedHandle::try_clone).transpose()?,
    }))
}

/// `crate::leads_session` on Windows: whether `pid` is a pane's first
/// program that this process started and that still runs.
pub(crate) fn leads_session(pid: u32) -> io::Result<bool> {
    let jobs = lock(&JOBS);
    Ok(jobs
        .iter()
        .find(|e| e.pid == pid)
        .is_some_and(|e| alive(&e.process)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Broken, this shows a command that stops the session daemon
    /// returning while the daemon still runs, or waiting its whole limit
    /// for a daemon that ended at once.
    #[test]
    fn a_process_end_watch_waits_for_that_process() {
        // This process runs.
        let me = ProcessEnd::watch(std::process::id()).expect("a watch on this process");
        assert!(!me.wait(Duration::from_millis(50)));
        assert!(!me.wait(Duration::ZERO));
        // A child that ends while it is watched (about a second).
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >NUL"])
            .spawn()
            .expect("cmd starts");
        let watch = ProcessEnd::watch(child.id()).expect("a watch on the child");
        let started = Instant::now();
        assert!(watch.wait(Duration::from_secs(60)), "it ended");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the wait ends with the process, not with its limit"
        );
        // Ended, its handle still held here: it has ended.
        match ProcessEnd::watch(child.id()) {
            Ok(again) => assert!(again.wait(Duration::ZERO)),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}"),
        }
        let _ = child.wait();
        // No process has the id 0.
        let none = ProcessEnd::watch(0).map(|_| ()).map_err(|e| e.kind());
        assert_eq!(none, Err(io::ErrorKind::NotFound));
    }

    #[test]
    fn a_command_line_is_taken_only_from_inside_its_buffer() {
        let header = size_of::<UNICODE_STRING>();
        let at = offset_of!(UNICODE_STRING, Buffer);
        let base = 0x10_000usize;
        let mut bytes = vec![0u8; header + 8];
        let text: Vec<u8> = "abcd".encode_utf16().flat_map(u16::to_ne_bytes).collect();
        bytes[header..].copy_from_slice(&text);
        let set = |b: &mut Vec<u8>, len: u16, ptr: usize| {
            b[0..2].copy_from_slice(&len.to_ne_bytes());
            b[at..at + size_of::<usize>()].copy_from_slice(&ptr.to_ne_bytes());
        };
        set(&mut bytes, 8, base + header);
        assert_eq!(
            text_in(&bytes, base).map(|w| String::from_utf16_lossy(&w)),
            Some("abcd".to_owned())
        );
        // Past the end, before the text, inside the header, odd: refused.
        for (len, ptr) in [
            (10, base + header),
            (8, base - 2),
            (8, base),
            (7, base + header),
            (8, base + header + 2),
        ] {
            set(&mut bytes, len, ptr);
            assert_eq!(text_in(&bytes, base), None, "{len} {ptr:#x}");
        }
    }

    /// A child that runs until it is killed, and a handle of it.
    fn child_and_handle() -> (std::process::Child, OwnedHandle) {
        use std::os::windows::io::AsHandle as _;
        let child = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let handle = child.as_handle().try_clone_to_owned().unwrap();
        (child, handle)
    }

    fn registered(pid: u32) -> bool {
        lock(&JOBS).iter().any(|e| e.pid == pid)
    }

    /// Windows (CI). Broken, this shows a hand-over forgetting the entry of
    /// a process it was not about (the entry of a program handed away
    /// dropped, its id given to a new pane's program, and the hand-over's
    /// forget then taking the new pane's entry).
    #[test]
    fn an_entry_is_forgotten_only_with_a_handle_of_its_own_process() {
        let (mut a, a_handle) = child_and_handle();
        let (mut b, b_handle) = child_and_handle();
        let a_pid = a.id();
        register_hosted(a_pid, a_handle.try_clone().unwrap(), None);
        assert!(leads_session(a_pid).unwrap());
        forget(a_pid, &b_handle);
        assert!(
            leads_session(a_pid).unwrap(),
            "a handle of another process forgot the entry"
        );
        forget(a_pid, &a_handle);
        assert!(!registered(a_pid), "its own handle did not forget it");
        for c in [&mut a, &mut b] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Windows (CI). Broken, this shows a late look at a pane that is gone
    /// going through the registry by the bare process id (the entry is
    /// dropped once its processes ended, and the id is then free for a
    /// newer process, whose job such a look would find and end), or a
    /// token that does not keep the id bound to the pane's own program
    /// until it is dropped, or an ended entry kept in the registry.
    #[test]
    fn a_token_keeps_its_pane_after_the_registry_dropped_it() {
        let (mut a, a_handle) = child_and_handle();
        let (mut b, b_handle) = child_and_handle();
        let a_pid = a.id();
        let b_pid = b.id();
        // A job of its own, as a pane's first program has (a running
        // process can be put in one on Windows 8 and later).
        register(a_pid, &a_handle);
        let t = token(a_pid).unwrap().expect("a token of a running pane");
        assert!(token(u32::MAX - 7).unwrap().is_none());
        let held = t.job.is_some();
        println!("OBSERVED: the program was put in a job of its own: {held}");
        if held {
            assert_eq!(t.groups().unwrap(), [a_pid]);
        }
        let _ = a.kill();
        let _ = a.wait();
        // Only the registry and the token hold the ended program now.
        drop(a);
        drop(a_handle);
        // The job lists a process a moment longer than the process's own
        // handle says it runs (a run showed the list not yet empty right
        // after the wait): the list is given that moment.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !t.groups().unwrap().is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(t.groups().unwrap().is_empty());
        assert!(
            token(a_pid).unwrap().is_none(),
            "a token of an ended program"
        );
        // Any registration drops the ended entry at once.
        register_hosted(b_pid, b_handle.try_clone().unwrap(), None);
        assert!(!registered(a_pid), "an ended entry was kept");
        assert!(session_groups(a_pid).unwrap().is_empty());
        // The token still holds the ended program: its id names that
        // process and no newer one, and the token ends nothing.
        let named = open(a_pid, PROCESS_QUERY_LIMITED_INFORMATION).expect("the id names a process");
        assert!(
            same_process(&named, &t.process),
            "the id was given to another process while the token lived"
        );
        assert_eq!(t.terminate().unwrap(), 0);
        assert!(alive(&b_handle), "the other pane's program was ended");
        drop(t);
        forget(b_pid, &b_handle);
        let _ = b.kill();
        let _ = b.wait();
    }

    /// What the system tells of this test process and of a child it
    /// starts (Windows CI): the foreground of `cmd /c ping` is the ping,
    /// its command line is split as written, the folder is the one the
    /// child started in.
    #[test]
    fn observation_of_the_process_facts() {
        let dir = std::env::temp_dir().join(format!("winproc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let shown = dir.display().to_string();
        let dir_plain = shown.strip_prefix(r"\\?\").unwrap_or(&shown).to_owned();
        let mut child = std::process::Command::new("cmd")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 > nul"])
            .current_dir(&dir_plain)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let cmd = child.id();
        let end = Instant::now() + Duration::from_secs(10);
        let mut fg = foreground(cmd);
        while fg.as_ref().is_none_or(|f| f.pid == cmd) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            fg = foreground(cmd);
        }
        println!("OBSERVED: foreground of cmd /c ping: {fg:?}");
        let argv = fg.as_ref().and_then(|f| command_line(f.pid));
        println!("OBSERVED: its command line: {argv:?}");
        let folder = current_folder(cmd);
        println!("OBSERVED: cmd's folder: {folder:?} (started in {dir_plain})");
        println!("OBSERVED: machine name: {:?}", machine_name());
        let _ = child.kill();
        let _ = child.wait();
        let fg = fg.expect("a foreground");
        assert!(
            fg.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("ping.exe")),
            "{fg:?}"
        );
        assert_eq!(
            argv.map(|a| a[1..].to_vec()),
            Some(vec![
                "-n".to_owned(),
                "30".to_owned(),
                "127.0.0.1".to_owned()
            ])
        );
        assert_eq!(folder, Some(PathBuf::from(&dir_plain)));
        assert!(machine_name().is_some());
        // This test process's own facts: no foreground of its own but
        // itself when it runs nothing (the snapshot may be a moment old).
        assert_eq!(foreground(u32::MAX - 7), None);
        assert_eq!(current_folder(u32::MAX - 7), None);
        assert_eq!(command_line(u32::MAX - 7), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
