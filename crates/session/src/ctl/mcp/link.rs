//! The server's control attachments, shared by the calls in flight.
//!
//! A command-line [`Attachment`](super::super::control::Attachment) serves
//! one call at a time. Here a ten-minute `pane_wait` must not hold up a
//! `pane_run` in the same session, so each attachment's connection is
//! owned by one thread ([`Link`]): it sends the calls handed to it, reads
//! every message, and gives each answer to the call whose number it
//! repeats. Calls in flight on one attachment share its "allow for this
//! session" answers, which the daemon ties to the attachment.
//!
//! [`Links`] keeps at most [`LINKS_MAX`] attachments, one per session and
//! client name: a request under another client name never uses an
//! attachment opened under another (its old one is closed once its calls
//! ended). When a fifth is needed, the one used least recently with no
//! call in flight is closed; if every one has a call in flight, the call
//! is refused with `limit`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crabitty_session_client::ClientError;
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::Rights;
use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::layout::LayoutDoc;
use crabitty_session_proto::msg::ControlMsg;
use crabitty_session_transport::TransportError;

use super::super::control::{
    Attachment, CANCEL_WAIT, CallPort, Caller, CtlError, Hooks, PING_AFTER, POLL, answer_of,
};

/// Most control attachments the server keeps open at a time.
pub(crate) const LINKS_MAX: usize = 4;
/// While no call waits, how long the thread sleeps between looks at the
/// connection.
const IDLE: Duration = Duration::from_millis(250);
/// While calls wait, how long one read of the connection waits.
const BUSY: Duration = Duration::from_millis(20);

type Reply = Sender<Result<ControlMsg, CtlError>>;

enum Cmd {
    Call {
        call: u32,
        msg: Box<ControlMsg>,
        reply: Reply,
    },
    Cancel(u32),
    /// The caller gave up on a cancelled call: its entry goes, and a late
    /// answer is skipped as one for an unknown call.
    Forget(u32),
    Close,
}

/// The connection was lost (the next call reconnects).
fn lost() -> CtlError {
    CtlError::Client(ClientError::Transport(TransportError::Io(
        std::io::Error::other("the connection to the background session service was lost"),
    )))
}

/// One control attachment, its connection owned by a thread of its own.
pub(crate) struct Link {
    tx: Sender<Cmd>,
    next: AtomicU32,
    alive: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// The session.
    pub session: SessionId,
    /// The session's name.
    pub name: String,
    /// The label it opened with (`mcp:` and the client's name).
    pub label: String,
    /// The daemon's id of the attachment.
    pub control: u64,
    /// The rights granted.
    pub rights: Rights,
    /// The session's layout: from the open, replaced each time a layout
    /// of the session was read since (a short-lived attachment of a
    /// resolution, the session list).
    layout: Mutex<LayoutDoc>,
    /// Calls in flight on it.
    in_flight: AtomicUsize,
    last_used: Mutex<Instant>,
    /// A request under another client name came: closed once its calls
    /// ended, never used again.
    retiring: AtomicBool,
}

impl Link {
    /// Takes over an open attachment.
    pub(crate) fn start(att: Attachment, label: String) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let session = att.session;
        let name = att.name.clone();
        let control = att.control;
        let rights = att.rights;
        let layout = att.layout.clone();
        let port = att.into_port();
        let flag = Arc::clone(&alive);
        let thread = std::thread::Builder::new()
            .name("mcp-link".into())
            .spawn(move || pump(port, &rx, &flag))
            .ok();
        if thread.is_none() {
            alive.store(false, Ordering::Release);
        }
        Arc::new(Self {
            tx,
            next: AtomicU32::new(1),
            alive,
            thread: Mutex::new(thread),
            session,
            name,
            label,
            control,
            rights,
            layout: Mutex::new(layout),
            in_flight: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
            retiring: AtomicBool::new(false),
        })
    }

    /// Whether its connection still stands.
    pub(crate) fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Closes the connection: the daemon drops what it still holds for it
    /// (a write that waits for a person is withdrawn, nothing is typed).
    pub(crate) fn close(&self) {
        let _ = self.tx.send(Cmd::Close);
        self.alive.store(false, Ordering::Release);
    }

    /// Waits for the thread to end after [`Self::close`].
    pub(crate) fn join(&self) {
        let t = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(t) = t {
            let _ = t.join();
        }
    }

    /// The layout as last read.
    pub(crate) fn layout(&self) -> LayoutDoc {
        self.layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Keeps `layout`, read just now for this session.
    pub(crate) fn set_layout(&self, layout: LayoutDoc) {
        *self
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = layout;
    }

    fn busy(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

/// Sends calls on `link` as one of the calls in flight. Of the hooks only
/// `interrupt` is used (the server prints nothing while a call waits and
/// subscribes to no events).
pub(crate) struct LinkCaller(pub Arc<Link>);

impl Caller for LinkCaller {
    fn call(
        &mut self,
        make: impl FnOnce(u32) -> ControlMsg,
        hooks: &mut Hooks<'_>,
    ) -> Result<ControlMsg, CtlError> {
        let link = &self.0;
        let call = loop {
            let n = link.next.fetch_add(1, Ordering::Relaxed);
            if n != 0 {
                break n;
            }
        };
        let (reply, rx) = mpsc::channel();
        link.tx
            .send(Cmd::Call {
                call,
                msg: Box::new(make(call)),
                reply,
            })
            .map_err(|_| lost())?;
        let mut cancelled: Option<Instant> = None;
        loop {
            match rx.recv_timeout(POLL) {
                Ok(r) => return r,
                Err(RecvTimeoutError::Disconnected) => return Err(lost()),
                Err(RecvTimeoutError::Timeout) => {
                    if cancelled.is_none()
                        && hooks.interrupt.is_some_and(|f| f.load(Ordering::Acquire))
                    {
                        let _ = link.tx.send(Cmd::Cancel(call));
                        cancelled = Some(Instant::now());
                    }
                    if cancelled.is_some_and(|t| t.elapsed() > CANCEL_WAIT) {
                        let _ = link.tx.send(Cmd::Forget(call));
                        return Err(CtlError::Cancelled);
                    }
                }
            }
        }
    }
}

/// The thread of one attachment.
fn pump(mut port: Box<dyn CallPort>, rx: &Receiver<Cmd>, alive: &AtomicBool) {
    let mut pending: HashMap<u32, Reply> = HashMap::new();
    let mut last_sent = Instant::now();
    let mut nonce = 0u64;
    let end = loop {
        // What the calls ask for.
        let first = if pending.is_empty() {
            match rx.recv_timeout(IDLE) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break None,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break None,
            }
        };
        let mut closing = false;
        let mut failed = None;
        let mut next = first;
        while let Some(c) = next.take() {
            match c {
                Cmd::Call { call, msg, reply } => {
                    if let std::collections::hash_map::Entry::Vacant(slot) = pending.entry(call) {
                        match port.send(*msg) {
                            Ok(()) => {
                                last_sent = Instant::now();
                                slot.insert(reply);
                            }
                            Err(e) => {
                                let _ = reply.send(Err(CtlError::Client(e)));
                                failed = Some(lost());
                            }
                        }
                    } else {
                        let _ = reply.send(Err(CtlError::Refused {
                            name: Refusal::Limit,
                            message: "too many calls are in progress".into(),
                        }));
                    }
                }
                Cmd::Cancel(call) => {
                    if pending.contains_key(&call)
                        && port.send(ControlMsg::CallCancel { call }).is_ok()
                    {
                        last_sent = Instant::now();
                    }
                }
                Cmd::Forget(call) => {
                    pending.remove(&call);
                }
                Cmd::Close => closing = true,
            }
            if closing || failed.is_some() {
                break;
            }
            next = rx.try_recv().ok();
        }
        if closing {
            break None;
        }
        if let Some(e) = failed {
            break Some(e);
        }
        if last_sent.elapsed() >= PING_AFTER {
            nonce = nonce.wrapping_add(1);
            if port.send(ControlMsg::Ping { nonce }).is_err() {
                break Some(lost());
            }
            last_sent = Instant::now();
        }
        // What the daemon sent.
        let wait = if pending.is_empty() {
            Duration::from_millis(1)
        } else {
            BUSY
        };
        let mut deadline = Instant::now() + wait;
        let mut gone = None;
        loop {
            match port.next(deadline) {
                Ok(None) => break,
                Ok(Some(m)) => {
                    if let Some(call) = answer_of(&m) {
                        if let Some(reply) = pending.remove(&call) {
                            let r = match m {
                                ControlMsg::CallError { name, message, .. } => {
                                    Err(CtlError::Refused { name, message })
                                }
                                other => Ok(other),
                            };
                            let _ = reply.send(r);
                        }
                    } else {
                        match m {
                            ControlMsg::Bye { reason } => {
                                gone = Some(CtlError::Closed(reason));
                                break;
                            }
                            // An in-order refusal: this attachment sends
                            // none, so its state is unknown; end it.
                            ControlMsg::Error { code, message, .. } => {
                                gone = Some(CtlError::Daemon { code, message });
                                break;
                            }
                            // Pongs and event notices (none are asked for).
                            _ => {}
                        }
                    }
                    // Read on what is buffered without waiting longer.
                    deadline = Instant::now() + Duration::from_millis(1);
                }
                Err(e) => {
                    gone = Some(CtlError::Client(e));
                    break;
                }
            }
        }
        if let Some(e) = gone {
            break Some(e);
        }
    };
    alive.store(false, Ordering::Release);
    for (_, reply) in pending.drain() {
        let e = match &end {
            Some(CtlError::Closed(r)) => CtlError::Closed(*r),
            Some(CtlError::Daemon { code, message }) => CtlError::Daemon {
                code: *code,
                message: message.clone(),
            },
            _ => lost(),
        };
        let _ = reply.send(Err(e));
    }
    drop(port);
}

/// Whether `e` means the attachment is gone and the next call must open a
/// new one.
pub(crate) fn ends_link(e: &CtlError) -> bool {
    matches!(
        e,
        CtlError::Client(_) | CtlError::Closed(_) | CtlError::Daemon { .. }
    )
}

/// The attachments the server holds.
#[derive(Default)]
pub(crate) struct Links {
    all: Vec<Arc<Link>>,
}

/// Why no attachment could be had.
pub(crate) enum Want {
    /// Open a new one for the session (the caller opens it and hands it
    /// back with [`Links::add`]).
    Open,
    /// This one serves the call.
    Use(Arc<Link>),
}

impl Links {
    /// The attachment for `session` and `label`, marked as used by one
    /// more call; or what to do instead. A link under another label for
    /// the session is retired; when [`LINKS_MAX`] are open and every one
    /// has a call in flight, `limit`.
    pub(crate) fn get(&mut self, session: SessionId, label: &str) -> Result<Want, CtlError> {
        self.sweep();
        for l in &self.all {
            if l.session != session || !l.alive() || l.retiring.load(Ordering::Acquire) {
                continue;
            }
            if l.label == label {
                l.in_flight.fetch_add(1, Ordering::AcqRel);
                return Ok(Want::Use(Arc::clone(l)));
            }
            l.retiring.store(true, Ordering::Release);
        }
        self.sweep();
        if self.all.iter().filter(|l| l.alive()).count() >= LINKS_MAX {
            let idle = self
                .all
                .iter()
                .enumerate()
                .filter(|(_, l)| l.alive() && l.busy() == 0)
                .min_by_key(|(_, l)| {
                    *l.last_used
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                })
                .map(|(i, _)| i);
            match idle {
                Some(i) => {
                    let l = self.all.remove(i);
                    l.close();
                }
                None => {
                    return Err(CtlError::Refused {
                        name: Refusal::Limit,
                        message: format!(
                            "the server holds {LINKS_MAX} control attachments, each with a call in progress; try again when one ended"
                        ),
                    });
                }
            }
        }
        Ok(Want::Open)
    }

    /// Adds a link just opened, used by one call.
    pub(crate) fn add(&mut self, link: Arc<Link>) {
        link.in_flight.fetch_add(1, Ordering::AcqRel);
        self.all.push(link);
    }

    /// A call on `link` ended; `dead` when its error ended the link.
    pub(crate) fn release(&mut self, link: &Arc<Link>, dead: bool) {
        link.in_flight.fetch_sub(1, Ordering::AcqRel);
        *link
            .last_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
        if dead {
            link.close();
        }
        self.sweep();
    }

    /// Closes and forgets links that are dead, or retiring with no call
    /// in flight.
    fn sweep(&mut self) {
        self.all.retain(|l| {
            let keep = l.alive() && !(l.retiring.load(Ordering::Acquire) && l.busy() == 0);
            if !keep && l.busy() == 0 {
                l.close();
            }
            keep || l.busy() > 0
        });
    }

    /// Keeps `layout` for the live link of `session` under `label`, if
    /// there is one.
    pub(crate) fn refresh(&self, session: SessionId, label: &str, layout: &LayoutDoc) {
        for l in &self.all {
            if l.session == session && l.label == label && l.alive() {
                l.set_layout(layout.clone());
            }
        }
    }

    /// Closes every link and waits for their threads.
    pub(crate) fn close_all(&mut self) {
        for l in &self.all {
            l.close();
        }
        for l in self.all.drain(..) {
            l.join();
        }
    }
}
