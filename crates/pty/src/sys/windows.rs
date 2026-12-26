//! Windows ConPTY (renderer spec section 8.3). Allowed to use `unsafe`.
//!
//! - Pseudoconsole: the bundled `conpty.dll` (`ConptyCreatePseudoConsole`
//!   and friends), loaded with `LoadLibraryExW` by full path from the
//!   executable's directory (never through the DLL search path) when it and
//!   `OpenConsole.exe` are present; else the inbox kernel32 API (ADR 0110).
//!   Flags: none inbox; `PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES` bundled.
//! - Pipes: two named pipes (`winpipe::pipe_pair`: random names, one
//!   instance each, for this account alone, not inheritable), so that a
//!   pane's reads and writes can be paused (`wingate.rs`) and its ends
//!   handed to another process. Our ends are overlapped server ends; the
//!   pseudoconsole gets synchronous client ends, which it duplicates, so
//!   ours are closed right after `CreatePseudoConsole` (Microsoft Learn,
//!   "Creating a Pseudoconsole session").
//! - A pane started in a pane host (`hosted.rs`): the host runs this same
//!   spawn; here only the handles it duplicated into this process are
//!   held, and resize and close go to the host. `Control` and `Child`
//!   carry either kind.
//! - Process: `CreateProcessW` with `STARTUPINFOEXW` carrying
//!   `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, `EXTENDED_STARTUPINFO_PRESENT |
//!   CREATE_UNICODE_ENVIRONMENT`, `bInheritHandles = FALSE`, an environment
//!   block built from the `Command` only, the program looked up on the
//!   child's `PATH` by us, and a C-runtime-quoted command line
//!   (`winargs`). The process is created suspended, put in a job object of
//!   its own (`winproc::register`) and only then resumed, so everything it
//!   starts is in that job unless it leaves on purpose; a close with a
//!   grace ends what is left in it.
//! - Ctrl+C: a process started with `CREATE_NEW_PROCESS_GROUP` ignores
//!   Ctrl+C, and "this attribute of ignoring or processing CTRL+C is
//!   inherited by child processes" (Microsoft Learn,
//!   "SetConsoleCtrlHandler" and "Process Creation Flags"). The session
//!   daemon is started that way, so without more every program of
//!   its panes that leaves Ctrl+C to the system (`ping`, most command-line
//!   tools) would never be stopped by it. Before the first program is
//!   created, this process therefore sets itself back to processing Ctrl+C
//!   (`SetConsoleCtrlHandler(NULL, FALSE)`), once: its children start with
//!   the system's own behaviour. A process without a console of its own
//!   (the service, the window app) gets no Ctrl+C either way.
//! - Standard handles: `STARTF_USESTDHANDLES` with all three handles NULL.
//!   Without the flag, a console child of a process whose own standard
//!   handles are redirected (a GUI-subsystem build started with pipes, a
//!   test runner, CI) can keep those redirected handles and write past the
//!   pseudoconsole (reported in the wild, for example the Wine bug 58967
//!   and Vim pull request 19589; not stated on Microsoft Learn). With the
//!   flag, Microsoft Learn ("GetStdHandle", section "Attach/detach
//!   behavior", read 2026-11-16) documents the outcome: "If the existing
//!   value of the standard handle is NULL [...] the handle is replaced with
//!   a console handle", i.e. the pseudoconsole's. Unverified until the
//!   Windows CI run (`crates/pty/tests/windows.rs`,
//!   `child_stdio_attaches_to_the_pseudoconsole`).
//! - Exit: `Child::wait` waits on the process handle, then releases and
//!   closes the pseudoconsole while the reader keeps draining, so the output
//!   pipe reaches EOF. `ReleasePseudoConsole` (`HRESULT (HPCON)`, Windows 11
//!   24H2 build 26100+, Microsoft Learn) is looked up at run time, never
//!   linked. `ClosePseudoConsole` sends `CTRL_CLOSE_EVENT` to clients still
//!   attached (grandchildren the program left behind) and, before 24H2,
//!   waits until they are gone and the output is drained; the reader is on
//!   another thread, so that wait ends (Microsoft Learn,
//!   "ClosePseudoConsole", Remarks). On every build the output pipe then
//!   breaks, which the reader reports as EOF. `terminate` (and dropping the
//!   control) closes the pseudoconsole on a short-lived thread for the same
//!   reason.

#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::core::HRESULT;

use super::hosted::HostLink;
use super::winargs;
use super::wingate::OvPipe;
use super::winpipe::{Direction, pipe_pair};
use crate::{ConptySource, ExitStatus, PtyBackend, PtyError, SpawnOptions, WinSize};

/// From the ConPTY package's `conpty.h` (not on Microsoft Learn): measure
/// glyph widths by grapheme cluster, as vt-core does. Unverified until the
/// owner's Windows checklist.
const PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES: u32 = 0x08;

type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type CloseFn = unsafe extern "system" fn(HPCON);
type ReleaseFn = unsafe extern "system" fn(HPCON) -> HRESULT;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A loaded `conpty.dll`, freed on drop.
#[derive(Debug)]
struct Module(HMODULE);

// SAFETY: an HMODULE is a process-wide value, not tied to the loading
// thread; `FreeLibrary` may be called from any thread.
unsafe impl Send for Module {}
// SAFETY: as above; the handle is never mutated after loading.
unsafe impl Sync for Module {}

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful `LoadLibraryExW` and is
        // freed exactly once, after the last pseudoconsole using it closed
        // (the `Api` holding it outlives every call through its pointers).
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

/// The ConPTY entry points in use.
struct Api {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
    release: Option<ReleaseFn>,
    flags: u32,
    backend: PtyBackend,
    // Declared last: dropped after nothing can call through the pointers.
    _module: Option<Module>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("backend", &self.backend)
            .field("release", &self.release.is_some())
            .finish_non_exhaustive()
    }
}

fn to_wide_nul(s: &OsStr) -> io::Result<Vec<u16>> {
    winargs::wide_nul(&s.encode_wide().collect::<Vec<u16>>())
}

/// Looks up an export of `module`.
///
/// # Safety
/// `F` must be the function pointer type matching the export's real
/// signature.
unsafe fn export<F: Copy>(module: HMODULE, name: &'static [u8]) -> Option<F> {
    debug_assert_eq!(name.last(), Some(&0));
    // SAFETY: `name` is NUL-terminated; `module` is a loaded module.
    let proc = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    debug_assert_eq!(size_of::<F>(), size_of_val(&proc));
    // SAFETY: both are plain function pointers of the same size; the caller
    // guarantees the signature.
    Some(unsafe { std::mem::transmute_copy::<_, F>(&proc) })
}

impl Api {
    fn inbox() -> Self {
        // `ReleasePseudoConsole` exists in kernel32 only from Windows 11
        // 24H2 (ADR 0110), so it is looked up at run time.
        let kernel32 = to_wide_nul(OsStr::new("kernel32.dll")).unwrap_or_default();
        // SAFETY: kernel32 is loaded in every process; the name is
        // NUL-terminated.
        let module = unsafe { GetModuleHandleW(kernel32.as_ptr()) };
        let release = if module.is_null() {
            None
        } else {
            // SAFETY: `HRESULT ReleasePseudoConsole(HPCON)` (Microsoft Learn).
            unsafe { export::<ReleaseFn>(module, b"ReleasePseudoConsole\0") }
        };
        Self {
            create: CreatePseudoConsole,
            resize: ResizePseudoConsole,
            close: ClosePseudoConsole,
            release,
            flags: 0,
            backend: PtyBackend::ConptyInbox,
            _module: None,
        }
    }

    /// Loads `dir\conpty.dll` by full path. `OpenConsole.exe`, which the
    /// DLL starts, must sit next to it.
    fn bundled(dir: &Path) -> io::Result<Self> {
        let dll = dir.join("conpty.dll");
        if !dll.is_file() || !dir.join("OpenConsole.exe").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no conpty.dll and OpenConsole.exe in {}", dir.display()),
            ));
        }
        let dll = std::path::absolute(&dll)?;
        let path = to_wide_nul(dll.as_os_str())?;
        // SAFETY: `path` is an absolute, NUL-terminated path. The flags
        // restrict the DLL's own dependencies to its directory and
        // System32; the DLL search path (current directory, PATH) is never
        // consulted.
        let handle = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let module = Module(handle);
        // SAFETY: the package's `Conpty*` exports have the signatures of
        // the kernel32 functions they mirror (the package's `conpty.h`).
        let (create, resize, close, release) = unsafe {
            (
                export::<CreateFn>(handle, b"ConptyCreatePseudoConsole\0"),
                export::<ResizeFn>(handle, b"ConptyResizePseudoConsole\0"),
                export::<CloseFn>(handle, b"ConptyClosePseudoConsole\0"),
                export::<ReleaseFn>(handle, b"ConptyReleasePseudoConsole\0"),
            )
        };
        let (Some(create), Some(resize), Some(close)) = (create, resize, close) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "conpty.dll lacks the ConptyCreatePseudoConsole family of exports",
            ));
        };
        Ok(Self {
            create,
            resize,
            close,
            release,
            flags: PSEUDOCONSOLE_GLYPH_WIDTH_GRAPHEMES,
            backend: PtyBackend::ConptyBundled,
            _module: Some(module),
        })
    }

    fn select(source: &ConptySource) -> io::Result<Self> {
        match source {
            ConptySource::Inbox => Ok(Self::inbox()),
            ConptySource::Bundled(dir) => Self::bundled(dir),
            ConptySource::Auto => {
                let dir = std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(Path::to_path_buf));
                Ok(dir
                    .and_then(|dir| Self::bundled(&dir).ok())
                    .unwrap_or_else(Self::inbox))
            }
        }
    }
}

/// A pseudoconsole shared by the control and the child handle.
#[derive(Debug)]
pub(crate) struct Console {
    hpc: Mutex<Option<HPCON>>,
    api: Api,
}

impl Console {
    fn resize(&self, size: WinSize) -> io::Result<()> {
        let hpc = lock(&self.hpc);
        let Some(hpc) = *hpc else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the pseudoconsole has been closed",
            ));
        };
        // SAFETY: `hpc` is open (it is removed from the mutex before it is
        // closed, and we hold the mutex).
        let hr = unsafe { (self.api.resize)(hpc, coord(size)) };
        if hr < 0 {
            return Err(winargs::hresult_error(hr));
        }
        Ok(())
    }

    /// Closes the pseudoconsole if still open; with `release`, first lets
    /// it end on its own once its clients are gone. May block until the
    /// output pipe is drained on older builds.
    pub(crate) fn close(&self, release: bool) {
        let Some(hpc) = lock(&self.hpc).take() else {
            return;
        };
        if release && let Some(release) = self.api.release {
            // SAFETY: `hpc` is open and owned by us alone now.
            unsafe {
                release(hpc);
            }
        }
        // SAFETY: `hpc` is open, taken out of the mutex, so closed once.
        unsafe { (self.api.close)(hpc) }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.close(false);
    }
}

fn coord(size: WinSize) -> COORD {
    let clamp = |v: u16| v.clamp(1, i16::MAX.cast_unsigned()).cast_signed();
    COORD {
        X: clamp(size.cols),
        Y: clamp(size.rows),
    }
}

/// Output: our (server) end of the pipe ConPTY writes to. The end of
/// output (the pseudoconsole gone) reads as 0.
#[derive(Debug)]
pub(crate) struct Reader {
    pub(crate) io: OvPipe,
}

impl Reader {
    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io.read(buf)
    }
}

/// Input: our (server) end of the pipe ConPTY reads from.
#[derive(Debug)]
pub(crate) struct Writer {
    pub(crate) io: OvPipe,
}

impl Writer {
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io.write(buf)
    }

    /// The console echoes typed keys only inside a line-mode read, so
    /// nothing is marked here: always `None`.
    pub(crate) fn echo_modes(&self) -> Option<crate::EchoModes> {
        None
    }

    /// Always `None` (see [`Writer::echo_modes`]).
    pub(crate) fn unread_output(&self) -> Option<u32> {
        None
    }
}

/// Where a pane's pseudoconsole is.
#[derive(Debug)]
pub(crate) enum Control {
    /// In this process (no pane host).
    Local(Arc<Console>),
    /// In a pane host, reached through its control pipe.
    Hosted(Arc<HostLink>),
}

impl Control {
    pub(crate) fn resize(&self, size: WinSize) -> Result<(), PtyError> {
        match self {
            Self::Local(console) => console.resize(size).map_err(PtyError::Io),
            Self::Hosted(link) => link.resize(size),
        }
    }

    pub(crate) fn terminate(&self) {
        let console = match self {
            Self::Local(console) => console,
            Self::Hosted(link) => {
                link.terminate();
                return;
            }
        };
        if lock(&console.hpc).is_none() {
            return;
        }
        // Closing ends the clients; it may block until the output is
        // drained, so it never runs on the caller's (UI) thread.
        let closer = Arc::clone(console);
        let spawned = std::thread::Builder::new()
            .name("conpty-close".into())
            .spawn(move || closer.close(false));
        if spawned.is_err() {
            console.close(false);
        }
    }

    pub(crate) fn backend(&self) -> PtyBackend {
        match self {
            Self::Local(console) => console.api.backend,
            Self::Hosted(link) => link.backend(),
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Debug)]
pub(crate) struct Child {
    pub(crate) process: OwnedHandle,
    pub(crate) id: u32,
    /// The pseudoconsole to close once the program exits; `None` for a
    /// pane in a pane host, which closes it itself.
    pub(crate) console: Option<Arc<Console>>,
    pub(crate) status: Option<ExitStatus>,
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus, PtyError> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        // SAFETY: the process handle is owned by `self` and open.
        let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle(), INFINITE) };
        if waited != WAIT_OBJECT_0 {
            return Err(PtyError::Io(io::Error::last_os_error()));
        }
        let mut code = 0u32;
        // SAFETY: as above; `code` is a valid out pointer.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(PtyError::Io(io::Error::last_os_error()));
        }
        // The program is gone: end the pseudoconsole so the output pipe
        // reaches EOF once the reader has drained it (a pane host does
        // this for its own pane).
        if let Some(console) = &self.console {
            console.close(true);
        }
        let status = ExitStatus {
            code: Some(code.cast_signed()),
            signal: None,
        };
        self.status = Some(status);
        Ok(status)
    }
}

/// A `PROC_THREAD_ATTRIBUTE_LIST` in a buffer we own, deleted on drop.
struct AttributeList {
    buf: Vec<u64>,
}

impl AttributeList {
    fn with_pseudoconsole(hpc: HPCON) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a null list with a size pointer asks for the required
        // size (the call fails with ERROR_INSUFFICIENT_BUFFER by design).
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = Self {
            buf: vec![0u64; size.div_ceil(size_of::<u64>())],
        };
        // SAFETY: the buffer is at least `size` bytes and 8-byte aligned.
        if unsafe { InitializeProcThreadAttributeList(list.ptr(), 1, 0, &mut size) } == 0 {
            // Not initialised: nothing to delete.
            list.buf = Vec::new();
            return Err(io::Error::last_os_error());
        }
        // SAFETY: for PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE the value is the
        // HPCON itself, with size `sizeof(HPCON)` (Microsoft Learn,
        // "Creating a Pseudoconsole session"); the list was initialised for
        // one attribute.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list.ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const c_void,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            // SAFETY: the list was initialised and is deleted once.
            unsafe { DeleteProcThreadAttributeList(self.ptr()) }
        }
    }
}

/// Environment, program path, command line and directory, all as
/// NUL-terminated UTF-16.
pub(crate) struct Launch {
    application: Vec<u16>,
    command_line: Vec<u16>,
    environment: Vec<u16>,
    cwd: Option<Vec<u16>>,
}

/// The full path of the command interpreter, in the folder the system names
/// itself: `ComSpec`, `SystemRoot` and `PATH` are the caller's to change.
fn command_interpreter() -> io::Result<Vec<u16>> {
    let mut buf = vec![0u16; 260];
    loop {
        let room = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `buf` is valid for `room` units and alive for the call.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), room) } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        // Without enough room, `n` is the size to come back with.
        if n < buf.len() {
            buf.truncate(n);
            buf.extend(r"\cmd.exe".encode_utf16());
            return Ok(buf);
        }
        buf.resize(n + 1, 0);
    }
}

/// The file that `name`, a bare program name, starts in a pane whose `PATH`
/// is `path`: the lookup of the pane's start itself, for those who say
/// beforehand what will run. `None`: no such program, or not a bare name.
#[must_use]
pub fn find_program(name: &OsStr, path: &OsStr) -> Option<PathBuf> {
    let name = winargs::wide(name);
    if winargs::is_path(&name) {
        return None;
    }
    winargs::resolve_program(&name, Some(&winargs::wide(path)), is_file)
        .map(|p| PathBuf::from(OsString::from_wide(&p)))
}

fn is_file(path: &[u16]) -> bool {
    PathBuf::from(OsString::from_wide(path)).is_file()
}

/// What to start: the application and its command line. A command script
/// (`.cmd`, `.bat`) is run by the command interpreter, with a line made for
/// it ([`winargs::script_command_line`]) or not at all. `CreateProcessW`
/// would take the script itself and put the interpreter before a line made
/// for other programs, in which an argument can run a command.
fn image(
    program: &[u16],
    application: Vec<u16>,
    args: &[Vec<u16>],
) -> io::Result<(Vec<u16>, Vec<u16>)> {
    if !winargs::is_command_script(&application) {
        let line = winargs::command_line(program, args)?;
        return Ok((application, line));
    }
    // From our folder, as the system finds a program given by a relative
    // path: the interpreter starts in the pane's folder.
    let script = std::path::absolute(OsString::from_wide(&application))?;
    // The interpreter would start, say so in a pane and end at once.
    if !script.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the command script does not exist",
        ));
    }
    let cmd = command_interpreter()?;
    let line = winargs::script_command_line(&cmd, &winargs::wide(script.as_os_str()), args)?;
    Ok((cmd, line))
}

pub(crate) fn prepare(command: &crate::Command) -> io::Result<Launch> {
    let inherited: Vec<(Vec<u16>, Vec<u16>)> = if command.inherit_env {
        std::env::vars_os()
            .map(|(k, v)| (winargs::wide(&k), winargs::wide(&v)))
            .collect()
    } else {
        Vec::new()
    };
    let changes: Vec<(Vec<u16>, Option<Vec<u16>>)> = command
        .env
        .iter()
        .map(|(k, v)| (winargs::wide(k), v.as_deref().map(winargs::wide)))
        .collect();
    let vars = winargs::environment(inherited, &changes)?;

    let program = winargs::wide(&command.program);
    if program.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty program name",
        ));
    }
    let our_path = std::env::var_os("PATH").map(|p| winargs::wide(&p));
    let path = winargs::lookup(&vars, "PATH").or(our_path.as_deref());
    let Some(application) = winargs::resolve_program(&program, path, is_file) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "program not found on PATH",
        ));
    };
    let args: Vec<Vec<u16>> = command.args.iter().map(|a| winargs::wide(a)).collect();
    let (application, command_line) = image(&program, application, &args)?;
    Ok(Launch {
        command_line,
        application: winargs::wide_nul(&application)?,
        environment: winargs::environment_block(&vars),
        cwd: command
            .cwd
            .as_ref()
            .map(|d| winargs::wide_nul(&winargs::wide(d.as_os_str())))
            .transpose()?,
    })
}

pub(crate) fn spawn(options: &SpawnOptions) -> Result<crate::Pty, PtyError> {
    let command = &options.command;
    let spawn_error = |source| PtyError::Spawn {
        program: command.program.clone(),
        source,
    };
    // Argument and environment errors are the caller's: report them before
    // creating anything.
    let mut launch = prepare(command).map_err(spawn_error)?;

    let api = Api::select(&options.conpty).map_err(PtyError::Open)?;
    let input = pipe_pair(Direction::Input).map_err(PtyError::Open)?;
    let output = pipe_pair(Direction::Output).map_err(PtyError::Open)?;
    let (input_read, input_write) = (input.client, input.server);
    let (output_read, output_write) = (output.server, output.client);
    let reader = OvPipe::new(output_read).map_err(PtyError::Open)?;
    let writer = OvPipe::new(input_write).map_err(PtyError::Open)?;
    let mut hpc: HPCON = 0;
    // SAFETY: both handles are open pipe ends we own; `hpc` is a valid out
    // pointer. ConPTY duplicates the handles it keeps.
    let hr = unsafe {
        (api.create)(
            coord(options.size),
            input_read.as_raw_handle(),
            output_write.as_raw_handle(),
            api.flags,
            &mut hpc,
        )
    };
    drop(input_read);
    drop(output_write);
    if hr < 0 {
        return Err(PtyError::Open(winargs::hresult_error(hr)));
    }
    let console = Arc::new(Console {
        hpc: Mutex::new(Some(hpc)),
        api,
    });

    let created = create_process(&mut launch, hpc);
    let (process, id) = match created {
        Ok(created) => created,
        Err(e) => {
            // Drop our read end first so a pseudoconsole that is writing
            // its first frame fails instead of blocking the close.
            drop(reader);
            drop(console);
            return Err(spawn_error(e));
        }
    };

    Ok(crate::Pty {
        reader: crate::PtyReader {
            inner: Reader { io: reader },
        },
        writer: crate::PtyWriter {
            inner: Writer { io: writer },
        },
        control: crate::PtyControl {
            inner: Control::Local(Arc::clone(&console)),
        },
        child: crate::Child {
            inner: Child {
                process,
                id,
                console: Some(console),
                status: None,
            },
        },
    })
}

/// Sets this process back to processing Ctrl+C, once, so the programs it
/// starts do not inherit "ignore Ctrl+C" from it (module docs).
fn children_get_ctrl_c() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: no handler routine is passed (NULL), only the flag of
        // this process is changed; the call takes no pointer of ours.
        unsafe { SetConsoleCtrlHandler(None, 0) };
    });
}

fn create_process(launch: &mut Launch, hpc: HPCON) -> io::Result<(OwnedHandle, u32)> {
    children_get_ctrl_c();
    let mut attributes = AttributeList::with_pseudoconsole(hpc)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(u32::MAX);
    startup.lpAttributeList = attributes.ptr();
    // NULL standard handles with STARTF_USESTDHANDLES: the child's console
    // initialisation replaces them with the pseudoconsole's handles, and
    // our own (possibly redirected) handles never reach it (module docs).
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = std::ptr::null_mut();
    startup.StartupInfo.hStdOutput = std::ptr::null_mut();
    startup.StartupInfo.hStdError = std::ptr::null_mut();
    let mut info = PROCESS_INFORMATION::default();
    let cwd = launch.cwd.as_ref().map_or(std::ptr::null(), |d| d.as_ptr());
    // SAFETY: every string is NUL-terminated and outlives the call; the
    // command line buffer is mutable as CreateProcessW requires; the
    // environment block is UTF-16 with the double-NUL terminator, matching
    // CREATE_UNICODE_ENVIRONMENT; `startup` is a STARTUPINFOEXW with its
    // size set and an initialised attribute list, matching
    // EXTENDED_STARTUPINFO_PRESENT; bInheritHandles is FALSE and the
    // standard handles are NULL, so no handle reaches the child except
    // through the pseudoconsole attribute.
    let ok = unsafe {
        CreateProcessW(
            launch.application.as_ptr(),
            launch.command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            launch.environment.as_ptr().cast(),
            cwd,
            &startup.StartupInfo,
            &mut info,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: on success both handles are open and ours to close.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    drop(attributes);
    // The pane's job is joined before the program runs (module docs).
    super::winproc::register(info.dwProcessId, &process);
    // SAFETY: `thread` is the open handle of the program's first thread,
    // which was created suspended.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        let e = io::Error::last_os_error();
        // SAFETY: `process` is open and ours; a program that cannot run is
        // ended rather than left suspended.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(e);
    }
    drop(thread);
    Ok((process, info.dwProcessId))
}

// ------------------------------------------------------- program running

/// Whether the process `pid` (a pane's shell) has a descendant process
/// running: the "program running" test of the close confirmation on
/// Windows (daily-driver spec 3.5). `None` when the snapshot fails.
///
/// A Toolhelp process snapshot (Microsoft Learn,
/// "CreateToolhelp32Snapshot", "Process32FirstW", "Process32NextW",
/// "PROCESSENTRY32W"; tlhelp32.h) lists every process with its parent's id
/// (`th32ParentProcessID`); the processes whose parent chain reaches `pid`
/// are its descendants. The pseudoconsole's host (conhost / OpenConsole) is
/// started by the terminal, not by the shell, so it is not one of them.
///
/// Chosen over `GetConsoleProcessList` (the console's attached processes),
/// which needs the calling process attached to that console: a terminal
/// hosting many pseudoconsoles would have to `AttachConsole` to each one
/// in turn. Known limit (our choice, the safe direction): parent ids are
/// not unique over time, so a process whose original parent exited and
/// whose id was reused by the shell counts as the shell's child, and the
/// window asks once too often. Background jobs count as running.
pub(crate) fn has_descendants(pid: u32) -> Option<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: no pointers are passed; the returned handle is checked and
    // closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return None;
    }
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    // SAFETY: an all-zero PROCESSENTRY32W is a valid value of the plain C
    // struct; `dwSize` is set as the API requires before the first call.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: `snap` is a live snapshot handle and `entry` a valid,
    // writable PROCESSENTRY32W with `dwSize` set.
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) } != 0;
    while ok {
        pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as for Process32FirstW.
        ok = unsafe { Process32NextW(snap, &mut entry) } != 0;
    }
    // SAFETY: `snap` is a handle we own and close once.
    unsafe { CloseHandle(snap) };
    if pairs.is_empty() {
        return None;
    }
    Some(descends_from(&pairs, pid))
}

/// Whether any process of `pairs` (`(pid, parent pid)`) other than `root`
/// has `root` on its parent chain. Chains are followed at most
/// `pairs.len()` steps, so a cycle (reused ids) cannot loop.
pub(crate) fn descends_from(pairs: &[(u32, u32)], root: u32) -> bool {
    let parent = |p: u32| pairs.iter().find(|(id, _)| *id == p).map(|(_, pp)| *pp);
    pairs.iter().any(|&(id, first)| {
        if id == root || id == 0 {
            return false;
        }
        let mut p = first;
        for _ in 0..pairs.len() {
            if p == root {
                return true;
            }
            if p == 0 {
                return false;
            }
            match parent(p) {
                Some(next) if next != p => p = next,
                _ => return false,
            }
        }
        false
    })
}

#[cfg(test)]
mod descendant_tests {
    use super::*;

    #[test]
    fn descendants_follow_parent_chains() {
        // 4 is the shell; 10 its child, 11 a grandchild; 5 a sibling.
        let pairs = [(1, 0), (4, 1), (5, 1), (10, 4), (11, 10), (20, 5)];
        assert!(descends_from(&pairs, 4));
        assert!(!descends_from(&pairs[..3], 4), "no children");
        // A cycle from reused ids terminates.
        assert!(!descends_from(&[(7, 8), (8, 7), (4, 1)], 4));
    }

    /// Prints what the check sees for this test process (Windows CI): a
    /// spawned `cmd /c ping` is a child while it runs.
    #[test]
    fn observation_of_the_toolhelp_check() {
        let me = std::process::id();
        println!("has_descendants(self) before = {:?}", has_descendants(me));
        let child = std::process::Command::new("cmd")
            .args(["/c", "ping", "-n", "3", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn();
        if let Ok(mut c) = child {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let seen = has_descendants(me);
            println!("has_descendants(self) with a child = {seen:?}");
            assert_eq!(seen, Some(true));
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
