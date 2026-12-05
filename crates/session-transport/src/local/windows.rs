//! Windows: the per-user named pipe (spec 4.1, 4.2 item 4, 20), built on
//! `crabitty_ipc::endpoint` (first instance, remote clients rejected, the
//! long-lived reader and writer). No `unsafe` here.
//!
//! The daemon's side ([`SysListener`]) binds an
//! [`ipc::SessionPipe`] whose access list names the owner explicitly and
//! gives every right to the user's SID and the guest rights to elevated
//! administrators and SYSTEM; each client is identified from its token
//! after its first byte and judged by [`crate::classify_private`]. The
//! owner's own client keeps the check it always had: the pipe's server
//! process runs as this user at this integrity level. An elevated window
//! has a pipe and a daemon of its own (`…-admin`, [`crate::pipe_name`]);
//! no daemon runs as SYSTEM ([`crate::system_service_refusal`]).
//!
//! Type-checked only (`just check-windows`); run by Windows CI and the
//! owner's checklist. There is no start lock: two starters may both spawn
//! a daemon; the second loses at the pipe's first instance and exits.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crabitty_config::dirs::AppDirs;
use crabitty_ipc::IpcError;
use crabitty_ipc::endpoint as ipc;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
};

use super::{Halves, START_WAIT};
use crate::{
    AccountId, Autostart, Endpoint, Integrity, PeerInfo, PeerKind, PipePeer, ShutdownHandle,
    Started, TokenFacts, Transport, TransportError,
};

/// How long one connect waits while every pipe instance is busy.
const BUSY_WAIT: Duration = Duration::from_secs(2);

const PIPE_PREFIX: &str = r"\\.\pipe\";

pub(crate) fn for_user(_dirs: &AppDirs) -> Result<Endpoint, TransportError> {
    let t = facts(&ipc::our_token()?);
    Ok(Endpoint {
        path: crate::pipe_name(&t.sid, elevated(&t)),
    })
}

/// A token's facts as the classification reads them.
pub(crate) fn facts(t: &ipc::PeerToken) -> TokenFacts {
    TokenFacts {
        sid: t.sid.clone(),
        integrity: Integrity::from_rid(t.integrity),
        admin: t.admin,
    }
}

/// An elevated window (Administrators enabled at high integrity), which
/// has a daemon of its own; SYSTEM runs none.
fn elevated(t: &TokenFacts) -> bool {
    t.admin && t.integrity >= Integrity::High && t.sid != ipc::SYSTEM_SID
}

pub(crate) fn check_override(path: PathBuf) -> Result<PathBuf, TransportError> {
    if path.to_string_lossy().starts_with(PIPE_PREFIX) && path.as_os_str().len() > PIPE_PREFIX.len()
    {
        Ok(path)
    } else {
        Err(TransportError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} must name a local pipe", Endpoint::env_var()),
        )))
    }
}

pub(crate) fn map(e: IpcError) -> TransportError {
    match e {
        IpcError::NoInstance => TransportError::NotRunning,
        IpcError::InstanceRunning => TransportError::Io(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another background session service holds the pipe",
        )),
        IpcError::Unresponsive => TransportError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "the background session service does not accept connections",
        )),
        IpcError::Untrusted(m) => TransportError::Peer(m),
        IpcError::Io(e) => TransportError::Io(e),
        other => TransportError::Io(io::Error::other(other.to_string())),
    }
}

#[derive(Debug)]
pub(crate) struct SysListener {
    inner: ipc::SessionPipe,
    /// This daemon's own token.
    own: TokenFacts,
}

#[derive(Debug)]
pub(crate) struct SysStopper(ipc::PipeStopper);

impl SysStopper {
    pub(crate) fn stop(&self) {
        self.0.stop();
    }
}

impl SysListener {
    pub(crate) fn bind(path: &Path) -> Result<Self, TransportError> {
        let (own, sddl) = Self::own_and_access()?;
        Ok(Self {
            inner: ipc::SessionPipe::bind(path, &sddl).map_err(map)?,
            own,
        })
    }

    /// A further instance of a pipe another process of ours may serve
    /// (`windows_handoff::bind_next`), with the same access list and the
    /// same judging of each client as [`SysListener::bind`].
    pub(crate) fn bind_next(path: &Path) -> Result<Self, TransportError> {
        let (own, sddl) = Self::own_and_access()?;
        Ok(Self {
            inner: ipc::SessionPipe::bind_next(path, &sddl).map_err(map)?,
            own,
        })
    }

    /// This daemon's own token and the private pipe's access list; refused
    /// for an account that runs no daemon.
    fn own_and_access() -> Result<(TokenFacts, String), TransportError> {
        if let Some(m) = crate::system_service_refusal() {
            return Err(TransportError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                m,
            )));
        }
        let own = facts(&ipc::our_token()?);
        let sddl = ipc::private_pipe_sddl(&own.sid).ok_or_else(|| {
            TransportError::Io(io::Error::other(
                "this account's identifier is not readable",
            ))
        })?;
        Ok((own, sddl))
    }

    pub(crate) fn stopper(&self) -> SysStopper {
        SysStopper(self.inner.stopper())
    }

    pub(crate) fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        loop {
            let Some((conn, token, pid)) = self.inner.accept()? else {
                return Err(TransportError::Io(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the listener was stopped",
                )));
            };
            if let Some(peer) = private_peer(&self.own, &token, pid) {
                return Ok(Box::new(PipeTransport { conn, peer }));
            }
            // Refused: closed with nothing more read.
            conn.shutdown();
        }
    }
}

/// Who an identified client of the private pipe is, or `None` for a
/// client that is refused ([`crate::classify_private`]).
fn private_peer(own: &TokenFacts, token: &ipc::PeerToken, pid: Option<u32>) -> Option<PeerInfo> {
    let peer = facts(token);
    let kind = crate::classify_private(own, &peer);
    let info = match kind {
        PipePeer::Owner => PeerInfo {
            account_id: Some(AccountId::Sid(own.sid.clone())),
            ..PeerInfo::admin(PeerKind::Local, pid, None)
        },
        PipePeer::Administrator | PipePeer::System => PeerInfo::root_guest_named(
            pid,
            crate::root_guest_label(&kind, token.name.as_deref(), &token.sid),
        ),
        PipePeer::Refused(_) => return None,
    };
    Some(PeerInfo {
        integrity: Some(peer.integrity),
        ..info
    })
}

/// A connection on a session pipe (either side).
pub(crate) struct PipeTransport {
    pub(crate) conn: ipc::PipeConn,
    pub(crate) peer: PeerInfo,
}

impl Read for PipeTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.conn.read(buf)
    }
}

impl Write for PipeTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.conn.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Transport for PipeTransport {
    fn split_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        Ok(Box::new(self.conn.writer()))
    }

    fn shutdown(&self) {
        self.conn.shutdown();
    }

    fn shutdown_handle(&self) -> ShutdownHandle {
        let shut = self.conn.shutdown_handle();
        ShutdownHandle::new(move || shut.shutdown())
    }

    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

fn try_connect(path: &Path) -> Result<ipc::PipeConn, TransportError> {
    ipc::PipeConn::connect(path, Instant::now() + BUSY_WAIT).map_err(map)
}

fn connect_conn(path: &Path, start: &Autostart) -> Result<ipc::PipeConn, TransportError> {
    match (try_connect(path), start) {
        (Err(TransportError::NotRunning), Autostart::Spawn { session_binary }) => {
            autostart(path, session_binary)
        }
        (r, _) => r,
    }
}

pub(crate) fn connect(
    path: &Path,
    start: &Autostart,
) -> Result<Box<dyn Transport>, TransportError> {
    let conn = connect_conn(path, start)?;
    let pid = conn.server_pid();
    Ok(Box::new(PipeTransport {
        conn,
        peer: PeerInfo::admin(PeerKind::Local, pid, None),
    }))
}

/// `crate::start_local`: connects, spawning the daemon when it does not
/// answer, and says how (no systemd here: always the detached spawn).
pub(crate) fn start(
    path: &Path,
    session_binary: &Path,
) -> Result<(Box<dyn Transport>, Started), TransportError> {
    let (conn, how) = match try_connect(path) {
        Err(TransportError::NotRunning) => (autostart(path, session_binary)?, Started::Detached),
        r => (r?, Started::AlreadyRunning),
    };
    let pid = conn.server_pid();
    Ok((
        Box::new(PipeTransport {
            conn,
            peer: PeerInfo::admin(PeerKind::Local, pid, None),
        }),
        how,
    ))
}

pub(crate) fn connect_halves(path: &Path, start: &Autostart) -> Result<Halves, TransportError> {
    let conn = connect_conn(path, start)?;
    let writer = conn.writer();
    let shut = conn.shutdown_handle();
    Ok(Halves {
        reader: Box::new(conn),
        writer: Box::new(writer),
        shutdown: ShutdownHandle::new(move || shut.shutdown()),
    })
}

/// Spec 4.2 item 4: `CreateProcess` with `DETACHED_PROCESS |
/// CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB` (without the
/// last when the job forbids breaking away), then wait for the pipe.
fn autostart(path: &Path, session_binary: &Path) -> Result<ipc::PipeConn, TransportError> {
    use std::os::windows::process::CommandExt as _;
    // SYSTEM runs no daemon: refused before anything is started.
    if let Some(m) = crate::system_service_refusal() {
        return Err(TransportError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            m,
        )));
    }
    if !session_binary.is_absolute() {
        return Err(TransportError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session executable must be an absolute path",
        )));
    }
    // The service runs on after this process: it must not hold this
    // process's standard streams (a program that reads this command's
    // output to its end would wait for as long as the service runs).
    ipc::std_handles_not_inherited();
    let spawn = |flags: u32| {
        Command::new(session_binary)
            .args(["daemon", "--detach"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    let mut child = match spawn(base | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(c) => c,
        Err(_) => spawn(base)?,
    };
    let deadline = Instant::now() + START_WAIT;
    loop {
        match try_connect(path) {
            Err(TransportError::NotRunning) => {}
            r => return r,
        }
        if let Ok(Some(st)) = child.try_wait() {
            // Another starter's daemon may have won the pipe.
            if let Ok(c) = try_connect(path) {
                return Ok(c);
            }
            return Err(TransportError::Io(io::Error::other(format!(
                "the background session service stopped while starting ({st})"
            ))));
        }
        if Instant::now() >= deadline {
            return Err(TransportError::NotRunning);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Nothing to do on Windows: the starter's creation flags detach the
/// daemon (spec 4.2 item 4).
pub fn detach() -> io::Result<()> {
    Ok(())
}
