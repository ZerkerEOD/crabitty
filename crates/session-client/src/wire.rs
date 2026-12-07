//! One transport's plumbing (spec 6.2, 6.3, 6.13): a reader thread that
//! forwards received bytes, a writer thread that frames queued messages by
//! lane priority, the frame decoder, and the hello exchange.
//!
//! The reader owns the `Box<dyn Transport>` and blocks in `read`; whoever
//! needs to end it uses the [`ShutdownHandle`] taken before the move (spec
//! 26.2). Received bytes reach the consumer through one bounded channel
//! shared with the attached session's wake-ups, so a fast daemon is slowed
//! by the transport's own back-pressure, never by an unbounded queue.

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{
    ControlMsg, ErrorAbout, ErrorCode, LimitSummary, RefuseReason, Role,
};
use crabitty_session_proto::{
    DEFAULT_MAX_FRAME, Decoder, Encoder, Limits, MAX_MAX_FRAME, MIN_MAX_FRAME, Message, ProtoError,
    features, text,
};
use crabitty_session_transport::{PeerInfo, ShutdownHandle, Transport, TransportError};
use zeroize::Zeroize;

use crate::{ClientError, HelloOptions};

/// Saved-state versions this client restores (spec 6.5: 6, and 5 and 4 by
/// the vt-core down-conversions).
pub(crate) const SAVED_STATE_VERSIONS: [u32; 3] = [
    crabitty_vt_core::snapshot::SAVED_STATE_VERSION,
    crabitty_vt_core::snapshot::SAVED_STATE_VERSION_NO_CHARGES,
    crabitty_vt_core::snapshot::SAVED_STATE_VERSION_NO_IMAGES,
];

/// Events reaching a connection's consumer.
pub(crate) enum Ev {
    /// From the reader thread of wire `wid`.
    Net { wid: u64, net: Net },
    /// A command was queued for the attached session.
    Wake,
}

/// What a reader thread reports.
pub(crate) enum Net {
    /// Bytes received.
    Bytes(Vec<u8>),
    /// End of the stream: `None` end of file, else the read error.
    End(Option<std::io::Error>),
}

/// What the writer thread is told.
enum WOut {
    Msg(Box<Message>),
    Configure { max_frame: u32, zstd: bool },
    Close,
}

/// The consumer side of the event channel.
pub(crate) struct Chan {
    pub(crate) rx: Receiver<Ev>,
    pub(crate) tx: SyncSender<Ev>,
    next_wid: u64,
}

/// Events buffered between the reader thread and the consumer (each at
/// most 64 KiB of bytes).
const CHANNEL_DEPTH: usize = 64;

impl Chan {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_DEPTH);
        Self {
            rx,
            tx,
            next_wid: 1,
        }
    }

    /// The receiving end alone (its own sender dropped, so the receiver
    /// sees the end once the reader threads are gone).
    pub(crate) fn into_rx(self) -> Receiver<Ev> {
        self.rx
    }
}

/// A second sending handle on a wire's writer (the channel pump and the
/// unattached channels of mobile spec 18.1 send through it).
#[derive(Clone)]
pub(crate) struct WireTx(mpsc::Sender<WOut>);

impl WireTx {
    /// Queues a message.
    pub(crate) fn send(&self, m: Message) {
        let _ = self.0.send(WOut::Msg(Box::new(m)));
    }

    /// Ends the connection after the queued messages are written.
    pub(crate) fn close(&self) {
        let _ = self.0.send(WOut::Close);
    }

    /// `Error{Protocol}` for a violation by the daemon, then close.
    pub(crate) fn violation(&self, e: &ProtoError) {
        self.send(Message::Control(ControlMsg::Error {
            code: ErrorCode::Protocol,
            message: text::sanitize(&e.to_string(), text::MESSAGE_MAX),
            about: ErrorAbout::Request,
        }));
        self.close();
    }
}

/// What the daemon said in its `ServerHello` (spec 6.3), its texts
/// sanitised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// Major version chosen.
    pub version: u16,
    /// The daemon's application version: its build stamp
    /// (`crabitty_brand::VERSION_TEXT` of its build, which
    /// `crabitty_brand::compare_builds` compares with this one's), or a
    /// package version alone from a daemon built before the stamp.
    pub app_version: String,
    /// Random per daemon life (spec 3.4).
    pub daemon_epoch: u64,
    /// Host label.
    pub host_label: String,
    /// The daemon identity's key id.
    pub daemon_key_id: Option<[u8; 16]>,
    /// The daemon engine's conformance revision.
    pub conformance_rev: u32,
    /// The saved-state version snapshots use.
    pub saved_state_version: u32,
    /// Negotiated features.
    pub features: u64,
    /// Negotiated frame cap.
    pub max_frame: u32,
    /// The client is an admin of this daemon.
    pub admin: bool,
    /// The highest role this connection may attach with.
    pub role_ceiling: Role,
    /// The daemon's configured limits.
    pub limits: LimitSummary,
    /// Why the daemon does not run with what its config file says (one
    /// sentence, cleaned), as its last `ConfigState` told this connection
    /// (feature `CONFIG_STATE`): `None` until the connection asked
    /// (`Connection::config_problem`) and whenever the daemon uses the
    /// file. Not part of the hello, whose fields never change.
    pub config_problem: Option<String>,
}

/// One transport with its threads and decoder.
pub(crate) struct Wire {
    pub(crate) wid: u64,
    out: mpsc::Sender<WOut>,
    shutdown: ShutdownHandle,
    pub(crate) decoder: Decoder,
    pub(crate) peer: PeerInfo,
    pub(crate) last_recv: Instant,
    pub(crate) last_sent: Instant,
    /// The transport ended or was closed by this side.
    pub(crate) ended: bool,
    /// Why the daemon refused the hello, if it did.
    pub(crate) refused: Option<RefuseReason>,
    /// The hello exchange succeeded: before it, even a `Ping` is a message
    /// before the hello (spec 6.3).
    greeted: bool,
}

impl Wire {
    /// Starts the reader and writer threads on `t`.
    pub(crate) fn start(t: Box<dyn Transport>, chan: &mut Chan) -> Result<Self, ClientError> {
        let writer = t
            .split_writer()
            .map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
        let shutdown = t.shutdown_handle();
        let peer = t.peer().clone();
        let wid = chan.next_wid;
        chan.next_wid += 1;
        let ev = chan.tx.clone();
        let (out, orx) = mpsc::channel();
        let sd = shutdown.clone();
        let spawn = |name: &str| std::thread::Builder::new().name(name.into());
        spawn("session-client-write")
            .spawn(move || write_loop(writer, &orx, &sd))
            .map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
        if let Err(e) = spawn("session-client-read").spawn(move || read_loop(t, wid, &ev)) {
            shutdown.shutdown();
            return Err(ClientError::Transport(TransportError::Io(e)));
        }
        let now = Instant::now();
        Ok(Self {
            wid,
            out,
            shutdown,
            decoder: Decoder::new(Limits::default()),
            peer,
            last_recv: now,
            last_sent: now,
            ended: false,
            refused: None,
            greeted: false,
        })
    }

    /// Queues a message.
    pub(crate) fn send(&mut self, m: Message) {
        self.last_sent = Instant::now();
        let _ = self.out.send(WOut::Msg(Box::new(m)));
    }

    /// Queues a control message.
    pub(crate) fn control(&mut self, c: ControlMsg) {
        self.send(Message::Control(c));
    }

    /// Another sending handle on this wire's writer.
    pub(crate) fn tx(&self) -> WireTx {
        WireTx(self.out.clone())
    }

    /// Ends the connection after the queued messages are written.
    pub(crate) fn close(&self) {
        let _ = self.out.send(WOut::Close);
    }

    /// Ends the connection now.
    pub(crate) fn kill(&mut self) {
        self.ended = true;
        self.shutdown.shutdown();
    }

    /// Breaks the connection for a protocol violation by the daemon: an
    /// `Error{Protocol}` (spec 6.13) and close.
    pub(crate) fn violation(&mut self, e: &ProtoError) {
        self.control(ControlMsg::Error {
            code: ErrorCode::Protocol,
            message: text::sanitize(&e.to_string(), text::MESSAGE_MAX),
            about: ErrorAbout::Request,
        });
        self.close();
        self.ended = true;
    }

    /// Feeds received bytes to the decoder.
    pub(crate) fn feed(&mut self, b: &[u8]) -> Result<(), ProtoError> {
        self.last_recv = Instant::now();
        self.decoder.push(b)
    }

    /// The hello exchange (spec 6.3): sends `ClientHello`, waits for the
    /// `ServerHello` (or `Refused`) within `hello_timeout`, checks it and
    /// switches the decoder and encoder to the negotiated parameters.
    /// While `hold` says the user is answering a prompt of the transport
    /// (an SSH askpass prompt, spec 7.2), the timeout starts again instead
    /// of expiring.
    pub(crate) fn handshake(
        &mut self,
        chan: &Chan,
        h: &HelloOptions,
        hello_timeout: Duration,
        hold: &dyn Fn() -> bool,
    ) -> Result<ServerInfo, ClientError> {
        let offered = h.features & features::OFFERED;
        let max_frame = h.max_frame.clamp(MIN_MAX_FRAME, MAX_MAX_FRAME);
        self.control(ControlMsg::ClientHello {
            magic: crabitty_brand::SESSION_PROTO_MAGIC,
            versions: [crabitty_session_proto::PROTO_VERSION.0; 2],
            app_version: text::sanitize(&h.app_version, text::NAME_MAX),
            client_kind: h.client_kind,
            features: offered,
            conformance_rev: crabitty_vt_core::CONFORMANCE_REV,
            saved_state_versions: SAVED_STATE_VERSIONS.to_vec(),
            max_frame,
            resume: h.resume,
        });
        // While the transport holds a prompt the timer does not run; once
        // the prompt was seen answered the hello gets one whole timeout
        // more (it may be on its way already: the daemon answers right
        // after the prompt).
        let mut held = false;
        let m = loop {
            match self.next_message(chan, Instant::now() + hello_timeout) {
                Ok(m) => break m,
                Err(ClientError::Timeout) if hold() => held = true,
                Err(ClientError::Timeout) if held => held = false,
                Err(e) => {
                    self.kill();
                    return Err(e);
                }
            }
        };
        let r = match m {
            Message::Control(ControlMsg::ServerHello {
                version,
                app_version,
                daemon_epoch,
                host_label,
                daemon_key_id,
                conformance_rev,
                saved_state_version,
                features: f,
                max_frame: mf,
                admin,
                role_ceiling,
                limits,
            }) => {
                if version != crabitty_session_proto::PROTO_VERSION.0 {
                    Err(ProtoError::Malformed(
                        "hello: a version the client did not offer",
                    ))
                } else if f & !offered != 0 {
                    Err(ProtoError::Malformed(
                        "hello: features the client did not offer",
                    ))
                } else if mf > max_frame {
                    Err(ProtoError::Malformed("hello: max_frame over the client's"))
                } else if !SAVED_STATE_VERSIONS.contains(&saved_state_version) {
                    Err(ProtoError::Malformed(
                        "hello: a saved-state version not offered",
                    ))
                } else {
                    Ok(ServerInfo {
                        version,
                        app_version: text::sanitize(&app_version, text::NAME_MAX),
                        daemon_epoch,
                        host_label: text::sanitize(&host_label, text::HOST_LABEL_MAX),
                        daemon_key_id,
                        conformance_rev,
                        saved_state_version,
                        features: f,
                        max_frame: mf,
                        admin,
                        role_ceiling,
                        limits,
                        config_problem: None,
                    })
                }
            }
            Message::Control(ControlMsg::Refused {
                reason,
                daemon_versions,
                message,
            }) => {
                self.kill();
                self.refused = Some(reason);
                return Err(ClientError::Refused {
                    reason,
                    message: refusal_text(reason, daemon_versions, &message),
                });
            }
            _ => Err(ProtoError::Malformed("a message before the hello")),
        };
        match r {
            Ok(info) => {
                self.greeted = true;
                self.decoder.set_features(info.features);
                self.decoder.set_max_frame(info.max_frame);
                let _ = self.out.send(WOut::Configure {
                    max_frame: info.max_frame,
                    zstd: info.features & features::ZSTD != 0,
                });
                Ok(info)
            }
            Err(e) => {
                // A hello that is wrong closes the connection (spec 6.3).
                self.kill();
                Err(ClientError::Protocol(e))
            }
        }
    }

    /// The next decoded message, waiting until `deadline`. `Ping`s are
    /// answered here. A decoder error is a protocol error (the caller
    /// decides whether it closes); the end of the transport is
    /// [`ClientError::Transport`].
    pub(crate) fn next_message(
        &mut self,
        chan: &Chan,
        deadline: Instant,
    ) -> Result<Message, ClientError> {
        loop {
            match self.decoder.next() {
                Ok(Some(Message::Control(ControlMsg::Ping { nonce }))) if self.greeted => {
                    self.control(ControlMsg::Pong { nonce });
                    continue;
                }
                Ok(Some(m)) => return Ok(m),
                Ok(None) => {}
                Err(e) => return Err(ClientError::Protocol(e)),
            }
            if self.ended {
                return Err(ClientError::Transport(TransportError::Io(eof())));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::Timeout);
            }
            match chan.rx.recv_timeout(deadline - now) {
                Ok(Ev::Net { wid, net }) if wid == self.wid => match net {
                    Net::Bytes(b) => {
                        if let Err(e) = self.feed(&b) {
                            return Err(ClientError::Protocol(e));
                        }
                    }
                    Net::End(e) => {
                        self.ended = true;
                        return Err(ClientError::Transport(end_error(e)));
                    }
                },
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return Err(ClientError::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Transport(TransportError::Io(eof())));
                }
            }
        }
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        // The writer flushes what is queued, then shuts the transport down,
        // which ends the reader.
        let _ = self.out.send(WOut::Close);
    }
}

/// The text of a refused hello for the user.
fn refusal_text(reason: RefuseReason, versions: [u16; 2], message: &str) -> String {
    let why = match reason {
        RefuseReason::Version => format!(
            "no common protocol version (the session daemon speaks {} to {})",
            versions[0], versions[1]
        ),
        RefuseReason::SavedState => {
            "the saved-state version of the session daemon is newer: update this program".into()
        }
        RefuseReason::Limit => "a limit of the session daemon was reached".into(),
        RefuseReason::ShuttingDown => "the session daemon is shutting down".into(),
        RefuseReason::Forbidden => "not allowed on this transport".into(),
    };
    let m = text::sanitize(message, text::MESSAGE_MAX);
    if m.is_empty() {
        why
    } else {
        format!("{why}: {m}")
    }
}

pub(crate) fn eof() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "the session daemon closed the connection",
    )
}

/// The transport error for the end of a stream (an SSH verdict when the
/// transport carries one, spec 7.2).
pub(crate) fn end_error(e: Option<std::io::Error>) -> TransportError {
    match e {
        None => TransportError::Io(eof()),
        Some(e) => match crabitty_session_transport::ssh_failure(&e) {
            Some(f) => TransportError::Ssh(f.clone()),
            None => TransportError::Io(e),
        },
    }
}

fn read_loop(mut t: Box<dyn Transport>, wid: u64, ev: &SyncSender<Ev>) {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match t.read(&mut buf) {
            Ok(0) => {
                let _ = ev.send(Ev::Net {
                    wid,
                    net: Net::End(None),
                });
                break;
            }
            Ok(n) => {
                if ev
                    .send(Ev::Net {
                        wid,
                        net: Net::Bytes(buf[..n].to_vec()),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = ev.send(Ev::Net {
                    wid,
                    net: Net::End(Some(e)),
                });
                break;
            }
        }
    }
    t.shutdown();
}

fn write_loop(mut w: Box<dyn Write + Send>, rx: &Receiver<WOut>, sd: &ShutdownHandle) {
    let mut enc = Encoder::new(DEFAULT_MAX_FRAME, false);
    let mut pending_cfg: Option<(u32, bool)> = None;
    let mut closing = false;
    let mut frame = Vec::new();
    // A message with a secret was framed since the frame buffer was last
    // overwritten.
    let mut secret = false;
    let apply = |o: WOut,
                 enc: &mut Encoder,
                 pending_cfg: &mut Option<(u32, bool)>,
                 closing: &mut bool,
                 secret: &mut bool| match o {
        // A message over a cap is a bug of this crate; it is dropped
        // rather than sent to a daemon that would close the connection.
        // A secret the message carried is overwritten once the encoder
        // holds its bytes (mobile spec 18.4).
        WOut::Msg(mut m) => {
            let _ = enc.queue(&m);
            *secret |= crate::secrets::wipe(&mut m);
        }
        WOut::Configure { max_frame, zstd } => *pending_cfg = Some((max_frame, zstd)),
        WOut::Close => *closing = true,
    };
    loop {
        if enc.is_idle() {
            if secret {
                frame.zeroize();
                secret = false;
            }
            if let Some((mf, z)) = pending_cfg.take() {
                enc = Encoder::new(mf, z);
            }
            if closing {
                let _ = w.flush();
                sd.shutdown();
                return;
            }
            match rx.recv() {
                Ok(o) => apply(o, &mut enc, &mut pending_cfg, &mut closing, &mut secret),
                Err(_) => closing = true,
            }
        }
        while let Ok(o) = rx.try_recv() {
            apply(o, &mut enc, &mut pending_cfg, &mut closing, &mut secret);
        }
        frame.clear();
        if enc.next_frame(&mut frame).is_some()
            && w.write_all(&frame).and_then(|()| w.flush()).is_err()
        {
            sd.shutdown();
            return;
        }
    }
}
