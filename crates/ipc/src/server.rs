//! The accept thread and its hand-off to the UI thread.
//!
//! One thread accepts; each connection is handled on a short-lived thread
//! of its own (at most [`MAX_CONNECTIONS`] at once; more are closed at
//! once), so a client that connects and stays silent never delays the
//! next one. A client has [`HELLO_TIMEOUT`] per frame. For each
//! connection: peer check (in `sys`), hello,
//! request, validation, then the request is queued for the UI thread, the
//! shell's wake function runs, and the thread waits up to
//! [`REPLY_TIMEOUT`] for [`Incoming::reply`]. Without a reply in time the
//! client gets [`Response::Failed`]; the queued request stays queued and
//! the window may still open (spec 10.4).
//!
//! Version 2 (remote-sessions spec 8.3): the hello picks the highest
//! version both sides speak ([`crate::negotiate`]); the request is decoded
//! as that version defines it. `OpenSession` requests go to their own queue
//! ([`Server::try_next_session`], [`IncomingSession`]) when the shell
//! serves sessions ([`ServeOptions::sessions`]); otherwise they are
//! answered at once with [`Response::Failed`]. The version-1 queue and
//! [`InstanceRequest`] are unchanged, so a shell that knows nothing of
//! sessions keeps working.
//!
//! Version 3: `Windows`, `Promote` and `Inside` go to a third queue
//! ([`Server::try_next_windows`], [`IncomingWindows`]) when the shell
//! serves them ([`ServeOptions::windows`]). An `Inside` is answered from
//! [`IncomingWindows::peer_pid`], never from anything the client sent. A `Promote` is answered when
//! the hand-over's outcome is known, so its connection waits up to
//! [`PROMOTE_REPLY_TIMEOUT`] instead of [`REPLY_TIMEOUT`]; the UI thread
//! never waits, it replies when it knows. At most [`MAX_PROMOTES`] such
//! waits run at once, so they cannot use up the connections that open
//! windows.
//!
//! Version 4: `LayoutApply` and `LayoutSave` go to a fourth queue
//! ([`Server::try_next_layout`], [`IncomingLayout`]) when the shell serves
//! them ([`ServeOptions::layouts`]); otherwise they are answered at once
//! with [`Response::Failed`]. A `LayoutApply` is answered when the last
//! window of the layout has opened, so its connection waits up to
//! [`LAYOUT_REPLY_TIMEOUT`]; at most [`MAX_LAYOUT_APPLIES`] such waits run
//! at once. The request names a file; nothing here opens it.
//!
//! Version 5: an `OpenSessionNoted` goes to the session queue as an
//! `OpenSession` does, its note in [`OpenSessionWindow::note`] (checked for
//! its length only; the UI thread cleans it before a window shows it).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::request::{
    InstanceRequest, LayoutRequest, OpenSessionWindow, Validated, WindowsRequest, validate,
};
use crate::sys::{SysConn, SysListener, SysStopper};
use crate::{
    ClientHello, HELLO_TIMEOUT, IpcError, LAYOUT_REPLY_TIMEOUT, LAYOUT_SAVE_REPLY_TIMEOUT,
    PROMOTE_REPLY_TIMEOUT, REPLY_TIMEOUT, Response, ServerHello, negotiate, read_frame,
    read_request, write_frame,
};

/// How a [`Server`] serves (see [`crate::Listener::serve_with`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServeOptions {
    /// Queue `OpenSession` requests (version 2) for
    /// [`Server::try_next_session`]; without it they are answered
    /// [`Response::Failed`] at once.
    pub sessions: bool,
    /// Queue `Windows`, `Promote` and `Inside` requests (version 3) for
    /// [`Server::try_next_windows`]; without it they are answered
    /// [`Response::Failed`] at once.
    pub windows: bool,
    /// How long a `Promote` waits for its answer; `None`:
    /// [`PROMOTE_REPLY_TIMEOUT`] (tests set a short time).
    pub promote_reply: Option<std::time::Duration>,
    /// Queue `LayoutApply` and `LayoutSave` requests (version 4) for
    /// [`Server::try_next_layout`]; without it they are answered
    /// [`Response::Failed`] at once.
    pub layouts: bool,
    /// How long a `LayoutApply` waits for its answer; `None`:
    /// [`LAYOUT_REPLY_TIMEOUT`] (tests set a short time).
    pub layout_reply: Option<std::time::Duration>,
}

/// The message for an `OpenSession` a shell does not serve.
pub(crate) const NO_SESSIONS: &str = "session windows cannot be opened on this system";

/// The message when the window of an `Open` was not confirmed in time.
pub(crate) const OPEN_LATE: &str = "the window was not confirmed in time and may still open";

/// The message when a request was dropped unanswered.
pub(crate) const NOT_HANDLED: &str = "the request was not handled";

/// The message when the process is shutting down and takes no request.
fn shutting_down() -> String {
    format!("{} is shutting down", crabitty_brand::PRODUCT_NAME)
}

/// The message for a `Windows`, `Promote` or `Inside` a shell does not
/// serve.
pub(crate) const NO_WINDOWS: &str =
    "open windows cannot be listed or made into sessions on this system";

/// The message when a hand-over's outcome is not known in time.
pub(crate) const PROMOTE_PENDING: &str =
    "the window is still becoming a session, and whether that worked is not known yet";

/// The message when too many hand-overs are waiting for their outcome.
pub(crate) const PROMOTE_BUSY: &str =
    "too many windows are becoming sessions at the same time; try again in a moment";

/// `Promote` requests waiting for their outcome at the same time; more are
/// answered [`Response::Failed`] at once.
pub(crate) const MAX_PROMOTES: usize = 4;

/// The message for a `LayoutApply` or `LayoutSave` a shell does not serve.
pub(crate) const NO_LAYOUTS: &str = "layouts cannot be applied or saved on this system yet";

/// The message when a layout's windows are not all open in time.
pub(crate) const LAYOUT_PENDING: &str =
    "the layout is still being applied; its other windows may still open";

/// The message when too many layouts are being applied.
pub(crate) const LAYOUT_BUSY: &str = "another layout is still being applied";

/// The message when the open windows cannot be listed in time.
pub(crate) const LAYOUT_SAVE_LATE: &str = "its open windows could not be listed in time";

/// The message for a saved layout that is longer than an answer may be.
pub(crate) const LAYOUT_TOO_LONG: &str = "the layout is too long to save";

/// `LayoutApply` requests waiting for their windows at the same time; more
/// are answered [`Response::Failed`] at once.
pub(crate) const MAX_LAYOUT_APPLIES: usize = 2;

/// A `LayoutApply` or `LayoutSave` request waiting for the UI thread
/// (version 4).
#[derive(Debug)]
pub struct IncomingLayout {
    /// What the client asked for, validated. The file a `LayoutApply`
    /// names has not been opened.
    pub request: LayoutRequest,
    /// As [`Incoming::peer_pid`].
    pub peer_pid: Option<u32>,
    /// As [`Incoming::received`].
    pub received: Instant,
    reply: SyncSender<Response>,
}

impl IncomingLayout {
    /// Answers the client. A `LayoutSave`: at once (within
    /// [`LAYOUT_SAVE_REPLY_TIMEOUT`]). A `LayoutApply`: when its last
    /// window has opened, within [`LAYOUT_REPLY_TIMEOUT`]; the UI thread
    /// keeps the [`IncomingLayout::replier`] and must not wait.
    pub fn reply(self, response: Response) {
        let _ = self.reply.send(response);
    }

    /// Only the means to answer, to keep until the layout is applied.
    /// Dropping it unanswered answers `Failed`.
    #[must_use]
    pub fn replier(self) -> Replier {
        Replier(self.reply)
    }
}

/// A `Windows`, `Promote` or `Inside` request waiting for the UI thread
/// (version 3).
#[derive(Debug)]
pub struct IncomingWindows {
    /// What the client asked for, validated.
    pub request: WindowsRequest,
    /// As [`Incoming::peer_pid`]. A `Promote` and an `Inside` are judged
    /// by it: which window the requester runs in is found from this
    /// process id, never from the message.
    pub peer_pid: Option<u32>,
    /// As [`Incoming::received`].
    pub received: Instant,
    reply: SyncSender<Response>,
}

impl IncomingWindows {
    /// Answers the client. A list: at once (within [`REPLY_TIMEOUT`]). A
    /// `Promote`: when the hand-over's outcome is known, from any thread,
    /// within [`PROMOTE_REPLY_TIMEOUT`]; the UI thread keeps the request
    /// (or its [`IncomingWindows::replier`]) and must not wait.
    pub fn reply(self, response: Response) {
        let _ = self.reply.send(response);
    }

    /// Only the means to answer, to keep until the outcome is known.
    /// Dropping it unanswered answers `Failed`.
    #[must_use]
    pub fn replier(self) -> Replier {
        Replier(self.reply)
    }
}

/// The means to answer one request later ([`IncomingWindows::replier`],
/// [`IncomingLayout::replier`]).
#[derive(Debug)]
pub struct Replier(SyncSender<Response>);

impl Replier {
    /// Answers the client.
    pub fn reply(self, response: Response) {
        let _ = self.0.send(response);
    }
}

/// An `OpenSession` request waiting for the UI thread (version 2).
#[derive(Debug)]
pub struct IncomingSession {
    /// What the client asked for, validated.
    pub request: OpenSessionWindow,
    /// As [`Incoming::peer_pid`].
    pub peer_pid: Option<u32>,
    /// As [`Incoming::received`].
    pub received: Instant,
    reply: SyncSender<Response>,
}

impl IncomingSession {
    /// Answers the client, as [`Incoming::reply`] (within
    /// [`REPLY_TIMEOUT`]; the window opens asynchronously).
    pub fn reply(self, response: Response) {
        let _ = self.reply.send(response);
    }
}

/// A request waiting for the UI thread.
#[derive(Debug)]
pub struct Incoming {
    /// What the client asked for, validated.
    pub request: InstanceRequest,
    /// The client's process id where the platform reports it (Linux
    /// `SO_PEERCRED`, Windows `GetNamedPipeClientProcessId`).
    pub peer_pid: Option<u32>,
    /// When the server read the request (for the `ipc_request_received`
    /// trace mark and the warm-path measurement).
    pub received: Instant,
    reply: SyncSender<Response>,
}

impl Incoming {
    /// Answers the client. Call as soon as the request is accepted (the
    /// window opens asynchronously): [`Response::Done`], or
    /// [`Response::Failed`] with a message the client prints (unknown
    /// profile, ...). Dropping an `Incoming` without replying answers
    /// `Failed`.
    pub fn reply(self, response: Response) {
        let _ = self.reply.send(response);
    }
}

/// The running server. Owned by the UI thread; dropping it (or
/// [`Server::shutdown`]) stops the accept thread and removes the endpoint.
#[derive(Debug)]
pub struct Server {
    rx: Receiver<Incoming>,
    sessions: Receiver<IncomingSession>,
    windows: Receiver<IncomingWindows>,
    layouts: Receiver<IncomingLayout>,
    stopper: SysStopper,
    thread: Option<JoinHandle<()>>,
    endpoint: PathBuf,
}

type Wake = Box<dyn Fn() + Send + Sync>;

/// Connections handled at the same time; more are closed unanswered.
pub(crate) const MAX_CONNECTIONS: usize = 16;

impl Server {
    pub(crate) fn start(
        sys: SysListener,
        endpoint: PathBuf,
        app_version: &str,
        options: ServeOptions,
        wake: Wake,
    ) -> Result<Self, IpcError> {
        let (tx, rx) = mpsc::channel();
        let (stx, sessions) = mpsc::channel();
        let (wtx, windows) = mpsc::channel();
        let (ltx, layouts) = mpsc::channel();
        let queues = Queues {
            open: tx,
            sessions: options.sessions.then_some(stx),
            windows: options.windows.then_some(wtx),
            promote_reply: options.promote_reply.unwrap_or(PROMOTE_REPLY_TIMEOUT),
            promotes: Arc::new(AtomicUsize::new(0)),
            layouts: options.layouts.then_some(ltx),
            layout_reply: options.layout_reply.unwrap_or(LAYOUT_REPLY_TIMEOUT),
            applies: Arc::new(AtomicUsize::new(0)),
        };
        let stopper = sys.stopper();
        let app_version = app_version.to_owned();
        let thread = std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || accept_loop(sys, &queues, wake, &app_version))?;
        Ok(Self {
            rx,
            sessions,
            windows,
            layouts,
            stopper,
            thread: Some(thread),
            endpoint,
        })
    }

    /// The next queued request, if any (UI thread, after a wake).
    pub fn try_next(&self) -> Option<Incoming> {
        self.rx.try_recv().ok()
    }

    /// The next queued `OpenSession` request, if any (UI thread, after a
    /// wake; only with [`ServeOptions::sessions`]).
    pub fn try_next_session(&self) -> Option<IncomingSession> {
        self.sessions.try_recv().ok()
    }

    /// The next queued `Windows`, `Promote` or `Inside` request, if any (UI thread,
    /// after a wake; only with [`ServeOptions::windows`]).
    pub fn try_next_windows(&self) -> Option<IncomingWindows> {
        self.windows.try_recv().ok()
    }

    /// The next queued `LayoutApply` or `LayoutSave` request, if any (UI
    /// thread, after a wake; only with [`ServeOptions::layouts`]).
    pub fn try_next_layout(&self) -> Option<IncomingLayout> {
        self.layouts.try_recv().ok()
    }

    /// The endpoint served.
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Stops accepting, waits for the accept thread (at most the current
    /// connection's deadlines), and removes the endpoint. Requests still
    /// queued are answered `Failed` by their dropped reply channels.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.stopper.stop();
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Where validated requests go.
#[derive(Clone)]
struct Queues {
    open: Sender<Incoming>,
    /// `None`: sessions are not served.
    sessions: Option<Sender<IncomingSession>>,
    /// `None`: the window requests are not served.
    windows: Option<Sender<IncomingWindows>>,
    /// How long a `Promote` waits for its answer.
    promote_reply: std::time::Duration,
    /// `Promote` requests waiting for their outcome.
    promotes: Arc<AtomicUsize>,
    /// `None`: the layout requests are not served.
    layouts: Option<Sender<IncomingLayout>>,
    /// How long a `LayoutApply` waits for its answer.
    layout_reply: std::time::Duration,
    /// `LayoutApply` requests waiting for their windows.
    applies: Arc<AtomicUsize>,
}

/// One of a few places for a request that waits long ([`MAX_PROMOTES`],
/// [`MAX_LAYOUT_APPLIES`]), given back when dropped.
struct WaitSlot(Arc<AtomicUsize>);

impl WaitSlot {
    fn take(count: &Arc<AtomicUsize>, most: usize) -> Option<Self> {
        if count.fetch_add(1, Ordering::SeqCst) >= most {
            count.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(Arc::clone(count)))
    }
}

impl Drop for WaitSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(mut sys: SysListener, tx: &Queues, wake: Wake, app: &str) {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::from(wake);
    let active = Arc::new(AtomicUsize::new(0));
    let mut failures = 0u32;
    loop {
        match sys.accept() {
            Ok(None) => break,
            Ok(Some((conn, peer_pid))) => {
                failures = 0;
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    // The phones' `sys::other` connection owns nothing to
                    // close (mobile spec 19.5).
                    #[cfg_attr(
                        not(any(target_os = "linux", target_os = "macos", windows)),
                        allow(clippy::drop_non_drop)
                    )]
                    drop(conn);
                    continue;
                }
                let (tx, wake, app, active2) = (
                    tx.clone(),
                    Arc::clone(&wake),
                    app.to_owned(),
                    Arc::clone(&active),
                );
                let spawned =
                    std::thread::Builder::new()
                        .name("ipc-conn".into())
                        .spawn(move || {
                            let _ = handle(conn, peer_pid, &tx, &*wake, &app);
                            active2.fetch_sub(1, Ordering::SeqCst);
                        });
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(_) => {
                // EMFILE and friends: back off instead of spinning; give up
                // after a long run of failures (the instance keeps working,
                // later launches start their own process).
                failures += 1;
                if failures > 100 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        if sys.stopped() {
            break;
        }
    }
    // `sys` drops here: the endpoint is removed.
}

fn handle(
    mut conn: SysConn,
    peer_pid: Option<u32>,
    tx: &Queues,
    wake: &(dyn Fn() + Send + Sync),
    app: &str,
) -> Result<(), IpcError> {
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    let hello: ClientHello = read_frame(&mut conn)?;
    // Not our protocol: close without answering.
    hello.check()?;
    let version = match negotiate(&hello.versions) {
        Some(v) if hello.app_version == app => v,
        _ => return write_frame(&mut conn, &ServerHello::Incompatible),
    };
    write_frame(
        &mut conn,
        &ServerHello::Accept {
            version,
            app_version: app.to_owned(),
            pid: std::process::id(),
        },
    )?;
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    // Version 1: the frozen enum, in which `OpenSession` does not decode.
    let request = read_request(&mut conn, version)?;
    let received = Instant::now();
    let (reply, answer) = mpsc::sync_channel(1);
    // A hand-over's answer comes when its outcome is known.
    let mut wait = REPLY_TIMEOUT;
    let mut late = OPEN_LATE;
    let mut slot = None;
    let queued = match validate(request) {
        Err(message) => Err(message),
        Ok(Validated::Windows(request)) => match &tx.windows {
            None => Err(NO_WINDOWS.to_owned()),
            Some(w) => {
                let promote = matches!(request, WindowsRequest::Promote(_));
                if promote {
                    wait = tx.promote_reply;
                    late = PROMOTE_PENDING;
                    slot = WaitSlot::take(&tx.promotes, MAX_PROMOTES);
                }
                if promote && slot.is_none() {
                    Err(PROMOTE_BUSY.to_owned())
                } else {
                    w.send(IncomingWindows {
                        request,
                        peer_pid,
                        received,
                        reply,
                    })
                    .map_err(|_| shutting_down())
                }
            }
        },
        Ok(Validated::Layout(request)) => match &tx.layouts {
            None => Err(NO_LAYOUTS.to_owned()),
            Some(l) => {
                let apply = matches!(request, LayoutRequest::Apply(_));
                if apply {
                    wait = tx.layout_reply;
                    late = LAYOUT_PENDING;
                    slot = WaitSlot::take(&tx.applies, MAX_LAYOUT_APPLIES);
                } else {
                    wait = LAYOUT_SAVE_REPLY_TIMEOUT;
                    late = LAYOUT_SAVE_LATE;
                }
                if apply && slot.is_none() {
                    Err(LAYOUT_BUSY.to_owned())
                } else {
                    l.send(IncomingLayout {
                        request,
                        peer_pid,
                        received,
                        reply,
                    })
                    .map_err(|_| shutting_down())
                }
            }
        },
        Ok(Validated::Instance(request)) => tx
            .open
            .send(Incoming {
                request,
                peer_pid,
                received,
                reply,
            })
            .map_err(|_| shutting_down()),
        Ok(Validated::Session(request)) => match &tx.sessions {
            None => Err(NO_SESSIONS.to_owned()),
            Some(s) => s
                .send(IncomingSession {
                    request,
                    peer_pid,
                    received,
                    reply,
                })
                .map_err(|_| shutting_down()),
        },
    };
    let response = match queued {
        Err(message) => Response::Failed(message),
        Ok(()) => {
            wake();
            match answer.recv_timeout(wait.saturating_sub(received.elapsed())) {
                Ok(r) => r.bounded(),
                Err(RecvTimeoutError::Timeout) => Response::Failed(late.into()),
                Err(RecvTimeoutError::Disconnected) => Response::Failed(NOT_HANDLED.into()),
            }
        }
    };
    drop(slot);
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    write_frame(&mut conn, &response)
}

/// Version 2 against real sockets in a private directory (never the
/// session's runtime directory).
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;
    use crate::{
        LayoutOutcome, LayoutReport, LayoutSaved, LayoutWindowReport, Listener,
        MIN_PROTOCOL_VERSION, OpenRequest, OpenSessionRequest, OsBytes, PROTOCOL_VERSION,
        PromoteWindow, Request, SavedLayout, WindowInfo, connect_at,
    };

    const APP: &str = "9.9.9-v2";

    fn sessions() -> ServeOptions {
        ServeOptions {
            sessions: true,
            ..ServeOptions::default()
        }
    }

    /// Sessions and windows, with a short wait for a hand-over's answer.
    fn windows() -> ServeOptions {
        ServeOptions {
            sessions: true,
            windows: true,
            promote_reply: Some(REPLY_TIMEOUT + Duration::from_millis(600)),
            ..ServeOptions::default()
        }
    }

    /// Everything, with a short wait for a layout's windows.
    fn layouts() -> ServeOptions {
        ServeOptions {
            layouts: true,
            layout_reply: Some(Duration::from_millis(600)),
            ..windows()
        }
    }

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A private runtime directory and the endpoint in it.
    fn runtime(tag: &str) -> (Dir, PathBuf) {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = Path::new("/tmp").join(format!(
            "ipc-v2-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let endpoint = dir.join("ipc").join("instance-test.sock");
        (Dir(dir), endpoint)
    }

    /// A server whose UI thread answers every request `Done`, recording
    /// what it saw. A window list is answered with `listed`. A hand-over
    /// is answered by its window's name: `late-*` after 300 ms from
    /// another thread, `never-*` not at all (the request is kept),
    /// `drop-*` by dropping the request, `taken-*` with a reason, any
    /// other with the session's name at once.
    struct Ui {
        server: Arc<Mutex<Option<Server>>>,
        seen: Arc<Mutex<Vec<String>>>,
        listed: Arc<Mutex<Vec<WindowInfo>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Ui {
        fn start(endpoint: &Path, options: ServeOptions) -> Self {
            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let wake_tx = Mutex::new(wake_tx);
            let server = Listener::bind_at(endpoint)
                .unwrap()
                .serve_with(APP, options, move || {
                    let _ = wake_tx.lock().unwrap().send(());
                })
                .unwrap();
            let server = Arc::new(Mutex::new(Some(server)));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let listed = Arc::new(Mutex::new(Vec::new()));
            let (s2, seen2, listed2) =
                (Arc::clone(&server), Arc::clone(&seen), Arc::clone(&listed));
            let thread = std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut kept_layouts = Vec::new();
                while wake_rx.recv().is_ok() {
                    let guard = s2.lock().unwrap();
                    let Some(server) = guard.as_ref() else { break };
                    while let Some(i) = server.try_next() {
                        seen2.lock().unwrap().push(format!("{:?}", i.request));
                        i.reply(Response::Done);
                    }
                    while let Some(i) = server.try_next_session() {
                        let line = match &i.request.note {
                            None => format!("session {:?}", i.request.session),
                            Some(n) => format!("session {:?} note {n:?}", i.request.session),
                        };
                        seen2.lock().unwrap().push(line);
                        i.reply(Response::Done);
                    }
                    while let Some(i) = server.try_next_windows() {
                        seen2
                            .lock()
                            .unwrap()
                            .push(format!("windows {:?} from {:?}", i.request, i.peer_pid));
                        let p = match &i.request {
                            WindowsRequest::List => {
                                i.reply(Response::Windows(listed2.lock().unwrap().clone()));
                                continue;
                            }
                            WindowsRequest::Inside => {
                                // This stand-in's one window holds the
                                // test process and nothing else.
                                let inside = i.peer_pid == Some(std::process::id());
                                i.reply(Response::Inside(inside));
                                continue;
                            }
                            WindowsRequest::Promote(p) => p.clone(),
                        };
                        let window = p.window.clone().unwrap_or_else(|| "own-1".into());
                        let session = p.name.clone().unwrap_or_else(|| window.clone());
                        match window.split('-').next().unwrap_or_default() {
                            "late" => {
                                let r = i.replier();
                                std::thread::spawn(move || {
                                    // Later than a plain request is waited for.
                                    std::thread::sleep(REPLY_TIMEOUT + Duration::from_millis(200));
                                    r.reply(Response::Promoted(session));
                                });
                            }
                            "never" => kept.push(i),
                            "drop" => drop(i),
                            "taken" => i.reply(Response::Failed("the name is taken".into())),
                            _ => i.reply(Response::Promoted(session)),
                        }
                    }
                    // A layout is answered by its file's name: `late*`
                    // after 300 ms from another thread, `never*` not at
                    // all, `drop*` by dropping the request, `big*` with a
                    // report over every cap, any other with a report of
                    // one window. A save is answered with a text, `gone`
                    // with no such window, `huge` with a text too long.
                    while let Some(i) = server.try_next_layout() {
                        seen2
                            .lock()
                            .unwrap()
                            .push(format!("layout {:?}", i.request));
                        let done = || {
                            Response::LayoutApplied(LayoutReport {
                                windows: vec![LayoutWindowReport::default()],
                                programs: 2,
                                ..LayoutReport::default()
                            })
                        };
                        let a = match &i.request {
                            LayoutRequest::Save(s) => {
                                let text = match s.window.as_deref() {
                                    Some("gone") => {
                                        i.reply(Response::LayoutSaved(LayoutSaved::NoWindow));
                                        continue;
                                    }
                                    Some("huge") => "t".repeat(crate::MAX_LAYOUT_TEXT_BYTES + 1),
                                    _ => "version = 1\n".to_owned(),
                                };
                                i.reply(Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
                                    text,
                                    windows: 1,
                                    left_out: 0,
                                })));
                                continue;
                            }
                            LayoutRequest::Apply(a) => a.clone(),
                        };
                        let name = a.path.file_name().unwrap().to_string_lossy().into_owned();
                        if name.starts_with("late") {
                            let r = i.replier();
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(300));
                                r.reply(done());
                            });
                        } else if name.starts_with("never") {
                            kept_layouts.push(i);
                        } else if name.starts_with("drop") {
                            drop(i);
                        } else if name.starts_with("big") {
                            i.reply(Response::LayoutApplied(LayoutReport {
                                details: vec!["d".repeat(100_000); 40],
                                ..LayoutReport::default()
                            }));
                        } else {
                            i.reply(done());
                        }
                    }
                }
            });
            Self {
                server,
                seen,
                listed,
                thread: Some(thread),
            }
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for Ui {
        fn drop(&mut self) {
            if let Some(s) = self.server.lock().unwrap().take() {
                s.shutdown();
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn session_request() -> Request {
        Request::OpenSession(OpenSessionRequest {
            host: Some("prod1".into()),
            session: Some("work".into()),
            read_only: true,
            ..OpenSessionRequest::default()
        })
    }

    /// A hand-written exchange: hello offering `versions`, then `request`
    /// as raw frame bytes; returns the server's hello and its response, if
    /// any.
    fn raw(endpoint: &Path, versions: Vec<u16>, request: &[u8]) -> (ServerHello, Option<Response>) {
        let mut s = UnixStream::connect(endpoint).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let hello = ClientHello {
            versions,
            ..ClientHello::current(APP)
        };
        write_frame(&mut s, &hello).unwrap();
        let sh: ServerHello = read_frame(&mut s).unwrap();
        std::io::Write::write_all(&mut s, request).unwrap();
        (sh, read_frame::<Response>(&mut s).ok())
    }

    fn frame<T: serde::Serialize>(m: &T) -> Vec<u8> {
        let mut v = Vec::new();
        write_frame(&mut v, m).unwrap();
        v
    }

    #[test]
    fn version_2_open_session_reaches_the_session_queue() {
        let (_d, ep) = runtime("v2");
        let ui = Ui::start(&ep, sessions());
        assert_eq!(
            connect_at(&ep, &session_request(), APP).unwrap(),
            Response::Done
        );
        assert_eq!(ui.seen(), [r#"session Some("work")"#]);
        // Version-1 kinds still go to the old queue under version 2.
        let open = Request::Open(OpenRequest::default());
        assert_eq!(connect_at(&ep, &open, APP).unwrap(), Response::Done);
        assert_eq!(ui.seen().len(), 2);
        assert!(ui.seen()[1].starts_with("Open("), "{:?}", ui.seen());
    }

    #[test]
    fn a_shell_without_sessions_answers_failed_at_once() {
        let (_d, ep) = runtime("nosess");
        let ui = Ui::start(&ep, ServeOptions::default());
        let t = Instant::now();
        let r = connect_at(&ep, &session_request(), APP).unwrap();
        assert_eq!(r, Response::Failed(NO_SESSIONS.into()));
        assert!(t.elapsed() < REPLY_TIMEOUT, "{:?}", t.elapsed());
        assert!(ui.seen().is_empty());
    }

    #[test]
    fn an_invalid_session_request_never_reaches_the_ui() {
        let (_d, ep) = runtime("badsess");
        let ui = Ui::start(&ep, sessions());
        let bad = Request::OpenSession(OpenSessionRequest {
            host: Some("-oProxyCommand=x".into()),
            ..OpenSessionRequest::default()
        });
        let r = connect_at(&ep, &bad, APP).unwrap();
        assert!(matches!(r, Response::Failed(_)), "{r:?}");
        assert!(ui.seen().is_empty());
    }

    #[test]
    fn version_1_clients_are_still_answered() {
        let (_d, ep) = runtime("v1");
        let ui = Ui::start(&ep, sessions());
        // A version-1 client: hello [1], then a version-1 Open.
        let (hello, response) = raw(
            &ep,
            vec![1],
            &frame(&Request::Open(OpenRequest {
                command: vec![OsBytes(b"htop".to_vec())],
                ..OpenRequest::default()
            })),
        );
        assert!(
            matches!(hello, ServerHello::Accept { version: 1, .. }),
            "{hello:?}"
        );
        assert_eq!(response, Some(Response::Done));
        let (_, response) = raw(
            &ep,
            vec![1],
            &frame(&Request::Activate {
                activation_token: None,
            }),
        );
        assert_eq!(response, Some(Response::Done));
        // Under version 1 an OpenSession does not exist: the frame does not
        // decode and the connection closes unanswered.
        let (_, response) = raw(&ep, vec![1], &frame(&session_request()));
        assert_eq!(response, None);
        assert_eq!(ui.seen().len(), 2, "{:?}", ui.seen());
        // Offering both: version 2 is chosen.
        let (hello, response) = raw(&ep, vec![1, 2], &frame(&session_request()));
        assert!(
            matches!(hello, ServerHello::Accept { version: 2, .. }),
            "{hello:?}"
        );
        assert_eq!(response, Some(Response::Done));
        // A version-2 client: version 2 is chosen and its kinds are
        // answered; the version-3 kinds do not exist for it (the frame does
        // not decode, the connection closes unanswered, the UI sees
        // nothing).
        let before = ui.seen().len();
        for r in [
            Request::Windows,
            Request::Promote {
                window: Some("default-1".into()),
                keep_open: true,
                name: None,
                nested: false,
            },
            Request::Inside,
        ] {
            let (hello, response) = raw(&ep, vec![1, 2], &frame(&r));
            assert!(
                matches!(hello, ServerHello::Accept { version: 2, .. }),
                "{hello:?}"
            );
            assert_eq!(response, None, "{r:?}");
        }
        assert_eq!(ui.seen().len(), before, "{:?}", ui.seen());
        // Only future versions: incompatible.
        let mut s = UnixStream::connect(&ep).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let hello = ClientHello {
            versions: vec![PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 2],
            ..ClientHello::current(APP)
        };
        write_frame(&mut s, &hello).unwrap();
        assert_eq!(
            read_frame::<ServerHello>(&mut s).unwrap(),
            ServerHello::Incompatible
        );
    }

    fn promote(window: Option<&str>, name: Option<&str>) -> Request {
        Request::Promote {
            window: window.map(str::to_owned),
            keep_open: true,
            name: name.map(str::to_owned),
            nested: false,
        }
    }

    fn info(name: &str, tabs: u32, panes: u32, title: &str) -> WindowInfo {
        WindowInfo {
            name: name.into(),
            tabs,
            panes,
            title: title.into(),
        }
    }

    #[test]
    fn the_windows_are_listed() {
        let (_d, ep) = runtime("list");
        let ui = Ui::start(&ep, windows());
        // None.
        assert_eq!(
            connect_at(&ep, &Request::Windows, APP).unwrap(),
            Response::Windows(Vec::new())
        );
        // One.
        let one = vec![info("default-1", 1, 1, "fish")];
        ui.listed.lock().unwrap().clone_from(&one);
        assert_eq!(
            connect_at(&ep, &Request::Windows, APP).unwrap(),
            Response::Windows(one)
        );
        // Several; a title over the cap is cut by the server, an entry
        // without a proper name is left out.
        let several = vec![
            info("default-1", 2, 5, "vim"),
            info("fish-2", 1, 1, &"t".repeat(crate::MAX_TITLE_BYTES + 40)),
            info("not a name", 1, 1, ""),
            info("work.3", 3, 3, "caf\u{e9} \u{1b}[2J"),
        ];
        ui.listed.lock().unwrap().clone_from(&several);
        let Response::Windows(got) = connect_at(&ep, &Request::Windows, APP).unwrap() else {
            panic!("not a list")
        };
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], several[0]);
        assert_eq!(got[1].title.len(), crate::MAX_TITLE_BYTES);
        assert_eq!(got[2], several[3]);
        // The server learns the requester's process from the socket.
        let me = std::process::id();
        assert!(
            ui.seen()
                .iter()
                .all(|s| s == &format!("windows List from Some({me})")),
            "{:?}",
            ui.seen()
        );
    }

    #[test]
    fn a_hand_over_is_answered_when_its_outcome_is_known() {
        let (_d, ep) = runtime("promote");
        let ui = Ui::start(&ep, windows());
        // At once.
        assert_eq!(
            connect_at(&ep, &promote(Some("default-1"), None), APP).unwrap(),
            Response::Promoted("default-1".into())
        );
        assert_eq!(
            connect_at(&ep, &promote(Some("default-1"), Some("work")), APP).unwrap(),
            Response::Promoted("work".into())
        );
        // The requester's own window.
        assert_eq!(
            connect_at(&ep, &promote(None, None), APP).unwrap(),
            Response::Promoted("own-1".into())
        );
        // Later than a window may take to open, from another thread.
        let t = Instant::now();
        assert_eq!(
            connect_at(&ep, &promote(Some("late-1"), None), APP).unwrap(),
            Response::Promoted("late-1".into())
        );
        assert!(t.elapsed() > REPLY_TIMEOUT, "{:?}", t.elapsed());
        // A failure carries its reason.
        assert_eq!(
            connect_at(&ep, &promote(Some("taken-1"), None), APP).unwrap(),
            Response::Failed("the name is taken".into())
        );
        // The request was dropped unanswered.
        let r = connect_at(&ep, &promote(Some("drop-1"), None), APP).unwrap();
        assert_eq!(r, Response::Failed("the request was not handled".into()));
        // What the UI saw: the validated request and the peer's process.
        let me = std::process::id();
        let first = PromoteWindow {
            window: Some("default-1".into()),
            keep_open: true,
            name: None,
            nested: false,
        };
        assert_eq!(
            ui.seen()[0],
            format!(
                "windows {:?} from Some({me})",
                WindowsRequest::Promote(first)
            )
        );
    }

    #[test]
    fn an_outcome_that_stays_open_is_answered_with_a_reason() {
        let (_d, ep) = runtime("pending");
        let _ui = Ui::start(&ep, windows());
        let t = Instant::now();
        let r = connect_at(&ep, &promote(Some("never-1"), None), APP).unwrap();
        assert_eq!(r, Response::Failed(PROMOTE_PENDING.into()));
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(550) && took < Duration::from_secs(5),
            "{took:?}"
        );
    }

    #[test]
    fn only_a_few_hand_overs_wait_at_once() {
        let (_d, ep) = runtime("busy");
        let ui = Ui::start(
            &ep,
            ServeOptions {
                promote_reply: Some(Duration::from_secs(2)),
                ..windows()
            },
        );
        let waiting: Vec<_> = (0..MAX_PROMOTES)
            .map(|n| {
                let ep = ep.clone();
                std::thread::spawn(move || {
                    connect_at(&ep, &promote(Some(&format!("never-{n}")), None), APP)
                })
            })
            .collect();
        // All of them are with the UI before one more asks.
        let t = Instant::now();
        while ui.seen().len() < MAX_PROMOTES {
            assert!(t.elapsed() < Duration::from_secs(1), "{:?}", ui.seen());
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        assert_eq!(
            connect_at(&ep, &promote(Some("default-1"), None), APP).unwrap(),
            Response::Failed(PROMOTE_BUSY.into())
        );
        assert!(t.elapsed() < REPLY_TIMEOUT, "{:?}", t.elapsed());
        // Lists and windows are still served meanwhile.
        assert_eq!(
            connect_at(&ep, &Request::Windows, APP).unwrap(),
            Response::Windows(Vec::new())
        );
        for w in waiting {
            assert_eq!(
                w.join().unwrap().unwrap(),
                Response::Failed(PROMOTE_PENDING.into())
            );
        }
        // The places are free again.
        assert_eq!(
            connect_at(&ep, &promote(Some("default-1"), None), APP).unwrap(),
            Response::Promoted("default-1".into())
        );
    }

    #[test]
    fn inside_is_answered_from_the_peer_process() {
        let (_d, ep) = runtime("inside");
        let ui = Ui::start(&ep, windows());
        let t = Instant::now();
        assert_eq!(
            connect_at(&ep, &Request::Inside, APP).unwrap(),
            Response::Inside(true)
        );
        assert!(t.elapsed() < REPLY_TIMEOUT, "{:?}", t.elapsed());
        // The request has no fields: what the UI thread judges is the
        // process id the socket reports.
        let me = std::process::id();
        assert_eq!(ui.seen(), [format!("windows Inside from Some({me})")]);
        // Bytes after the request kind do not make it another request: the
        // frame does not decode and the connection closes unanswered.
        let (_, response) = raw(&ep, vec![3], &[2, 0, 0, 0, 5, 1]);
        assert_eq!(response, None);
        assert_eq!(ui.seen().len(), 1, "{:?}", ui.seen());
    }

    #[test]
    fn a_shell_without_windows_answers_failed_at_once() {
        let (_d, ep) = runtime("nowin");
        let ui = Ui::start(&ep, sessions());
        for r in [
            Request::Windows,
            promote(Some("default-1"), None),
            Request::Inside,
        ] {
            let t = Instant::now();
            assert_eq!(
                connect_at(&ep, &r, APP).unwrap(),
                Response::Failed(NO_WINDOWS.into())
            );
            assert!(t.elapsed() < REPLY_TIMEOUT, "{:?}", t.elapsed());
        }
        assert!(ui.seen().is_empty());
    }

    #[test]
    fn a_bad_or_oversized_hand_over_never_reaches_the_ui() {
        let (_d, ep) = runtime("badwin");
        let ui = Ui::start(&ep, windows());
        // The client refuses to send a name over the cap.
        let long = "n".repeat(crate::MAX_WINDOW_NAME_BYTES + 1);
        assert!(matches!(
            connect_at(&ep, &promote(Some(&long), None), APP),
            Err(IpcError::Protocol(_))
        ));
        // Sent all the same, the server refuses it; so it does a name that
        // is not one.
        for r in [
            promote(Some(&long), None),
            promote(None, Some(&long)),
            promote(Some("../default-1"), None),
            promote(Some("default-1"), Some("a b")),
            promote(Some(""), None),
            promote(Some("a\u{1b}[2J"), None),
        ] {
            let (_, response) = raw(&ep, vec![1, 2, 3], &frame(&r));
            assert!(matches!(response, Some(Response::Failed(_))), "{r:?}");
        }
        // A frame that says it is longer than a frame may be, a request
        // kind that does not exist, and a cut-off hand-over: closed
        // unanswered.
        let mut cut = frame(&promote(Some("default-1"), None));
        cut.truncate(cut.len() - 2);
        cut[0] -= 2;
        for bytes in [
            (crate::MAX_FRAME_BYTES + 1).to_le_bytes().to_vec(),
            vec![1, 0, 0, 0, 9],
            cut,
        ] {
            let (_, response) = raw(&ep, vec![3], &bytes);
            assert_eq!(response, None, "{bytes:?}");
        }
        assert!(ui.seen().is_empty(), "{:?}", ui.seen());
    }

    /// A version-2 server (hand-written: it accepts version 2): this
    /// build's client refuses to send it a request it could not understand.
    #[test]
    fn a_version_2_server_is_not_asked_for_windows() {
        let (_d, ep) = runtime("v2srv");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(ep.parent().unwrap())
            .unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&ep).unwrap();
        let server = std::thread::spawn(move || {
            let mut read = Vec::new();
            for _ in 0..4 {
                let (mut c, _) = listener.accept().unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let hello: ClientHello = read_frame(&mut c).unwrap();
                assert_eq!(hello.versions, [1, 2, 3, 4, 5]);
                write_frame(
                    &mut c,
                    &ServerHello::Accept {
                        version: 2,
                        app_version: APP.into(),
                        pid: std::process::id(),
                    },
                )
                .unwrap();
                let r = read_request(&mut c, 2).ok();
                if r.is_some() {
                    write_frame(&mut c, &Response::Done).unwrap();
                }
                read.push(r);
            }
            read
        });
        assert!(matches!(
            connect_at(&ep, &Request::Windows, APP),
            Err(IpcError::Incompatible)
        ));
        assert!(matches!(
            connect_at(&ep, &promote(Some("default-1"), None), APP),
            Err(IpcError::Incompatible)
        ));
        assert!(matches!(
            connect_at(&ep, &Request::Inside, APP),
            Err(IpcError::Incompatible)
        ));
        assert_eq!(
            connect_at(&ep, &session_request(), APP).unwrap(),
            Response::Done
        );
        let read = server.join().unwrap();
        assert_eq!(read, [None, None, None, Some(session_request())]);
    }

    fn apply(file: &str) -> Request {
        Request::LayoutApply {
            path: OsBytes(format!("/layouts/{file}").into_bytes()),
            file_hash: [3; 32],
            user: true,
        }
    }

    fn save(window: Option<&str>) -> Request {
        Request::LayoutSave {
            window: window.map(str::to_owned),
            with_commands: false,
        }
    }

    #[test]
    fn a_layout_is_answered_when_its_windows_are_open() {
        let (_d, ep) = runtime("layout");
        let ui = Ui::start(&ep, layouts());
        let done = |r: Response| match r {
            Response::LayoutApplied(report) => {
                assert_eq!(report.outcome, LayoutOutcome::Done);
                assert_eq!((report.windows.len(), report.programs), (1, 2));
            }
            other => panic!("{other:?}"),
        };
        done(connect_at(&ep, &apply("dev.toml"), APP).unwrap());
        // Later than a window opening takes, from another thread.
        done(connect_at(&ep, &apply("late.toml"), APP).unwrap());
        // The request reached the UI thread as a path and a hash, unopened.
        assert!(
            ui.seen()[0].contains(r#"path: "/layouts/dev.toml""#)
                && ui.seen()[0].contains("user: true"),
            "{:?}",
            ui.seen()
        );
        // Dropped unanswered: a plain failure, not a hang.
        let t = Instant::now();
        let r = connect_at(&ep, &apply("drop.toml"), APP).unwrap();
        assert!(matches!(&r, Response::Failed(_)), "{r:?}");
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        // A report over every cap is cut by the server and believed by the
        // client.
        let Response::LayoutApplied(big) = connect_at(&ep, &apply("big.toml"), APP).unwrap() else {
            panic!("not a report")
        };
        assert_eq!(big.details.len(), crate::MAX_LAYOUT_LINES);
        assert!(
            big.details
                .iter()
                .all(|d| d.len() == crate::MAX_LAYOUT_LINE_BYTES)
        );
    }

    #[test]
    fn a_layout_that_stays_open_is_answered_with_a_reason() {
        let (_d, ep) = runtime("layoutlate");
        let _ui = Ui::start(&ep, layouts());
        let t = Instant::now();
        let r = connect_at(&ep, &apply("never.toml"), APP).unwrap();
        assert_eq!(r, Response::Failed(LAYOUT_PENDING.into()));
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(500) && took < Duration::from_secs(3),
            "{took:?}"
        );
    }

    #[test]
    fn only_a_few_layouts_are_applied_at_once() {
        let (_d, ep) = runtime("layoutbusy");
        let options = ServeOptions {
            layout_reply: Some(Duration::from_secs(2)),
            ..layouts()
        };
        let _ui = Ui::start(&ep, options);
        let waiting: Vec<_> = (0..MAX_LAYOUT_APPLIES)
            .map(|n| {
                let ep = ep.clone();
                std::thread::spawn(move || {
                    connect_at(&ep, &apply(&format!("never{n}.toml")), APP).unwrap()
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(300));
        // One more is refused at once; a save and a window still pass.
        let t = Instant::now();
        assert_eq!(
            connect_at(&ep, &apply("dev.toml"), APP).unwrap(),
            Response::Failed(LAYOUT_BUSY.into())
        );
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        assert!(matches!(
            connect_at(&ep, &save(None), APP).unwrap(),
            Response::LayoutSaved(LayoutSaved::Text(_))
        ));
        let open = Request::Open(OpenRequest::default());
        assert_eq!(connect_at(&ep, &open, APP).unwrap(), Response::Done);
        for w in waiting {
            assert_eq!(w.join().unwrap(), Response::Failed(LAYOUT_PENDING.into()));
        }
        // The places are free again.
        assert!(matches!(
            connect_at(&ep, &apply("dev.toml"), APP).unwrap(),
            Response::LayoutApplied(_)
        ));
    }

    #[test]
    fn the_open_windows_are_saved_as_text() {
        let (_d, ep) = runtime("layoutsave");
        let ui = Ui::start(&ep, layouts());
        assert_eq!(
            connect_at(&ep, &save(Some("default-1")), APP).unwrap(),
            Response::LayoutSaved(LayoutSaved::Text(SavedLayout {
                text: "version = 1\n".into(),
                windows: 1,
                left_out: 0,
            }))
        );
        assert_eq!(
            connect_at(&ep, &save(Some("gone")), APP).unwrap(),
            Response::LayoutSaved(LayoutSaved::NoWindow)
        );
        // A text too long for an answer: a plain failure.
        assert_eq!(
            connect_at(&ep, &save(Some("huge")), APP).unwrap(),
            Response::Failed(LAYOUT_TOO_LONG.into())
        );
        assert_eq!(ui.seen().len(), 3, "{:?}", ui.seen());
    }

    #[test]
    fn a_shell_without_layouts_answers_failed_at_once() {
        let (_d, ep) = runtime("nolayout");
        let ui = Ui::start(&ep, windows());
        for r in [apply("dev.toml"), save(None)] {
            let t = Instant::now();
            assert_eq!(
                connect_at(&ep, &r, APP).unwrap(),
                Response::Failed(NO_LAYOUTS.into())
            );
            assert!(t.elapsed() < REPLY_TIMEOUT, "{:?}", t.elapsed());
        }
        assert!(ui.seen().is_empty());
    }

    #[test]
    fn a_bad_layout_request_never_reaches_the_ui() {
        let (_d, ep) = runtime("badlayout");
        let ui = Ui::start(&ep, layouts());
        let relative = Request::LayoutApply {
            path: OsBytes(b"dev.toml".to_vec()),
            file_hash: [0; 32],
            user: true,
        };
        let long = Request::LayoutApply {
            path: OsBytes(vec![b'/'; crate::MAX_LAYOUT_PATH_BYTES + 1]),
            file_hash: [0; 32],
            user: false,
        };
        // The client refuses to send a path over the cap.
        assert!(matches!(
            connect_at(&ep, &long, APP),
            Err(IpcError::Protocol(_))
        ));
        // Sent all the same, the server refuses it.
        for r in [relative, long, save(Some("a b")), save(Some("../x"))] {
            let (_, response) = raw(&ep, vec![4], &frame(&r));
            assert!(matches!(response, Some(Response::Failed(_))), "{r:?}");
        }
        // A hash of 31 bytes, and a ninth request kind: closed unanswered.
        let mut short = frame(&apply("dev.toml"));
        short.truncate(short.len() - 2);
        short[0] -= 2;
        for bytes in [short, vec![1, 0, 0, 0, 8]] {
            let (_, response) = raw(&ep, vec![4], &bytes);
            assert_eq!(response, None, "{bytes:?}");
        }
        assert!(ui.seen().is_empty(), "{:?}", ui.seen());
    }

    /// A version-3 client (hand-written: it offers versions 1 to 3) is
    /// still served, and a layout request it sends all the same does not
    /// decode under version 3: the connection closes, nothing hangs and
    /// nothing reaches the UI thread.
    #[test]
    fn version_3_clients_are_still_answered() {
        let (_d, ep) = runtime("v3client");
        let ui = Ui::start(&ep, layouts());
        let (hello, response) = raw(&ep, vec![1, 2, 3], &frame(&Request::Windows));
        assert!(
            matches!(hello, ServerHello::Accept { version: 3, .. }),
            "{hello:?}"
        );
        assert_eq!(response, Some(Response::Windows(Vec::new())));
        let t = Instant::now();
        for r in [apply("dev.toml"), save(None)] {
            let (hello, response) = raw(&ep, vec![1, 2, 3], &frame(&r));
            assert!(matches!(hello, ServerHello::Accept { version: 3, .. }));
            assert_eq!(response, None, "{r:?}");
        }
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(ui.seen().len(), 1, "{:?}", ui.seen());
    }

    /// A version-3 server (hand-written: it accepts version 3): this
    /// build's client refuses to send it a layout request it could not
    /// understand, and says so at once.
    #[test]
    fn a_version_3_server_is_not_asked_for_layouts() {
        let (_d, ep) = runtime("v3srv");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(ep.parent().unwrap())
            .unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&ep).unwrap();
        let server = std::thread::spawn(move || {
            let mut read = Vec::new();
            for _ in 0..3 {
                let (mut c, _) = listener.accept().unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let hello: ClientHello = read_frame(&mut c).unwrap();
                assert_eq!(hello.versions, [1, 2, 3, 4, 5]);
                write_frame(
                    &mut c,
                    &ServerHello::Accept {
                        version: 3,
                        app_version: APP.into(),
                        pid: std::process::id(),
                    },
                )
                .unwrap();
                let r = read_request(&mut c, 3).ok();
                if r.is_some() {
                    write_frame(&mut c, &Response::Inside(false)).unwrap();
                }
                read.push(r);
            }
            read
        });
        let t = Instant::now();
        assert!(matches!(
            connect_at(&ep, &apply("dev.toml"), APP),
            Err(IpcError::Incompatible)
        ));
        assert!(matches!(
            connect_at(&ep, &save(None), APP),
            Err(IpcError::Incompatible)
        ));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(
            connect_at(&ep, &Request::Inside, APP).unwrap(),
            Response::Inside(false)
        );
        let read = server.join().unwrap();
        assert_eq!(read, [None, None, Some(Request::Inside)]);
    }

    /// A build of another application version, whatever protocol it
    /// speaks: the hello is refused in both directions.
    #[test]
    fn another_application_version_is_refused_at_the_hello() {
        let (_d, ep) = runtime("otherapp");
        let ui = Ui::start(&ep, layouts());
        assert!(matches!(
            connect_at(&ep, &apply("dev.toml"), "0.0.1-other"),
            Err(IpcError::Incompatible)
        ));
        assert!(matches!(
            connect_at(&ep, &save(None), "0.0.1-other"),
            Err(IpcError::Incompatible)
        ));
        assert!(ui.seen().is_empty());
    }

    /// A version-1 server (hand-written: it accepts version 1 and reads the
    /// frozen enum): this build's client still opens windows through it,
    /// and refuses to send an OpenSession it could not understand.
    #[test]
    fn a_version_1_server_still_serves_this_client() {
        let (_d, ep) = runtime("oldsrv");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(ep.parent().unwrap())
            .unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&ep).unwrap();
        let server = std::thread::spawn(move || {
            let mut got = Vec::new();
            for _ in 0..2 {
                let (mut c, _) = listener.accept().unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let hello: ClientHello = read_frame(&mut c).unwrap();
                assert!(hello.versions.contains(&MIN_PROTOCOL_VERSION));
                write_frame(
                    &mut c,
                    &ServerHello::Accept {
                        version: 1,
                        app_version: APP.into(),
                        pid: std::process::id(),
                    },
                )
                .unwrap();
                match read_request(&mut c, 1) {
                    Ok(r) => {
                        got.push(r);
                        write_frame(&mut c, &Response::Done).unwrap();
                    }
                    Err(_) => got.push(Request::Activate {
                        activation_token: Some("nothing read".into()),
                    }),
                }
            }
            got
        });
        let open = Request::Open(OpenRequest::default());
        assert_eq!(connect_at(&ep, &open, APP).unwrap(), Response::Done);
        assert!(matches!(
            connect_at(&ep, &session_request(), APP),
            Err(IpcError::Incompatible)
        ));
        let got = server.join().unwrap();
        assert_eq!(got[0], open);
        assert!(
            matches!(&got[1], Request::Activate { activation_token: Some(t) } if t == "nothing read"),
            "the OpenSession was never sent: {got:?}"
        );
    }

    fn noted(note: Option<&str>) -> Request {
        let Request::OpenSession(open) = session_request() else {
            unreachable!()
        };
        Request::OpenSessionNoted {
            open,
            note: note.map(str::to_owned),
        }
    }

    /// Broken, this would show the note of a session window opened by a
    /// second launch dropped on the way to the UI thread (the fault this
    /// version mends), or a version-5 request without a note answered
    /// differently from a plain one.
    #[test]
    fn version_5_carries_the_note_to_the_session_queue() {
        let (_d, ep) = runtime("v5");
        let ui = Ui::start(&ep, sessions());
        assert_eq!(
            connect_at(&ep, &noted(Some("Also open in: a phone.")), APP).unwrap(),
            Response::Done
        );
        assert_eq!(connect_at(&ep, &noted(None), APP).unwrap(), Response::Done);
        // Control characters travel as they are: the instance cleans them
        // before a window shows the note.
        assert_eq!(
            connect_at(&ep, &noted(Some("a\u{1b}[2J\nb")), APP).unwrap(),
            Response::Done
        );
        assert_eq!(
            ui.seen(),
            [
                r#"session Some("work") note "Also open in: a phone.""#,
                r#"session Some("work")"#,
                r#"session Some("work") note "a\u{1b}[2J\nb""#,
            ]
        );
        // A shell that does not serve sessions answers it as it answers an
        // `OpenSession`.
        drop(ui);
        let (_d2, ep2) = runtime("v5nosess");
        let ui = Ui::start(&ep2, ServeOptions::default());
        assert_eq!(
            connect_at(&ep2, &noted(Some("x")), APP).unwrap(),
            Response::Failed(NO_SESSIONS.into())
        );
        assert!(ui.seen().is_empty());
    }

    /// Broken, this would show a note longer than a window keeps sent by
    /// this client, or believed by the server from a client that sends it
    /// all the same.
    #[test]
    fn a_note_over_the_cap_is_refused_on_both_sides() {
        let (_d, ep) = runtime("v5long");
        let ui = Ui::start(&ep, sessions());
        let over = "n".repeat(crate::MAX_NOTE_BYTES + 1);
        // The client refuses to send it.
        assert!(matches!(
            connect_at(&ep, &noted(Some(&over)), APP),
            Err(IpcError::Protocol(_))
        ));
        // Sent all the same, the server refuses it with a reason.
        let (hello, response) = raw(&ep, vec![5], &frame(&noted(Some(&over))));
        assert!(
            matches!(hello, ServerHello::Accept { version: 5, .. }),
            "{hello:?}"
        );
        assert_eq!(
            response,
            Some(Response::Failed(
                "the note for the new window is too long".into()
            ))
        );
        // A noted request whose session part is hostile: refused too.
        let Request::OpenSessionNoted { mut open, note } = noted(Some("fine")) else {
            unreachable!()
        };
        open.host = Some("-oProxyCommand=x".into());
        let (_, response) = raw(
            &ep,
            vec![5],
            &frame(&Request::OpenSessionNoted { open, note }),
        );
        assert!(
            matches!(response, Some(Response::Failed(_))),
            "{response:?}"
        );
        // The longest note passes.
        let most = "n".repeat(crate::MAX_NOTE_BYTES);
        assert_eq!(
            connect_at(&ep, &noted(Some(&most)), APP).unwrap(),
            Response::Done
        );
        assert_eq!(ui.seen().len(), 1, "{:?}", ui.seen());
    }

    /// Broken, this would show a version-4 client no longer served by this
    /// build, or the new kind decoding under version 4.
    #[test]
    fn version_4_clients_are_still_answered() {
        let (_d, ep) = runtime("v4client");
        let ui = Ui::start(&ep, layouts());
        let (hello, response) = raw(&ep, vec![1, 2, 3, 4], &frame(&session_request()));
        assert!(
            matches!(hello, ServerHello::Accept { version: 4, .. }),
            "{hello:?}"
        );
        assert_eq!(response, Some(Response::Done));
        let (hello, response) = raw(&ep, vec![1, 2, 3, 4], &frame(&save(None)));
        assert!(matches!(hello, ServerHello::Accept { version: 4, .. }));
        assert!(
            matches!(response, Some(Response::LayoutSaved(_))),
            "{response:?}"
        );
        // A noted request sent all the same under version 4: it does not
        // decode, the connection closes unanswered, the UI sees nothing.
        let before = ui.seen().len();
        let t = Instant::now();
        let (_, response) = raw(&ep, vec![1, 2, 3, 4], &frame(&noted(Some("x"))));
        assert_eq!(response, None);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(ui.seen().len(), before, "{:?}", ui.seen());
    }

    /// Broken, this would show a launch with a note failing against (or
    /// sending what cannot be read to) an instance of protocol version 2
    /// to 4, when the window could open there without the note. Version 1
    /// has no session window: there the client gives up without sending.
    #[test]
    fn an_older_server_opens_the_window_without_the_note() {
        let (_d, ep) = runtime("v4srv");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(ep.parent().unwrap())
            .unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&ep).unwrap();
        let versions = [4u16, 3, 2, 1];
        let server = std::thread::spawn(move || {
            let mut read = Vec::new();
            for version in versions {
                let (mut c, _) = listener.accept().unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let hello: ClientHello = read_frame(&mut c).unwrap();
                assert_eq!(hello.versions, [1, 2, 3, 4, 5]);
                write_frame(
                    &mut c,
                    &ServerHello::Accept {
                        version,
                        app_version: APP.into(),
                        pid: std::process::id(),
                    },
                )
                .unwrap();
                let r = read_request(&mut c, version).ok();
                if r.is_some() {
                    write_frame(&mut c, &Response::Done).unwrap();
                }
                read.push(r);
            }
            read
        });
        for _ in 0..3 {
            assert_eq!(
                connect_at(&ep, &noted(Some("Also open in: a phone.")), APP).unwrap(),
                Response::Done
            );
        }
        assert!(matches!(
            connect_at(&ep, &noted(Some("Also open in: a phone.")), APP),
            Err(IpcError::Incompatible)
        ));
        let read = server.join().unwrap();
        let plain = Some(session_request());
        assert_eq!(read, [plain.clone(), plain.clone(), plain, None]);
    }
}
