//! The agents channel on a connection without an attachment (mobile spec
//! 9, 18.1): the device agent dials the host, session-client opens the
//! plugin channel before any attachment (feature bit 13), and one worker
//! thread owns the channel: it sends what the [`Pipe`] queued and pushes
//! what arrives into the channel's model.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use hermitty_device_agent::RoutePref;
use hermitty_pairing::Role;
use hermitty_session_client::{Connection, HelloOptions, UnattachedChannel};
use hermitty_session_proto::msg::ClientKind;

use super::channel::Shared;
use super::{AGENTS_CHANNEL, AGENTS_PLUGIN, ChannelPipe, lock};
use crate::api::CoreError;
use crate::api::ctx::Ctx;

/// The dial's deadline.
const CONNECT_DEADLINE: Duration = Duration::from_secs(20);
/// The frame cap through the broker (7.3).
const MAX_FRAME_HOSTED: u32 = 64 << 10;
/// How long the worker waits for a message before it looks at its queue.
const POLL: Duration = Duration::from_millis(50);

/// A host id (32 lowercase hex digits) as a key id.
pub(crate) fn key_id(host: &str) -> Result<hermitty_crypto::KeyId, CoreError> {
    if host.len() != 32
        || host
            .bytes()
            .any(|b| !matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(CoreError::Invalid {
            detail: "not a host id".into(),
        });
    }
    hermitty_relay_client::encoding::hex_decode::<16>(host)
        .map(hermitty_crypto::KeyId)
        .ok_or_else(|| CoreError::Invalid {
            detail: "not a host id".into(),
        })
}

/// What the worker is told through the queue.
enum Cmd {
    Send(Vec<u8>),
    Close,
}

/// The [`ChannelPipe`] of an unattached channel: a queue to its worker.
struct Pipe {
    tx: Mutex<Sender<Cmd>>,
    closed: AtomicBool,
}

impl ChannelPipe for Pipe {
    fn send(&self, message: Vec<u8>) -> Result<(), CoreError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Unreachable {
                detail: "the agents channel is closed".into(),
            });
        }
        lock(&self.tx)
            .send(Cmd::Send(message))
            .map_err(|_| CoreError::Unreachable {
                detail: "the agents channel is closed".into(),
            })
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = lock(&self.tx).send(Cmd::Close);
        }
    }
}

/// Starts the worker once the channel's model exists.
pub(crate) type Start = Box<dyn FnOnce(Arc<Shared>) + Send>;

/// Dials `host` and opens the agents channel on the connection: the pipe,
/// whether this device was paired as an admin, and the worker's start.
pub(crate) fn connect(
    ctx: &Arc<Ctx>,
    host: &str,
) -> Result<(Arc<dyn ChannelPipe>, bool, Start), CoreError> {
    let id = key_id(host)?;
    let agent = ctx.agent()?;
    let known = agent
        .known()
        .map_err(|e| CoreError::internal(e.to_string()))?;
    let daemon = known
        .daemons
        .iter()
        .find(|d| d.key.key_id() == id)
        .ok_or_else(|| CoreError::NotPaired {
            host: host.to_owned(),
        })?;
    let admin = daemon.role == Role::Admin;
    let connected = agent
        .connect(
            &id,
            RoutePref::Auto,
            None,
            Instant::now() + CONNECT_DEADLINE,
        )
        .map_err(|e| match e {
            hermitty_device_agent::AgentError::KeyChanged => {
                // 6.5: the hosts module marks the host and tells the shell.
                ctx.broadcast(&crate::api::ctx::Signal::KeyChanged {
                    host: host.to_owned(),
                });
                CoreError::KeyChanged {
                    host: host.to_owned(),
                }
            }
            other => CoreError::Unreachable {
                detail: other.to_string(),
            },
        })?;
    // A promoted rotation changed the host's id (7.3).
    ctx.key_seen(&id, &connected.daemon_key);
    ctx.flush_rekeys();
    // 7.1, 7.3: every offered feature (`CHANNELS_UNATTACHED` among them)
    // and the route's frame cap (64 KiB through the broker).
    let mut hello = HelloOptions::new(ClientKind::Mobile, &ctx.config.app_version);
    if matches!(connected.route, hermitty_device_agent::Route::Broker { .. }) {
        hello.max_frame = MAX_FRAME_HOSTED;
    }
    let mut conn =
        Connection::open(connected.transport, hello).map_err(|e| CoreError::Unreachable {
            detail: e.to_string(),
        })?;
    let chan = conn
        .open_channel(AGENTS_PLUGIN, AGENTS_CHANNEL)
        .map_err(|e| CoreError::Refused {
            detail: format!("the host's agents channel: {e}"),
        })?;
    let (tx, rx) = mpsc::channel();
    let pipe = Arc::new(Pipe {
        tx: Mutex::new(tx),
        closed: AtomicBool::new(false),
    });
    let start: Start = Box::new(move |shared: Arc<Shared>| {
        // The worker holds the channel weakly: a channel the shell dropped
        // without `close` ends its worker and connection too.
        let weak = Arc::downgrade(&shared);
        let spawned = std::thread::Builder::new()
            .name("agents-channel".into())
            .spawn(move || run(conn, chan, &rx, &weak));
        if spawned.is_err() {
            shared.closed_by_peer("the agents channel could not start");
        }
    });
    Ok((pipe, admin, start))
}

/// The worker: the connection lives as long as the channel.
fn run(conn: Connection, mut chan: UnattachedChannel, rx: &Receiver<Cmd>, shared: &Weak<Shared>) {
    let reason = 'outer: loop {
        loop {
            match rx.try_recv() {
                Ok(Cmd::Send(m)) => {
                    if let Err(e) = chan.send(&m) {
                        break 'outer Some(format!("the agents channel failed: {e}"));
                    }
                }
                Ok(Cmd::Close) | Err(TryRecvError::Disconnected) => break 'outer None,
                Err(TryRecvError::Empty) => break,
            }
        }
        let Some(s) = shared.upgrade() else {
            break None;
        };
        match chan.recv(POLL) {
            Ok(Some(m)) => s.receive(&m),
            Ok(None) => {}
            Err(e) => break Some(format!("the agents channel ended: {e}")),
        }
    };
    if let (Some(reason), Some(s)) = (reason, shared.upgrade()) {
        s.closed_by_peer(&reason);
    }
    chan.close();
    drop(conn);
}
