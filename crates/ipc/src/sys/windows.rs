//! Windows: a local named pipe restricted to the user (spec 10.2). The
//! one module of this crate allowed `unsafe` (spec section 18); every
//! block states its safety argument.
//!
//! Sources (Microsoft Learn, read 2026-11-16): "CreateNamedPipeW"
//! (`FILE_FLAG_FIRST_PIPE_INSTANCE`: creation fails with
//! `ERROR_ACCESS_DENIED` when an instance of the pipe already exists;
//! `PIPE_REJECT_REMOTE_CLIENTS`: connections from remote clients are
//! automatically rejected), "Named Pipe Security and Access Rights",
//! "Security Descriptor String Format" (SDDL `D:P(A;;GA;;;<SID>)`: a
//! protected DACL with one allow entry, generic all, for the SID),
//! "ConnectNamedPipe" (overlapped: `ERROR_IO_PENDING`, or
//! `ERROR_PIPE_CONNECTED` when the client connected before the call),
//! "DisconnectNamedPipe" (unread data is discarded, hence the server
//! waits for the client to close first), "GetNamedPipeServerProcessId",
//! "GetNamedPipeClientProcessId", "CreateFileW" (`SECURITY_SQOS_PRESENT |
//! SECURITY_IDENTIFICATION`: the server may identify but not impersonate
//! the client), "WaitNamedPipeW", "CancelIoEx", "GetOverlappedResult",
//! "GetTokenInformation" (`TokenUser`, `TokenIntegrityLevel`),
//! "ProcessIdToSessionId", "AllowSetForegroundWindow".
//!
//! Identity: both sides compare the peer process's token user SID **and**
//! integrity level with their own. The DACL admits the user's SID, which
//! an elevated process of the same user also carries; the integrity
//! check keeps an elevated launch out of a non-elevated instance and, the
//! important direction, a non-elevated process from asking an elevated
//! instance to run a command. Unverified until Windows CI and the owner's
//! checklist (spec 22.3).
//!
//! Review against Microsoft Learn (2026-11-16, WP-X; each item names the
//! page):
//! - "CreateNamedPipeW": `FILE_FLAG_FIRST_PIPE_INSTANCE` on an existing
//!   pipe fails with `ERROR_ACCESS_DENIED` (confirmed). The same code is
//!   returned when an instance's type, access, instance count or time-out
//!   differ from the existing instances', so a pipe of our name created by
//!   another build with other parameters also reads as "instance running";
//!   the client side then finds it incompatible and starts a separate
//!   process (spec 10.4), which is the wanted outcome.
//! - "ConnectNamedPipe": overlapped pending is `ERROR_IO_PENDING`;
//!   `ERROR_PIPE_CONNECTED` is "a good connection ... even though the
//!   function returns zero" (handled as connected without waiting, so the
//!   event need not be signalled); `ERROR_NO_DATA` means the previous
//!   client closed before the server disconnected (handled: disconnect and
//!   listen again); the event "should" be manual-reset (it is).
//! - "CancelIoEx": the OVERLAPPED must not be freed or reused until the
//!   cancelled operation completed; `GetOverlappedResult(bWait = TRUE)` is
//!   the documented way to wait, and a cancelled operation reports
//!   `ERROR_OPERATION_ABORTED` (both done in `overlapped` and
//!   `wait_connect`).
//! - "DisconnectNamedPipe": unread data is discarded; the page offers
//!   `FlushFileBuffers`, which "does not return until the client process
//!   has read all the data" and so has no time limit. A request and
//!   response connection instead waits at most 200 ms for the client's
//!   end-of-file (`SysConn::drop`), which a well-behaved client sends
//!   after reading the response; a client that never reads cannot hold the
//!   connection thread. A long-lived connection's server end flushes on a
//!   thread of its own and disconnects when the flush returns or after
//!   `FLUSH_WAIT` (`disconnect_when_read`), so its last frame reaches a
//!   client that reads it, and nobody waits for one that does not.
//! - "WaitNamedPipeW": with no instance it "returns immediately, regardless
//!   of the time-out value", without a documented error code; `connect`
//!   ignores its result and retries `CreateFileW`, whose
//!   `ERROR_FILE_NOT_FOUND` is documented. A time-out of 0 would mean
//!   `NMPWAIT_USE_DEFAULT_WAIT`, so at least 1 ms is passed.
//! - "ProcessIdToSessionId" requires `PROCESS_QUERY_INFORMATION`; it is
//!   only called for this process, which has every right on itself.
//! - "OpenProcessToken": the process handle needs
//!   `PROCESS_QUERY_LIMITED_INFORMATION`. No current page states that a
//!   medium-integrity process may open an elevated process (or its token)
//!   with it, and the archived "Windows Integrity Mechanism Design" says
//!   process and token objects are labelled against lower-integrity
//!   access. Both directions fail closed here: a non-elevated client that
//!   cannot read the elevated server's identity gets `Untrusted` and
//!   starts its own process; an elevated client of a non-elevated server
//!   is identified but rejected by the integrity comparison. Unverified
//!   until the owner's checklist (spec 22.3).
//! - "Well-known SIDs": the integrity level is one of the mandatory-label
//!   RIDs (low 0x1000, medium 0x2000, medium plus 0x2100, high 0x3000,
//!   system 0x4000); the code compares the label SID's last sub-authority.
//! - "Named Pipe Security and Access Rights": a null descriptor would grant
//!   read access to Everyone; ours is a protected DACL for the user's SID.
//!   The page suggests the logon SID to keep other sessions of the same
//!   user out; the session id in the pipe name and the client's identity
//!   check cover that (a same-user process can do anything the user can).
//!
//! All pipe I/O is overlapped with a deadline: a peer that stops talking
//! costs at most the deadline, and the operation is cancelled
//! (`CancelIoEx`) and waited for before its buffer goes out of scope.

#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
    ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
    GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResetEvent, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::IpcError;

/// Pipe buffer sizes (advisory; frames are at most 256 KiB).
const PIPE_BUFFER: u32 = 64 * 1024;

pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Takes ownership of a handle returned by a Win32 call; `None` for null
/// or `INVALID_HANDLE_VALUE`.
pub(crate) fn owned(h: HANDLE) -> Option<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `h` was just returned by a successful Win32 call that
    // creates a handle the caller must close (CreateNamedPipeW,
    // CreateFileW, CreateEventW, OpenProcess, OpenProcessToken); nobody
    // else owns it, so `OwnedHandle` may close it exactly once.
    Some(unsafe { OwnedHandle::from_raw_handle(h as RawHandle) })
}

pub(crate) fn raw(h: &OwnedHandle) -> HANDLE {
    h.as_raw_handle() as HANDLE
}

/// A manual-reset event, initially not signalled.
pub(crate) fn event() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name are allowed ("CreateEventW");
    // the returned handle is checked by `owned`.
    let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    owned(h).ok_or_else(io::Error::last_os_error)
}

/// A token's user SID (string form, canonical) and integrity RID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) sid: String,
    pub(crate) integrity: u32,
}

/// `GetTokenInformation` into an 8-byte aligned buffer.
pub(crate) fn token_info(token: HANDLE, class: i32) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: a size query: null buffer with length 0 is documented to
    // fail with ERROR_INSUFFICIENT_BUFFER and set `len`.
    let ok = unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(e);
        }
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let cap = u32::try_from(buf.len() * 8).map_err(|_| io::Error::other("token info size"))?;
    // SAFETY: `buf` is writable for `cap` bytes, aligned for the token
    // structures (all pointer-aligned), and outlives the call.
    let ok = unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), cap, &mut len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

pub(crate) fn sid_string(sid: *mut core::ffi::c_void) -> io::Result<String> {
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` points into a live TOKEN_USER buffer; on success the
    // system allocates `out` with LocalAlloc and we free it below.
    if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut n = 0usize;
    // SAFETY: `out` is a NUL-terminated UTF-16 string from the call
    // above; we read up to (not past) its terminator.
    while unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` code units starting at `out` are initialised (above).
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
    // SAFETY: `out` came from LocalAlloc inside ConvertSidToStringSidW and
    // is freed once.
    unsafe { LocalFree(out as HLOCAL) };
    Ok(s)
}

pub(crate) fn token_identity(token: HANDLE) -> io::Result<Identity> {
    let user = token_info(token, TokenUser)?;
    // SAFETY: `user` holds a TOKEN_USER written by GetTokenInformation;
    // its `Sid` points inside the same buffer, alive for this scope.
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let sid = sid_string(sid)?;
    let label = token_info(token, TokenIntegrityLevel)?;
    // SAFETY: as above for TOKEN_MANDATORY_LABEL; the integrity SID's
    // last sub-authority is its RID ("GetSidSubAuthority",
    // "GetSidSubAuthorityCount"); the count is read before indexing.
    let integrity = unsafe {
        let l = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(l);
        if count == 0 {
            return Err(io::Error::other("integrity SID without sub-authority"));
        }
        *GetSidSubAuthority(l, u32::from(count) - 1)
    };
    Ok(Identity { sid, integrity })
}

fn process_identity(process: HANDLE) -> io::Result<Identity> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle with query access (the
    // current-process pseudo handle or one from OpenProcess); `token`
    // receives a new handle on success.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token).ok_or_else(io::Error::last_os_error)?;
    token_identity(raw(&token))
}

pub(crate) fn our_identity() -> io::Result<Identity> {
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no
    // closing and is always valid in this process.
    process_identity(unsafe { GetCurrentProcess() })
}

fn pid_identity(pid: u32) -> io::Result<Identity> {
    // SAFETY: OpenProcess with a plain pid; the result is checked.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let h = owned(h).ok_or_else(io::Error::last_os_error)?;
    process_identity(raw(&h))
}

/// A handle of process `pid` with the right to wait on it and no other
/// ("Process Security and Access Rights": `SYNCHRONIZE`, "required to
/// wait for the process to terminate using the wait functions").
pub(crate) fn open_exit_watch(pid: u32) -> io::Result<OwnedHandle> {
    if pid == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: OpenProcess with plain values; the result is checked and
    // owned by `owned`.
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    owned(h).ok_or_else(io::Error::last_os_error)
}

/// Waits at most `wait` for the process of `h` to end ("WaitForSingleObject":
/// a process object is signalled when the process terminates): `Ok(true)`
/// when it has, `Ok(false)` when the wait ran out.
pub(crate) fn wait_exit(h: &OwnedHandle, wait: Duration) -> io::Result<bool> {
    // SAFETY: `h` is an open process handle with SYNCHRONIZE access that
    // stays open for the call (borrowed); the wait is bounded by `millis`,
    // which never passes INFINITE.
    match unsafe { WaitForSingleObject(raw(h), millis(wait)) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn session_id() -> io::Result<u32> {
    let mut session = 0u32;
    // SAFETY: plain out-parameter.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(session)
}

pub(crate) fn endpoint_from(_env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, IpcError> {
    let me = our_identity()?;
    Ok(PathBuf::from(format!(
        r"\\.\pipe\{}-instance-{}-{}",
        crabitty_brand::DIR_NAME,
        me.sid,
        session_id()?
    )))
}

/// The SDDL string of the pipe's security descriptor: a protected DACL
/// with one entry, generic all for the user's SID.
pub(crate) fn pipe_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})")
}

/// A security descriptor from `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
/// freed with `LocalFree`.
#[derive(Debug)]
pub(crate) struct Descriptor(pub(crate) PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is a self-contained LocalAlloc block, not tied to
// the thread that allocated it; it is only read (by CreateNamedPipeW) and
// freed once, by its single owner.
unsafe impl Send for Descriptor {}

impl Descriptor {
    pub(crate) fn new(sddl: &str) -> io::Result<Self> {
        let s = wide(OsStr::new(sddl));
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `s` is NUL-terminated and alive for the call; `sd`
        // receives a LocalAlloc'd descriptor on success.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                s.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion above, freed once.
        unsafe { LocalFree(self.0 as HLOCAL) };
    }
}

/// Runs one overlapped operation on `handle` and waits for it until
/// `deadline`; on timeout cancels it and waits for the cancellation, so
/// the OVERLAPPED and buffer passed to `start` are never used after this
/// returns. `start` issues the call and returns its BOOL.
fn overlapped(
    handle: HANDLE,
    event: &OwnedHandle,
    deadline: Option<Instant>,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<u32> {
    let mut ov = OVERLAPPED {
        hEvent: raw(event),
        ..OVERLAPPED::default()
    };
    // SAFETY: our own event handle.
    unsafe { ResetEvent(raw(event)) };
    let ok = start(&mut ov);
    if ok == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(e);
        }
        let ms = match deadline {
            None => u32::MAX, // INFINITE
            Some(d) => millis(d.saturating_duration_since(Instant::now())),
        };
        // SAFETY: waits on our own event.
        if unsafe { WaitForSingleObject(raw(event), ms) } != WAIT_OBJECT_0 {
            // SAFETY: cancels exactly this operation (same handle and
            // OVERLAPPED), which may already have completed.
            unsafe { CancelIoEx(handle, &ov) };
        }
    }
    let mut n = 0u32;
    // SAFETY: `ov` is the OVERLAPPED of the operation started above;
    // bWait = TRUE blocks until it completed or its cancellation took
    // effect, after which the system no longer touches `ov` or the buffer.
    if unsafe { GetOverlappedResult(handle, &ov, &mut n, 1) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED as i32)
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        return Err(e);
    }
    Ok(n)
}

pub(crate) fn millis(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX - 1)
}

/// The bound server pipe. One instance listens; when a client connects,
/// that instance goes to the connection and a new one listens.
#[derive(Debug)]
pub(crate) struct SysListener {
    /// The instance waiting for the next client (`None` after a failed
    /// re-creation; retried on the next accept).
    listening: Option<OwnedHandle>,
    name: Vec<u16>,
    sd: Descriptor,
    me: Identity,
    connect_event: OwnedHandle,
    stop_event: Arc<OwnedHandle>,
    stop: Arc<AtomicBool>,
}

/// Stops a [`SysListener`]'s accept loop from another thread.
#[derive(Debug)]
pub(crate) struct SysStopper {
    pub(crate) stop_event: Arc<OwnedHandle>,
    pub(crate) stop: Arc<AtomicBool>,
}

impl SysStopper {
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // SAFETY: our own event handle, alive through the Arc.
        unsafe { SetEvent(raw(&self.stop_event)) };
    }
}

/// One instance of the pipe. `first`: `FILE_FLAG_FIRST_PIPE_INSTANCE`.
fn create_instance(name: &[u16], sd: &Descriptor, first: bool) -> io::Result<OwnedHandle> {
    create_instance_with(name, sd, first, 0)
}

/// [`create_instance`] with `extra` access bits in the open mode
/// ("CreateNamedPipeW": `WRITE_DAC` lets the server change the pipe's
/// access list later).
pub(crate) fn create_instance_with(
    name: &[u16],
    sd: &Descriptor,
    first: bool,
    extra: u32,
) -> io::Result<OwnedHandle> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | extra;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` is NUL-terminated, `sa` and the descriptor it points
    // to are alive for the call; the handle is checked by `owned`.
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &sa,
        )
    };
    owned(h).ok_or_else(io::Error::last_os_error)
}

/// Cancels every operation pending on the pipe `pipe` names, issued
/// through any of its handles by any thread ("CancelIoEx" with no
/// OVERLAPPED). Each cancelled operation completes with
/// `ERROR_OPERATION_ABORTED`, which its own waiter handles.
pub(crate) fn cancel_all(pipe: &OwnedHandle) {
    // SAFETY: our pipe handle; a null OVERLAPPED asks for every operation
    // on it, and no OVERLAPPED of ours is touched or freed here.
    unsafe { CancelIoEx(raw(pipe), std::ptr::null()) };
}

/// Clears the inherit flag of `h` (a handle of this process, or null),
/// so that no process started later with handle inheritance gets it
/// ("SetHandleInformation", `HANDLE_FLAG_INHERIT`). A failure leaves the
/// handle as it was.
pub(crate) fn not_inherited(h: RawHandle) {
    if h.is_null() {
        return;
    }
    // SAFETY: plain call on a handle this process holds; only its
    // inherit flag changes, and an invalid handle makes the call fail.
    unsafe { SetHandleInformation(h as HANDLE, HANDLE_FLAG_INHERIT, 0) };
}

pub(crate) fn disconnect(pipe: &OwnedHandle) {
    // SAFETY: our pipe handle; disconnecting an unconnected instance is
    // harmless.
    unsafe { DisconnectNamedPipe(raw(pipe)) };
}

/// How long the server end of a long-lived connection, when it ends,
/// waits for its client to read what was written to it before it
/// disconnects ("DisconnectNamedPipe": unread data is discarded).
pub(crate) const FLUSH_WAIT: Duration = Duration::from_secs(2);

/// Disconnects the server end `pipe` once its client has read everything
/// written to it, or once `wait` has passed, whichever comes first
/// ("FlushFileBuffers" on a pipe "does not return until the client process
/// has read all the data"; it also returns when the client's end is
/// closed). On threads of its own: the caller never waits and holds no
/// lock of a reader or writer meanwhile; reads and writes of this end have
/// already been told that it ends. When no thread can be started, it
/// disconnects at once.
pub(crate) fn disconnect_when_read(pipe: Arc<OwnedHandle>, wait: Duration) {
    let waiting = Arc::clone(&pipe);
    let started = std::thread::Builder::new()
        .name("pipe-end".into())
        .spawn(move || {
            let flushing = Arc::clone(&waiting);
            let read = finished_within(
                move || {
                    // SAFETY: our pipe handle, kept open by the Arc for
                    // the call; no memory of ours is passed. The call
                    // returns when the client has read everything, when
                    // its end closes, or when the instance is
                    // disconnected (below).
                    unsafe { FlushFileBuffers(raw(&flushing)) };
                },
                wait,
            );
            if !read {
                // The client did not read in time: the flush still waiting
                // is cancelled, and the disconnect ends it in any case.
                cancel_all(&waiting);
            }
            disconnect(&waiting);
        });
    if started.is_err() {
        disconnect(&pipe);
    }
}

/// Runs `work` on a thread of its own and waits at most `wait` for it to
/// finish; whether it did. A `work` still running afterwards goes on
/// alone. When no thread can be started, `false` at once.
pub(crate) fn finished_within(work: impl FnOnce() + Send + 'static, wait: Duration) -> bool {
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let started = std::thread::Builder::new()
        .name("pipe-flush".into())
        .spawn(move || {
            work();
            let _ = done.send(());
        });
    started.is_ok() && finished.recv_timeout(wait).is_ok()
}

impl SysListener {
    pub(crate) fn bind(path: &Path) -> Result<Self, IpcError> {
        let me = our_identity()?;
        let sd = Descriptor::new(&pipe_sddl(&me.sid))?;
        let name = wide(path.as_os_str());
        let first = create_instance(&name, &sd, true).map_err(|e| match e.raw_os_error() {
            // An instance of that name exists (ours running, or a
            // squatter; the client side tells them apart).
            Some(c) if c == ERROR_ACCESS_DENIED as i32 || c == ERROR_PIPE_BUSY as i32 => {
                IpcError::InstanceRunning
            }
            _ => IpcError::Io(e),
        })?;
        Ok(Self {
            listening: Some(first),
            name,
            sd,
            me,
            connect_event: event()?,
            stop_event: Arc::new(event()?),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// [`SysListener::bind`] without `FILE_FLAG_FIRST_PIPE_INSTANCE`: a
    /// further instance of a pipe of this name, which may exist already.
    pub(crate) fn bind_next(path: &Path) -> Result<Self, IpcError> {
        let me = our_identity()?;
        let sd = Descriptor::new(&pipe_sddl(&me.sid))?;
        let name = wide(path.as_os_str());
        let next = create_instance(&name, &sd, false)?;
        Ok(Self {
            listening: Some(next),
            name,
            sd,
            me,
            connect_event: event()?,
            stop_event: Arc::new(event()?),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper {
            stop_event: Arc::clone(&self.stop_event),
            stop: Arc::clone(&self.stop),
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Waits for a client on the listening instance (or the stop event).
    /// `Ok(true)`: connected; `Ok(false)`: the client went away or the
    /// instance needs a reset.
    fn wait_connect(&self, pipe: &OwnedHandle) -> io::Result<Option<bool>> {
        let h = raw(pipe);
        let mut ov = OVERLAPPED {
            hEvent: raw(&self.connect_event),
            ..OVERLAPPED::default()
        };
        // SAFETY: our own event.
        unsafe { ResetEvent(raw(&self.connect_event)) };
        // SAFETY: overlapped connect on our pipe; `ov` stays alive and in
        // place until the operation completes or is cancelled and waited
        // for below.
        if unsafe { ConnectNamedPipe(h, &mut ov) } != 0 {
            return Ok(Some(true));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|c| c as u32) {
            Some(ERROR_PIPE_CONNECTED) => Ok(Some(true)),
            Some(ERROR_NO_DATA) => Ok(Some(false)),
            Some(ERROR_IO_PENDING) => {
                let handles = [raw(&self.connect_event), raw(&self.stop_event)];
                // SAFETY: two valid event handles, wait for any.
                let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::MAX) };
                if w != WAIT_OBJECT_0 {
                    // SAFETY: cancel this connect (same handle and
                    // OVERLAPPED); it may already have completed.
                    unsafe { CancelIoEx(h, &ov) };
                }
                let mut n = 0u32;
                // SAFETY: wait for completion or cancellation of the
                // connect started above before `ov` goes out of scope.
                let done = unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } != 0;
                if self.stopped() {
                    return Ok(None);
                }
                Ok(Some(done))
            }
            _ => Err(e),
        }
    }

    /// The next client running as this user at this integrity level.
    /// `Ok(None)` once stopped.
    pub(crate) fn accept(&mut self) -> io::Result<Option<(SysConn, Option<u32>)>> {
        loop {
            if self.stopped() {
                return Ok(None);
            }
            let pipe = match self.listening.take() {
                Some(p) => p,
                None => create_instance(&self.name, &self.sd, false)?,
            };
            match self.wait_connect(&pipe)? {
                None => {
                    disconnect(&pipe);
                    return Ok(None);
                }
                Some(false) => {
                    disconnect(&pipe);
                    self.listening = Some(pipe);
                    continue;
                }
                Some(true) => {}
            }
            // A new instance listens while this one is served (on failure,
            // the next accept retries).
            self.listening = create_instance(&self.name, &self.sd, false).ok();
            let mut pid = 0u32;
            // SAFETY: plain out-parameter on our connected pipe.
            let have_pid = unsafe { GetNamedPipeClientProcessId(raw(&pipe), &mut pid) } != 0;
            if !have_pid || pid_identity(pid).ok().as_ref() != Some(&self.me) {
                // Another user, or another integrity level: close without
                // reading a byte.
                disconnect(&pipe);
                continue;
            }
            return Ok(Some((
                SysConn {
                    pipe,
                    event: event()?,
                    deadline: None,
                    server_pid: None,
                    server_side: true,
                },
                Some(pid),
            )));
        }
    }
}

/// One side of a connected pipe.
#[derive(Debug)]
pub(crate) struct SysConn {
    pub(crate) pipe: OwnedHandle,
    pub(crate) event: OwnedHandle,
    pub(crate) deadline: Option<Instant>,
    /// Client side: the verified server process id.
    pub(crate) server_pid: Option<u32>,
    /// Server side: disconnect the instance before it closes.
    pub(crate) server_side: bool,
}

impl SysConn {
    pub(crate) fn set_deadline(&mut self, at: Instant) {
        self.deadline = Some(at);
    }

    /// The server's hello named `pid`: it must be the process the pipe
    /// reports (verified at connect); then let it take the foreground.
    pub(crate) fn server_accepted(&mut self, pid: u32) -> Result<(), IpcError> {
        if self.server_pid != Some(pid) {
            return Err(IpcError::Protocol(
                "the hello names another process than the pipe's server".into(),
            ));
        }
        // SAFETY: plain call; failure (we are not allowed to grant
        // foreground rights) only means the window may not come to front.
        unsafe { AllowSetForegroundWindow(pid) };
        Ok(())
    }

    fn timed_out(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

impl Read for SysConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.timed_out() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let pipe = raw(&self.pipe);
        let ptr = buf.as_mut_ptr();
        // SAFETY (closure): `buf` is valid for `len` bytes and outlives
        // the operation, which `overlapped` waits for before returning.
        match overlapped(pipe, &self.event, self.deadline, |ov| unsafe {
            ReadFile(pipe, ptr, len, std::ptr::null_mut(), ov)
        }) {
            Ok(n) => Ok(n as usize),
            Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl Write for SysConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.timed_out() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let pipe = raw(&self.pipe);
        let ptr = buf.as_ptr();
        // SAFETY (closure): as in `read`, for a read-only buffer.
        overlapped(pipe, &self.event, self.deadline, |ov| unsafe {
            WriteFile(pipe, ptr, len, std::ptr::null_mut(), ov)
        })
        .map(|n| n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SysConn {
    fn drop(&mut self) {
        if !self.server_side {
            return;
        }
        // DisconnectNamedPipe discards unread data: wait (bounded) for the
        // client to read the response and close its end first.
        self.deadline = Some(Instant::now() + Duration::from_millis(200));
        let mut byte = [0u8; 1];
        let _ = self.read(&mut byte);
        disconnect(&self.pipe);
    }
}

pub(crate) fn connect(path: &Path, deadline: Instant) -> Result<SysConn, IpcError> {
    let me = our_identity()?;
    let name = wide(path.as_os_str());
    let pipe = loop {
        // SAFETY: `name` is NUL-terminated; the result is checked.
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if let Some(h) = owned(h) {
            break h;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|c| c as u32) {
            Some(ERROR_FILE_NOT_FOUND) => return Err(IpcError::NoInstance),
            Some(ERROR_ACCESS_DENIED) => {
                return Err(IpcError::Untrusted(
                    "access to the instance pipe was denied".into(),
                ));
            }
            Some(ERROR_PIPE_BUSY) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(IpcError::Unresponsive);
                }
                // SAFETY: NUL-terminated name; waits at most `left`.
                unsafe { WaitNamedPipeW(name.as_ptr(), millis(left).max(1)) };
            }
            _ => return Err(IpcError::Io(e)),
        }
    };
    let mut pid = 0u32;
    // SAFETY: plain out-parameter on our connected pipe handle.
    if unsafe { GetNamedPipeServerProcessId(raw(&pipe), &mut pid) } == 0 {
        return Err(IpcError::Io(io::Error::last_os_error()));
    }
    match pid_identity(pid) {
        Ok(id) if id == me => {}
        Ok(id) if id.sid == me.sid => {
            return Err(IpcError::Untrusted(format!(
                "the instance runs at another integrity level ({:#x}, ours {:#x})",
                id.integrity, me.integrity
            )));
        }
        Ok(_) => {
            return Err(IpcError::Untrusted(
                "the instance pipe belongs to another user".into(),
            ));
        }
        Err(e) => {
            return Err(IpcError::Untrusted(format!(
                "cannot verify the instance's owner: {e}"
            )));
        }
    }
    Ok(SysConn {
        pipe,
        event: event()?,
        deadline: None,
        server_pid: Some(pid),
        server_side: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_grants_only_the_user() {
        assert_eq!(
            pipe_sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
    }

    /// Broken, a window that handed its panes to the daemon would never
    /// learn that the daemon died (an ended process read as running) and
    /// its panes would stay paused, or it would take a running daemon as
    /// gone and read its panes beside it.
    #[test]
    fn the_exit_watch_tells_a_running_process_from_an_ended_one() {
        assert!(open_exit_watch(0).is_err());
        let me = open_exit_watch(std::process::id()).unwrap();
        assert!(!wait_exit(&me, Duration::from_millis(10)).unwrap());
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        // The child's handle in `child` keeps its id from being reused.
        let watch = open_exit_watch(child.id()).unwrap();
        assert!(wait_exit(&watch, Duration::from_secs(30)).unwrap());
        let _ = child.wait();
    }

    #[test]
    fn endpoint_names_user_and_session() {
        let p = endpoint_from(&|_| None).unwrap();
        let s = p.to_string_lossy();
        assert!(s.starts_with(r"\\.\pipe\"), "{s}");
        assert!(s.contains("-instance-S-1-"), "{s}");
    }
}
