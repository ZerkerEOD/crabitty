//! Live upgrade on Windows (spec 4.4): the request, the old daemon's side
//! and the new daemon's side around the steps every system shares
//! (`super::run`).
//!
//! A pseudoconsole lives only as long as the process that made it, so on
//! Windows every pane of an upgradable daemon is kept by a pane host
//! process (`super::pane`), and a pane moves by a claim on its host, never
//! by handles on the hand-over channel.
//!
//! The order:
//!
//! 1. `sessiond --upgrade` (the new installed version) connects to the
//!    running daemon's upgrade pipe (`windows_handoff::upgrade_pipe`) and
//!    asks ([`request`]); both ends check the other's account and
//!    integrity level before a byte is read (the threat: a
//!    lower-integrity process of the same account asking for an upgrade,
//!    or posing as the new daemon). The old daemon answers "go on" or
//!    why not.
//! 2. The requester starts **its own version's** session executable as
//!    `daemon --detach --take-over` and tells the old daemon the new
//!    process's id. The old daemon runs nothing from the request.
//! 3. The new daemon connects to the same upgrade pipe ([`take_over`]);
//!    the old daemon takes that connection only when the pipe names the
//!    process the requester named, and the hello names it too.
//! 4. The shared steps (`run::hand_over`): clients disconnected, panes
//!    quiesced (each pane host armed for a claim), manifest and one
//!    `PaneHosted` frame per pane, `Ready`.
//! 5. Commit (`run::commit`): the old daemon keeps its endpoint instance
//!    (refusing); the new daemon binds a further instance of the endpoint
//!    pipe (`windows_handoff::bind_next`), then takes every pane's claim,
//!    then says `Bound`; the old daemon closes its instance, releases its
//!    panes, stops and says `Released`.
//!
//! Before the new daemon's first claim succeeded, any failure (the new
//! process gone, a deadline, a refused frame, a failed bind, a first claim
//! refused) leaves the old daemon serving with every pane: nothing was
//! taken from it. A claim that fails after another one succeeded leaves
//! that pane out (the new daemon does not start it).
//!
//! The requester learns the outcome from the old daemon on its request
//! connection, as on Unix.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::SessionId;
use crabitty_session_transport::Endpoint;
use crabitty_session_transport::windows_handoff::{self, Handoff, HandoffStopper};

use super::run::{
    self, AfterStart, Ctx, Exe, HELLO_WAIT, READY_WAIT, RELEASE_WAIT, REQUEST_MAGIC, STEP_WAIT,
    Start, clip, fail_point, lock, log,
};
use super::wire::{self, Channel, Msg};
use crate::actor::ActorHandle;
use crate::{DaemonError, DaemonOptions};

/// How long a requester or a new daemon waits for a busy pipe.
const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// Connections that may wait behind the request being served.
const WAITING: usize = 4;

/// Process creation flags ("Process Creation Flags", Microsoft Learn): no
/// console, a process group of its own, out of the starter's job where the
/// job allows it (as the endpoint's autostart starts the daemon).
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

// ---------------------------------------------------------------- requester

/// Reads exactly `buf.len()` bytes.
fn read_exact(h: &Handoff, buf: &mut [u8]) -> io::Result<()> {
    let mut at = 0;
    while at < buf.len() {
        match h.read_some(&mut buf[at..], None)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => at += n,
        }
    }
    Ok(())
}

/// Reads the text of an answer ([`reply`]): its length (`u32`
/// little-endian, at most `wire::MAX_TEXT`), then that many bytes. The
/// length comes first so that the requester never reads past the answer:
/// closing the server's end of a pipe drops what the client has not read
/// yet ("DisconnectNamedPipe", Microsoft Learn), so the daemon waits for
/// the requester to close first, and the requester closes once it has the
/// whole answer.
fn read_text(h: &Handoff) -> io::Result<String> {
    let mut len = [0u8; 4];
    read_exact(h, &mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n > wire::MAX_TEXT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the answer is longer than any the daemon gives",
        ));
    }
    let mut text = vec![0u8; n];
    read_exact(h, &mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// How long the daemon waits for a requester to read its answer and close.
const ANSWER_READ_WAIT: Duration = Duration::from_secs(2);

/// Debug builds only (tests): the file named by
/// `<ENV_PREFIX>_TEST_UPGRADE_LOG`, opened to append, to which the new
/// daemon's standard error goes. A detached daemon's goes nowhere
/// otherwise, and a test must be able to show why a take-over failed.
fn test_log() -> Option<std::fs::File> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let p = std::env::var_os(format!("{}_TEST_UPGRADE_LOG", crabitty_brand::ENV_PREFIX))?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .ok()
}

/// The session executable of this installation: this process's own when
/// it is the session executable, else the one beside it.
fn session_binary() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    let name = format!(
        "{}{}",
        crabitty_brand::SESSION_BINARY_NAME,
        std::env::consts::EXE_SUFFIX
    );
    if me
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(name.as_str()))
    {
        return Ok(me);
    }
    let beside = me
        .parent()
        .map(|d| d.join(&name))
        .ok_or("this program has no folder")?;
    if beside.is_file() {
        Ok(beside)
    } else {
        Err(format!("{} is missing", beside.display()))
    }
}

/// Starts `binary daemon --detach --take-over` detached from this process:
/// its standard streams go nowhere, and this process's own are not
/// inherited (the requester's caller must not wait for the new daemon).
fn start_new_daemon(binary: &std::path::Path) -> io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    windows_handoff::std_handles_not_inherited();
    let spawn = |flags: u32| {
        let err = test_log().map_or_else(Stdio::null, Stdio::from);
        Command::new(binary)
            .args(["daemon", "--detach", "--take-over"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err)
            .creation_flags(flags)
            .spawn()
    };
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    match spawn(base | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(c) => Ok(c),
        Err(_) => spawn(base),
    }
}

/// `sessiond --upgrade` on Windows (module comment, steps 1 and 2): `Ok`
/// with the old daemon's answer once the new daemon holds the endpoint,
/// `Err` with why not (the old daemon then still serves).
pub fn request(e: &Endpoint, wait: Duration) -> Result<String, String> {
    let h = windows_handoff::connect(e, CONNECT_WAIT).map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => format!(
            "no running daemon accepts upgrades ({}: {err})",
            windows_handoff::upgrade_pipe(e).display()
        ),
        _ => format!("the upgrade pipe: {err}"),
    })?;
    h.set_deadline(Some(STEP_WAIT));
    let mut req = REQUEST_MAGIC.to_vec();
    req.extend_from_slice(&wire::VERSION.to_le_bytes());
    h.write_all(&req).map_err(|e| e.to_string())?;
    // The first byte: 0 is "go on"; anything else starts the refusal
    // ([`reply`]).
    let mut go = [0u8; 1];
    read_exact(&h, &mut go).map_err(|e| format!("no answer from the daemon: {e}"))?;
    if go[0] != 0 {
        let why = read_text(&h).unwrap_or_else(|e| format!("no reason was given ({e})"));
        return Err(why);
    }
    let binary = session_binary()?;
    let child = start_new_daemon(&binary)
        .map_err(|err| format!("cannot start {}: {err}", binary.display()))?;
    h.write_all(&child.id().to_le_bytes())
        .map_err(|e| e.to_string())?;
    h.set_deadline(Some(wait));
    let mut status = [0u8; 1];
    read_exact(&h, &mut status).map_err(|e| format!("no answer from the daemon: {e}"))?;
    let text = read_text(&h).map_err(|e| format!("the daemon's answer was cut off ({e})"))?;
    if status[0] == 0 { Ok(text) } else { Err(text) }
}

// ------------------------------------------------------------- old daemon

/// The upgrade pipe of a running daemon: one accept thread hands every
/// checked connection to one worker, which serves requests one at a time
/// and takes the new daemon's connection from the same queue.
pub(super) struct RequestServer {
    stopper: HandoffStopper,
    accept: Option<std::thread::JoinHandle<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
    current: Arc<Mutex<Option<windows_handoff::HandoffShutdown>>>,
    /// Whether a hand-over went through (then the requester's answer is
    /// on its way and is not cut off).
    ctx: Arc<Ctx>,
}

impl RequestServer {
    pub(super) fn start(ctx: Arc<Ctx>) -> io::Result<Self> {
        let own = Arc::clone(&ctx);
        let mut l = windows_handoff::listen(&ctx.o.endpoint)?;
        let stopper = l.stopper();
        let (tx, rx) = sync_channel::<Handoff>(WAITING);
        let accept = std::thread::Builder::new()
            .name("sessiond-upgrade-accept".into())
            .spawn(move || {
                loop {
                    match l.accept() {
                        Ok(Some(h)) => match tx.try_send(h) {
                            // Too many wait: closed unread.
                            Ok(()) | Err(TrySendError::Full(_)) => {}
                            Err(TrySendError::Disconnected(_)) => return,
                        },
                        Ok(None) => return,
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })?;
        let current: Arc<Mutex<Option<windows_handoff::HandoffShutdown>>> = Arc::default();
        let cur = Arc::clone(&current);
        let worker = std::thread::Builder::new()
            .name("sessiond-upgrade".into())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    *lock(&cur) = Some(req.shutdown_handle());
                    serve_request(&ctx, &req, &rx);
                    *lock(&cur) = None;
                }
            });
        let worker = match worker {
            Ok(w) => w,
            Err(e) => {
                stopper.stop();
                let _ = accept.join();
                return Err(e);
            }
        };
        Ok(Self {
            stopper,
            accept: Some(accept),
            worker: Some(worker),
            current,
            ctx: own,
        })
    }
}

impl Drop for RequestServer {
    fn drop(&mut self) {
        self.stopper.stop();
        // The daemon stops after a hand-over while the worker may still be
        // writing the requester's answer: that connection is left to the
        // worker, which ends it within `ANSWER_READ_WAIT`. Any other stop
        // ends the connection being served.
        if !self.ctx.handed_over()
            && let Some(c) = lock(&self.current).as_ref()
        {
            c.shutdown();
        }
        // The accept thread ends (and with it the queue's sender), so the
        // worker's wait ends too.
        for t in [self.accept.take(), self.worker.take()]
            .into_iter()
            .flatten()
        {
            let _ = t.join();
        }
    }
}

/// The final answer to a requester: a status byte (0: done), the text's
/// length (`u32` little-endian) and the text ([`read_text`]). Then the
/// daemon waits, [`ANSWER_READ_WAIT`] at most, for the requester to read
/// it and close: closing the server's end of a pipe first would drop an
/// answer not read yet.
fn reply(req: &Handoff, r: &Result<String, String>) {
    let (status, text) = match r {
        Ok(t) => (0u8, t),
        Err(t) => (1u8, t),
    };
    let text = &text.as_bytes()[..text.len().min(wire::MAX_TEXT)];
    let mut b = vec![status];
    b.extend_from_slice(&u32::try_from(text.len()).unwrap_or(0).to_le_bytes());
    b.extend_from_slice(text);
    if req.write_all(&b).is_ok() {
        req.set_deadline(Some(ANSWER_READ_WAIT));
        let mut one = [0u8; 1];
        let _ = req.read_some(&mut one, None);
    }
}

/// One connection taken from the queue as a request.
fn serve_request(ctx: &Arc<Ctx>, req: &Handoff, conns: &Receiver<Handoff>) {
    req.set_deadline(Some(Duration::from_secs(5)));
    let mut head = [0u8; 12];
    if read_exact(req, &mut head).is_err()
        || head[..8] != REQUEST_MAGIC
        || u32::from_le_bytes([head[8], head[9], head[10], head[11]]) != wire::VERSION
    {
        // Not a request of this version (a new daemon whose requester went
        // away, or another build): closed.
        reply(req, &Err("not an upgrade request of this version".into()));
        return;
    }
    let r = upgrade(ctx, req, conns);
    if let Err(e) = &r {
        log(&format!("failed, this daemon serves on: {e}"));
    }
    reply(req, &r);
}

/// The old daemon's side (module comment, steps 1 to 5). The upgrade lock
/// (`Ctx::busy`) is held throughout and, once the new daemon holds the
/// endpoint, never let go: this daemon takes no window any more.
fn upgrade(ctx: &Arc<Ctx>, req: &Handoff, conns: &Receiver<Handoff>) -> Result<String, String> {
    let Ok(one) = ctx.busy.try_lock() else {
        return Err("an upgrade is in progress, or a window is becoming a session".into());
    };
    if ctx.handle.stopping() {
        return Err("the daemon is stopping".into());
    }
    fail_point("spawn")?;
    // Go on: the requester starts its own version's daemon.
    req.write_all(&[0])
        .map_err(|e| format!("the requester went away: {e}"))?;
    req.set_deadline(Some(HELLO_WAIT));
    let mut pid = [0u8; 4];
    read_exact(req, &mut pid).map_err(|e| format!("the requester started no daemon: {e}"))?;
    let child = u32::from_le_bytes(pid);
    // The new daemon: the connection whose process the pipe names as the
    // one the requester started. Any other connection meanwhile is closed.
    let until = Instant::now() + HELLO_WAIT;
    let ch = loop {
        let left = until.saturating_duration_since(Instant::now());
        match conns.recv_timeout(left) {
            Ok(h) if h.peer_pid() == Some(child) => break Channel::new(h),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                return Err("the new daemon did not connect".into());
            }
            Err(RecvTimeoutError::Disconnected) => return Err("the daemon is stopping".into()),
        }
    };
    match run::hand_over(ctx, &ch, child, None) {
        Ok(()) => {
            std::mem::forget(one);
            Ok(format!(
                "the session daemon was handed over to process {child}"
            ))
        }
        Err(e) => {
            let _ = ch.send(&Msg::Failed(clip(&e)), &[]);
            Err(e)
        }
    }
}

// ------------------------------------------------------------- new daemon

/// Takes every claim of `adopted` (module comment, step 5), in pane order.
/// A refused claim before any other succeeded fails the take-over (the old
/// daemon keeps every pane); a later one leaves that pane out.
fn take_claims(adopted: &run::Received) -> Result<(), String> {
    let mut table = lock(&adopted.adopted);
    let mut keys: Vec<_> = table.keys().copied().collect();
    keys.sort();
    let mut taken = 0usize;
    for k in keys {
        let Some(a) = table.get_mut(&k) else { continue };
        let had_claim = a.claim.is_some();
        match a.take_claim() {
            Ok(()) => taken += usize::from(had_claim),
            Err(e) if taken == 0 => {
                return Err(format!("session {} pane {}: {e}", k.0.0, k.1.0));
            }
            Err(e) => {
                log(&format!(
                    "session {} pane {}: not taken over: {e}",
                    k.0.0, k.1.0
                ));
                a.refused = Some(format!("its pane host refused the claim: {e}"));
            }
        }
    }
    Ok(())
}

/// The new daemon's side (`daemon --take-over` on Windows; module comment,
/// steps 3 and 5).
pub(super) fn take_over(
    o: DaemonOptions,
    exe: Exe,
    sources: crabitty_config::Sources,
) -> Result<(), DaemonError> {
    let refuse = |m: String| DaemonError::Failed(format!("take-over refused: {m}"));
    // The pipe's server is checked by the connect: our account and
    // integrity level. Only the daemon that holds the endpoint serves the
    // upgrade pipe beside it (it made the pipe's first instance at start).
    let h =
        windows_handoff::connect(&o.endpoint, CONNECT_WAIT).map_err(|e| refuse(e.to_string()))?;
    let ch = Channel::new(h);
    crate::hardening::check_daemon_dirs(&o.dirs.state)?;
    let mut startup = crabitty_core::Startup::load_from(sources.clone(), None);
    crate::actor::root_config(&mut startup, &sources)?;
    let fail = |ch: &Channel, m: String| {
        let _ = ch.send(&Msg::Failed(clip(&m)), &[]);
        DaemonError::Failed(format!("take-over failed: {m}"))
    };
    fail_point("hello").map_err(|e| fail(&ch, e))?;
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| fail(&ch, e.to_string()))?;
    ch.send(
        &Msg::Hello(wire::Hello {
            magic: wire::MAGIC,
            version: wire::VERSION,
            pid: std::process::id(),
            app_version: crabitty_brand::VERSION_TEXT.into(),
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
        }),
        &[],
    )
    .map_err(|e| DaemonError::Failed(e.to_string()))?;
    let received = run::receive(&ch, &startup).map_err(|e| fail(&ch, e))?;
    if received.display > 0 {
        log(&format!(
            "{} pane(s) came from another engine revision: restored in display mode, \
             parsing resumed",
            received.display
        ));
    }
    // Until the claims below, every pane is still the old daemon's: a
    // failure drops the claims untaken.
    if let Err(e) = fail_point("ready") {
        return Err(fail(&ch, e));
    }
    ch.send(&Msg::Ready, &[])
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
    ch.set_deadline(Some(READY_WAIT)).ok();
    match ch.recv() {
        Ok((Msg::Commit, _)) => {}
        Ok((Msg::Failed(e), _)) => {
            return Err(DaemonError::Failed(format!(
                "the running daemon stopped the hand-over: {e}"
            )));
        }
        Ok(_) => return Err(fail(&ch, "out of order".into())),
        Err(e) => return Err(DaemonError::Failed(format!("hand-over: {e}"))),
    }
    if let Err(e) = fail_point("commit") {
        // Gone right after the commit: the old daemon still has its
        // instance and every pane, and serves on.
        return Err(DaemonError::Failed(e));
    }
    // A further instance of the endpoint beside the old daemon's.
    ch.set_deadline(Some(STEP_WAIT)).ok();
    let listener = match fail_point("bind")
        .map_err(DaemonError::Failed)
        .and_then(|()| windows_handoff::bind_next(&o.endpoint).map_err(DaemonError::Transport))
    {
        Ok(l) => l,
        Err(e) => return Err(fail(&ch, e.to_string())),
    };
    if let Err(e) = fail_point("claim").and_then(|()| take_claims(&received)) {
        // Nothing was taken: the old daemon keeps every pane. The instance
        // bound above closes with `listener`.
        drop(listener);
        return Err(fail(&ch, e));
    }
    ch.send(&Msg::Bound, &[])
        .map_err(|e| DaemonError::Failed(e.to_string()))?;
    // ---- from here this daemon owns the endpoint and the panes ----
    ch.set_deadline(Some(RELEASE_WAIT)).ok();
    match ch.recv() {
        Ok((Msg::Released, _)) => {}
        Ok(_) => log("the old daemon broke the hand-over order after the commit; going on"),
        Err(wire::WireError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(e) => log(&format!("no word from the old daemon ({e}); going on")),
    }
    drop(ch);
    let run::Received {
        epoch,
        dormant,
        tmux,
        adopted,
        ..
    } = received;
    let ids: Vec<SessionId> = dormant
        .iter()
        .map(crate::persist::DormantSession::id)
        .collect();
    let start = Start {
        listener,
        epoch,
        adopted,
        dormant,
    };
    let after: AfterStart = Box::new(move |h: &ActorHandle| {
        run::import(h, &ids, &tmux);
    });
    run::serve(o, exe, sources, startup, start, Some(after))
}
