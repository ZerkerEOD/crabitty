//! Pipes, a pseudoconsole and a program in it, the way the terminal does
//! it: inbox `CreatePseudoConsole`, a suspended start, a job object of its
//! own that allows breakaway, then resume.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, CreatePipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateEventW, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::util::{Owned, last_error, own_sid, random_hex, wide};

/// Our two ends and the pseudoconsole's two ends.
pub struct Pipes {
    /// We read the program's output here.
    pub our_out: Owned,
    /// We write the program's input here.
    pub our_in: Owned,
    /// The pseudoconsole reads input here.
    pub pc_in: Owned,
    /// The pseudoconsole writes output here.
    pub pc_out: Owned,
    /// Whether our ends are overlapped (named pipes).
    pub overlapped: bool,
}

pub fn anonymous_pipes() -> Result<Pipes, String> {
    let (mut in_r, mut in_w, mut out_r, mut out_w) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    // SAFETY: out pointers are writable; default security, not inheritable.
    if unsafe { CreatePipe(&mut in_r, &mut in_w, std::ptr::null(), 0) } == 0 {
        return Err(format!("CreatePipe error {}", last_error()));
    }
    // SAFETY: as above.
    if unsafe { CreatePipe(&mut out_r, &mut out_w, std::ptr::null(), 0) } == 0 {
        return Err(format!("CreatePipe error {}", last_error()));
    }
    Ok(Pipes {
        our_out: Owned(out_r),
        our_in: Owned(in_w),
        pc_in: Owned(in_r),
        pc_out: Owned(out_w),
        overlapped: false,
    })
}

/// A security descriptor from SDDL, freed on drop.
pub struct Sd(pub PSECURITY_DESCRIPTOR);

impl Sd {
    pub fn from_sddl(sddl: &str) -> Result<Self, String> {
        let w = wide(sddl);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; `sd` receives a LocalAlloc'd
        // descriptor.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(format!("SDDL `{sddl}` error {}", last_error()));
        }
        Ok(Self(sd))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated with LocalAlloc by the conversion call.
        unsafe { LocalFree(self.0 as *mut c_void) };
    }
}

/// Connects a server end whose client is already open.
fn connect_server(server: &Owned) -> Result<(), String> {
    // SAFETY: a manual-reset event with default security.
    let ev = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
        .ok_or("CreateEventW")?;
    let mut ov = OVERLAPPED {
        hEvent: ev.raw(),
        ..Default::default()
    };
    // SAFETY: `server` is an overlapped pipe server end; `ov` outlives the
    // operation (waited for below).
    if unsafe { ConnectNamedPipe(server.raw(), &mut ov) } != 0 {
        return Ok(());
    }
    match last_error() {
        ERROR_PIPE_CONNECTED => Ok(()),
        ERROR_IO_PENDING => {
            // SAFETY: as above; waits for the pending connect.
            unsafe { WaitForSingleObject(ev.raw(), 5000) };
            let mut n = 0u32;
            // SAFETY: `ov` belongs to the operation started above.
            if unsafe { GetOverlappedResult(server.raw(), &ov, &mut n, 0) } != 0 {
                Ok(())
            } else {
                Err(format!("connect error {}", last_error()))
            }
        }
        e => Err(format!("ConnectNamedPipe error {e}")),
    }
}

/// Two named pipes with random names, one instance each, an owner-only DACL
/// and remote clients refused. Our ends are overlapped server ends; the
/// pseudoconsole's ends are synchronous client ends.
pub fn named_pipes() -> Result<Pipes, String> {
    let sid = own_sid();
    let sd = Sd::from_sddl(&format!("O:{sid}D:P(A;;GA;;;{sid})"))?;
    let sa = sd.attributes();
    let make = |dir: &str, access: u32, client_access: u32| -> Result<(Owned, Owned), String> {
        let name = wide(&format!("\\\\.\\pipe\\facts-{dir}-{}", random_hex(16)));
        // SAFETY: `name` is NUL-terminated; `sa` points at a live
        // descriptor.
        let server = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                access | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                &sa,
            )
        };
        let server = Owned::new(server)
            .ok_or_else(|| format!("CreateNamedPipeW {dir} error {}", last_error()))?;
        // SAFETY: `name` is NUL-terminated; synchronous client end.
        let client = unsafe {
            CreateFileW(
                name.as_ptr(),
                client_access,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        let client = Owned::new(client)
            .ok_or_else(|| format!("CreateFileW {dir} error {}", last_error()))?;
        connect_server(&server)?;
        Ok((server, client))
    };
    // Input: we write (outbound from the server), the pseudoconsole reads.
    let (our_in, pc_in) = make("in", PIPE_ACCESS_OUTBOUND, GENERIC_READ)?;
    // Output: the pseudoconsole writes, we read (inbound to the server).
    let (our_out, pc_out) = make("out", PIPE_ACCESS_INBOUND, GENERIC_WRITE)?;
    Ok(Pipes {
        our_out,
        our_in,
        pc_in,
        pc_out,
        overlapped: true,
    })
}

pub fn coord(cols: i16, rows: i16) -> COORD {
    COORD { X: cols, Y: rows }
}

pub fn create_pc(pipes: &Pipes, cols: i16, rows: i16) -> Result<HPCON, String> {
    let mut hpc: HPCON = 0;
    // SAFETY: both handles are open pipe ends; `hpc` is writable.
    let hr = unsafe {
        CreatePseudoConsole(
            coord(cols, rows),
            pipes.pc_in.raw(),
            pipes.pc_out.raw(),
            0,
            &mut hpc,
        )
    };
    if hr < 0 {
        return Err(format!("CreatePseudoConsole hr=0x{:08x}", hr as u32));
    }
    Ok(hpc)
}

pub fn resize_pc(hpc: HPCON, cols: i16, rows: i16) -> i32 {
    // SAFETY: `hpc` is an open pseudoconsole.
    unsafe { ResizePseudoConsole(hpc, coord(cols, rows)) }
}

pub fn close_pc(hpc: HPCON) {
    // SAFETY: `hpc` is open and closed once by the caller's contract.
    unsafe { ClosePseudoConsole(hpc) }
}

/// A job that allows breakaway, as the terminal makes for each pane.
pub fn new_job() -> Result<Owned, String> {
    // SAFETY: an unnamed job with default security.
    let job = Owned::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })
        .ok_or_else(|| format!("CreateJobObjectW error {}", last_error()))?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: `limits` is the structure the class names, with its size.
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!("SetInformationJobObject error {}", last_error()));
    }
    Ok(job)
}

pub struct Started {
    pub process: Owned,
    pub pid: u32,
    pub job: Owned,
}

/// Starts `command_line` suspended, attached to `hpc` when given (else with
/// `flags` such as CREATE_NO_WINDOW), in a new job, then resumes it.
pub fn start(command_line: &str, hpc: Option<HPCON>, flags: u32) -> Result<Started, String> {
    let mut size = 0usize;
    let mut attr_buf: Vec<u64> = Vec::new();
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    let mut creation = CREATE_SUSPENDED | flags;
    if let Some(hpc) = hpc {
        // SAFETY: a null list asks for the size.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        attr_buf = vec![0u64; size.div_ceil(8) + 1];
        let list = attr_buf.as_mut_ptr().cast();
        // SAFETY: the buffer holds `size` bytes.
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
            return Err(format!(
                "InitializeProcThreadAttributeList error {}",
                last_error()
            ));
        }
        // SAFETY: the pseudoconsole attribute's value is the HPCON itself.
        if unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const c_void,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(format!("UpdateProcThreadAttribute error {}", last_error()));
        }
        startup.lpAttributeList = list;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        creation |= EXTENDED_STARTUPINFO_PRESENT;
    }
    let mut cmd = wide(command_line);
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every string is NUL-terminated; the command line is mutable;
    // `startup` is initialised as `creation` says.
    let ok = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            creation,
            std::ptr::null(),
            std::ptr::null(),
            &startup.StartupInfo,
            &mut info,
        )
    };
    let err = last_error();
    if hpc.is_some() {
        // SAFETY: the list was initialised above and is deleted once.
        unsafe { DeleteProcThreadAttributeList(attr_buf.as_mut_ptr().cast()) };
    }
    if ok == 0 {
        return Err(format!("CreateProcessW `{command_line}` error {err}"));
    }
    let process = Owned(info.hProcess);
    let thread = Owned(info.hThread);
    let job = new_job()?;
    // SAFETY: both handles are open.
    if unsafe { AssignProcessToJobObject(job.raw(), process.raw()) } == 0 {
        eprintln!("AssignProcessToJobObject error {}", last_error());
    }
    // SAFETY: the first thread, created suspended.
    unsafe { ResumeThread(thread.raw()) };
    Ok(Started {
        process,
        pid: info.dwProcessId,
        job,
    })
}

/// Runs `f` with the raw handle, for clarity at call sites.
pub fn raw(h: &Owned) -> HANDLE {
    h.raw()
}
