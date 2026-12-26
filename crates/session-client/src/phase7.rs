//! Phase 7 additions (`docs/specs/mobile.md` 18.1, 18.4): the notice sink
//! a phone sets on its connections, `DeviceLeave`, and plugin channels on a
//! connection without an attachment (feature bit 13).
//!
//! **Notices.** Without a sink nothing changes: a [`Connection`] keeps
//! `DaemonRotation` and `NotifyEpoch` for [`Connection::take_notices`] and
//! an attached session drops and counts them (the desktop, whose local
//! daemon consumes them first). With a sink, the connection, its pump and
//! its attached session hand each one to [`NoticeSink::notice`] and carry
//! out the [`NoticeReply`]: `Ack` sends `RotationAck` (when `DEVICES` was
//! granted), `Close` ends the connection or the link for good (no
//! reconnect).
//!
//! **Unattached channels.** The first [`Connection::open_channel`] starts
//! a pump thread that takes the connection's reader over: it answers
//! pings, sends a ping every `Timing::ping_after`, gives up after
//! `Timing::lost_after` without a byte from the daemon, keeps each
//! channel's messages for its [`UnattachedChannel`] and hands everything
//! else to the connection, whose requests keep working. A connection that
//! carries such channels cannot attach afterwards (this client's choice;
//! the daemon would allow it, 18.1): the phone attaches on a connection of
//! its own. Dropping the [`Connection`] ends the transport and so its
//! channels.

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crabitty_session_proto::msg::{ChannelCloseReason, ControlMsg, ErrorCode, PluginMsg};
use crabitty_session_proto::{Decoder, Message, ProtoError, features, text};
use crabitty_session_transport::TransportError;

use crate::phase6::{self, DaemonNotice, RequestError};
use crate::wire::{Chan, Ev, Net, WireTx};
use crate::{ClientError, Connection, Timing};

/// What the link does after a notice (18.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeReply {
    /// Nothing to answer.
    Continue,
    /// Send `RotationAck { next_key_id }`.
    Ack {
        /// The verified next key's id.
        next_key_id: [u8; 16],
    },
    /// Send `NotifyEpochAck { epoch }`: the device stored `K_notify` of
    /// that epoch (supporter-services 10.2 as amended; sent only when the
    /// daemon granted `EPOCH_ACK`).
    AckEpoch {
        /// The epoch now held.
        epoch: u32,
    },
    /// End the link for good.
    Close,
}

/// Whether a connection granted `features` may send `NotifyEpochAck`.
pub(crate) const fn epoch_ack_granted(granted: u64) -> bool {
    let need = features::DEVICES | features::EPOCH_ACK;
    granted & need == need
}

/// Receives the `DaemonRotation` and `NotifyEpoch` notices of a
/// connection and its link (18.4). Called on the link's worker thread;
/// must not block for long.
pub trait NoticeSink: Send + Sync {
    /// One notice.
    fn notice(&self, n: DaemonNotice) -> NoticeReply;
}

/// Why [`Connection::attach`] refuses on a connection with unattached
/// channels.
pub(crate) const CHANNELS_THEN_ATTACH: &str =
    "this connection carries plugin channels without an attachment: attach on another connection";

/// The daemon's reasons for refusing a channel that mean the plugin or
/// channel is not there, or plugins do not run there (the message of the
/// [`ClientError::Daemon`] of [`Connection::open_channel`], word for word).
pub const NO_PLUGIN_WORDS: [&str; 5] = [
    "the plugin is not running",
    "no such plugin",
    "the plugin serves no such channel",
    "plugins are not running",
    "plugin channels are not available",
];

/// Messages kept for one channel before it is closed for the daemon's
/// excess (spec 6.12 `Limit`), and their bytes.
const INBOX_MESSAGES: usize = 1024;
const INBOX_BYTES: usize = 4 << 20;
/// Messages for the connection kept while nobody reads them (the oldest
/// is dropped first).
const CONTROL_KEPT: usize = 256;

// ------------------------------------------------------------------- hub

/// One unattached channel's state, shared by the pump and its handle.
struct Slot {
    state: SlotState,
    /// The daemon said `ChannelOpened` (a channel it closed right after
    /// still hands its messages to the opener).
    opened: bool,
    inbox: VecDeque<Vec<u8>>,
    inbox_bytes: usize,
}

#[derive(Clone, Debug)]
enum SlotState {
    Opening,
    Open,
    Refused(String),
    Closed(&'static str),
}

/// How the connection under the pump ended.
#[derive(Clone)]
enum End {
    Transport(String),
    Protocol(ProtoError),
}

impl End {
    fn error(&self) -> ClientError {
        match self {
            Self::Transport(why) => ClientError::Transport(TransportError::Io(
                std::io::Error::new(std::io::ErrorKind::ConnectionAborted, why.clone()),
            )),
            Self::Protocol(e) => ClientError::Protocol(e.clone()),
        }
    }
}

#[derive(Default)]
struct HubState {
    /// Messages for the connection (replies, events, notices without a
    /// sink).
    control: VecDeque<Message>,
    chans: BTreeMap<u32, Slot>,
    ended: Option<End>,
    sink: Option<Arc<dyn NoticeSink>>,
}

/// What the pump shares with the connection and the channel handles.
#[derive(Default)]
struct Hub {
    st: Mutex<HubState>,
    cv: Condvar,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits on the condition variable until `deadline`; `false` when it
    /// passed.
    fn wait<'a>(
        &self,
        g: MutexGuard<'a, HubState>,
        deadline: Instant,
    ) -> (MutexGuard<'a, HubState>, bool) {
        let now = Instant::now();
        if now >= deadline {
            return (g, false);
        }
        let (g, _) = self
            .cv
            .wait_timeout(g, deadline - now)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (g, true)
    }

    fn end(&self, e: End) {
        let mut st = self.lock();
        if st.ended.is_none() {
            st.ended = Some(e);
        }
        drop(st);
        self.cv.notify_all();
    }
}

/// The pump of a connection with unattached channels (crate-private; the
/// connection holds it).
pub(crate) struct Pump {
    hub: Arc<Hub>,
    tx: WireTx,
    next_chan: u32,
}

impl Pump {
    /// The next message for the connection (its `next`), waiting until
    /// `deadline`.
    pub(crate) fn next(&self, deadline: Instant) -> Result<Message, ClientError> {
        let mut st = self.hub.lock();
        loop {
            if let Some(m) = st.control.pop_front() {
                return Ok(m);
            }
            if let Some(e) = &st.ended {
                return Err(e.error());
            }
            let (g, more) = self.hub.wait(st, deadline);
            st = g;
            if !more {
                return Err(ClientError::Timeout);
            }
        }
    }
}

/// The pump thread: decodes what the daemon sends and routes it.
struct PumpLoop {
    rx: Receiver<Ev>,
    wid: u64,
    dec: Decoder,
    tx: WireTx,
    hub: Arc<Hub>,
    timing: Timing,
    devices: bool,
    /// `EPOCH_ACK` was granted (`NotifyEpochAck` may be sent).
    epoch_ack: bool,
    last_recv: Instant,
    next_ping: Instant,
    nonce: u64,
}

impl PumpLoop {
    fn run(mut self) {
        loop {
            let now = Instant::now();
            if now.duration_since(self.last_recv) >= self.timing.lost_after {
                self.hub.end(End::Transport(
                    "the session daemon stopped answering".into(),
                ));
                self.tx.close();
                return;
            }
            if now >= self.next_ping {
                self.nonce = self.nonce.wrapping_add(1);
                self.tx
                    .send(Message::Control(ControlMsg::Ping { nonce: self.nonce }));
                self.next_ping = now + self.timing.ping_after;
            }
            let until = self.next_ping.min(self.last_recv + self.timing.lost_after);
            match self.rx.recv_timeout(until.saturating_duration_since(now)) {
                Ok(Ev::Net { wid, net }) if wid == self.wid => match net {
                    Net::Bytes(b) => {
                        self.last_recv = Instant::now();
                        if let Err(e) = self.dec.push(&b) {
                            return self.violation(e);
                        }
                        loop {
                            match self.dec.next() {
                                Ok(Some(m)) => {
                                    if !self.route(m) {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => return self.violation(e),
                            }
                        }
                    }
                    Net::End(e) => {
                        let why = crate::wire::end_error(e).to_string();
                        return self.hub.end(End::Transport(why));
                    }
                },
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return self.hub.end(End::Transport(crate::wire::eof().to_string()));
                }
            }
        }
    }

    fn violation(&self, e: ProtoError) {
        self.tx.violation(&e);
        self.hub.end(End::Protocol(e));
    }

    /// One message; `false` when the pump ends.
    fn route(&mut self, m: Message) -> bool {
        use ControlMsg as C;
        match m {
            Message::Control(C::Ping { nonce }) => {
                self.tx.send(Message::Control(C::Pong { nonce }));
            }
            Message::Control(C::Pong { .. }) => {}
            Message::Control(C::Bye { reason }) => {
                self.hub.end(End::Transport(format!(
                    "the session daemon closed the connection ({})",
                    crate::bye_words(reason)
                )));
                self.tx.close();
                return false;
            }
            Message::Control(c) => {
                let sink = self.hub.lock().sink.clone();
                match (sink, phase6::notice(&c)) {
                    (Some(sink), Some(n)) => match sink.notice(n) {
                        NoticeReply::Continue => {}
                        NoticeReply::Ack { next_key_id } => {
                            if self.devices {
                                self.tx
                                    .send(Message::Control(C::RotationAck { next_key_id }));
                            }
                        }
                        NoticeReply::AckEpoch { epoch } => {
                            if self.epoch_ack {
                                self.tx.send(Message::Control(C::NotifyEpochAck { epoch }));
                            }
                        }
                        NoticeReply::Close => {
                            self.hub.end(End::Transport(
                                "closed after a notice from the session daemon".into(),
                            ));
                            self.tx.close();
                            return false;
                        }
                    },
                    _ => {
                        let mut st = self.hub.lock();
                        if st.control.len() >= CONTROL_KEPT {
                            st.control.pop_front();
                        }
                        st.control.push_back(Message::Control(c));
                        drop(st);
                        self.hub.cv.notify_all();
                    }
                }
            }
            Message::Plugin(p) => return self.plugin(p),
            // Nothing else is sent to a connection without an attachment;
            // a stray stream or bulk message is dropped (as an attached
            // session drops what it did not ask for).
            _ => {}
        }
        true
    }

    fn plugin(&mut self, p: PluginMsg) -> bool {
        let mut st = self.hub.lock();
        match p {
            PluginMsg::ChannelOpened { chan } => {
                if let Some(s) = st.chans.get_mut(&chan)
                    && matches!(s.state, SlotState::Opening)
                {
                    s.state = SlotState::Open;
                    s.opened = true;
                }
            }
            PluginMsg::ChannelRefused { chan, message } => {
                if let Some(s) = st.chans.get_mut(&chan)
                    && matches!(s.state, SlotState::Opening)
                {
                    s.state = SlotState::Refused(text::sanitize(&message, text::MESSAGE_MAX));
                }
            }
            PluginMsg::ChannelData { chan, bytes } => {
                if let Some(s) = st.chans.get_mut(&chan)
                    && matches!(s.state, SlotState::Open)
                {
                    if s.inbox.len() >= INBOX_MESSAGES || s.inbox_bytes + bytes.len() > INBOX_BYTES
                    {
                        // The reader does not keep up: closed for excess.
                        s.state = SlotState::Closed("a channel limit was exceeded");
                        self.tx.send(Message::Plugin(PluginMsg::ChannelClose {
                            chan,
                            reason: ChannelCloseReason::Limit,
                        }));
                    } else {
                        s.inbox_bytes += bytes.len();
                        s.inbox.push_back(bytes);
                    }
                }
            }
            PluginMsg::ChannelClose { chan, reason } => {
                if let Some(s) = st.chans.get_mut(&chan)
                    && matches!(s.state, SlotState::Opening | SlotState::Open)
                {
                    s.state = SlotState::Closed(match reason {
                        ChannelCloseReason::Normal => "closed",
                        ChannelCloseReason::PluginGone => "the plugin stopped",
                        ChannelCloseReason::Limit => "a channel limit was exceeded",
                        ChannelCloseReason::Detached => "detached",
                    });
                }
            }
            PluginMsg::ChannelOpen { .. } => {
                drop(st);
                self.violation(ProtoError::Malformed(
                    "a channel opened by the session daemon",
                ));
                return false;
            }
        }
        drop(st);
        self.hub.cv.notify_all();
        true
    }
}

// --------------------------------------------------------------- channels

/// A plugin channel on a connection without an attachment (18.1).
pub struct UnattachedChannel {
    hub: Arc<Hub>,
    tx: WireTx,
    chan: u32,
    max_bytes: usize,
}

impl std::fmt::Debug for UnattachedChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnattachedChannel")
            .field("chan", &self.chan)
            .finish_non_exhaustive()
    }
}

/// The error of a channel that is no longer open.
fn closed(why: &str) -> ClientError {
    ClientError::Transport(TransportError::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        format!("the channel is closed: {why}"),
    )))
}

impl UnattachedChannel {
    /// Sends one channel message (at most the daemon's channel message
    /// cap, 64 KiB by default).
    pub fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        if data.len() > self.max_bytes {
            return Err(ClientError::Protocol(ProtoError::TooLarge {
                what: "channel message",
                limit: self.max_bytes as u64,
            }));
        }
        let st = self.hub.lock();
        if let Some(e) = &st.ended {
            return Err(e.error());
        }
        match st.chans.get(&self.chan).map(|s| &s.state) {
            Some(SlotState::Open) => {}
            Some(SlotState::Closed(why)) => return Err(closed(why)),
            _ => return Err(closed("not open")),
        }
        drop(st);
        self.tx.send(Message::Plugin(PluginMsg::ChannelData {
            chan: self.chan,
            bytes: data.to_vec(),
        }));
        Ok(())
    }

    /// The next message, waiting at most `timeout`; `Ok(None)` on timeout.
    /// Messages that arrived before the channel closed are handed out
    /// first; then the close is an error.
    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        let deadline = Instant::now() + timeout;
        let mut st = self.hub.lock();
        loop {
            let Some(s) = st.chans.get_mut(&self.chan) else {
                return Err(closed("not open"));
            };
            if let Some(b) = s.inbox.pop_front() {
                s.inbox_bytes -= b.len();
                return Ok(Some(b));
            }
            if let SlotState::Closed(why) = s.state {
                return Err(closed(why));
            }
            if let Some(e) = &st.ended {
                return Err(e.error());
            }
            let (g, more) = self.hub.wait(st, deadline);
            st = g;
            if !more {
                return Ok(None);
            }
        }
    }

    /// Closes the channel (the daemon's plugin is told).
    pub fn close(self) {}
}

impl Drop for UnattachedChannel {
    fn drop(&mut self) {
        let mut st = self.hub.lock();
        let open = st
            .chans
            .remove(&self.chan)
            .is_some_and(|s| matches!(s.state, SlotState::Open));
        if open && st.ended.is_none() {
            self.tx.send(Message::Plugin(PluginMsg::ChannelClose {
                chan: self.chan,
                reason: ChannelCloseReason::Normal,
            }));
        }
    }
}

// ------------------------------------------------------------ connection

impl Connection {
    /// Delivers `DaemonRotation` and `NotifyEpoch` to `sink` instead of
    /// dropping them; without a sink nothing changes (18.4). Notices this
    /// connection kept so far go to the sink at once. An attachment made
    /// from this connection keeps the sink.
    pub fn set_notice_sink(&mut self, sink: Arc<dyn NoticeSink>) {
        self.opts.notices = Some(sink.clone());
        if let Some(p) = &self.pump {
            p.hub.lock().sink = Some(sink.clone());
        }
        for n in std::mem::take(&mut self.notices) {
            if self.deliver_notice(&sink, n).is_err() {
                break;
            }
        }
    }

    /// Carries out the sink's answer to one notice; `Close` ends the
    /// connection and is an error.
    pub(crate) fn deliver_notice(
        &mut self,
        sink: &Arc<dyn NoticeSink>,
        n: DaemonNotice,
    ) -> Result<(), ClientError> {
        match sink.notice(n) {
            NoticeReply::Continue => Ok(()),
            NoticeReply::Ack { next_key_id } => {
                if self.server.features & features::DEVICES != 0 {
                    self.wire.control(ControlMsg::RotationAck { next_key_id });
                }
                Ok(())
            }
            NoticeReply::AckEpoch { epoch } => {
                if epoch_ack_granted(self.server.features) {
                    self.wire.control(ControlMsg::NotifyEpochAck { epoch });
                }
                Ok(())
            }
            NoticeReply::Close => {
                self.wire.close();
                self.wire.ended = true;
                Err(End::Transport("closed after a notice from the session daemon".into()).error())
            }
        }
    }

    /// `DeviceLeave` (18.2; `DEVICES`; a paired TLS or broker peer, for
    /// itself): the daemon answers `Done` and closes the connection.
    pub fn device_leave(&mut self) -> Result<(), RequestError> {
        self.done(ControlMsg::DeviceLeave)
    }

    /// Opens plugin channel `name` of `plugin` before or without an
    /// attachment (18.1; needs feature `CHANNELS_UNATTACHED`, and
    /// `PLUGIN_CHANNELS`). Refused without sending when the daemon did
    /// not grant them; the daemon's refusal is
    /// [`ClientError::Daemon`] with code `Failed` and its (sanitised)
    /// reason. Waits at most `Timing::request` for the answer.
    pub fn open_channel(
        &mut self,
        plugin: &str,
        name: &str,
    ) -> Result<UnattachedChannel, ClientError> {
        if plugin.is_empty() || name.is_empty() || plugin.len() > 255 || name.len() > text::NAME_MAX
        {
            return Err(ClientError::Protocol(ProtoError::Malformed(
                "a plugin or channel name",
            )));
        }
        if self.unpaired {
            return Err(ClientError::Unsupported(phase6::UNPAIRED));
        }
        let need = features::PLUGIN_CHANNELS | features::CHANNELS_UNATTACHED;
        if self.server.features & need != need {
            return Err(ClientError::Unsupported(
                "the session daemon does not offer plugin channels without an attachment",
            ));
        }
        if self.wire.ended {
            return Err(ClientError::Transport(TransportError::Io(
                crate::wire::eof(),
            )));
        }
        let limits = self.wire.decoder.limits().clone();
        if self.pump.is_none() {
            self.start_pump()?;
        }
        let Some(p) = &mut self.pump else {
            return Err(ClientError::Unsupported("no channel pump"));
        };
        let chan = {
            let mut st = p.hub.lock();
            if let Some(e) = &st.ended {
                return Err(e.error());
            }
            if st.chans.len() >= limits.channels {
                return Err(ClientError::Unsupported("too many plugin channels"));
            }
            p.next_chan = p.next_chan.wrapping_add(1).max(1);
            while st.chans.contains_key(&p.next_chan) {
                p.next_chan = p.next_chan.wrapping_add(1).max(1);
            }
            let chan = p.next_chan;
            st.chans.insert(
                chan,
                Slot {
                    state: SlotState::Opening,
                    opened: false,
                    inbox: VecDeque::new(),
                    inbox_bytes: 0,
                },
            );
            chan
        };
        p.tx.send(Message::Plugin(PluginMsg::ChannelOpen {
            chan,
            plugin: plugin.to_owned(),
            name: name.to_owned(),
        }));
        let handle = UnattachedChannel {
            hub: p.hub.clone(),
            tx: p.tx.clone(),
            chan,
            max_bytes: limits.channel_message_bytes,
        };
        let deadline = Instant::now() + self.opts.timing.request;
        let hub = p.hub.clone();
        let mut st = hub.lock();
        loop {
            let state = st.chans.get(&chan).map(|s| (s.state.clone(), s.opened));
            match state {
                Some((SlotState::Open, _) | (SlotState::Closed(_), true)) => {
                    drop(st);
                    return Ok(handle);
                }
                Some((SlotState::Refused(message), _)) => {
                    drop(st);
                    drop(handle);
                    return Err(ClientError::Daemon {
                        code: ErrorCode::Failed,
                        message,
                    });
                }
                Some((SlotState::Closed(why), false)) => {
                    drop(st);
                    drop(handle);
                    return Err(closed(why));
                }
                Some((SlotState::Opening, _)) | None => {}
            }
            if let Some(e) = &st.ended {
                let e = e.error();
                drop(st);
                drop(handle);
                return Err(e);
            }
            let (g, more) = hub.wait(st, deadline);
            st = g;
            if !more {
                drop(st);
                // A late `ChannelOpened` finds no slot and is ignored; the
                // daemon's half is closed so it does not linger.
                handle.tx.send(Message::Plugin(PluginMsg::ChannelClose {
                    chan,
                    reason: ChannelCloseReason::Normal,
                }));
                drop(handle);
                return Err(ClientError::Timeout);
            }
        }
    }

    /// Hands the connection's reader to a pump thread (the first
    /// unattached channel).
    fn start_pump(&mut self) -> Result<(), ClientError> {
        let hub = Arc::new(Hub::default());
        hub.lock().sink = self.opts.notices.clone();
        let tx = self.wire.tx();
        let limits = self.wire.decoder.limits().clone();
        // The live decoder (with the negotiated features, the frame cap
        // and any bytes of a partial frame) goes to the pump; the
        // connection keeps one for its limits only.
        let dec = std::mem::replace(&mut self.wire.decoder, Decoder::new(limits));
        let rx = std::mem::replace(&mut self.chan, Chan::new()).into_rx();
        let now = Instant::now();
        let pump = PumpLoop {
            rx,
            wid: self.wire.wid,
            dec,
            tx: tx.clone(),
            hub: hub.clone(),
            timing: self.opts.timing.clone(),
            devices: self.server.features & features::DEVICES != 0,
            epoch_ack: epoch_ack_granted(self.server.features),
            last_recv: now,
            next_ping: now + self.opts.timing.ping_after,
            nonce: 0,
        };
        std::thread::Builder::new()
            .name("session-client-channels".into())
            .spawn(move || pump.run())
            .map_err(|e| ClientError::Transport(TransportError::Io(e)))?;
        self.pump = Some(Pump {
            hub,
            tx,
            next_chan: 0,
        });
        Ok(())
    }
}
