//! Windows spawning of service plugins (spec 8.2, 8.4; ADR 0114).
//!
//! - **AppContainer** per plugin, profile `<app id>.plugin.<16 hex digits
//!   of SHA-256(plugin id)>`, no capabilities; LPAC (opting out of "ALL
//!   APPLICATION PACKAGES") when the plan asks for it. The container's SID
//!   gets read and execute on the plugin's install directory and read and
//!   write on its data directory, both the application's own directories;
//!   user files are never touched.
//! - **Job object**: kill on close (the GUI holds the only handle, so the
//!   plugin dies with the GUI), one active process, the memory limit, die
//!   on unhandled exception.
//! - **Child process policy** restricted: the plugin cannot create
//!   processes.
//! - **Channel**: two anonymous pipes, one per direction (no name exists
//!   to squat or connect to), plus one for standard output and error and
//!   `NUL` as standard input; only these handles are inherited (handle
//!   list). The plugin finds the RPC handles in `<ENV_PREFIX>_RPC_HANDLES`.
//! - Without AppContainer (creation failed): untrusted plugins are refused,
//!   bundled and trusted ones run in the job only, with a warning in their
//!   log (the restricted-token fallback of spec 8.4 is not built).
//!
//! The only module of this crate that uses `unsafe`; every block states
//! why it is sound.

#![allow(unsafe_code)]

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
    HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, FreeSid, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_CAPABILITIES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_NAME_NORMALIZED,
    GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
    PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::{
    PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT, PROCESS_CREATION_CHILD_PROCESS_RESTRICTED,
};

use crate::service::{Child, ExitInfo, LaunchPlan, ServiceError, Spawned};

/// The AppContainer profile name of a plugin (spec 8.2).
pub fn profile_name(plugin_id: &str) -> String {
    let h = crate::aot::sha256(plugin_id.as_bytes());
    let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}.plugin.{hex}", crabitty_brand::APP_ID)
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn last_error(what: &str) -> std::io::Error {
    let e = std::io::Error::last_os_error();
    std::io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// The final path of an open file (`\\?\C:\...`), read from its handle.
pub fn final_path(f: &std::fs::File) -> std::io::Result<PathBuf> {
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: the handle is a live file handle owned by `f` for the
        // duration of the call; the buffer pointer and its length in
        // characters describe `buf` exactly.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                f.as_raw_handle() as HANDLE,
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        if n == 0 {
            return Err(last_error("GetFinalPathNameByHandleW"));
        }
        if n < buf.len() {
            buf.truncate(n);
            return Ok(PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        if n > 32 * 1024 {
            return Err(std::io::Error::other("path too long"));
        }
        buf.resize(n + 1, 0);
    }
}

/// A SID from the AppContainer functions, freed with `FreeSid`.
struct ContainerSid(PSID);

impl Drop for ContainerSid {
    fn drop(&mut self) {
        // SAFETY: the SID was allocated by CreateAppContainerProfile or
        // DeriveAppContainerSidFromAppContainerName, whose documentation
        // says to free it with FreeSid; it is freed once, here.
        unsafe { FreeSid(self.0) };
    }
}

fn container_sid(name: &str) -> std::io::Result<ContainerSid> {
    let n = wide(OsStr::new(name));
    let display = wide(OsStr::new(name));
    let mut sid: PSID = null_mut();
    // SAFETY: all strings are NUL-terminated UTF-16 buffers alive across
    // the call; no capabilities (null, 0); `sid` receives an allocated SID.
    let hr = unsafe {
        CreateAppContainerProfile(
            n.as_ptr(),
            display.as_ptr(),
            display.as_ptr(),
            null(),
            0,
            &mut sid,
        )
    };
    if hr >= 0 {
        return Ok(ContainerSid(sid));
    }
    // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS): the profile exists.
    if hr as u32 == (0x8007_0000 | ERROR_ALREADY_EXISTS) {
        let mut sid: PSID = null_mut();
        // SAFETY: as above.
        let hr = unsafe { DeriveAppContainerSidFromAppContainerName(n.as_ptr(), &mut sid) };
        if hr >= 0 {
            return Ok(ContainerSid(sid));
        }
        return Err(std::io::Error::from_raw_os_error(hr));
    }
    Err(std::io::Error::from_raw_os_error(hr))
}

/// Adds an inheritable allow entry for `sid` to `path`'s DACL.
fn grant(path: &Path, sid: &ContainerSid, access: u32) -> std::io::Result<()> {
    let p = wide(path.as_os_str());
    let mut old: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `p` is a NUL-terminated path; the out pointers receive the
    // DACL (inside `sd`) and the descriptor, freed with LocalFree below.
    let r = unsafe {
        GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old,
            null_mut(),
            &mut sd,
        )
    };
    if r != 0 {
        return Err(std::io::Error::from_raw_os_error(r as i32));
    }
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.0.cast(),
        },
    };
    let mut new: *mut ACL = null_mut();
    // SAFETY: one entry; `old` points into `sd` (alive); `new` receives a
    // LocalAlloc'ed ACL freed below.
    let r = unsafe { SetEntriesInAclW(1, &ea, old, &mut new) };
    let result = if r == 0 {
        // SAFETY: `p` and `new` are valid; only the DACL is set.
        let r = unsafe {
            SetNamedSecurityInfoW(
                p.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new,
                null(),
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(r as i32))
        }
    } else {
        Err(std::io::Error::from_raw_os_error(r as i32))
    };
    // SAFETY: both were allocated by the calls above with LocalAlloc and
    // are not used afterwards; LocalFree(NULL) is a no-op.
    unsafe {
        LocalFree(new.cast());
        LocalFree(sd);
    }
    result
}

/// An anonymous pipe; both ends inheritable until `host_end` is
/// restricted.
fn pipe() -> std::io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: the out pointers are valid; on success both handles are new
    // and owned by nobody else, so wrapping them once is sound.
    unsafe {
        if CreatePipe(&mut r, &mut w, &sa, 0) == 0 {
            return Err(last_error("CreatePipe"));
        }
        Ok((
            OwnedHandle::from_raw_handle(r as RawHandle),
            OwnedHandle::from_raw_handle(w as RawHandle),
        ))
    }
}

fn set_inherit(h: &impl AsRawHandle, on: bool) -> std::io::Result<()> {
    // SAFETY: a live handle; only its inherit flag changes.
    let ok = unsafe {
        SetHandleInformation(
            h.as_raw_handle() as HANDLE,
            HANDLE_FLAG_INHERIT,
            if on { HANDLE_FLAG_INHERIT } else { 0 },
        )
    };
    if ok == 0 {
        Err(last_error("SetHandleInformation"))
    } else {
        Ok(())
    }
}

/// A job object that holds a brokered program and what it starts, so that
/// all of it can be ended at a timeout. It sets no limit: programs that
/// outlive the one asked for (as on the other systems) go on when the job's
/// handle closes.
pub(crate) struct ProgramJob(OwnedHandle);

impl ProgramJob {
    /// A job holding `child`; everything it starts from now on is in it.
    pub(crate) fn holding(child: &std::process::Child) -> std::io::Result<Self> {
        // SAFETY: no security attributes, no name; returns a new handle or 0.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(last_error("CreateJobObjectW"));
        }
        // SAFETY: a new handle owned by us alone.
        let job = unsafe { OwnedHandle::from_raw_handle(job as RawHandle) };
        // SAFETY: a live job handle, and the handle of a process we
        // started, which `child` keeps open during the call.
        let ok = unsafe {
            AssignProcessToJobObject(
                job.as_raw_handle() as HANDLE,
                child.as_raw_handle() as HANDLE,
            )
        };
        if ok == 0 {
            return Err(last_error("AssignProcessToJobObject"));
        }
        Ok(Self(job))
    }

    /// Ends every process in it.
    pub(crate) fn end(&self) {
        // SAFETY: the job handle is live and owned by this struct.
        unsafe { TerminateJobObject(self.0.as_raw_handle() as HANDLE, 1) };
    }
}

struct WinChild {
    process: OwnedHandle,
    job: OwnedHandle,
    pid: u32,
}

impl Child for WinChild {
    fn kill(&mut self) {
        // SAFETY: the job handle is live and owned by this struct.
        unsafe { TerminateJobObject(self.job.as_raw_handle() as HANDLE, 1) };
    }

    fn try_wait(&mut self) -> Option<ExitInfo> {
        let h = self.process.as_raw_handle() as HANDLE;
        // SAFETY: a live process handle with SYNCHRONIZE access (the
        // creator's handle has all access).
        if unsafe { WaitForSingleObject(h, 0) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        // SAFETY: as above; `code` is a valid out pointer.
        unsafe { GetExitCodeProcess(h, &mut code) };
        Some(ExitInfo {
            code: Some(code as i32),
            text: format!("exit code {code:#x}"),
        })
    }

    fn id(&self) -> u32 {
        self.pid
    }

    fn pass_handle(&self, file: &std::fs::File) -> std::io::Result<u32> {
        let mut out: HANDLE = null_mut();
        // SAFETY: duplicates a live file handle of this process into the
        // plugin's process (the creator's handle has PROCESS_DUP_HANDLE);
        // the duplicate belongs to the plugin, which closes it.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                file.as_raw_handle() as HANDLE,
                self.process.as_raw_handle() as HANDLE,
                &mut out,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(last_error("DuplicateHandle"));
        }
        // Kernel handle values fit in 32 bits (documented for 32/64-bit
        // interoperability).
        Ok(out as usize as u32)
    }
}

/// A `PROC_THREAD_ATTRIBUTE_LIST` in an owned buffer.
struct Attributes {
    buf: Vec<usize>,
}

impl Attributes {
    fn new(count: u32) -> std::io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: the documented size query: null list, `size` receives
        // the bytes needed (the call "fails" with ERROR_INSUFFICIENT_BUFFER).
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        let mut buf = vec![0usize; size.div_ceil(std::mem::size_of::<usize>()) + 1];
        // SAFETY: `buf` has at least `size` bytes, pointer-aligned.
        if unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), count, 0, &mut size)
        } == 0
        {
            return Err(last_error("InitializeProcThreadAttributeList"));
        }
        Ok(Self { buf })
    }

    fn ptr(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast()
    }

    /// Sets one attribute. `value` must stay alive and unmoved until the
    /// process is created (callers keep it in the same scope).
    fn set(&mut self, attribute: u32, value: *const c_void, size: usize) -> std::io::Result<()> {
        // SAFETY: an initialised list; `value` points to `size` readable
        // bytes that outlive CreateProcessW (caller contract above).
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.ptr(),
                0,
                attribute as usize,
                value,
                size,
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            Err(last_error("UpdateProcThreadAttribute"))
        } else {
            Ok(())
        }
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`, deleted once.
        unsafe { DeleteProcThreadAttributeList(self.ptr()) };
    }
}

fn quote(arg: &OsStr) -> Vec<u16> {
    // The program path is the only argument; paths cannot contain `"`.
    let mut v: Vec<u16> = Vec::new();
    v.push(u16::from(b'"'));
    v.extend(arg.encode_wide());
    v.push(u16::from(b'"'));
    v.push(0);
    v
}

/// The variables a plugin inherits besides its RPC handles. `SystemRoot`
/// and `SystemDrive` are needed by the loader and Winsock. `TEMP`, `TMP`
/// and `LOCALAPPDATA` are needed by CreateProcessW itself when it starts
/// an AppContainer process: it rewrites them to the container's own
/// folders and fails with ERROR_ENVVAR_NOT_FOUND (203) when the block
/// lacks them (observed on Windows Server 2022). Their values never reach
/// a contained plugin; in the job-only fallback the plugin sees the
/// user's own directories.
const INHERITED_ENV: [&str; 5] = ["LOCALAPPDATA", "SystemDrive", "SystemRoot", "TEMP", "TMP"];

/// A double-NUL-terminated UTF-16 environment block, sorted by name
/// without regard to case as CreateProcessW documents.
fn environment_block(rpc_env: String) -> Vec<u16> {
    let mut vars: Vec<String> = std::iter::once(rpc_env)
        .chain(
            INHERITED_ENV
                .iter()
                .filter_map(|k| Some(format!("{k}={}", std::env::var(k).ok()?))),
        )
        .collect();
    vars.sort_by_key(|kv| {
        kv.split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase()
    });
    let mut env: Vec<u16> = Vec::new();
    for kv in vars {
        env.extend(OsStr::new(&kv).encode_wide());
        env.push(0);
    }
    env.push(0);
    env
}

pub(crate) fn spawn(plan: &LaunchPlan) -> Result<Spawned, ServiceError> {
    let io = ServiceError::Spawn;
    if !plan.program.is_absolute() {
        return Err(io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "program must be an absolute path",
        )));
    }
    // AppContainer, or the documented fallback.
    let sid = match container_sid(&profile_name(&plan.plugin_id)) {
        Ok(s) => Some(s),
        Err(_) if plan.require_strong_sandbox => return Err(ServiceError::SandboxUnavailable),
        Err(_) => None,
    };
    let mut warnings = Vec::new();
    if let Some(sid) = &sid {
        for d in &plan.read_exec {
            grant(d, sid, FILE_GENERIC_READ | FILE_GENERIC_EXECUTE).map_err(io)?;
        }
        for d in &plan.read_write {
            grant(d, sid, FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE).map_err(io)?;
        }
    } else {
        warnings
            .push("supervisor: AppContainer unavailable; running in a job object only".to_owned());
    }

    let (to_plugin_r, to_plugin_w) = pipe().map_err(io)?;
    let (from_plugin_r, from_plugin_w) = pipe().map_err(io)?;
    let (log_r, log_w) = pipe().map_err(io)?;
    for host_end in [&to_plugin_w, &from_plugin_r, &log_r] {
        set_inherit(host_end, false).map_err(io)?;
    }
    let nul = std::fs::File::open("NUL").map_err(io)?;
    set_inherit(&nul, true).map_err(io)?;

    let rpc_env = format!(
        "{}{}={},{}",
        crabitty_brand::ENV_PREFIX,
        crabitty_plugin_rpc::RPC_HANDLES_ENV_SUFFIX,
        to_plugin_r.as_raw_handle() as usize,
        from_plugin_w.as_raw_handle() as usize
    );
    let env = environment_block(rpc_env);

    let handles: [HANDLE; 4] = [
        to_plugin_r.as_raw_handle() as HANDLE,
        from_plugin_w.as_raw_handle() as HANDLE,
        log_w.as_raw_handle() as HANDLE,
        nul.as_raw_handle() as HANDLE,
    ];
    let child_policy: u32 = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
    let lpac_policy: u32 = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid.as_ref().map_or(null_mut(), |s| s.0),
        Capabilities: null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let count = 2 + u32::from(sid.is_some()) + u32::from(sid.is_some() && plan.lpac);
    let mut attrs = Attributes::new(count).map_err(io)?;
    attrs
        .set(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            std::mem::size_of_val(&handles),
        )
        .map_err(io)?;
    attrs
        .set(
            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
            (&raw const child_policy).cast(),
            std::mem::size_of::<u32>(),
        )
        .map_err(io)?;
    if sid.is_some() {
        attrs
            .set(
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                (&raw const caps).cast(),
                std::mem::size_of::<SECURITY_CAPABILITIES>(),
            )
            .map_err(io)?;
        if plan.lpac {
            attrs
                .set(
                    PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                    (&raw const lpac_policy).cast(),
                    std::mem::size_of::<u32>(),
                )
                .map_err(io)?;
        }
    }

    // SAFETY: STARTUPINFOEXW is plain data; all-zero is its documented
    // initial state before the fields below are set.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = nul.as_raw_handle() as HANDLE;
    si.StartupInfo.hStdOutput = log_w.as_raw_handle() as HANDLE;
    si.StartupInfo.hStdError = log_w.as_raw_handle() as HANDLE;
    si.lpAttributeList = attrs.ptr();
    let app = wide(plan.program.as_os_str());
    let mut cmdline = quote(plan.program.as_os_str());
    let cwd = plan.read_write.first().map(|d| wide(d.as_os_str()));
    // SAFETY: PROCESS_INFORMATION is plain data, filled by CreateProcessW.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer refers to a live, NUL-terminated buffer or
    // structure in this frame (`app`, `cmdline` (mutable, as required),
    // `env` (double-NUL-terminated UTF-16), `cwd`, `si` with its attribute
    // list whose referenced values `handles`, `child_policy`,
    // `lpac_policy` and `caps` are all still in scope); inheritance is
    // limited to the handle list.
    // DETACHED_PROCESS, not CREATE_NO_WINDOW: with CREATE_NO_WINDOW a
    // console process gets a console host (conhost.exe) started for it,
    // which the job's one-process limit and the child-process policy
    // forbid; on Windows CI the plugin then died in its DLL
    // initialisation (0xC0000142) before printing anything. The plugin's
    // standard streams are the pipes above; it needs no console.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED
                | EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | DETACHED_PROCESS,
            env.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |c| c.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io(last_error("CreateProcessW")));
    }
    // SAFETY: on success both handles are new and owned by us alone.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(pi.hProcess as RawHandle),
            OwnedHandle::from_raw_handle(pi.hThread as RawHandle),
        )
    };
    drop(attrs);
    let kill = |p: &OwnedHandle| {
        // SAFETY: a live process handle; terminating a suspended process
        // we created.
        unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(p.as_raw_handle() as HANDLE, 1)
        };
    };

    // The job: created, limited, assigned before the first instruction
    // runs (the process is suspended).
    // SAFETY: no security attributes, no name; returns a new handle or 0.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        kill(&process);
        return Err(io(last_error("CreateJobObjectW")));
    }
    // SAFETY: a new handle owned by us alone.
    let job = unsafe { OwnedHandle::from_raw_handle(job as RawHandle) };
    // SAFETY: plain data, all-zero is valid before the fields are set.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = usize::try_from(plan.memory).unwrap_or(usize::MAX);
    // SAFETY: a live job handle and a correctly sized structure.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        kill(&process);
        return Err(io(last_error("SetInformationJobObject")));
    }
    // SAFETY: live job and process handles.
    if unsafe {
        AssignProcessToJobObject(
            job.as_raw_handle() as HANDLE,
            process.as_raw_handle() as HANDLE,
        )
    } == 0
    {
        kill(&process);
        return Err(io(last_error("AssignProcessToJobObject")));
    }
    // SAFETY: the primary thread of the process we created suspended.
    if unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) } == u32::MAX {
        kill(&process);
        return Err(io(last_error("ResumeThread")));
    }
    drop(thread);
    // The child's ends now live in the child.
    drop((to_plugin_r, from_plugin_w, log_w, nul));
    let _ = GetLastError;

    let log: Box<dyn std::io::Read + Send> = Box::new(std::fs::File::from(log_r));
    let warn: Box<dyn std::io::Read + Send> =
        Box::new(std::io::Cursor::new(warnings.join("\n").into_bytes()));
    let (reader, writer) = crabitty_plugin_rpc::conn::from_streams(
        std::fs::File::from(from_plugin_r),
        std::fs::File::from(to_plugin_w),
    );
    Ok(Spawned {
        child: Box::new(WinChild {
            process,
            job,
            pid: pi.dwProcessId,
        }),
        reader,
        writer,
        logs: vec![warn, log],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_block_is_sorted_and_double_nul_terminated() {
        let env = environment_block("ZZ_RPC_HANDLES=1,2".to_owned());
        assert_eq!(&env[env.len() - 2..], &[0, 0]);
        let text = String::from_utf16(&env[..env.len() - 2]).unwrap();
        let names: Vec<String> = text
            .split('\0')
            .map(|kv| kv.split('=').next().unwrap().to_ascii_uppercase())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert!(names.iter().any(|n| n == "ZZ_RPC_HANDLES"));
    }

    /// Broken, a timeout would end only the program itself and leave what
    /// it started running (git and ssh start helpers).
    #[test]
    fn ending_a_program_job_ends_what_the_program_started() {
        use std::os::windows::process::CommandExt as _;
        let sys = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
            .join("System32");
        // The command interpreter starts a second one, which says so and
        // then waits a minute (`ping`), holding the pipe open.
        let mut child = std::process::Command::new(sys.join("cmd.exe"))
            .raw_arg(r#"/d /s /c "cmd.exe /d /c "echo x& ping.exe -n 60 127.0.0.1"""#)
            .env("PATH", &sys)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            // CREATE_NO_WINDOW.
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        let job = ProgramJob::holding(&child).unwrap();
        let mut out = child.stdout.take().unwrap();
        // The first byte says that the second one runs.
        let mut first = [0u8; 1];
        std::io::Read::read_exact(&mut out, &mut first).unwrap();
        let t = std::time::Instant::now();
        job.end();
        // The pipe ends only when nobody holds it any more.
        std::io::copy(&mut out, &mut std::io::sink()).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(20));
        let _ = child.wait();
    }

    #[test]
    fn profile_names_fit() {
        let n = profile_name("dev.example.plugin");
        assert!(n.len() <= 64, "{n}");
        assert!(n.ends_with(&n[n.len() - 16..]));
        assert_ne!(n, profile_name("dev.example.other"));
    }
}
