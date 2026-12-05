//! Windows: a pane kept by a pane host process, one per pane. Allowed to
//! use `unsafe`; every block carries its argument.
//!
//! A pseudoconsole lives only as long as the process that made it, and it
//! cannot be given to another process (a run on a Windows runner: the
//! program ended 2 ms after its pseudoconsole's maker was killed, 10 ms
//! after it exited without closing it). So that a pane outlives the
//! process that shows it (a live upgrade of the daemon, a window's pane
//! that becomes a session's), a small host process per pane makes the
//! pseudoconsole and keeps it; the process that shows the pane (its
//! holder) holds the data pipes and the program's process and job, which
//! the host duplicated into it, and gives orders (resize, close, arm)
//! over the host's control pipe (`crate::hostwire`). Output and input
//! pass between the pseudoconsole and the holder with no extra hop.
//!
//! - [`spawn_hosted`] starts a host found only beside the running program
//!   (its folder, or the folder of this build inside it), never through
//!   `PATH` or the current folder, so a program planted in a folder
//!   searched for programs cannot become a pane host and see a pane's
//!   input. Without a host program (tests, development builds, or the
//!   switch [`host_switch_variable`] set to `off`) the pane starts in this
//!   process as [`crate::spawn`] starts it, on the same pausable pipes;
//!   handing it over then fails with "the pane host program is missing".
//! - [`crate::PtyControl::handover`] arms the host with a fresh secret and
//!   returns the claim; another process takes the pane with it
//!   ([`crate::handover::adopt`], [`claim`]): the host checks the secret
//!   (once, in constant time) and duplicates the handles into it.
//! - The host itself runs [`HostPane`] (the pane host program).
//!
//! What a pane does when a process goes:
//! - The host dies: the pseudoconsole ends with it, the program ends, the
//!   holder reads the end of output and the program's exit (through its
//!   own process handle): the pane ends as any pane whose program exits.
//! - The holder dies without having armed the host: the host closes the
//!   pseudoconsole (and ends the job if the program is still there after
//!   a grace), then exits. Armed: the host waits for the claim until the
//!   arm's deadline, then does the same.
//! - The program exits: the host closes the pseudoconsole as
//!   `Child::wait` does for a pane of this process, and exits (after a
//!   pending claim, if the host is armed).

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CreateProcessW, DETACHED_PROCESS, GetCurrentProcessId,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use super::windows::{Child, Control, Reader, Writer};
use super::wingate::OvPipe;
use super::winpipe::{
    self, INPUT_RIGHTS, JOB_RIGHTS, OUTPUT_RIGHTS, PROCESS_RIGHTS, PipeConn, Taken,
};
use super::{winargs, winproc};
use crate::hostwire::{self, ConptyMsg, Handles, HostClaim, HostMsg, SpawnMsg, TOKEN_LEN, Token};
use crate::{Command, ConptySource, Pty, PtyBackend, PtyError, SpawnOptions, WinSize};

/// What a pane is handed to another process with on Windows: a claim on
/// its host, armed for the receiver.
#[derive(Debug)]
pub struct PtyHandover {
    /// The claim.
    pub claim: HostClaim,
    /// The pane's program's process id.
    pub pid: u32,
}

/// The handles a claim gives: the pane's output and input, its program's
/// process and job, and the connection to its host that the claimant now
/// holds (dropping it without arming the host again ends the pane).
#[derive(Debug)]
pub struct Claimed {
    /// The read end of the program's output.
    pub reader: OwnedHandle,
    /// The write end of the program's input.
    pub writer: OwnedHandle,
    /// The program's process.
    pub process: OwnedHandle,
    /// The program's job; `None` when the host could not make one.
    pub job: Option<OwnedHandle>,
    /// The program's process id.
    pub child_pid: u32,
    /// Whether the host uses the bundled pseudoconsole.
    pub bundled: bool,
    /// The connection to the host.
    pub control: HostConnection,
}

/// A holder's connection to a pane host's control pipe.
#[derive(Debug)]
pub struct HostConnection {
    conn: PipeConn,
    host_pid: u32,
    pipe: String,
}

impl HostConnection {
    /// The host's process id.
    #[must_use]
    pub fn host_pid(&self) -> u32 {
        self.host_pid
    }
}

const MISSING: &str = "the pane host program is missing";

/// How long an armed host waits for the claim: the time a live upgrade
/// gives one step.
pub const ARM_MS: u32 = 30_000;

/// How long a new host may take to open its control pipe.
const HOST_START: Duration = Duration::from_secs(10);
/// How long a host may take to start the program and answer.
const OPEN_ANSWER: Duration = Duration::from_secs(30);
/// How long a host may take to take one frame or answer an arm or claim.
const FRAME: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn other(text: impl Into<String>) -> io::Error {
    io::Error::other(text.into())
}

// -------------------------------------------------------------- finding

/// The environment variable that turns pane hosts off when set to `off`
/// (the panes then start in this process): `<PREFIX>_PANE_HOST`. No other
/// value has a meaning; in particular it never names a program.
#[must_use]
pub fn host_switch_variable() -> String {
    format!("{}_PANE_HOST", crabitty_brand::ENV_PREFIX)
}

fn hosts_turned_off() -> bool {
    std::env::var_os(host_switch_variable()).is_some_and(|v| v.eq_ignore_ascii_case("off"))
}

/// The pane host program for this process: beside the running program,
/// else in the folder of this build beside it (where the installer puts
/// helper programs). `None` when there is none.
#[must_use]
pub fn host_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = format!(
        "{}{}",
        crabitty_brand::PANE_HOST_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    [dir.to_path_buf(), dir.join(crabitty_brand::BUILD_ID)]
        .into_iter()
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
}

// ------------------------------------------------------------ the holder

/// A holder's side of a hosted pane, inside its `Control`.
#[derive(Debug)]
pub(crate) struct HostLink {
    conn: Mutex<Option<PipeConn>>,
    host_pid: u32,
    pipe: String,
    child_pid: u32,
    /// A handle of the program: `child_pid` names no other process while
    /// the link lives, and a hand-over forgets the program's entry of the
    /// registry by it (`winproc::forget`).
    process: OwnedHandle,
    backend: PtyBackend,
    released: AtomicBool,
}

impl HostLink {
    fn closed() -> PtyError {
        PtyError::Io(io::Error::new(
            io::ErrorKind::NotConnected,
            "the pane has been closed",
        ))
    }

    pub(crate) fn resize(&self, size: WinSize) -> Result<(), PtyError> {
        let conn = lock(&self.conn);
        let Some(conn) = conn.as_ref() else {
            return Err(Self::closed());
        };
        conn.write_frame(
            &HostMsg::Resize([size.cols, size.rows, size.pixel_width, size.pixel_height]),
            Some(FRAME),
        )
        .map_err(PtyError::Io)
    }

    /// Ends the pane (or, once released, only lets go of the host): never
    /// blocks the caller; idempotent.
    pub(crate) fn terminate(&self) {
        let Some(conn) = lock(&self.conn).take() else {
            return;
        };
        if self.released.load(Ordering::Acquire) {
            // Handed over: the host serves the claimant now; closing our
            // connection is all.
            drop(conn);
            return;
        }
        // Closing the connection alone ends the pane too (an unarmed
        // host whose holder goes closes its pane); the frame makes it
        // immediate. A host that does not take it within a moment is
        // dropped all the same.
        let _ = std::thread::Builder::new()
            .name("pane-host-close".into())
            .spawn(move || {
                let _ = conn.write_frame(&HostMsg::Close, Some(Duration::from_secs(1)));
            });
    }

    pub(crate) fn backend(&self) -> PtyBackend {
        self.backend
    }

    /// Arms the host with a fresh secret and returns the claim.
    fn arm(&self) -> Result<PtyHandover, PtyError> {
        let conn = lock(&self.conn);
        let Some(conn) = conn.as_ref() else {
            return Err(Self::closed());
        };
        let mut secret = [0u8; TOKEN_LEN];
        winpipe::random_bytes(&mut secret).map_err(PtyError::Io)?;
        let token = Token(secret);
        zeroize::Zeroize::zeroize(&mut secret);
        conn.write_frame(
            &HostMsg::Arm {
                token: token.clone(),
                deadline_ms: ARM_MS,
            },
            Some(FRAME),
        )
        .map_err(PtyError::Io)?;
        match conn.read_frame(Some(FRAME)).map_err(PtyError::Io)? {
            Some(HostMsg::Armed) => Ok(PtyHandover {
                claim: HostClaim {
                    host_pid: self.host_pid,
                    pipe: self.pipe.clone(),
                    token,
                    child_pid: self.child_pid,
                },
                pid: self.child_pid,
            }),
            Some(HostMsg::Failed(t)) => Err(PtyError::Io(other(format!(
                "the pane host refused the hand-over: {t}"
            )))),
            Some(_) => Err(PtyError::Io(other("the pane host answered out of turn"))),
            None => Err(PtyError::Io(other("the pane host has gone"))),
        }
    }
}

/// [`crate::PtyControl::handover`] on Windows: arms the pane's host and
/// returns the claim.
pub(crate) fn handover(c: &Control) -> Result<PtyHandover, PtyError> {
    match c {
        Control::Local(_) => Err(PtyError::Unsupported(MISSING)),
        Control::Hosted(link) => link.arm(),
    }
}

/// [`crate::PtyControl::release`] on Windows.
pub(crate) fn release(c: &Control) {
    if let Control::Hosted(link) = c {
        link.released.store(true, Ordering::Release);
        winproc::forget(link.child_pid, &link.process);
    }
}

fn spawn_msg(options: &SpawnOptions) -> io::Result<SpawnMsg> {
    let text = |s: &OsString, what: &str| {
        s.clone().into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the {what} is not valid Unicode"),
            )
        })
    };
    let c = &options.command;
    Ok(SpawnMsg {
        program: text(&c.program, "program name")?,
        args: c
            .args
            .iter()
            .map(|a| text(a, "argument"))
            .collect::<io::Result<_>>()?,
        cwd: c
            .cwd
            .as_ref()
            .map(|d| text(&d.clone().into_os_string(), "working folder"))
            .transpose()?,
        inherit_env: c.inherit_env,
        env: c
            .env
            .iter()
            .map(|(k, v)| -> io::Result<(String, Option<String>)> {
                Ok((
                    text(k, "environment name")?,
                    v.as_ref()
                        .map(|v| text(v, "environment value"))
                        .transpose()?,
                ))
            })
            .collect::<io::Result<_>>()?,
        size: [
            options.size.cols.max(1),
            options.size.rows.max(1),
            options.size.pixel_width,
            options.size.pixel_height,
        ],
        conpty: match &options.conpty {
            ConptySource::Auto => ConptyMsg::Auto,
            ConptySource::Inbox => ConptyMsg::Inbox,
            ConptySource::Bundled(d) => {
                ConptyMsg::Bundled(text(&d.clone().into_os_string(), "console folder")?)
            }
        },
    })
}

/// The [`SpawnOptions`] a host builds from an `Open` frame.
#[must_use]
pub fn spawn_options(m: &SpawnMsg) -> SpawnOptions {
    SpawnOptions {
        command: Command {
            program: m.program.clone().into(),
            args: m.args.iter().map(OsString::from).collect(),
            login: false,
            cwd: m.cwd.as_ref().map(PathBuf::from),
            inherit_env: m.inherit_env,
            env: m
                .env
                .iter()
                .map(|(k, v)| (OsString::from(k), v.as_ref().map(OsString::from)))
                .collect(),
        },
        size: WinSize {
            cols: m.size[0],
            rows: m.size[1],
            pixel_width: m.size[2],
            pixel_height: m.size[3],
        },
        conpty: match &m.conpty {
            ConptyMsg::Auto => ConptySource::Auto,
            ConptyMsg::Inbox => ConptySource::Inbox,
            ConptyMsg::Bundled(d) => ConptySource::Bundled(PathBuf::from(d)),
        },
    }
}

/// Starts `options.command` in a new pane host (found beside this
/// program only, module docs) and returns the pane as [`crate::spawn`]
/// does. Without a host program, or with hosts turned off, the pane
/// starts in this process.
pub fn spawn_hosted(options: &SpawnOptions) -> Result<Pty, PtyError> {
    if hosts_turned_off() {
        return crate::spawn(options);
    }
    match host_program() {
        Some(host) => spawn_hosted_at(options, &host),
        None => crate::spawn(options),
    }
}

/// [`spawn_hosted`] with the host program `host` (tests name the one the
/// build made).
pub fn spawn_hosted_at(options: &SpawnOptions, host: &Path) -> Result<Pty, PtyError> {
    let command = &options.command;
    let spawn_error = |source| PtyError::Spawn {
        program: command.program.clone(),
        source,
    };
    // The caller's mistakes are reported before anything starts, as the
    // spawn in this process does: the host inherits this environment and
    // folder, so it would find the same.
    super::windows::prepare(command).map_err(spawn_error)?;
    if let Some(cwd) = &command.cwd
        && !cwd.is_dir()
    {
        return Err(spawn_error(io::Error::new(
            io::ErrorKind::NotFound,
            "the working folder does not exist",
        )));
    }
    let msg = spawn_msg(options).map_err(spawn_error)?;
    let pipe = hostwire::control_pipe_name(
        crabitty_brand::DIR_NAME,
        &winpipe::account_sid().map_err(PtyError::Open)?,
        &winpipe::random_hex(16).map_err(PtyError::Open)?,
    );
    let (host_process, host_pid) = start_host(host, &pipe).map_err(PtyError::Open)?;
    match open(&host_process, host_pid, &pipe, msg) {
        Ok(pty) => Ok(pty),
        Err(e) => {
            // A host that did not hand its pane over never stays behind
            // (its pane, if any, ends with it).
            // SAFETY: our own handle of the host we started.
            unsafe { TerminateProcess(host_process.as_raw_handle(), 1) };
            Err(match e {
                OpenError::Refused(text) => spawn_error(other(text)),
                OpenError::Io(e) => PtyError::Open(e),
            })
        }
    }
}

/// Why a host did not open a pane.
enum OpenError {
    /// The host answered that it could not start the program.
    Refused(String),
    /// Anything else.
    Io(io::Error),
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Starts the host program, detached from any console (a Ctrl+C or a
/// closed console of ours never reaches it), outside our job where the
/// job allows it (so that it outlives us), with our environment and
/// folder and no handle of ours.
fn start_host(host: &Path, pipe: &str) -> io::Result<(OwnedHandle, u32)> {
    let program = winargs::wide(host.as_os_str());
    // SAFETY: no pointer is passed.
    let me = unsafe { GetCurrentProcessId() };
    let args: Vec<Vec<u16>> = ["--pipe", pipe, "--owner", &me.to_string()]
        .iter()
        .map(|a| a.encode_utf16().collect())
        .collect();
    let application = winargs::wide_nul(&program)?;
    // STARTF_USESTDHANDLES with the three standard handles left NULL: no
    // handle of ours (redirected or not) reaches the host.
    let startup = STARTUPINFOW {
        cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(u32::MAX),
        dwFlags: STARTF_USESTDHANDLES,
        ..STARTUPINFOW::default()
    };
    let mut last = None;
    for flags in [
        DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
        DETACHED_PROCESS,
    ] {
        let mut command_line = winargs::command_line(&program, &args)?;
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the strings are NUL-terminated and outlive the call; the
        // command line buffer is mutable as CreateProcessW requires; a null
        // environment and folder are ours; bInheritHandles is FALSE and the
        // standard handles are NULL, so no handle of ours reaches the host.
        let ok = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                std::ptr::null(),
                &raw const startup,
                &raw mut info,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            // A job that does not allow leaving refuses the first flags.
            let denied = e.raw_os_error() == Some(ERROR_ACCESS_DENIED.cast_signed());
            last = Some(e);
            if denied {
                continue;
            }
            break;
        }
        // SAFETY: on success both handles are open and ours to close.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        drop(thread);
        return Ok((process, info.dwProcessId));
    }
    Err(last.unwrap_or_else(|| other("the pane host did not start")))
}

/// Whether the process of `h` still runs.
fn alive(h: &OwnedHandle) -> bool {
    // SAFETY: an open process handle; a zero wait never blocks.
    unsafe { WaitForSingleObject(h.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// Connects to a new host, asks it to start the program and builds the
/// pane from the handles it gives.
fn open(host: &OwnedHandle, host_pid: u32, pipe: &str, spawn: SpawnMsg) -> Result<Pty, OpenError> {
    let conn = winpipe::connect(pipe, host_pid, HOST_START, &|| alive(host))?;
    let mut secret = [0u8; TOKEN_LEN];
    winpipe::random_bytes(&mut secret)?;
    let token = Token(secret);
    zeroize::Zeroize::zeroize(&mut secret);
    conn.write_frame(&HostMsg::Open { token, spawn }, Some(FRAME))?;
    match conn.read_frame(Some(OPEN_ANSWER))? {
        Some(HostMsg::Opened(h)) => {
            let taken = winpipe::take(&h)?;
            Ok(hosted_pty(
                HostConnection {
                    conn,
                    host_pid,
                    pipe: pipe.to_owned(),
                },
                taken,
                h.child_pid,
                h.bundled,
            )?)
        }
        Some(HostMsg::Failed(t)) => Err(OpenError::Refused(t)),
        Some(_) => Err(OpenError::Io(other("the pane host answered out of turn"))),
        None => Err(OpenError::Io(other(
            "the pane host ended before it started the program",
        ))),
    }
}

/// A [`Pty`] over handles a host gave this process.
fn hosted_pty(
    control: HostConnection,
    taken: Taken,
    child_pid: u32,
    bundled: bool,
) -> io::Result<Pty> {
    let Taken {
        reader,
        writer,
        process,
        job,
    } = taken;
    let for_child = process.try_clone()?;
    let for_link = process.try_clone()?;
    winproc::register_hosted(child_pid, process, job);
    Ok(Pty {
        reader: crate::PtyReader {
            inner: Reader {
                io: OvPipe::new(reader)?,
            },
        },
        writer: crate::PtyWriter {
            inner: Writer {
                io: OvPipe::new(writer)?,
            },
        },
        control: crate::PtyControl {
            inner: Control::Hosted(Arc::new(HostLink {
                conn: Mutex::new(Some(control.conn)),
                host_pid: control.host_pid,
                pipe: control.pipe,
                child_pid,
                process: for_link,
                backend: if bundled {
                    PtyBackend::ConptyBundled
                } else {
                    PtyBackend::ConptyInbox
                },
                released: AtomicBool::new(false),
            })),
        },
        child: crate::Child {
            inner: Child {
                process: for_child,
                id: child_pid,
                console: None,
                status: None,
            },
        },
    })
}

/// Takes the pane of `claim` from its host: the host checks the secret and
/// duplicates the pane's handles into this process. The claim names the
/// host's process; a pipe served by any other process is refused.
pub fn claim(claim: &HostClaim) -> io::Result<Claimed> {
    if !hostwire::claim_ok(claim) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a claim on a pane host",
        ));
    }
    let conn = winpipe::connect(&claim.pipe, claim.host_pid, FRAME, &|| false)?;
    conn.write_frame(
        &HostMsg::Claim {
            token: claim.token.clone(),
        },
        Some(FRAME),
    )?;
    match conn.read_frame(Some(FRAME))? {
        Some(HostMsg::Claimed(h)) if h.child_pid == claim.child_pid => {
            let t = winpipe::take(&h)?;
            Ok(Claimed {
                reader: t.reader,
                writer: t.writer,
                process: t.process,
                job: t.job,
                child_pid: h.child_pid,
                bundled: h.bundled,
                control: HostConnection {
                    conn,
                    host_pid: claim.host_pid,
                    pipe: claim.pipe.clone(),
                },
            })
        }
        Some(HostMsg::Claimed(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the pane host gave another program than the claim names",
        )),
        Some(HostMsg::Failed(t)) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the pane host refused the claim: {t}"),
        )),
        Some(_) => Err(other("the pane host answered out of turn")),
        None => Err(other("the pane host has gone")),
    }
}

/// [`crate::handover::adopt`] on Windows: claims the pane and remembers its
/// program and job for the process facts and a close with a grace.
pub(crate) fn adopt(h: PtyHandover) -> Result<Pty, PtyError> {
    if h.pid != h.claim.child_pid {
        return Err(PtyError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the hand-over names two different programs",
        )));
    }
    let c = claim(&h.claim).map_err(PtyError::Io)?;
    hosted_pty(
        c.control,
        Taken {
            reader: c.reader,
            writer: c.writer,
            process: c.process,
            job: c.job,
        },
        c.child_pid,
        c.bundled,
    )
    .map_err(PtyError::Io)
}

// -------------------------------------------------------------- the host

/// The pane host program's side of its pane: the pane started with
/// [`crate::spawn`] (job object, suspended start, Ctrl+C reset, bundled or
/// system pseudoconsole, the pane's named pipes), the host's own copies
/// of the pipe ends (never read while a holder may read them; they keep
/// the pseudoconsole from seeing a broken pipe while the pane moves), and
/// what it duplicates into a holder.
#[derive(Debug)]
pub struct HostPane {
    control: crate::PtyControl,
    child: Mutex<Option<crate::Child>>,
    reader: Mutex<Option<crate::PtyReader>>,
    /// Never written; kept so that the input pipe stays whole.
    _writer: crate::PtyWriter,
    out_end: OwnedHandle,
    in_end: OwnedHandle,
    process: OwnedHandle,
    job: Option<OwnedHandle>,
    child_pid: u32,
    bundled: bool,
    drained: AtomicBool,
}

impl HostPane {
    /// Starts the pane's program.
    pub fn spawn(options: &SpawnOptions) -> Result<Self, PtyError> {
        let pty = crate::spawn(options)?;
        let child_pid = pty.child.id();
        let process = pty.child.inner.process.try_clone().map_err(PtyError::Io)?;
        let out_end = pty
            .reader
            .inner
            .io
            .handle
            .try_clone()
            .map_err(PtyError::Io)?;
        let in_end = pty
            .writer
            .inner
            .io
            .handle
            .try_clone()
            .map_err(PtyError::Io)?;
        let bundled = pty.control.backend() == PtyBackend::ConptyBundled;
        Ok(Self {
            job: winproc::job_of(child_pid),
            control: pty.control,
            child: Mutex::new(Some(pty.child)),
            reader: Mutex::new(Some(pty.reader)),
            _writer: pty.writer,
            out_end,
            in_end,
            process,
            child_pid,
            bundled,
            drained: AtomicBool::new(false),
        })
    }

    /// The program's process id.
    #[must_use]
    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// The program, for the thread that waits for it ([`crate::Child::wait`]
    /// closes the pseudoconsole once the program has exited). Once.
    pub fn take_child(&self) -> Option<crate::Child> {
        lock(&self.child).take()
    }

    /// Duplicates the pane's four handles into process `peer_pid` with the
    /// least rights each needs ([`OUTPUT_RIGHTS`], [`INPUT_RIGHTS`],
    /// [`PROCESS_RIGHTS`], [`JOB_RIGHTS`]) and returns their values there.
    pub fn give(&self, peer_pid: u32) -> io::Result<Handles> {
        let mut items = vec![
            (self.out_end.as_handle(), OUTPUT_RIGHTS),
            (self.in_end.as_handle(), INPUT_RIGHTS),
            (self.process.as_handle(), PROCESS_RIGHTS),
        ];
        if let Some(job) = &self.job {
            items.push((job.as_handle(), JOB_RIGHTS));
        }
        let values = winpipe::duplicate_into(peer_pid, &items)?;
        Ok(Handles {
            reader: values[0],
            writer: values[1],
            process: values[2],
            job: values.get(3).copied().unwrap_or(0),
            child_pid: self.child_pid,
            bundled: self.bundled,
        })
    }

    /// Applies a new size to the pseudoconsole.
    pub fn resize(&self, size: WinSize) -> Result<(), PtyError> {
        self.control.resize(size)
    }

    /// Closes the pseudoconsole (on a thread of its own), which ends the
    /// programs attached to it.
    pub fn close(&self) {
        self.control.terminate();
    }

    /// Reads and drops the pane's output from now on, on a thread of its
    /// own, until the end of output: for when nobody holds the pane, so
    /// that closing the pseudoconsole is never held up by output nobody
    /// reads. Once.
    pub fn drain(&self) {
        if self.drained.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(mut reader) = lock(&self.reader).take() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("pane-host-drain".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                while matches!(io::Read::read(&mut reader, &mut buf), Ok(n) if n > 0) {}
            });
    }

    /// Ends every process of the pane's job (the program itself when it is
    /// in none).
    pub fn end_job(&self) {
        match &self.job {
            // SAFETY: our own job handle; every process in it ends.
            Some(job) => unsafe {
                TerminateJobObject(job.as_raw_handle(), winproc::ENDED_AFTER_GRACE);
            },
            // SAFETY: our own handle of the program.
            None => unsafe {
                TerminateProcess(self.process.as_raw_handle(), winproc::ENDED_AFTER_GRACE);
            },
        }
    }
}
