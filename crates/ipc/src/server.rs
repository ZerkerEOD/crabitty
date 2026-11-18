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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::request::{InstanceRequest, OpenSessionWindow, Validated, validate};
use crate::sys::{SysConn, SysListener, SysStopper};
use crate::{
    ClientHello, HELLO_TIMEOUT, IpcError, REPLY_TIMEOUT, Response, ServerHello, negotiate,
    read_frame, read_request, write_frame,
};

/// How a [`Server`] serves (see [`crate::Listener::serve_with`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServeOptions {
    /// Queue `OpenSession` requests (version 2) for
    /// [`Server::try_next_session`]; without it they are answered
    /// [`Response::Failed`] at once.
    pub sessions: bool,
}

/// The message for an `OpenSession` a shell does not serve.
pub(crate) const NO_SESSIONS: &str = "this instance cannot open session windows";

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
        let queues = Queues {
            open: tx,
            sessions: options.sessions.then_some(stx),
        };
        let stopper = sys.stopper();
        let app_version = app_version.to_owned();
        let thread = std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || accept_loop(sys, &queues, wake, &app_version))?;
        Ok(Self {
            rx,
            sessions,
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
                        not(any(target_os = "linux", windows)),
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
    let queued = match validate(request) {
        Err(message) => Err(message),
        Ok(Validated::Instance(request)) => tx
            .open
            .send(Incoming {
                request,
                peer_pid,
                received,
                reply,
            })
            .map_err(|_| "the instance is shutting down".to_owned()),
        Ok(Validated::Session(request)) => match &tx.sessions {
            None => Err(NO_SESSIONS.to_owned()),
            Some(s) => s
                .send(IncomingSession {
                    request,
                    peer_pid,
                    received,
                    reply,
                })
                .map_err(|_| "the instance is shutting down".to_owned()),
        },
    };
    let response = match queued {
        Err(message) => Response::Failed(message),
        Ok(()) => {
            wake();
            match answer.recv_timeout(REPLY_TIMEOUT.saturating_sub(received.elapsed())) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) => Response::Failed(
                    "the running instance did not confirm in time; the window may still open"
                        .into(),
                ),
                Err(RecvTimeoutError::Disconnected) => {
                    Response::Failed("the running instance did not handle the request".into())
                }
            }
        }
    };
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    write_frame(&mut conn, &response)
}

/// Version 2 against real sockets in a private directory (never the
/// session's runtime directory).
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;
    use crate::{
        Listener, MIN_PROTOCOL_VERSION, OpenRequest, OpenSessionRequest, OsBytes, PROTOCOL_VERSION,
        Request, connect_at,
    };

    const APP: &str = "9.9.9-v2";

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
    /// what it saw.
    struct Ui {
        server: Arc<Mutex<Option<Server>>>,
        seen: Arc<Mutex<Vec<String>>>,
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
            let (s2, seen2) = (Arc::clone(&server), Arc::clone(&seen));
            let thread = std::thread::spawn(move || {
                while wake_rx.recv().is_ok() {
                    let guard = s2.lock().unwrap();
                    let Some(server) = guard.as_ref() else { break };
                    while let Some(i) = server.try_next() {
                        seen2.lock().unwrap().push(format!("{:?}", i.request));
                        i.reply(Response::Done);
                    }
                    while let Some(i) = server.try_next_session() {
                        seen2
                            .lock()
                            .unwrap()
                            .push(format!("session {:?}", i.request.session));
                        i.reply(Response::Done);
                    }
                }
            });
            Self {
                server,
                seen,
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
        let ui = Ui::start(&ep, ServeOptions { sessions: true });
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
        let ui = Ui::start(&ep, ServeOptions { sessions: true });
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
        let ui = Ui::start(&ep, ServeOptions { sessions: true });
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
}
