//! Network targets through the local daemon (`docs/specs/supporter-
//! services.md` 6.5, 13.2): connect the local socket, complete a hello,
//! send `Dial{target}`, wait for `Dialed`, then start a fresh attach
//! connection inside the splice.
//!
//! The preamble reads whole frames only (the 8-byte header, then exactly
//! its body), so no byte after `Dialed` is consumed: whatever follows
//! belongs to the spliced connection. The local daemon is the user's own
//! process, but its answers are still checked as the codec checks any
//! peer's; and `Dialed` must name the key this side pinned.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crabitty_session_proto::msg::{
    ClientKind, ControlMsg, DialTarget, ErrorAbout, ErrorCode, RefuseReason, Role,
};
use crabitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, FRAME_HEADER_LEN, FrameHeader, Limits, MAX_MAX_FRAME,
    MIN_MAX_FRAME, Message, ProtoError, features, text,
};
use crabitty_session_transport::{
    Autostart, Endpoint, PeerInfo, PeerKind, ShutdownHandle, Transport, TransportError,
};

use crate::Dialer;
use crate::phase6::{Feature, key_id};

/// How long the preamble may take in all: the hello, then the local
/// daemon's TCP connect (or broker connect) and its TLS handshake (10 s,
/// 5.1). Our choice.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Unrelated messages the preamble skips before it gives up (the local
/// daemon sends none in practice; a flood is a broken daemon).
const SKIP_MAX: usize = 256;

/// A [`Dialer`] for a paired daemon reached through the local daemon.
///
/// [`Dialer::dial`] connects the local endpoint without starting a daemon
/// (`Autostart::Never`): a caller that may autostart connects first as in
/// Phase 5 (or uses [`DialDialer::dial_through`] on its own transport).
/// Every reconnect dials again with the same target; a broker ticket must
/// still be valid then.
#[derive(Clone, PartialEq, Eq)]
pub struct DialDialer {
    /// The local daemon's endpoint.
    pub local: Endpoint,
    /// The network target.
    pub target: DialTarget,
}

impl std::fmt::Debug for DialDialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The target carries a ticket: never printed.
        let kind = match &self.target {
            DialTarget::Tls { .. } => "Tls",
            DialTarget::Broker { .. } => "Broker",
        };
        f.debug_struct("DialDialer")
            .field("local", &self.local)
            .field("target", &kind)
            .finish()
    }
}

/// Why a dial through the local daemon failed.
#[derive(Debug)]
pub enum DialError {
    /// The local transport failed or ended.
    Transport(TransportError),
    /// The local daemon refused the hello.
    Refused {
        /// Why.
        reason: RefuseReason,
        /// Its text (sanitised).
        message: String,
    },
    /// The local daemon did not grant `DEVICES` (an older daemon).
    Unsupported(Feature),
    /// The local daemon answered `Error`: `Forbidden` on a network peer,
    /// `Limited` over 16 dialled connections, `Failed` with the reason (a
    /// pinned key that does not match, an unreachable target).
    Daemon {
        /// Code.
        code: ErrorCode,
        /// Message (sanitised).
        message: String,
    },
    /// The target is over a cap of the codec (nothing was sent), or the
    /// local daemon broke the protocol.
    Protocol(ProtoError),
    /// `Dialed` named another key than the one pinned in the target.
    KeyMismatch,
    /// No `Dialed` within [`DIAL_TIMEOUT`].
    Timeout,
}

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Refused { message, .. } => write!(
                f,
                "the background session service on this computer refused: {message}"
            ),
            Self::Unsupported(x) => {
                write!(
                    f,
                    "the background session service on this computer cannot dial: {}",
                    x.not_granted()
                )
            }
            Self::Daemon { code, message } => write!(f, "dial failed ({code:?}): {message}"),
            Self::Protocol(e) => write!(f, "dial failed: {e}"),
            Self::KeyMismatch => f.write_str(
                "the background session service on this computer reached a host with another key",
            ),
            Self::Timeout => {
                f.write_str("the background session service on this computer did not dial in time")
            }
        }
    }
}

impl std::error::Error for DialError {}

impl From<DialError> for TransportError {
    fn from(e: DialError) -> Self {
        use std::io::{Error, ErrorKind};
        match e {
            DialError::Transport(t) => t,
            DialError::Timeout => Self::Io(Error::new(ErrorKind::TimedOut, e.to_string())),
            DialError::Daemon {
                code: ErrorCode::Forbidden,
                ..
            } => Self::Io(Error::new(ErrorKind::PermissionDenied, e.to_string())),
            e => Self::Io(Error::other(e.to_string())),
        }
    }
}

impl From<std::io::Error> for DialError {
    fn from(e: std::io::Error) -> Self {
        Self::Transport(TransportError::Io(e))
    }
}

impl From<ProtoError> for DialError {
    fn from(e: ProtoError) -> Self {
        Self::Protocol(e)
    }
}

impl DialDialer {
    /// The `Dial` preamble on a connected local transport, within
    /// [`DIAL_TIMEOUT`]; the result is the splice, on which the caller
    /// starts a fresh attach connection (`Connection::open`). Its
    /// `PeerInfo.kind` is `Tls` or `Broker` (for `transport.lost`).
    pub fn dial_through(&self, local: Box<dyn Transport>) -> Result<Box<dyn Transport>, DialError> {
        self.dial_through_within(local, DIAL_TIMEOUT)
    }

    /// [`DialDialer::dial_through`] with an explicit time limit (tests).
    pub fn dial_through_within(
        &self,
        mut local: Box<dyn Transport>,
        limit: Duration,
    ) -> Result<Box<dyn Transport>, DialError> {
        let sd = local.shutdown_handle();
        let watch = Watchdog::start(sd.clone(), limit)?;
        let r = preamble(&mut *local, &self.target);
        if watch.finish() {
            // The watchdog shut the transport down: even a late success is
            // unusable.
            return Err(DialError::Timeout);
        }
        if let Err(e) = r {
            // The local daemon sees the end of the connection.
            sd.shutdown();
            return Err(e);
        }
        let kind = match self.target {
            DialTarget::Tls { .. } => PeerKind::Tls,
            DialTarget::Broker { .. } => PeerKind::Broker,
        };
        Ok(Box::new(Spliced {
            inner: local,
            peer: PeerInfo {
                kind,
                admin: false,
                pid: None,
                uid: None,
                bridge_addr: None,
                device: None,
                role_ceiling: Role::ReadWrite,
                scope: crabitty_session_transport::Scope::All,
                account: None,
                account_id: None,
                integrity: None,
            },
        }))
    }
}

impl Dialer for DialDialer {
    fn dial(&self) -> Result<Box<dyn Transport>, TransportError> {
        let t = crabitty_session_transport::connect_local(&self.local, Autostart::Never)?;
        self.dial_through(t).map_err(TransportError::from)
    }
}

/// Ends the transport if the preamble overruns its limit.
struct Watchdog {
    cancel: mpsc::Sender<()>,
    fired: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Watchdog {
    fn start(sd: ShutdownHandle, limit: Duration) -> Result<Self, DialError> {
        let (cancel, rx) = mpsc::channel::<()>();
        let fired = Arc::new(AtomicBool::new(false));
        let f = fired.clone();
        let thread = std::thread::Builder::new()
            .name("session-client-dial".into())
            .spawn(move || {
                if let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                    f.store(true, Ordering::SeqCst);
                    sd.shutdown();
                }
            })?;
        Ok(Self {
            cancel,
            fired,
            thread,
        })
    }

    /// Stops the watchdog; whether it had fired.
    fn finish(self) -> bool {
        let _ = self.cancel.send(());
        let _ = self.thread.join();
        self.fired.load(Ordering::SeqCst)
    }
}

/// The preamble of 6.5 on `io`: hello offering `DEVICES` only, `Dial`,
/// `Dialed` (checked against the pinned key). Returns the daemon key id.
/// Pings are answered; other unprompted messages are skipped.
pub(crate) fn preamble<S: Read + Write + ?Sized>(
    io: &mut S,
    target: &DialTarget,
) -> Result<[u8; 16], DialError> {
    let dial = Message::Control(ControlMsg::Dial {
        target: target.clone(),
    });
    // A target over a cap would close the local connection: refused here.
    crabitty_session_proto::check_message(&dial, &Limits::default())?;
    let pinned = match target {
        DialTarget::Tls { daemon_key, .. } | DialTarget::Broker { daemon_key, .. } => {
            key_id(daemon_key)
        }
    };
    let offered = features::DEVICES;
    let mut enc = Encoder::new(DEFAULT_MAX_FRAME, false);
    send(
        io,
        &mut enc,
        &Message::Control(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [crabitty_session_proto::PROTO_VERSION.0; 2],
            app_version: text::sanitize(env!("CARGO_PKG_VERSION"), text::NAME_MAX),
            client_kind: ClientKind::Ctl,
            features: offered,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: crate::wire::SAVED_STATE_VERSIONS.to_vec(),
            max_frame: MIN_MAX_FRAME,
            resume: false,
        }),
    )?;
    let mut dec = Decoder::new(Limits::default());
    match read_one(io, &mut dec)? {
        Message::Control(ControlMsg::ServerHello {
            version,
            features: f,
            max_frame,
            ..
        }) => {
            if version != crabitty_session_proto::PROTO_VERSION.0
                || f & !offered != 0
                || !(MIN_MAX_FRAME..=MIN_MAX_FRAME).contains(&max_frame)
            {
                return Err(
                    ProtoError::Malformed("hello: parameters the client did not offer").into(),
                );
            }
            if f & features::DEVICES == 0 {
                return Err(DialError::Unsupported(Feature::Devices));
            }
            dec.set_features(f);
            dec.set_max_frame(max_frame);
            enc = Encoder::new(max_frame, false);
        }
        Message::Control(ControlMsg::Refused {
            reason, message, ..
        }) => {
            return Err(DialError::Refused {
                reason,
                message: text::sanitize(&message, text::MESSAGE_MAX),
            });
        }
        _ => return Err(ProtoError::Malformed("a message before the hello").into()),
    }
    send(io, &mut enc, &dial)?;
    let mut skipped = 0;
    loop {
        let Message::Control(m) = read_one(io, &mut dec)? else {
            return Err(ProtoError::Malformed("a session message before Dialed").into());
        };
        match m {
            ControlMsg::Dialed { daemon_key_id } => {
                return if daemon_key_id == pinned {
                    Ok(daemon_key_id)
                } else {
                    Err(DialError::KeyMismatch)
                };
            }
            ControlMsg::Error { code, message, .. } => {
                return Err(DialError::Daemon {
                    code,
                    message: text::sanitize(&message, text::MESSAGE_MAX),
                });
            }
            ControlMsg::Bye { reason } => {
                return Err(DialError::Transport(TransportError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        format!(
                            "the background session service on this computer closed the connection ({})",
                            crate::bye_words(reason)
                        ),
                    ),
                )));
            }
            ControlMsg::Ping { nonce } => {
                send(io, &mut enc, &Message::Control(ControlMsg::Pong { nonce }))?;
            }
            m if crate::is_reply(&m) => {
                let e = ProtoError::Malformed("a reply of another request");
                let _ = send(
                    io,
                    &mut enc,
                    &Message::Control(ControlMsg::Error {
                        code: ErrorCode::Protocol,
                        message: e.to_string(),
                        about: ErrorAbout::Request,
                    }),
                );
                return Err(e.into());
            }
            _ => {
                skipped += 1;
                if skipped > SKIP_MAX {
                    return Err(ProtoError::Malformed("no Dialed").into());
                }
            }
        }
    }
}

fn send<S: Write + ?Sized>(io: &mut S, enc: &mut Encoder, m: &Message) -> Result<(), DialError> {
    let mut b = Vec::new();
    enc.encode(m, &mut b)?;
    io.write_all(&b)?;
    io.flush()?;
    Ok(())
}

/// The next message, reading whole frames only (never past a message's
/// last frame).
fn read_one<S: Read + ?Sized>(io: &mut S, dec: &mut Decoder) -> Result<Message, DialError> {
    loop {
        if let Some(m) = dec.next()? {
            return Ok(m);
        }
        let mut h = [0u8; FRAME_HEADER_LEN];
        io.read_exact(&mut h)?;
        // The decoder checks the header and its length against the
        // negotiated cap before a body byte is read.
        dec.push(&h)?;
        let len = FrameHeader::parse(&h)
            .ok_or(ProtoError::Malformed("frame header"))?
            .len;
        if len > MAX_MAX_FRAME {
            return Err(ProtoError::TooLarge {
                what: "frame",
                limit: u64::from(MAX_MAX_FRAME),
            }
            .into());
        }
        let mut body = vec![0u8; len as usize];
        io.read_exact(&mut body)?;
        dec.push(&body)?;
    }
}

/// The local transport after `Dialed`: the same bytes, the peer the splice
/// reaches.
struct Spliced {
    inner: Box<dyn Transport>,
    peer: PeerInfo,
}

impl Read for Spliced {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(b)
    }
}

impl Write for Spliced {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.inner.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Transport for Spliced {
    fn split_writer(&self) -> std::io::Result<Box<dyn Write + Send>> {
        self.inner.split_writer()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
    fn shutdown_handle(&self) -> ShutdownHandle {
        self.inner.shutdown_handle()
    }
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}
