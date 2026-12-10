//! Window hand-over (window-handover 4): a window of this user hands its
//! running panes to the daemon and becomes a session.
//!
//! The daemon listens on [`super::adopt_path`], beside its endpoint and in
//! the same checked private directory ([`Server`]); on Windows it is the
//! pipe `<endpoint>.adopt`. A peer of another user is closed before a byte
//! of it is read (`SO_PEERCRED`; on Windows the pipe's own check of the
//! client's account and integrity level). One connection is
//! served at a time, in arrival order; a few more wait, further ones are
//! refused. The messages and their order are [`wire`]'s; this module is the
//! state machine around them and the window's half ([`Client`]).
//!
//! What the daemon holds, step by step:
//!
//! - after `Reserved`: the name and ids, in the actor
//!   (`ActorMsg::AdoptReserve`), counted wherever a name or a limit is
//!   checked;
//! - after each pane frame: that pane's restored engine and, when its
//!   program runs, its adopted PTY (checked: a terminal, the pidfd or the
//!   start time names the pid, alive, ours), in this connection's own
//!   table. Nothing is read from any PTY. A window sends `Pane` on Linux,
//!   `PaneAt` on macOS and `PaneHosted` on Windows, where the pane's claim
//!   on its host is only kept here;
//! - at `End`: the panes move into the factory's table and the actor makes
//!   the session (`ActorMsg::Adopt`); only then do the panes' threads start
//!   reading. On Windows the factory takes each kept claim as the actor
//!   starts that pane (a pane whose host refuses is not started and stays
//!   the window's), so a refused session takes nothing from the window.
//!
//! Until the actor has made the session, anything that goes wrong (a frame
//! out of order or refused, a deadline, the window gone, the actor's
//! refusal) drops all of it: the hold is released and every adopted PTY is
//! let go without a signal (`pane::Adopted`'s drop), so the window, which
//! still has its own descriptors, carries on as if nothing had been asked.
//! Afterwards the session stays whatever happens to the connection, and a
//! window that did not see the answer asks again with `Query` on a fresh
//! connection: it is served after the first one ended, so its answer is
//! final.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_session_proto::ids::{PaneId, SessionId};
#[cfg(unix)]
use crabitty_session_proto::layout::LayoutDoc;

use super::pane::{Adopted, Adoptions};
use super::run::Handed;
#[cfg(unix)]
use super::wire::Hello;
#[cfg(unix)]
use super::wire::PaneMsg;
#[cfg(unix)]
use super::wire::adopt::PaneStart;
use super::wire::adopt::{self as wire, Msg, RefuseReason, Reserve, Reserved, SessionDoc, Welcome};
use super::wire::{Channel, MAX_TEXT, WireError};
use crate::actor::ActorHandle;
use crate::msg::{ActorMsg, AdoptHold, AdoptRefusal, LaunchFacts};

/// How long the daemon waits for a served connection's hello.
pub const HELLO_WAIT: Duration = Duration::from_secs(5);
/// How long it waits for each later frame.
pub const STEP_WAIT: Duration = Duration::from_secs(30);
/// How long one connection may take in all.
pub const TOTAL_WAIT: Duration = Duration::from_secs(120);
/// Connections that may wait behind the one being served.
pub const WAITING: usize = 4;
/// Bound sessions whose `not_started` lists are kept for a `Query`.
const REMEMBERED: usize = 64;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn log(m: &str) {
    eprintln!("{}: hand-over: {m}", crabitty_brand::SESSION_BINARY_NAME);
}

fn clip(s: &str) -> String {
    let mut s = s.to_owned();
    s.truncate(MAX_TEXT);
    while !s.is_char_boundary(s.len()) {
        s.pop();
    }
    s
}

/// What the endpoint works with.
pub struct Deps {
    /// The way into the actor.
    pub handle: ActorHandle,
    /// The table the daemon's pane factory claims taken-over panes from
    /// (`pane::UpgradeFactory::new`).
    pub adopted: Adoptions,
    /// The configuration the panes' engines are restored with.
    pub startup: crabitty_core::Startup,
    /// Held while a window is handed over, and by a live upgrade of the
    /// daemon: neither starts while the other runs (a session made after
    /// the upgrade listed the sessions would end with the old process).
    pub gate: Arc<Mutex<()>>,
}

/// The `not_started` lists of the last bound sessions.
type Memory = Mutex<VecDeque<(u64, Vec<u64>)>>;

/// Who is at the other end of a connection.
#[derive(Clone, Copy, Debug)]
struct Peer {
    /// Its process; `None` when the system could not tell it.
    pid: Option<u32>,
    /// Its user (ours; 0 on Windows, which names accounts otherwise).
    uid: u32,
}

/// A peer's process for the log: "process 123", or "an unknown process"
/// when the system could not tell it.
fn process(pid: Option<u32>) -> String {
    pid.map_or_else(
        || "an unknown process".to_owned(),
        |p| format!("process {p}"),
    )
}

/// What ends the connection being served, from another thread.
#[cfg(unix)]
type Closer = UnixStream;
#[cfg(windows)]
type Closer = crabitty_session_transport::windows_handoff::HandoffShutdown;

#[cfg(unix)]
fn closer(ch: &Channel) -> Option<Closer> {
    ch.socket().try_clone().ok()
}

#[cfg(windows)]
fn closer(ch: &Channel) -> Option<Closer> {
    Some(ch.shutdown_handle())
}

#[cfg(unix)]
fn close(c: &Closer) {
    crabitty_pty::shut_stream(c);
}

#[cfg(windows)]
fn close(c: &Closer) {
    c.shutdown();
}

/// The daemon's adopt endpoint. Dropping it stops serving and removes the
/// socket (the pipe on Windows).
pub struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    current: Arc<Mutex<Option<Closer>>>,
    accept: Option<std::thread::JoinHandle<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Windows: stops the pipe's accept.
    #[cfg(windows)]
    stopper: crabitty_session_transport::windows_handoff::HandoffStopper,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("path", &self.path).finish()
    }
}

impl Server {
    /// Binds `path` (mode 0600; a leftover socket of a crashed daemon is
    /// replaced, anything else there is an error) and serves peers of this
    /// process's user.
    #[cfg(unix)]
    pub fn start(path: PathBuf, deps: Deps) -> io::Result<Self> {
        Self::start_for(path, deps, rustix::process::geteuid().as_raw())
    }

    /// Serves the pipe `path` (its first instance) for clients of this
    /// account at this integrity level (Windows).
    #[cfg(windows)]
    pub fn start(path: PathBuf, deps: Deps) -> io::Result<Self> {
        use crabitty_session_transport::windows_handoff;
        // A daemon that just took over may find its predecessor still
        // closing the pipe.
        let mut l = windows_handoff::listen_at_within(&path, Duration::from_secs(5))?;
        let stopper = l.stopper();
        let stop = Arc::new(AtomicBool::new(false));
        let current: Arc<Mutex<Option<Closer>>> = Arc::default();
        let (tx, rx) = sync_channel::<(Channel, Peer)>(WAITING);
        let uid = crate::hardening::current_euid().unwrap_or(0);
        let s = Arc::clone(&stop);
        let accept = std::thread::Builder::new()
            .name("sessiond-adopt-accept".into())
            .spawn(move || {
                loop {
                    let h = match l.accept() {
                        Ok(Some(h)) => h,
                        Ok(None) => return,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                    };
                    if s.load(Ordering::Acquire) {
                        return;
                    }
                    let peer = Peer {
                        pid: h.peer_pid(),
                        uid,
                    };
                    match tx.try_send((Channel::new(h), peer)) {
                        Ok(()) => {}
                        Err(TrySendError::Full((c, _))) => refuse_busy(&c),
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            })?;
        let (s, cur) = (Arc::clone(&stop), Arc::clone(&current));
        let worker = std::thread::Builder::new()
            .name("sessiond-adopt".into())
            .spawn(move || work(&deps, &rx, &s, &cur));
        let worker = match worker {
            Ok(w) => w,
            Err(e) => {
                stop.store(true, Ordering::Release);
                stopper.stop();
                let _ = accept.join();
                return Err(e);
            }
        };
        Ok(Self {
            path,
            stop,
            current,
            accept: Some(accept),
            worker: Some(worker),
            stopper,
        })
    }

    /// [`Server::start`], serving peers whose uid is `uid` (tests: a
    /// peer of "another user").
    #[cfg(unix)]
    pub(crate) fn start_for(path: PathBuf, deps: Deps, uid: u32) -> io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        // Only the endpoint's lock holder gets here, so a leftover socket
        // is a crashed daemon's: removed (and only a socket).
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            if !m.file_type().is_socket() {
                return Err(io::Error::other(format!(
                    "{} exists and is not a socket",
                    path.display()
                )));
            }
            std::fs::remove_file(&path)?;
        }
        let l = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let current: Arc<Mutex<Option<Closer>>> = Arc::default();
        let (tx, rx) = sync_channel::<(Channel, Peer)>(WAITING);
        let s = Arc::clone(&stop);
        let accept = std::thread::Builder::new()
            .name("sessiond-adopt-accept".into())
            .spawn(move || {
                for c in l.incoming() {
                    if s.load(Ordering::Acquire) {
                        return;
                    }
                    let Ok(c) = c else { continue };
                    // Our user only, before anything is read (the directory
                    // is private as well).
                    let Ok(peer) = crabitty_pty::handover::peer_cred(&c) else {
                        continue;
                    };
                    if peer.uid != uid {
                        continue;
                    }
                    let peer = Peer {
                        pid: peer.pid,
                        uid: peer.uid,
                    };
                    match tx.try_send((Channel::new(c), peer)) {
                        Ok(()) => {}
                        Err(TrySendError::Full((c, _))) => refuse_busy(&c),
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            })?;
        let (s, cur) = (Arc::clone(&stop), Arc::clone(&current));
        let worker = std::thread::Builder::new()
            .name("sessiond-adopt".into())
            .spawn(move || work(&deps, &rx, &s, &cur));
        let worker = match worker {
            Ok(w) => w,
            Err(e) => {
                stop.store(true, Ordering::Release);
                let _ = UnixStream::connect(&path);
                let _ = accept.join();
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        };
        Ok(Self {
            path,
            stop,
            current,
            accept: Some(accept),
            worker: Some(worker),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Ends a connection being served: what it holds is released.
        if let Some(c) = lock(&self.current).as_ref() {
            close(c);
        }
        // Wakes the accept.
        #[cfg(unix)]
        let _ = UnixStream::connect(&self.path);
        #[cfg(windows)]
        self.stopper.stop();
        for t in [self.accept.take(), self.worker.take()]
            .into_iter()
            .flatten()
        {
            let _ = t.join();
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Too many wait: reads the peer's hello (so the answer is not lost to a
/// reset) and refuses.
fn refuse_busy(ch: &Channel) {
    let wait = Duration::from_secs(1);
    let _ = ch.set_deadline(Some(wait));
    let _ = wire::recv(ch, Some(Instant::now() + wait));
    refuse(ch, RefuseReason::Busy, "too many hand-overs are waiting");
}

fn refuse(ch: &Channel, reason: RefuseReason, text: &str) {
    let m = Msg::Refused {
        reason,
        text: clip(text),
    };
    let _ = wire::send(ch, &m, &[]);
}

fn work(
    deps: &Deps,
    rx: &Receiver<(Channel, Peer)>,
    stop: &AtomicBool,
    current: &Mutex<Option<Closer>>,
) {
    let memory = Memory::default();
    while let Ok((ch, peer)) = rx.recv() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        *lock(current) = closer(&ch);
        // A stop between the check and the store would miss this one.
        if stop.load(Ordering::Acquire) {
            return;
        }
        if let Err(e) = serve(deps, &memory, &ch, peer) {
            log(&format!("the window of {}: {e}", process(peer.pid)));
            // Tells a peer that is still there; one that is gone or broke
            // the framing is just closed.
            let _ = wire::send(&ch, &Msg::Failed(clip(&e)), &[]);
        }
        #[cfg(windows)]
        wait_closed(&ch);
        *lock(current) = None;
    }
}

/// How long the daemon waits on Windows for a window to read its last
/// frame and close the connection.
#[cfg(windows)]
const LAST_FRAME_WAIT: Duration = Duration::from_secs(2);

/// Windows: closing the server's end of a pipe drops what the client has
/// not read yet ("DisconnectNamedPipe", Microsoft Learn): a `Bound` lost
/// that way sends the window on to ask again, a refusal lost that way
/// reads as a lost connection. So after its last frame the daemon waits,
/// [`LAST_FRAME_WAIT`] at most, for the window to close its end first (a
/// window closes once it has the answer). Also ended by the server's
/// stop, through the connection's closer.
#[cfg(windows)]
fn wait_closed(ch: &Channel) {
    let _ = ch.set_deadline(Some(LAST_FRAME_WAIT));
    let _ = wire::recv(ch, Some(Instant::now() + LAST_FRAME_WAIT));
}

/// The hold of a connection: released when the connection is done with it,
/// however that happens (a no-op once the actor made the session).
struct Held {
    handle: ActorHandle,
    hold: AdoptHold,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.handle.post(ActorMsg::AdoptRelease(self.hold.session));
    }
}

/// One connection. An error is sent to the peer as `Failed` by the caller;
/// by then everything this function held is dropped.
fn serve(deps: &Deps, memory: &Memory, ch: &Channel, peer: Peer) -> Result<(), String> {
    let start = Instant::now();
    let total = start + TOTAL_WAIT;
    let step = || Some((Instant::now() + STEP_WAIT).min(total));
    // Bounds the daemon's own writes; reads carry their deadline.
    ch.set_deadline(Some(STEP_WAIT))
        .map_err(|e| e.to_string())?;
    let hello = match wire::recv(ch, Some(start + HELLO_WAIT)).map_err(|e| e.to_string())? {
        (Msg::Hello(h), _) => h,
        _ => return Err("out of order: no hello".into()),
    };
    if hello.version != wire::VERSION
        || hello.saved_state_version > crabitty_vt_core::snapshot::SAVED_STATE_VERSION
    {
        refuse(
            ch,
            RefuseReason::Version,
            &format!(
                "the window speaks hand-over version {} with saved state {}, the daemon {} with {}",
                hello.version,
                hello.saved_state_version,
                wire::VERSION,
                crabitty_vt_core::snapshot::SAVED_STATE_VERSION
            ),
        );
        return Ok(());
    }
    let welcome = Msg::Welcome(Welcome {
        version: wire::VERSION,
        conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
        saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
    });
    wire::send(ch, &welcome, &[]).map_err(|e| e.to_string())?;
    let (reserve, free_name) = match wire::recv(ch, step()).map_err(|e| e.to_string())? {
        (Msg::Reserve(r), _) => (r, false),
        (Msg::ReserveFree(r), _) => (r, true),
        (Msg::Query { session }, _) => return answer_query(deps, memory, ch, session),
        (Msg::Failed(_), _) => return Ok(()),
        _ => return Err("out of order: a reservation or a question was expected".into()),
    };

    // Not while the daemon hands itself over.
    let Ok(_gate) = deps.gate.try_lock() else {
        refuse(ch, RefuseReason::Busy, "the daemon is being upgraded");
        return Ok(());
    };
    // Reserve: the actor holds the name and gives the ids.
    let (tx, rx) = channel();
    let asked = deps.handle.post(ActorMsg::AdoptReserve {
        name: reserve.name.clone(),
        tabs: reserve.tabs,
        panes: reserve.panes,
        parked: reserve.parked,
        free_name,
        reply: tx,
    });
    // Waited for without a deadline: an answer that came after the
    // connection gave up would leave the name held.
    let hold = match rx.recv() {
        Ok(Ok(h)) if asked => h,
        Ok(Err(no)) => {
            let (reason, text) = match no {
                AdoptRefusal::NameTaken(t) => (RefuseReason::NameTaken, t),
                AdoptRefusal::Limits(t) => (RefuseReason::Limits, t),
                AdoptRefusal::Busy(t) => (RefuseReason::Busy, t),
                AdoptRefusal::Other(t) => (RefuseReason::Other, t),
            };
            refuse(ch, reason, &text);
            return Ok(());
        }
        _ => {
            refuse(ch, RefuseReason::Other, "the daemon is stopping");
            return Ok(());
        }
    };
    let held = Held {
        handle: deps.handle.clone(),
        hold,
    };
    let sid = held.hold.session;
    let ids = Reserved {
        session: sid.0,
        tab_ids: held.hold.tabs.clone(),
        pane_ids: held.hold.panes.iter().map(|p| p.0).collect(),
    };
    let reserved = if free_name {
        Msg::ReservedAs {
            name: held.hold.name.clone(),
            reserved: ids,
        }
    } else {
        Msg::Reserved(ids)
    };
    wire::send(ch, &reserved, &[]).map_err(|e| e.to_string())?;

    // Session: the layout must be the reserved one.
    let session = match wire::recv(ch, step()).map_err(|e| e.to_string())? {
        (Msg::Session(s), _) => *s,
        (Msg::Failed(_), _) => return Ok(()),
        _ => return Err("out of order: the layout was expected".into()),
    };
    let saved = check_session(&reserve, &held.hold, session)?;
    let want: BTreeSet<PaneId> = saved.doc.panes.iter().map(|f| f.pane).collect();

    // Panes: checked and stored, nothing read from any PTY.
    let mut panes: HashMap<PaneId, Adopted> = HashMap::new();
    loop {
        let (m, mut fds) = wire::recv(ch, step()).map_err(|e| e.to_string())?;
        let (mut p, how) = match m {
            Msg::Pane(p) => (p, Handed::Fds),
            Msg::PaneAt(p, t) => (p, Handed::Started(t)),
            Msg::PaneHosted(p, c) => (p, Handed::Hosted(c)),
            // The connection of a pane already sent: its fact and its
            // marks mode stay with it.
            Msg::PaneRemote(r) => {
                let found = if r.session == sid.0 {
                    panes.get_mut(&PaneId(r.pane))
                } else {
                    None
                };
                let Some(a) = found else {
                    return Err(format!(
                        "pane {}: a connection of a pane that was not sent",
                        r.pane
                    ));
                };
                super::run::handed_remote(a, &r)?;
                continue;
            }
            Msg::End => break,
            Msg::Failed(_) => return Ok(()),
            _ => return Err("out of order: a pane or the end was expected".into()),
        };
        let id = PaneId(p.pane);
        if p.session != sid.0 || !want.contains(&id) {
            return Err(format!("pane {}: not a pane of the layout", p.pane));
        }
        if panes.contains_key(&id) {
            return Err(format!("pane {}: sent twice", p.pane));
        }
        let (a, _) = super::run::adopt_pane(&deps.startup, &mut p, how, &mut fds)?;
        panes.insert(id, a);
    }
    if panes.len() != want.len() {
        return Err("a pane of the layout was not sent".into());
    }
    // Windows: each pane's claim stays untaken here; the factory takes it
    // when the actor starts that pane (`pane::UpgradeFactory`). A pane
    // whose host refuses is not started, so the actor names it in
    // `not_started` and the window keeps it. An actor that refuses the
    // session took no claim at all: every host is still the window's,
    // which resumes its panes.

    // End: the factory's table gets the panes, the actor makes the session.
    let count = panes.len();
    {
        let mut table = lock(&deps.adopted);
        for (p, a) in panes {
            table.insert((sid, p), a);
        }
    }
    let (tx, rx) = channel();
    let asked = deps.handle.post(ActorMsg::Adopt {
        saved: Box::new(saved),
        pid: peer.pid,
        uid: peer.uid,
        reply: tx,
    });
    // No deadline here either: the answer decides who runs the panes.
    let answer = rx.recv();
    // Whatever the factory did not claim is let go, never signalled.
    let left: Vec<Adopted> = {
        let mut table = lock(&deps.adopted);
        let keys: Vec<_> = table.keys().filter(|k| k.0 == sid).copied().collect();
        keys.iter().filter_map(|k| table.remove(k)).collect()
    };
    drop(left);
    let not_started: Vec<u64> = match answer {
        Ok(Ok(v)) if asked => v.into_iter().map(|p| p.0).collect(),
        Ok(Err(e)) => return Err(e),
        _ => return Err("the daemon is stopping".into()),
    };
    log(&format!(
        "the window of {} is session {} now ({count} panes, {} not started)",
        process(peer.pid),
        sid.0,
        not_started.len()
    ));
    {
        let mut m = lock(memory);
        if m.len() == REMEMBERED {
            m.pop_front();
        }
        m.push_back((sid.0, not_started.clone()));
    }
    drop(held);
    // The session runs whether or not the window hears of it.
    let bound = Msg::Bound {
        session: sid.0,
        not_started,
    };
    let _ = wire::send(ch, &bound, &[]);
    Ok(())
}

/// The `Session` frame against the reservation: the held id and name, the
/// reserved counts, held ids only; then the checks of a layout file.
fn check_session(
    r: &Reserve,
    hold: &AdoptHold,
    s: SessionDoc,
) -> Result<crate::persist::SavedSession, String> {
    let doc = s.doc;
    if doc.session != hold.session || doc.name != hold.name {
        return Err("the layout is not the reserved session".into());
    }
    if (doc.cols, doc.rows) != (r.cols, r.rows) {
        return Err("the layout has another size than the reservation".into());
    }
    let in_tabs: usize = doc.tabs.iter().map(|t| t.root.panes().len()).sum();
    if doc.tabs.len() != r.tabs as usize
        || in_tabs != r.panes as usize
        || doc.tray.len() != r.parked as usize
    {
        return Err("the layout has other counts than the reservation".into());
    }
    if doc.tabs.iter().any(|t| !hold.tabs.contains(&t.id.0))
        || doc.panes.iter().any(|f| !hold.panes.contains(&f.pane))
    {
        return Err("the layout uses an id that was not reserved".into());
    }
    let facts: Vec<LaunchFacts> = s
        .facts
        .into_iter()
        .map(|f| LaunchFacts {
            pane: PaneId(f.pane),
            profile: f.profile,
            argv: f.argv,
            cwd: f.cwd.map(PathBuf::from),
            title: f.title,
        })
        .collect();
    let now = crate::actor::now_ms();
    let saved = crate::persist::SavedSession::new(now, now, doc, &facts);
    saved
        .validate()
        .map_err(|e| format!("the layout cannot be used: {e}"))?;
    Ok(saved)
}

/// `Query`: whether the session runs, with what is remembered of its
/// hand-over.
fn answer_query(deps: &Deps, memory: &Memory, ch: &Channel, session: u64) -> Result<(), String> {
    let (tx, rx) = channel();
    let asked = deps.handle.post(ActorMsg::AdoptQuery {
        session: SessionId(session),
        reply: tx,
    });
    let runs = match rx.recv_timeout(STEP_WAIT) {
        Ok(r) if asked => r,
        _ => return Err("the daemon is stopping".into()),
    };
    let m = if runs {
        let not_started = lock(memory)
            .iter()
            .find(|(s, _)| *s == session)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        Msg::Bound {
            session,
            not_started,
        }
    } else {
        Msg::Unknown
    };
    wire::send(ch, &m, &[]).map_err(|e| e.to_string())
}

// ------------------------------------------------------------- the window

/// Why a step of the window's half failed.
#[derive(Debug)]
pub enum ClientError {
    /// The daemon said no before it held anything (`Refused`).
    Refused {
        /// Why.
        reason: RefuseReason,
        /// For a person.
        text: String,
    },
    /// The daemon stopped the hand-over (`Failed`): it holds nothing.
    Failed(String),
    /// The connection failed, timed out or carried something unexpected.
    /// Before [`Client::end`] was called the daemon holds nothing once the
    /// connection is closed; after it, the outcome is not known: ask with
    /// [`query`].
    Channel(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { text, .. } | Self::Failed(text) | Self::Channel(text) => {
                f.write_str(text)
            }
        }
    }
}

impl std::error::Error for ClientError {}

impl From<WireError> for ClientError {
    fn from(e: WireError) -> Self {
        Self::Channel(e.to_string())
    }
}

/// The daemon's `Bound`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    /// The session.
    pub session: u64,
    /// Panes the daemon does not run: the window keeps them.
    pub not_started: Vec<u64>,
}

/// The answer to a [`query`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryAnswer {
    /// The session runs: the hand-over went through.
    Bound(Bound),
    /// No such session: the daemon holds nothing of the window.
    Unknown,
}

/// The window's half of a hand-over (Unix), one blocking call per step (to
/// be driven off the user-interface thread):
/// [`Client::connect`], [`Client::reserve`], [`Client::send_session`],
/// [`Client::send_pane`] for every pane of the layout, [`Client::end`].
/// Dropping it before `end` gives everything up: the daemon lets go of
/// what it was sent, without a signal to any program.
#[cfg(unix)]
#[derive(Debug)]
pub struct Client {
    ch: Channel,
    welcome: Welcome,
}

#[cfg(unix)]
impl Client {
    /// Connects to the adopt socket at `path` ([`super::adopt_path`]),
    /// checks that the socket and its listener are this user's, and says
    /// hello. `wait` bounds this and every later step (the answer to the
    /// hello may take as long as the hand-overs waiting before this one).
    pub fn connect(path: &Path, app_version: &str, wait: Duration) -> Result<Self, ClientError> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let io = |e: io::Error| ClientError::Channel(format!("{}: {e}", path.display()));
        let me = rustix::process::geteuid().as_raw();
        let m = std::fs::symlink_metadata(path).map_err(io)?;
        if !m.file_type().is_socket() || m.uid() != me {
            return Err(ClientError::Channel(format!(
                "{} is not a socket of this user",
                path.display()
            )));
        }
        let sock = UnixStream::connect(path).map_err(io)?;
        if !crabitty_pty::handover::peer_cred(&sock).is_ok_and(|p| p.uid == me) {
            return Err(ClientError::Channel(
                "the daemon at the socket is not this user's".into(),
            ));
        }
        let ch = Channel::new(sock);
        ch.set_deadline(Some(wait)).map_err(io)?;
        let hello = Msg::Hello(Hello {
            magic: wire::MAGIC,
            version: wire::VERSION,
            pid: std::process::id(),
            app_version: clip(app_version),
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_version: crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
        });
        let mut c = Self {
            ch,
            welcome: Welcome {
                version: 0,
                conformance_rev: 0,
                saved_state_version: 0,
            },
        };
        c.send(&hello, &[])?;
        match c.recv()? {
            Msg::Welcome(w) if w.version == wire::VERSION => c.welcome = w,
            Msg::Welcome(w) => {
                return Err(ClientError::Refused {
                    reason: RefuseReason::Version,
                    text: format!("the daemon speaks hand-over version {}", w.version),
                });
            }
            _ => return Err(ClientError::Channel("out of order: no welcome".into())),
        }
        Ok(c)
    }

    /// What the daemon said about itself.
    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Bounds every later step (`None`: wait for ever).
    pub fn set_deadline(&self, wait: Option<Duration>) -> io::Result<()> {
        self.ch.set_deadline(wait)
    }

    /// Asks the daemon to hold the name and to give ids for the counts.
    /// [`ClientError::Refused`] with `NameTaken` means: try another name
    /// on a new connection.
    pub fn reserve(&mut self, r: Reserve) -> Result<Reserved, ClientError> {
        let (tabs, panes) = (r.tabs as usize, (r.panes + r.parked) as usize);
        self.send(&Msg::Reserve(r), &[])?;
        match self.recv()? {
            Msg::Reserved(got) if got.tab_ids.len() == tabs && got.pane_ids.len() == panes => {
                Ok(got)
            }
            _ => Err(ClientError::Channel("out of order: no reservation".into())),
        }
    }

    /// Sends the layout, written with the reserved ids, and how each pane
    /// was started.
    pub fn send_session(
        &mut self,
        doc: LayoutDoc,
        facts: Vec<PaneStart>,
    ) -> Result<(), ClientError> {
        self.send(&Msg::Session(Box::new(SessionDoc { doc, facts })), &[])
    }

    /// Sends one pane. `fds` is the PTY master and the pidfd of a pane
    /// whose program runs (`p.live`), `None` otherwise. The window keeps
    /// its own descriptors and must not read from the master from the
    /// moment it took the pane's saved state until the outcome is known.
    pub fn send_pane(
        &mut self,
        p: &PaneMsg,
        fds: Option<(BorrowedFd<'_>, BorrowedFd<'_>)>,
    ) -> Result<(), ClientError> {
        // The frame owns its copy (wiped when dropped, as `p` is).
        let m = Msg::Pane(p.clone());
        match fds {
            Some((master, pidfd)) => self.send(&m, &[master, pidfd]),
            None => self.send(&m, &[]),
        }
    }

    /// Sends one pane whose program is named by its start time in
    /// microseconds (`started_us`; macOS), with its PTY master when its
    /// program runs (`p.live`).
    pub fn send_pane_at(
        &mut self,
        p: &PaneMsg,
        started_us: u64,
        master: Option<BorrowedFd<'_>>,
    ) -> Result<(), ClientError> {
        let m = Msg::PaneAt(p.clone(), started_us);
        match master {
            Some(fd) => self.send(&m, &[fd]),
            None => self.send(&m, &[]),
        }
    }

    /// Sends the connection the pane sent just before makes: its facts and
    /// whether a command mark had come on it. Only to a daemon whose
    /// control hello offers `REMOTE_MARKS`.
    pub fn send_remote(&mut self, r: super::wire::PaneRemoteMsg) -> Result<(), ClientError> {
        self.send(&Msg::PaneRemote(r), &[])
    }

    /// Says that every pane was sent and waits for the outcome. `Ok`: the
    /// session runs and the daemon reads the panes (except those in
    /// `not_started`). [`ClientError::Failed`]: the daemon holds nothing.
    /// [`ClientError::Channel`]: not known, ask with [`query`].
    pub fn end(mut self) -> Result<Bound, ClientError> {
        self.send(&Msg::End, &[])?;
        match self.recv()? {
            Msg::Bound {
                session,
                not_started,
            } => Ok(Bound {
                session,
                not_started,
            }),
            _ => Err(ClientError::Channel("out of order: no outcome".into())),
        }
    }

    /// Gives the hand-over up with a reason for the daemon's log.
    pub fn abandon(self, why: &str) {
        let _ = wire::send(&self.ch, &Msg::Failed(clip(why)), &[]);
    }

    /// Sends; when that fails because the daemon already closed, its last
    /// word (a `Failed` or `Refused` still unread) is the error.
    fn send(&mut self, m: &Msg, fds: &[BorrowedFd<'_>]) -> Result<(), ClientError> {
        match wire::send(&self.ch, m, fds) {
            Ok(()) => Ok(()),
            Err(WireError::Io(e)) => {
                let until = Instant::now() + Duration::from_secs(1);
                match wire::recv(&self.ch, Some(until)) {
                    Ok((m, _)) => Err(said_no(m)),
                    Err(_) => Err(WireError::Io(e).into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Receives the next frame; a `Failed` or `Refused` is the error.
    fn recv(&mut self) -> Result<Msg, ClientError> {
        match wire::recv(&self.ch, None)?.0 {
            m @ (Msg::Failed(_) | Msg::Refused { .. }) => Err(said_no(m)),
            m => Ok(m),
        }
    }
}

#[cfg(unix)]
fn said_no(m: Msg) -> ClientError {
    match m {
        Msg::Failed(text) => ClientError::Failed(text),
        Msg::Refused { reason, text } => ClientError::Refused { reason, text },
        _ => ClientError::Channel("out of order".into()),
    }
}

/// Asks, on a fresh connection, whether the hand-over that reserved
/// `session` ended bound. The daemon answers after any hand-over still in
/// progress has ended, so the answer is final: `Bound` means the daemon
/// runs the panes, `Unknown` that it holds nothing of them. An error means
/// the daemon could not be asked (gone, or `wait` passed): ask again.
#[cfg(unix)]
pub fn query(
    path: &Path,
    app_version: &str,
    session: u64,
    wait: Duration,
) -> Result<QueryAnswer, ClientError> {
    let mut c = Client::connect(path, app_version, wait)?;
    c.send(&Msg::Query { session }, &[])?;
    match c.recv()? {
        Msg::Bound {
            session: s,
            not_started,
        } if s == session => Ok(QueryAnswer::Bound(Bound {
            session,
            not_started,
        })),
        Msg::Unknown => Ok(QueryAnswer::Unknown),
        _ => Err(ClientError::Channel("out of order: no answer".into())),
    }
}

// Linux: the tests hand over real PTYs with their pidfds.
#[cfg(all(test, target_os = "linux"))]
mod tests;
