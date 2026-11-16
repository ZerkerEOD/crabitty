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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::request::{InstanceRequest, validate};
use crate::sys::{SysConn, SysListener, SysStopper};
use crate::{
    ClientHello, HELLO_TIMEOUT, IpcError, PROTOCOL_VERSION, REPLY_TIMEOUT, Request, Response,
    ServerHello, read_frame, write_frame,
};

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
        wake: Wake,
    ) -> Result<Self, IpcError> {
        let (tx, rx) = mpsc::channel();
        let stopper = sys.stopper();
        let app_version = app_version.to_owned();
        let thread = std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || accept_loop(sys, &tx, wake, &app_version))?;
        Ok(Self {
            rx,
            stopper,
            thread: Some(thread),
            endpoint,
        })
    }

    /// The next queued request, if any (UI thread, after a wake).
    pub fn try_next(&self) -> Option<Incoming> {
        self.rx.try_recv().ok()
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

fn accept_loop(mut sys: SysListener, tx: &Sender<Incoming>, wake: Wake, app: &str) {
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
    tx: &Sender<Incoming>,
    wake: &(dyn Fn() + Send + Sync),
    app: &str,
) -> Result<(), IpcError> {
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    let hello: ClientHello = read_frame(&mut conn)?;
    // Not our protocol: close without answering.
    hello.check()?;
    if !hello.versions.contains(&PROTOCOL_VERSION) || hello.app_version != app {
        return write_frame(&mut conn, &ServerHello::Incompatible);
    }
    write_frame(
        &mut conn,
        &ServerHello::Accept {
            version: PROTOCOL_VERSION,
            app_version: app.to_owned(),
            pid: std::process::id(),
        },
    )?;
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    let request: Request = read_frame(&mut conn)?;
    let received = Instant::now();
    let response = match validate(request) {
        Err(message) => Response::Failed(message),
        Ok(request) => {
            let (reply, answer) = mpsc::sync_channel(1);
            let incoming = Incoming {
                request,
                peer_pid,
                received,
                reply,
            };
            if tx.send(incoming).is_err() {
                Response::Failed("the instance is shutting down".into())
            } else {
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
        }
    };
    conn.set_deadline(Instant::now() + HELLO_TIMEOUT);
    write_frame(&mut conn, &response)
}
