//! Windows accounts on the session daemon's pipes: who may open them, who
//! the peer is, and the account lookups the allow list needs.
//!
//! The access-list builders at the top are plain text and are compiled
//! and tested on every system. Everything below them is Windows only and
//! uses `unsafe`, each block with its safety argument.
//!
//! Sources (Microsoft Learn): "Named Pipe Security and Access Rights"
//! (`FILE_CREATE_PIPE_INSTANCE` is the same bit as `FILE_APPEND_DATA`,
//! so a client must be given the individual rights, never
//! `FILE_GENERIC_WRITE`), "Security Descriptor String Format" (`O:` the
//! owner, `D:P` a protected access list, a right written as a hexadecimal
//! number), "Well-known SIDs" (`BA` Administrators, `SY` SYSTEM,
//! `S-1-5-18`, `S-1-5-32-544`; the mandatory-label RIDs),
//! "ImpersonateNamedPipeClient" (the security context of the last message
//! read, so one byte is read first), "OpenThreadToken" (`OpenAsSelf`),
//! "RevertToSelf" (a thread that cannot revert must not go on: the
//! process ends), "GetTokenInformation" (`TokenUser`, `TokenGroups`,
//! `TokenIntegrityLevel`), "SID_AND_ATTRIBUTES" (`SE_GROUP_ENABLED` 0x4,
//! `SE_GROUP_USE_FOR_DENY_ONLY` 0x10), "GetSecurityInfo" and
//! "SetSecurityInfo" (`SE_KERNEL_OBJECT`, the owner needs `READ_CONTROL`),
//! "LookupAccountNameW", "LookupAccountSidW", "ConvertStringSidToSidW",
//! "FindFirstFileW" on `\\.\pipe\*`.
//!
//! What a real Windows runner answered decides the details: a guest that
//! the access list admits must open the pipe with exactly
//! [`GUEST_ACCESS`] (`GENERIC_READ | GENERIC_WRITE` is refused);
//! identification-level impersonation gives the client's user SID,
//! integrity level and groups across accounts, also without the
//! impersonation privilege; the client can read the pipe's owner; pipe
//! names can be listed by every account.

#![cfg_attr(windows, allow(unsafe_code))]

/// The rights a client of another account (a listed guest, an elevated
/// administrator, SYSTEM) is given on a session pipe and must open it
/// with: read data, write data, read attributes, read control,
/// synchronize. It leaves out the create-instance right
/// (`FILE_APPEND_DATA`), so such a client can never add an instance of
/// the pipe and take the next connections meant for the daemon.
pub const GUEST_ACCESS: u32 = 0x0012_0083;
/// The well-known SID of SYSTEM.
pub const SYSTEM_SID: &str = "S-1-5-18";
/// The well-known SID of the Administrators group.
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// The lowest mandatory-label RID of each integrity level.
pub const INTEGRITY_LOW: u32 = 0x1000;
/// See [`INTEGRITY_LOW`].
pub const INTEGRITY_MEDIUM: u32 = 0x2000;
/// See [`INTEGRITY_LOW`].
pub const INTEGRITY_HIGH: u32 = 0x3000;
/// See [`INTEGRITY_LOW`].
pub const INTEGRITY_SYSTEM: u32 = 0x4000;

/// Whether `s` is a SID in the text form this code writes into an access
/// list: `S-1-`, then decimal numbers separated by single dashes, at most
/// 184 characters. Nothing else ever reaches an SDDL string, so an entry
/// cannot close its parenthesis and add rights of its own.
#[must_use]
pub fn sid_text_ok(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-1-") else {
        return false;
    };
    s.len() <= 184
        && !rest.is_empty()
        && rest
            .split('-')
            .all(|p| !p.is_empty() && p.len() <= 20 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The access list of the daemon's private pipe: the owner explicitly,
/// every right for the owner's SID, and [`GUEST_ACCESS`] for an elevated
/// administrator (`BA` matches only a token in which Administrators is
/// enabled: under UAC an ordinary token carries it for deny only) and for
/// SYSTEM. `None` for an owner that is not a SID's text form.
#[must_use]
pub fn private_pipe_sddl(owner: &str) -> Option<String> {
    sid_text_ok(owner).then(|| {
        format!(
            "O:{owner}D:P(A;;GA;;;{owner})(A;;{GUEST_ACCESS:#010x};;;BA)(A;;{GUEST_ACCESS:#010x};;;SY)"
        )
    })
}

/// The access list of the daemon's shared pipe: the owner explicitly,
/// every right for the owner's SID, and [`GUEST_ACCESS`] for each listed
/// account's SID (in order, each once; the owner's own SID and anything
/// that is not a SID's text form are left out). `None` for an owner that
/// is not a SID's text form.
#[must_use]
pub fn share_pipe_sddl(owner: &str, guests: &[String]) -> Option<String> {
    if !sid_text_ok(owner) {
        return None;
    }
    let mut out = format!("O:{owner}D:P(A;;GA;;;{owner})");
    let mut seen: Vec<&str> = Vec::new();
    for g in guests {
        if g == owner || !sid_text_ok(g) || seen.contains(&g.as_str()) {
            continue;
        }
        seen.push(g);
        out.push_str(&format!("(A;;{GUEST_ACCESS:#010x};;;{g})"));
    }
    Some(out)
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::io::{self, Read as _};
    use std::os::windows::io::OwnedHandle;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING,
        ERROR_NO_DATA, ERROR_NONE_MAPPED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
        INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSidToSidW, GetSecurityInfo, SE_KERNEL_OBJECT, SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, LookupAccountNameW,
        LookupAccountSidW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SID_AND_ATTRIBUTES, SID_NAME_USE, SidTypeUser,
        TOKEN_GROUPS, TOKEN_QUERY, TokenGroups,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FindClose, FindFirstFileW, FindNextFileW, OPEN_EXISTING,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WIN32_FIND_DATAW, WRITE_DAC,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
        ImpersonateNamedPipeClient, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken, ResetEvent,
        SetEvent, WaitForMultipleObjects,
    };

    use super::{ADMINISTRATORS_SID, GUEST_ACCESS, SYSTEM_SID};
    use crate::IpcError;
    use crate::sys::windows::{
        Descriptor, SysConn, SysStopper, create_instance_with, disconnect, event, millis, owned,
        raw, sid_string, token_identity, token_info, wide,
    };

    /// `SE_GROUP_ENABLED` ("SID_AND_ATTRIBUTES").
    const GROUP_ENABLED: u32 = 0x4;
    /// `SE_GROUP_USE_FOR_DENY_ONLY`.
    const GROUP_DENY_ONLY: u32 = 0x10;
    /// Most groups of a token looked at.
    const GROUPS_MAX: usize = 4096;
    /// How long an accepted client has to send its first byte.
    pub const IDENTIFY_WAIT: Duration = Duration::from_secs(5);
    /// Connections being identified at once; more are closed unread.
    pub const IDENTIFYING_MAX: usize = 16;
    /// Most pipe names [`list_pipes`] returns.
    pub const PIPES_MAX: usize = 8192;

    /// What a token says about its account.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PeerToken {
        /// The user SID, in canonical text form.
        pub sid: String,
        /// The integrity level's RID.
        pub integrity: u32,
        /// Whether Administrators is enabled in the token (an elevated
        /// administrator; under UAC an ordinary token has it for deny only).
        pub admin: bool,
        /// `DOMAIN\name` of an administrator or of SYSTEM, from the SID;
        /// `None` for anyone else or when the system does not know it.
        pub name: Option<String>,
    }

    /// The facts of the token behind `token` (opened with query access).
    fn token_facts(token: HANDLE) -> io::Result<PeerToken> {
        let id = token_identity(token)?;
        let groups = token_info(token, TokenGroups)?;
        let bytes = groups.len() * 8;
        let mut admin = false;
        // SAFETY: `groups` holds a TOKEN_GROUPS written by
        // GetTokenInformation, 8-byte aligned; the count is read first and
        // every element read lies inside the buffer (checked against its
        // length below); each SID points inside the same buffer.
        unsafe {
            let g = groups.as_ptr().cast::<TOKEN_GROUPS>();
            let count = ((*g).GroupCount as usize).min(GROUPS_MAX);
            let first = std::ptr::addr_of!((*g).Groups).cast::<SID_AND_ATTRIBUTES>();
            let offset = std::mem::offset_of!(TOKEN_GROUPS, Groups);
            for i in 0..count {
                let end = offset + (i + 1) * std::mem::size_of::<SID_AND_ATTRIBUTES>();
                if end > bytes {
                    break;
                }
                let e = &*first.add(i);
                let on = e.Attributes & GROUP_ENABLED != 0 && e.Attributes & GROUP_DENY_ONLY == 0;
                if on && sid_string(e.Sid).is_ok_and(|s| s == ADMINISTRATORS_SID) {
                    admin = true;
                    break;
                }
            }
        }
        Ok(PeerToken {
            sid: id.sid,
            integrity: id.integrity,
            admin,
            name: None,
        })
    }

    /// This process's own token facts.
    pub fn our_token() -> io::Result<PeerToken> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the current-process pseudo handle; `token` receives a
        // new handle on success, owned below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = owned(token).ok_or_else(io::Error::last_os_error)?;
        token_facts(raw(&token))
    }

    /// Ends the impersonation of the calling thread when dropped. A thread
    /// that cannot go back to its own identity must not run on as the
    /// client ("RevertToSelf"): the process ends.
    struct Revert;

    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: plain call on the calling thread.
            if unsafe { RevertToSelf() } == 0 {
                std::process::abort();
            }
        }
    }

    /// The client of the connected server pipe `pipe`, by impersonating it
    /// for as long as its token is read (the caller has read one byte
    /// from it first). Identification level is enough and needs no
    /// privilege.
    fn impersonated(pipe: HANDLE) -> io::Result<PeerToken> {
        // SAFETY: our connected server pipe handle.
        if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let revert = Revert;
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the calling thread's pseudo handle; `OpenAsSelf` makes
        // the access check against the process, which an identification
        // token needs; `token` is owned below.
        let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
        let facts = if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            match owned(token) {
                Some(t) => token_facts(raw(&t)),
                None => Err(io::Error::last_os_error()),
            }
        };
        drop(revert);
        facts
    }

    /// The owner SID of the object behind `handle` (a pipe opened with
    /// `READ_CONTROL`).
    pub fn object_owner(handle: HANDLE) -> io::Result<String> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: out-parameters only; on success `sd` is a LocalAlloc
        // block that holds `owner`, freed below after the SID is copied.
        let e = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        let s = if owner.is_null() {
            Err(io::Error::other("the object has no owner"))
        } else {
            sid_string(owner)
        };
        // SAFETY: allocated by GetSecurityInfo, freed once.
        unsafe { LocalFree(sd as HLOCAL) };
        s
    }

    /// Replaces the access list of the object behind `handle` (opened
    /// with `WRITE_DAC`) with the one of `sddl`, protected.
    pub fn set_access_list(handle: HANDLE, sddl: &str) -> io::Result<()> {
        let d = Descriptor::new(sddl)?;
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `d` is a live descriptor; the out-parameters point into
        // it and are used while it lives.
        if unsafe { GetSecurityDescriptorDacl(d.0, &mut present, &mut dacl, &mut defaulted) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || dacl.is_null() {
            return Err(io::Error::other("the access list is missing"));
        }
        // SAFETY: `dacl` lives inside `d`, which outlives the call.
        let e = unsafe {
            SetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        Ok(())
    }

    fn from_wide(buf: &[u16]) -> String {
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }

    /// The SID of the account `name` (`name`, `DOMAIN\name` or
    /// `name@domain`) and whether it is a user's account, not a group's or
    /// another kind's. `Ok(None)` when no account has that name.
    pub fn lookup_name(name: &str) -> io::Result<Option<(String, bool)>> {
        let w = wide(OsStr::new(name));
        let mut sid_len = 0u32;
        let mut dom_len = 0u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: a size query (null buffers, zero lengths), documented to
        // fail with ERROR_INSUFFICIENT_BUFFER and set both lengths.
        let ok = unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut sid_len,
                std::ptr::null_mut(),
                &mut dom_len,
                &mut kind,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_NONE_MAPPED) => return Ok(None),
                Some(ERROR_INSUFFICIENT_BUFFER) => {}
                _ => return Err(e),
            }
        }
        if sid_len == 0 || sid_len > 1024 || dom_len > 1024 {
            return Err(io::Error::other("the account lookup gave odd sizes"));
        }
        let mut sid = vec![0u64; (sid_len as usize).div_ceil(8)];
        let mut dom = vec![0u16; dom_len as usize + 1];
        let mut dom_len = dom_len + 1;
        // SAFETY: both buffers are writable for the lengths passed and
        // outlive the call; `sid` is aligned for a SID.
        let ok = unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                w.as_ptr(),
                sid.as_mut_ptr().cast(),
                &mut sid_len,
                dom.as_mut_ptr(),
                &mut dom_len,
                &mut kind,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_NONE_MAPPED) => Ok(None),
                _ => Err(e),
            };
        }
        let text = sid_string(sid.as_mut_ptr().cast())?;
        Ok(Some((text, kind == SidTypeUser)))
    }

    /// `DOMAIN` and `name` of the SID `sid`, as the system names it now;
    /// `None` when it does not know the SID or `sid` is not one.
    #[must_use]
    pub fn lookup_sid(sid: &str) -> Option<(String, String)> {
        if !super::sid_text_ok(sid) {
            return None;
        }
        let w = wide(OsStr::new(sid));
        let mut psid: PSID = std::ptr::null_mut();
        // SAFETY: NUL-terminated text; on success `psid` is a LocalAlloc
        // block freed below.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut psid) } == 0 {
            return None;
        }
        let mut name = vec![0u16; 257];
        let mut dom = vec![0u16; 257];
        let mut name_len = 257u32;
        let mut dom_len = 257u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: `psid` is a valid SID; both buffers are writable for the
        // lengths passed (in characters) and outlive the call.
        let ok = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                psid,
                name.as_mut_ptr(),
                &mut name_len,
                dom.as_mut_ptr(),
                &mut dom_len,
                &mut kind,
            )
        };
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(psid as HLOCAL) };
        if ok == 0 {
            return None;
        }
        let n = from_wide(&name);
        (!n.is_empty()).then(|| (from_wide(&dom), n))
    }

    /// Whether the system says the SID `sid` is a user's account:
    /// `Some(true)` for a user (`SidTypeUser`), `Some(false)` for any other
    /// kind it names (a group, an alias, a well-known group, a domain, a
    /// computer, a deleted account, a label); `None` when it cannot say:
    /// it does not know the SID now (for example an account of a domain
    /// that cannot be reached), the lookup failed, the kind is unknown or
    /// invalid, or `sid` is not a SID's text form.
    #[must_use]
    pub fn sid_is_user(sid: &str) -> Option<bool> {
        use windows_sys::Win32::Security::{SidTypeInvalid, SidTypeUnknown};
        if !super::sid_text_ok(sid) {
            return None;
        }
        let w = wide(OsStr::new(sid));
        let mut psid: PSID = std::ptr::null_mut();
        // SAFETY: NUL-terminated text; on success `psid` is a LocalAlloc
        // block freed below.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut psid) } == 0 {
            return None;
        }
        let mut name = vec![0u16; 257];
        let mut dom = vec![0u16; 257];
        let mut name_len = 257u32;
        let mut dom_len = 257u32;
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: `psid` is a valid SID; both buffers are writable for the
        // lengths passed (in characters) and outlive the call.
        let ok = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                psid,
                name.as_mut_ptr(),
                &mut name_len,
                dom.as_mut_ptr(),
                &mut dom_len,
                &mut kind,
            )
        };
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(psid as HLOCAL) };
        if ok == 0 {
            return None;
        }
        if kind == SidTypeUser {
            Some(true)
        } else if kind == SidTypeUnknown || kind == SidTypeInvalid {
            None
        } else {
            Some(false)
        }
    }

    /// The names of the pipes of this machine (`\\.\pipe\*`), at most
    /// `max` (and never more than [`PIPES_MAX`]). Every account can list
    /// them and every account chooses its own: the names are hostile text,
    /// never a decision on their own.
    pub fn list_pipes(max: usize) -> io::Result<Vec<String>> {
        let max = max.min(PIPES_MAX);
        let pattern = wide(OsStr::new(r"\\.\pipe\*"));
        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: NUL-terminated pattern; `data` is written on success; the
        // handle is closed with FindClose below.
        let h = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
        if h == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(Vec::new());
            }
            return Err(e);
        }
        let mut out = Vec::new();
        loop {
            if out.len() >= max {
                break;
            }
            out.push(from_wide(&data.cFileName));
            // SAFETY: the search handle from above; `data` is overwritten.
            if unsafe { FindNextFileW(h, &mut data) } == 0 {
                break;
            }
        }
        // SAFETY: closes the search handle once.
        unsafe { FindClose(h) };
        Ok(out)
    }

    /// Connects to the session pipe `path` as a client of another account
    /// (a listed guest, an elevated administrator, SYSTEM): it opens with
    /// exactly [`GUEST_ACCESS`] and identification-level quality of
    /// service, waiting while every instance is busy until `deadline`,
    /// then requires the pipe's owner to be `owner_sid` before a byte is
    /// written. Changing an object's owner to another account needs the
    /// restore privilege, so a pipe made by someone else under that name
    /// does not pass. No pipe: [`IpcError::NoInstance`]; no access, or
    /// another owner: [`IpcError::Untrusted`].
    pub(crate) fn connect_guest(
        path: &Path,
        owner_sid: &str,
        deadline: Instant,
    ) -> Result<SysConn, IpcError> {
        let name = wide(path.as_os_str());
        let pipe = loop {
            // SAFETY: `name` is NUL-terminated; the result is checked.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GUEST_ACCESS,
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
                    return Err(IpcError::Untrusted("access to the pipe was denied".into()));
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
        match object_owner(raw(&pipe)) {
            Ok(o) if o == owner_sid => {}
            Ok(_) => {
                return Err(IpcError::Untrusted(
                    "the pipe belongs to another account".into(),
                ));
            }
            Err(e) => {
                return Err(IpcError::Untrusted(format!(
                    "cannot read the pipe's owner: {e}"
                )));
            }
        }
        let mut pid = 0u32;
        // SAFETY: plain out-parameter on our connected pipe handle; the
        // pid is shown, never a decision input.
        let pid =
            (unsafe { GetNamedPipeServerProcessId(raw(&pipe), &mut pid) } != 0).then_some(pid);
        Ok(SysConn {
            pipe,
            event: event()?,
            deadline: None,
            server_pid: pid,
            server_side: false,
        })
    }

    /// A connection whose client was identified.
    #[derive(Debug)]
    pub(crate) struct Identified {
        /// The connection (server side).
        pub(crate) conn: SysConn,
        /// Who the client is.
        pub(crate) token: PeerToken,
        /// The byte read before the client was impersonated; it is the
        /// first byte of the stream and goes back in front of it.
        pub(crate) first: u8,
        /// The client's process id, shown and never a decision input.
        pub(crate) pid: Option<u32>,
    }

    /// Changes a [`SessionListener`]'s access list from another thread.
    #[derive(Clone, Debug)]
    pub(crate) struct AccessSetter {
        access: Arc<Mutex<Option<String>>>,
        ready: Arc<OwnedHandle>,
    }

    impl AccessSetter {
        /// From now on the pipe admits what `sddl` admits: the listening
        /// instance is replaced and the pipe's access list set.
        pub(crate) fn set(&self, sddl: String) {
            *self.access.lock().unwrap_or_else(PoisonError::into_inner) = Some(sddl);
            // SAFETY: our own event handle, alive through the Arc.
            unsafe { SetEvent(raw(&self.ready)) };
        }
    }

    /// Gives a slot of [`IDENTIFYING_MAX`] back when dropped.
    struct Slot(Arc<AtomicUsize>);

    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// What woke the wait for a client.
    enum Wake {
        Connected,
        Retry,
        Ready,
        Stopped,
    }

    /// A session pipe: the daemon's private pipe or its shared pipe. Each
    /// client is identified on a thread of its own (one byte, then its
    /// token through impersonation), so a client that never writes costs
    /// at most [`IDENTIFY_WAIT`] and never holds up the next accept; at
    /// most [`IDENTIFYING_MAX`] are identified at once.
    #[derive(Debug)]
    pub(crate) struct SessionListener {
        listening: Option<OwnedHandle>,
        name: Vec<u16>,
        sd: Descriptor,
        sddl: String,
        /// The pipe's access list must be set again on the next instance.
        dacl_due: bool,
        connect_event: OwnedHandle,
        ready: Arc<OwnedHandle>,
        stop_event: Arc<OwnedHandle>,
        stop: Arc<AtomicBool>,
        tx: mpsc::Sender<Identified>,
        rx: mpsc::Receiver<Identified>,
        busy: Arc<AtomicUsize>,
        access: Arc<Mutex<Option<String>>>,
    }

    impl SessionListener {
        /// Creates the first instance of `path` with the access list
        /// `sddl` (`FILE_FLAG_FIRST_PIPE_INSTANCE`: a pipe of that name
        /// that exists already, whoever made it, is
        /// [`IpcError::InstanceRunning`]).
        pub(crate) fn bind(path: &Path, sddl: &str) -> Result<Self, IpcError> {
            let sd = Descriptor::new(sddl)?;
            let name = wide(path.as_os_str());
            let first = create_instance_with(&name, &sd, true, WRITE_DAC).map_err(|e| {
                match e.raw_os_error().map(|c| c as u32) {
                    Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => IpcError::InstanceRunning,
                    _ => IpcError::Io(e),
                }
            })?;
            Self::serving(first, name, sd, sddl)
        }

        /// [`SessionListener::bind`] without `FILE_FLAG_FIRST_PIPE_INSTANCE`:
        /// a further instance of a pipe of this name, which another process
        /// of this account may still serve (a daemon that hands over to its
        /// successor keeps its instance until the successor has one, so the
        /// name never lapses). The system lets only an account with the
        /// pipe's create-instance right do this: the owner.
        pub(crate) fn bind_next(path: &Path, sddl: &str) -> Result<Self, IpcError> {
            let sd = Descriptor::new(sddl)?;
            let name = wide(path.as_os_str());
            let next = create_instance_with(&name, &sd, false, WRITE_DAC)?;
            Self::serving(next, name, sd, sddl)
        }

        fn serving(
            listening: OwnedHandle,
            name: Vec<u16>,
            sd: Descriptor,
            sddl: &str,
        ) -> Result<Self, IpcError> {
            let (tx, rx) = mpsc::channel();
            Ok(Self {
                listening: Some(listening),
                name,
                sd,
                sddl: sddl.to_owned(),
                dacl_due: false,
                connect_event: event()?,
                ready: Arc::new(event()?),
                stop_event: Arc::new(event()?),
                stop: Arc::new(AtomicBool::new(false)),
                tx,
                rx,
                busy: Arc::new(AtomicUsize::new(0)),
                access: Arc::new(Mutex::new(None)),
            })
        }

        pub(crate) fn stopper(&self) -> SysStopper {
            SysStopper {
                stop_event: Arc::clone(&self.stop_event),
                stop: Arc::clone(&self.stop),
            }
        }

        pub(crate) fn access_setter(&self) -> AccessSetter {
            AccessSetter {
                access: Arc::clone(&self.access),
                ready: Arc::clone(&self.ready),
            }
        }

        fn stopped(&self) -> bool {
            self.stop.load(Ordering::SeqCst)
        }

        fn new_instance(&self) -> io::Result<OwnedHandle> {
            create_instance_with(&self.name, &self.sd, false, WRITE_DAC)
        }

        /// A fresh listening instance in place of `old`, made before `old`
        /// goes so that the pipe's name never lapses (someone else could
        /// take it in between); the pipe's access list is set on it when
        /// it changed. On failure `old` stays.
        fn renew(&mut self, old: OwnedHandle) -> OwnedHandle {
            match self.new_instance() {
                Ok(new) => {
                    if self.dacl_due && set_access_list(raw(&new), &self.sddl).is_ok() {
                        self.dacl_due = false;
                    }
                    disconnect(&old);
                    new
                }
                Err(_) => {
                    disconnect(&old);
                    old
                }
            }
        }

        /// Waits for a client on `pipe`, the stop event or the ready event.
        fn wait(&self, pipe: &OwnedHandle) -> io::Result<Wake> {
            let h = raw(pipe);
            let mut ov = OVERLAPPED {
                hEvent: raw(&self.connect_event),
                ..OVERLAPPED::default()
            };
            // SAFETY: our own event.
            unsafe { ResetEvent(raw(&self.connect_event)) };
            // SAFETY: overlapped connect on our pipe; `ov` stays in place
            // until the operation completed or was cancelled and waited
            // for below.
            if unsafe { ConnectNamedPipe(h, &mut ov) } != 0 {
                return Ok(Wake::Connected);
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_PIPE_CONNECTED) => Ok(Wake::Connected),
                Some(ERROR_NO_DATA) => Ok(Wake::Retry),
                Some(ERROR_IO_PENDING) => {
                    let handles = [
                        raw(&self.connect_event),
                        raw(&self.stop_event),
                        raw(&self.ready),
                    ];
                    // SAFETY: three valid event handles, wait for any.
                    let w = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, u32::MAX) };
                    if w != WAIT_OBJECT_0 {
                        // SAFETY: cancels this connect (same handle and
                        // OVERLAPPED); it may already have completed.
                        unsafe { CancelIoEx(h, &ov) };
                    }
                    let mut n = 0u32;
                    // SAFETY: waits for the connect started above to end
                    // before `ov` goes out of scope.
                    let done = unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } != 0;
                    if self.stopped() {
                        return Ok(Wake::Stopped);
                    }
                    if done {
                        Ok(Wake::Connected)
                    } else if w == WAIT_OBJECT_0 + 2 {
                        Ok(Wake::Ready)
                    } else {
                        Ok(Wake::Retry)
                    }
                }
                _ => Err(e),
            }
        }

        /// The next identified client. `Ok(None)` once stopped.
        pub(crate) fn accept(&mut self) -> io::Result<Option<Identified>> {
            loop {
                if self.stopped() {
                    return Ok(None);
                }
                // Reset before looking: a thread that sends after this
                // sets the event again, so nothing is missed.
                // SAFETY: our own event.
                unsafe { ResetEvent(raw(&self.ready)) };
                let change = self
                    .access
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let mut renew = false;
                if let Some(sddl) = change
                    && let Ok(sd) = Descriptor::new(&sddl)
                {
                    self.sd = sd;
                    self.sddl = sddl;
                    self.dacl_due = true;
                    renew = true;
                }
                if let Ok(item) = self.rx.try_recv() {
                    return Ok(Some(item));
                }
                let pipe = match self.listening.take() {
                    Some(p) if renew => self.renew(p),
                    Some(p) => p,
                    None => self.new_instance()?,
                };
                match self.wait(&pipe)? {
                    Wake::Stopped => {
                        disconnect(&pipe);
                        return Ok(None);
                    }
                    Wake::Retry => {
                        disconnect(&pipe);
                        self.listening = Some(pipe);
                        continue;
                    }
                    Wake::Ready => {
                        // A cancelled connect: the instance is replaced
                        // rather than asked to listen again.
                        let p = self.renew(pipe);
                        self.listening = Some(p);
                        continue;
                    }
                    Wake::Connected => {}
                }
                // A new instance listens while this one is identified.
                self.listening = self.new_instance().ok();
                self.identify(pipe);
            }
        }

        /// Identifies the client of the connected `pipe` on a thread of its
        /// own; on any failure the connection is closed unread.
        fn identify(&self, pipe: OwnedHandle) {
            if self.busy.fetch_add(1, Ordering::SeqCst) >= IDENTIFYING_MAX {
                self.busy.fetch_sub(1, Ordering::SeqCst);
                disconnect(&pipe);
                return;
            }
            let slot = Slot(Arc::clone(&self.busy));
            let mut pid = 0u32;
            // SAFETY: plain out-parameter on our connected pipe.
            let pid =
                (unsafe { GetNamedPipeClientProcessId(raw(&pipe), &mut pid) } != 0).then_some(pid);
            let Ok(ev) = event() else {
                disconnect(&pipe);
                return;
            };
            let mut conn = SysConn {
                pipe,
                event: ev,
                deadline: Some(Instant::now() + IDENTIFY_WAIT),
                server_pid: None,
                server_side: true,
            };
            let tx = self.tx.clone();
            let ready = Arc::clone(&self.ready);
            // A thread that cannot start drops the connection, which
            // closes it.
            let _ = std::thread::Builder::new()
                .name("session-pipe-identify".into())
                .spawn(move || {
                    let _slot = slot;
                    let mut b = [0u8; 1];
                    if !matches!(conn.read(&mut b), Ok(1)) {
                        return;
                    }
                    let Ok(mut token) = impersonated(raw(&conn.pipe)) else {
                        return;
                    };
                    if token.admin || token.sid == SYSTEM_SID {
                        token.name = lookup_sid(&token.sid)
                            .map(|(d, n)| if d.is_empty() { n } else { format!("{d}\\{n}") });
                    }
                    conn.deadline = None;
                    let sent = tx.send(Identified {
                        conn,
                        token,
                        first: b[0],
                        pid,
                    });
                    if sent.is_ok() {
                        // SAFETY: our own event handle, alive through the
                        // Arc.
                        unsafe { SetEvent(raw(&ready)) };
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "S-1-5-21-1-2-3-1001";

    /// Broken, this shows the private pipe's list giving an administrator
    /// or SYSTEM the create-instance right (they could then take the
    /// daemon's next connections) or every right, or the owner missing.
    #[test]
    fn the_private_pipe_gives_administrators_and_system_only_the_guest_rights() {
        assert_eq!(
            private_pipe_sddl(OWNER).as_deref(),
            Some(
                "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)\
                 (A;;0x00120083;;;BA)(A;;0x00120083;;;SY)"
            )
        );
        // No create-instance bit (FILE_APPEND_DATA, 0x4) and no generic
        // write in what others get.
        assert_eq!(GUEST_ACCESS & 0x4, 0);
        assert_eq!(GUEST_ACCESS & 0x4000_0000, 0);
        assert_eq!(private_pipe_sddl("dana"), None);
    }

    /// Broken, this shows a listed SID missing from the shared pipe's
    /// list, the owner's SID given the guest rights instead of every
    /// right, a SID listed twice, or text that is no SID reaching the list
    /// (where it could close the entry and add rights of its own).
    #[test]
    fn the_shared_pipe_lists_each_guest_once_and_nothing_else() {
        let guests = vec![
            "S-1-5-21-1-2-3-1002".to_owned(),
            OWNER.to_owned(),
            "S-1-5-21-1-2-3-1002".to_owned(),
            "S-1-5-21-1-2-3-1003)(A;;GA;;;WD".to_owned(),
            "dana".to_owned(),
            "S-1-5-21-1-2-3-1004".to_owned(),
        ];
        assert_eq!(
            share_pipe_sddl(OWNER, &guests).as_deref(),
            Some(
                "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)\
                 (A;;0x00120083;;;S-1-5-21-1-2-3-1002)(A;;0x00120083;;;S-1-5-21-1-2-3-1004)"
            )
        );
        assert_eq!(
            share_pipe_sddl(OWNER, &[]).as_deref(),
            Some("O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)")
        );
        assert_eq!(share_pipe_sddl("WD", &guests), None);
    }

    /// Broken, this shows text that is not a SID taken for one.
    #[test]
    fn only_a_sids_text_passes() {
        for ok in [SYSTEM_SID, ADMINISTRATORS_SID, OWNER, "S-1-16-12288"] {
            assert!(sid_text_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5--18",
            "S-2-5-18",
            "s-1-5-18",
            "S-1-5-18)",
            "S-1-5-18 ",
            "S-1-5-x",
            &format!("S-1-5-{}", "1".repeat(21)),
            &format!("S-1-5{}", "-1".repeat(100)),
        ] {
            assert!(!sid_text_ok(bad), "{bad:?}");
        }
    }
}
