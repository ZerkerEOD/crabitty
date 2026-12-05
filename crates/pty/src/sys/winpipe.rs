//! Windows: the named pipes of a pane host, and moving a pane's handles
//! into another process. Allowed to use `unsafe`; every block carries its
//! argument.
//!
//! - Data pipes ([`pipe_pair`]): each is created by the process that starts
//!   the program (a pane host, or this process when there is none), with a
//!   random 128-bit name, as the first and only instance
//!   (`FILE_FLAG_FIRST_PIPE_INSTANCE`, one instance: a pipe of that name
//!   made by anyone else first makes the creation fail rather than be
//!   shared), with a protected DACL that admits the account alone and
//!   names it as owner, and with remote clients refused
//!   (`PIPE_REJECT_REMOTE_CLIENTS`). Our ends are overlapped server ends;
//!   the pseudoconsole gets synchronous client ends (Microsoft Learn,
//!   "CreatePseudoConsole": the channels are synchronous handles). A run
//!   on a Windows runner showed `CreatePseudoConsole` accepting such
//!   client ends and echo working through them.
//! - The control pipe of a host ([`ControlListener`], [`connect`]): the
//!   same DACL and refusal of remote clients, several instances (the
//!   holder's and a claimant's), byte mode, the frames of
//!   `crate::hostwire`. A client checks that the pipe's server is the
//!   process it expects (`GetNamedPipeServerProcessId`) and connects at
//!   the identification level only, so the host can never act as it.
//! - Handles move by being pushed: the process that has them opens the
//!   receiver with `PROCESS_DUP_HANDLE` and duplicates each one into it
//!   with the least rights the receiver needs ([`duplicate_into`]). A run
//!   on a Windows runner showed a process of the same account and
//!   integrity level able to do so, and showed that a lower-integrity
//!   process cannot open a higher one: the side that has the handles
//!   pushes.
//!
//! Sources (Microsoft Learn): "CreateNamedPipeW", "Named Pipe Security and
//! Access Rights", "Security Descriptor String Format", "ConnectNamedPipe",
//! "CreateFileW", "GetNamedPipeServerProcessId",
//! "GetNamedPipeClientProcessId", "WaitNamedPipeW", "DuplicateHandle",
//! "Process Security and Access Rights", "Job Object Security and Access
//! Rights", "File Access Rights Constants", "BCryptGenRandom",
//! "GetFileType", "GetProcessId".

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    DUPLICATE_CLOSE_SOURCE, DuplicateHandle, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
    ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_TYPE_PIPE, FILE_WRITE_DATA, GetFileType, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE, WriteFile,
};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::JobObjects::{
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
    QueryInformationJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessId, INFINITE, OpenProcess, OpenProcessToken, PROCESS_DUP_HANDLE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use zeroize::Zeroizing;

use super::wingate::{Ov, event, overlapped};
use crate::hostwire::{self, Handles, HostMsg, MAX_FRAME};

/// The rights of a duplicated read end of a pane's output: read, and
/// what waiting needs.
pub const OUTPUT_RIGHTS: u32 = FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
/// The rights of a duplicated write end of a pane's input: write, and what
/// waiting needs. Never `FILE_APPEND_DATA`, which on a pipe is the right
/// to create another instance of it. Not `FILE_READ_ATTRIBUTES` either:
/// the end we hold was made outbound, which gives it the rights of
/// `GENERIC_WRITE` and so not that one, and a duplicate cannot have a
/// right its source lacks (a run showed "Access is denied" here).
pub const INPUT_RIGHTS: u32 = FILE_WRITE_DATA | SYNCHRONIZE;
/// The rights of a duplicated handle of a pane's program: wait for it,
/// read its exit code and process facts, end it.
pub const PROCESS_RIGHTS: u32 =
    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
/// The rights of a duplicated handle of a pane's job: list its processes,
/// end them.
pub const JOB_RIGHTS: u32 = JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE;

/// Advisory buffer sizes of every pipe.
const PIPE_BUFFER: u32 = 64 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes ownership of a handle a Win32 call just created; `None` for null
/// or `INVALID_HANDLE_VALUE`.
fn owned(h: HANDLE) -> Option<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `h` was just returned by a successful call that creates a
    // handle the caller must close (CreateNamedPipeW, CreateFileW,
    // OpenProcess, OpenProcessToken); nobody else owns it.
    Some(unsafe { OwnedHandle::from_raw_handle(h) })
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn os_error(code: u32) -> Option<i32> {
    Some(code.cast_signed())
}

fn millis_until(deadline: Option<Instant>) -> u32 {
    match deadline {
        None => INFINITE,
        Some(d) => u32::try_from(d.saturating_duration_since(Instant::now()).as_millis())
            .unwrap_or(INFINITE - 1)
            .min(INFINITE - 1),
    }
}

// ------------------------------------------------------- secrets and names

/// Fills `buf` from the system's preferred random number generator.
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    let len = u32::try_from(buf.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many random bytes"))?;
    // SAFETY: no algorithm handle is passed, which the flag
    // `BCRYPT_USE_SYSTEM_PREFERRED_RNG` requires; `buf` is writable for
    // `len` bytes.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "the system's random number generator failed (status 0x{:08x})",
            status.cast_unsigned()
        )));
    }
    Ok(())
}

/// `n` random bytes as lowercase hexadecimal.
pub fn random_hex(n: usize) -> io::Result<String> {
    let mut b = Zeroizing::new(vec![0u8; n]);
    random_bytes(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// `GetTokenInformation` into an 8-byte aligned buffer.
fn token_info(token: HANDLE, class: i32) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: a size query: a null buffer of length 0 fails with
    // ERROR_INSUFFICIENT_BUFFER and sets `len`.
    let ok = unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &raw mut len) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != os_error(ERROR_INSUFFICIENT_BUFFER) {
            return Err(e);
        }
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let cap = u32::try_from(buf.len() * 8).map_err(|_| io::Error::other("token too large"))?;
    // SAFETY: `buf` is writable for `cap` bytes, aligned for the token
    // structures, and outlives the call.
    let ok =
        unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), cap, &raw mut len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn own_sid() -> io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the current-process pseudo handle is always valid and has
    // every right on itself; `token` receives a new handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token).ok_or_else(io::Error::last_os_error)?;
    let user = token_info(token.as_raw_handle(), TokenUser)?;
    // SAFETY: `user` holds a TOKEN_USER written by GetTokenInformation;
    // its `Sid` points inside the same buffer, alive for this scope.
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID (above); on success `out` is a string
    // the system allocated with LocalAlloc, freed below.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut out) } == 0 || out.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut n = 0usize;
    // SAFETY: `out` is NUL-terminated (above); reading stops at the NUL.
    while unsafe { *out.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` code units from `out` were just read one by one.
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, n) });
    // SAFETY: allocated by ConvertSidToStringSidW with LocalAlloc, freed
    // once.
    unsafe { LocalFree(out.cast::<core::ffi::c_void>()) };
    Ok(s)
}

/// This account's security identifier, in its string form (`S-1-5-…`).
pub fn account_sid() -> io::Result<String> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(s) = SID.get() {
        return Ok(s.clone());
    }
    let s = own_sid()?;
    Ok(SID.get_or_init(|| s).clone())
}

/// The SDDL of every pipe of a pane: owned by the account, a protected
/// DACL with one entry, everything for the account.
#[must_use]
pub fn owner_only_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

/// A security descriptor from SDDL, freed with `LocalFree`.
#[derive(Debug)]
struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is a self-contained LocalAlloc block, not tied to
// the thread that made it; it is only read (by CreateNamedPipeW) and freed
// once, by its one owner.
unsafe impl Send for Descriptor {}
// SAFETY: as above; nothing writes it after creation.
unsafe impl Sync for Descriptor {}

impl Descriptor {
    fn owner_only() -> io::Result<Self> {
        let s = wide(&owner_only_sddl(&account_sid()?));
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `s` is NUL-terminated and alive for the call; `sd`
        // receives a LocalAlloc'd descriptor on success.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                s.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(sd))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion above, freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// One instance of a named pipe with the owner-only DACL, byte mode,
/// remote clients refused.
fn create_instance(
    name: &[u16],
    sd: &Descriptor,
    open_mode: u32,
    instances: u32,
) -> io::Result<OwnedHandle> {
    let sa = sd.attributes();
    // SAFETY: `name` is NUL-terminated; `sa` and the descriptor it points
    // to are alive for the call; the handle is checked by `owned`.
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            instances,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &raw const sa,
        )
    };
    owned(h).ok_or_else(io::Error::last_os_error)
}

/// Waits until a client connects to `server` (overlapped). `Ok(false)`: a
/// client came and went before the server saw it.
fn connect_server(server: &OwnedHandle, ev: &OwnedHandle) -> io::Result<bool> {
    let h = server.as_raw_handle();
    // SAFETY (closure): overlapped connect on our pipe; the OVERLAPPED is
    // kept in place until the connect completed (`overlapped` waits).
    match overlapped(h, ev, None, INFINITE, |ov| unsafe {
        ConnectNamedPipe(h, ov)
    }) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == os_error(ERROR_PIPE_CONNECTED) => Ok(true),
        Err(e) if e.raw_os_error() == os_error(ERROR_NO_DATA) => Ok(false),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------- data pipes

/// One data pipe of a pane: the server end (overlapped, for the process
/// that shows the pane) and the client end (synchronous, for the
/// pseudoconsole), and the pipe's name.
#[derive(Debug)]
pub struct PipePair {
    /// The server end.
    pub server: OwnedHandle,
    /// The client end.
    pub client: OwnedHandle,
    /// The pipe's name (`\\.\pipe\…`).
    pub name: String,
}

/// Which way a data pipe carries bytes, seen from the pseudoconsole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The program's input: the pseudoconsole reads the client end.
    Input,
    /// The program's output: the pseudoconsole writes the client end.
    Output,
}

/// Creates one data pipe of a pane (module docs): a random name, the first
/// and only instance, the owner-only DACL, remote clients refused; the
/// client end is opened and connected before this returns.
pub fn pipe_pair(direction: Direction) -> io::Result<PipePair> {
    let sd = Descriptor::owner_only()?;
    let name = format!(
        "{}{}-pane-io-{}",
        hostwire::PIPE_PREFIX,
        crabitty_brand::DIR_NAME,
        random_hex(16)?
    );
    let wname = wide(&name);
    // Input: we write (outbound from the server), the pseudoconsole
    // reads. Output: the pseudoconsole writes, we read (inbound).
    let (open_mode, client_access) = match direction {
        Direction::Input => (PIPE_ACCESS_OUTBOUND, GENERIC_READ),
        Direction::Output => (PIPE_ACCESS_INBOUND, GENERIC_WRITE),
    };
    let server = create_instance(&wname, &sd, open_mode | FILE_FLAG_FIRST_PIPE_INSTANCE, 1)?;
    // SAFETY: `wname` is NUL-terminated; a synchronous client end (no
    // FILE_FLAG_OVERLAPPED), not shared, not inheritable; the handle is
    // checked by `owned`.
    let client = unsafe {
        CreateFileW(
            wname.as_ptr(),
            client_access,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    let client = owned(client).ok_or_else(io::Error::last_os_error)?;
    let ev = event()?;
    if !connect_server(&server, &ev)? {
        return Err(io::Error::other("the pane's pipe lost its client end"));
    }
    Ok(PipePair {
        server,
        client,
        name,
    })
}

// ------------------------------------------------------------ control pipe

/// One connection of a pane host's control pipe, from either side. One
/// thread may read frames while another writes them; two readers (or two
/// writers) at once wait for each other.
#[derive(Debug)]
pub struct PipeConn {
    pipe: OwnedHandle,
    read: Mutex<OwnedHandle>,
    write: Mutex<OwnedHandle>,
    peer_pid: u32,
    closed: AtomicBool,
}

impl PipeConn {
    fn new(pipe: OwnedHandle, peer_pid: u32) -> io::Result<Self> {
        Ok(Self {
            pipe,
            read: Mutex::new(event()?),
            write: Mutex::new(event()?),
            peer_pid,
            closed: AtomicBool::new(false),
        })
    }

    /// The process at the other end: the client's for a host, the
    /// server's (checked when connecting) for a client.
    #[must_use]
    pub fn peer_pid(&self) -> u32 {
        self.peer_pid
    }

    fn not_connected() -> io::Error {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "the pane host connection is closed",
        )
    }

    /// Reads until `buf` is full or the other end closes; how many bytes
    /// came. Past `deadline`: `TimedOut`.
    fn read_full(&self, buf: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
        let ev = lock(&self.read);
        let h = self.pipe.as_raw_handle();
        let mut at = 0;
        while at < buf.len() {
            if self.closed.load(Ordering::Acquire) {
                return Err(Self::not_connected());
            }
            let rest = &mut buf[at..];
            let len = u32::try_from(rest.len()).unwrap_or(u32::MAX);
            let ptr = rest.as_mut_ptr();
            // SAFETY (closure): `rest` is writable for `len` bytes and
            // outlives the operation, which `overlapped` waits for.
            let r = overlapped(h, &ev, None, millis_until(deadline), |ov| unsafe {
                ReadFile(h, ptr, len, std::ptr::null_mut(), ov)
            });
            match r {
                Ok(Ov::Done(0)) => return Ok(at),
                Ok(Ov::Done(n)) => at += n as usize,
                Ok(Ov::Stopped) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the pane host did not answer in time",
                    ));
                }
                Err(e) if closed_error(&e) => return Ok(at),
                Err(e) => return Err(e),
            }
        }
        Ok(at)
    }

    /// Writes all of `buf`. Past `deadline`: `TimedOut`.
    fn write_all(&self, buf: &[u8], deadline: Option<Instant>) -> io::Result<()> {
        let ev = lock(&self.write);
        let h = self.pipe.as_raw_handle();
        let mut at = 0;
        while at < buf.len() {
            if self.closed.load(Ordering::Acquire) {
                return Err(Self::not_connected());
            }
            let rest = &buf[at..];
            let len = u32::try_from(rest.len()).unwrap_or(u32::MAX);
            let ptr = rest.as_ptr();
            // SAFETY (closure): `rest` is readable for `len` bytes and
            // outlives the operation, which `overlapped` waits for.
            let r = overlapped(h, &ev, None, millis_until(deadline), |ov| unsafe {
                WriteFile(h, ptr, len, std::ptr::null_mut(), ov)
            });
            match r {
                Ok(Ov::Done(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ov::Done(n)) => at += n as usize,
                Ok(Ov::Stopped) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the pane host did not take a frame in time",
                    ));
                }
                Err(e) if closed_error(&e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the other end of the pane host connection closed",
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The next frame; `Ok(None)` when the other end closed between
    /// frames. A frame that is too large, cut short or invalid is an
    /// error (`InvalidData`); `timeout` bounds the whole frame.
    pub fn read_frame(&self, timeout: Option<Duration>) -> io::Result<Option<HostMsg>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut len = [0u8; 4];
        match self.read_full(&mut len, deadline)? {
            0 => return Ok(None),
            4 => {}
            _ => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
        let n = u32::from_le_bytes(len) as usize;
        if n == 0 || n > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a pane host frame of an impossible length",
            ));
        }
        let mut body = Zeroizing::new(vec![0u8; n]);
        if self.read_full(&mut body, deadline)? != n {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        hostwire::decode(&body)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Writes one frame; `timeout` bounds the whole frame.
    pub fn write_frame(&self, m: &HostMsg, timeout: Option<Duration>) -> io::Result<()> {
        let f = hostwire::encode(m).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.write_all(&f, timeout.map(|t| Instant::now() + t))
    }

    /// Ends the connection from this side: every transfer in progress on
    /// it (in any thread) is cancelled and later ones fail. Bytes already
    /// written stay readable by the other end: a connection is closed,
    /// never disconnected (`DisconnectNamedPipe` would throw away a last
    /// answer the other end has not read yet), and every instance is used
    /// for one connection only.
    pub fn hang_up(&self) {
        self.closed.store(true, Ordering::Release);
        // SAFETY: our pipe handle; a null OVERLAPPED cancels every
        // operation on it, each of which its own waiter then completes;
        // no OVERLAPPED of ours is touched here.
        unsafe { CancelIoEx(self.pipe.as_raw_handle(), std::ptr::null()) };
    }
}

/// The other end of a pipe is gone.
fn closed_error(e: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    matches!(
        e.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
    )
}

/// The server side of a pane host's control pipe: the first instance is
/// made at [`ControlListener::bind`], each accepted connection gets a new
/// one listening behind it.
#[derive(Debug)]
pub struct ControlListener {
    name: Vec<u16>,
    sd: Descriptor,
    listening: Mutex<Option<OwnedHandle>>,
    event: Mutex<OwnedHandle>,
}

impl ControlListener {
    /// Creates the first instance of the control pipe `name`. Fails when
    /// a pipe of that name exists already (whoever made it).
    pub fn bind(name: &str) -> io::Result<Self> {
        if !hostwire::pipe_name_ok(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a local pipe name",
            ));
        }
        let sd = Descriptor::owner_only()?;
        let wname = wide(name);
        let first = create_instance(
            &wname,
            &sd,
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_UNLIMITED_INSTANCES,
        )?;
        Ok(Self {
            name: wname,
            sd,
            listening: Mutex::new(Some(first)),
            event: Mutex::new(event()?),
        })
    }

    /// Waits for the next client and returns its connection, with the
    /// client's process id.
    pub fn accept(&self) -> io::Result<PipeConn> {
        let ev = lock(&self.event);
        loop {
            let pipe = match lock(&self.listening).take() {
                Some(p) => p,
                None => create_instance(
                    &self.name,
                    &self.sd,
                    PIPE_ACCESS_DUPLEX,
                    PIPE_UNLIMITED_INSTANCES,
                )?,
            };
            if !connect_server(&pipe, &ev)? {
                // SAFETY: our server end; it is reset for the next client.
                unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) };
                *lock(&self.listening) = Some(pipe);
                continue;
            }
            // The next client finds an instance waiting (on failure the
            // next accept makes one).
            *lock(&self.listening) = create_instance(
                &self.name,
                &self.sd,
                PIPE_ACCESS_DUPLEX,
                PIPE_UNLIMITED_INSTANCES,
            )
            .ok();
            let mut pid = 0u32;
            // SAFETY: plain out-parameter on our connected pipe.
            if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0
                || pid == 0
            {
                // SAFETY: as above.
                unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) };
                continue;
            }
            return PipeConn::new(pipe, pid);
        }
    }
}

/// Connects to the control pipe `name` of the host `server_pid`: the pipe
/// must be served by that process. While `coming()` says the host is
/// still starting, a pipe that does not exist yet is waited for until
/// `timeout`.
pub fn connect(
    name: &str,
    server_pid: u32,
    timeout: Duration,
    coming: &dyn Fn() -> bool,
) -> io::Result<PipeConn> {
    if !hostwire::pipe_name_ok(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a local pipe name",
        ));
    }
    let deadline = Instant::now() + timeout;
    let wname = wide(name);
    let pipe = loop {
        // SAFETY: `wname` is NUL-terminated; an overlapped client end at
        // the identification level (the server may learn who we are, not
        // act as us); the handle is checked by `owned`.
        let h = unsafe {
            CreateFileW(
                wname.as_ptr(),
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
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the pane host's pipe did not open in time ({e})"),
            ));
        }
        match e.raw_os_error().map(i32::cast_unsigned) {
            Some(ERROR_FILE_NOT_FOUND) if coming() => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Some(ERROR_PIPE_BUSY) => {
                let ms = u32::try_from(left.as_millis())
                    .unwrap_or(u32::MAX)
                    .clamp(1, 1000);
                // SAFETY: NUL-terminated name; waits at most `ms`.
                unsafe { WaitNamedPipeW(wname.as_ptr(), ms) };
            }
            _ => return Err(e),
        }
    };
    let mut pid = 0u32;
    // SAFETY: plain out-parameter on our connected pipe handle.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if pid != server_pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the pipe is not served by the pane host",
        ));
    }
    PipeConn::new(pipe, pid)
}

// ------------------------------------------------------- moving handles

/// Duplicates each handle of `items` (a handle of ours and the rights to
/// give) into process `peer_pid` and returns the values the handles have
/// there. All or nothing: when one fails, those already made in the peer
/// are closed again.
pub fn duplicate_into(peer_pid: u32, items: &[(BorrowedHandle<'_>, u32)]) -> io::Result<Vec<u64>> {
    // SAFETY: plain call with a process id; the handle is checked by
    // `owned`.
    let target =
        owned(unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, peer_pid) }).ok_or_else(|| {
            let e = io::Error::last_os_error();
            io::Error::new(e.kind(), format!("opening the receiving process: {e}"))
        })?;
    let mut made: Vec<HANDLE> = Vec::with_capacity(items.len());
    for (n, (h, rights)) in items.iter().enumerate() {
        let mut out: HANDLE = std::ptr::null_mut();
        // SAFETY: the source is an open handle of this process (borrowed
        // for the call); `target` has PROCESS_DUP_HANDLE; `out` is a valid
        // out pointer; the new handle is not inheritable and has exactly
        // `rights` (no DUPLICATE_SAME_ACCESS).
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                h.as_raw_handle(),
                target.as_raw_handle(),
                &raw mut out,
                *rights,
                0,
                0,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            for m in made {
                // SAFETY: `m` is a handle this call made in the target;
                // DUPLICATE_CLOSE_SOURCE with no destination closes it
                // there and creates nothing.
                unsafe {
                    DuplicateHandle(
                        target.as_raw_handle(),
                        m,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        0,
                        0,
                        DUPLICATE_CLOSE_SOURCE,
                    )
                };
            }
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "handle {} of {} with rights {rights:#x}: {e}",
                    n + 1,
                    items.len()
                ),
            ));
        }
        made.push(out);
    }
    Ok(made.into_iter().map(|h| h as usize as u64).collect())
}

/// The handles a host pushed into this process, taken over.
#[derive(Debug)]
pub(crate) struct Taken {
    pub(crate) reader: OwnedHandle,
    pub(crate) writer: OwnedHandle,
    pub(crate) process: OwnedHandle,
    pub(crate) job: Option<OwnedHandle>,
}

fn raw(v: u64) -> Option<HANDLE> {
    let v = usize::try_from(v).ok()?;
    (v != 0).then_some(v as HANDLE)
}

/// Takes over the handle values of `h`, which a host says it duplicated
/// into this process, after checking that each is what it should be:
/// two pipe ends, the process `h.child_pid` and a job (0: none). On any
/// doubt nothing is taken and nothing is closed: a wrong value might name
/// a handle of ours that has nothing to do with the pane.
pub(crate) fn take(h: &Handles) -> io::Result<Taken> {
    let bad = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the pane host handed over {what}"),
        )
    };
    let (Some(reader), Some(writer), Some(process)) =
        (raw(h.reader), raw(h.writer), raw(h.process))
    else {
        return Err(bad("an empty handle"));
    };
    let job = if h.job == 0 {
        None
    } else {
        Some(raw(h.job).ok_or_else(|| bad("an impossible job handle"))?)
    };
    let mut all = vec![reader, writer, process];
    all.extend(job);
    for (i, a) in all.iter().enumerate() {
        if all[..i].contains(a) {
            return Err(bad("the same handle twice"));
        }
    }
    // SAFETY: `GetFileType` only reads the handle's object type; a value
    // that is not an open file handle makes it report unknown. It needs no
    // particular right on the handle (the write end has only
    // `INPUT_RIGHTS`).
    let types = unsafe { (GetFileType(reader), GetFileType(writer)) };
    if types != (FILE_TYPE_PIPE, FILE_TYPE_PIPE) {
        let e = io::Error::last_os_error();
        return Err(bad(&format!(
            "something other than two pipe ends (types {} and {}: {e})",
            types.0, types.1
        )));
    }
    // SAFETY: `GetProcessId` only reads; a handle that is not a process
    // handle with query rights makes it return 0.
    let pid = unsafe { GetProcessId(process) };
    if pid != h.child_pid {
        let e = io::Error::last_os_error();
        return Err(bad(&format!(
            "another process than the pane's program ({pid}, not {}: {e})",
            h.child_pid
        )));
    }
    if let Some(job) = job {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the structure of that information class and its size;
        // a handle that is not a job with query rights makes it fail.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast::<core::ffi::c_void>(),
                u32::try_from(size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>()).unwrap_or(0),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(bad("something other than a job"));
        }
    }
    // SAFETY (all four): each value was checked above to be an open handle
    // of the right kind in this process, distinct from the others, and the
    // host duplicated it for us alone (it is in no other owner's hands
    // here), so each is owned, and closed, exactly once.
    let own = |h: HANDLE| unsafe { OwnedHandle::from_raw_handle(h) };
    Ok(Taken {
        reader: own(reader),
        writer: own(writer),
        process: own(process),
        job: job.map(own),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sddl_names_the_account_as_owner_and_admits_it_alone() {
        assert_eq!(
            owner_only_sddl("S-1-5-21-1-2-3-1001"),
            "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
    }

    #[test]
    fn rights_never_include_creating_a_pipe_instance_or_more() {
        use windows_sys::Win32::Storage::FileSystem::FILE_APPEND_DATA;
        assert_eq!(INPUT_RIGHTS & FILE_APPEND_DATA, 0);
        assert_eq!(OUTPUT_RIGHTS & FILE_WRITE_DATA, 0);
        assert_eq!(INPUT_RIGHTS & FILE_READ_DATA, 0);
        // An outbound end does not have it, so it cannot be asked for.
        assert_eq!(INPUT_RIGHTS & FILE_READ_ATTRIBUTES, 0);
    }
}
