//! "Record This Pane" for a pane of a window that is a session of the
//! background session service (PROTOCOL.md section 6): the pane's output is
//! the service's, so the service's instance of this plugin records it with
//! its own recorder, into its own log and recordings folder, and the
//! window's instance asks it to over the `record` channel.
//!
//! - [`Asker`]: the window's side. It opens the channel to this machine's
//!   own service (`channels3.open-host(none)`), sends `toggle` with the
//!   service's ids of the pane (`sessions3.pane-place`), and keeps which
//!   panes the service says it records for this window process (the status
//!   item counts them). Every few seconds it also asks which of this
//!   window process's session panes the service records however they were
//!   switched on (`ask`): from another window, from the service's own
//!   instance, from a window that closed since.
//! - [`Server`]: the service's side. It serves only a connection the host
//!   says is an administrator connection and read-write, and only a pane
//!   its own host places in the session named, not a tmux mirror. The
//!   recording itself is the recorder's (`Recorder::toggle_recording`), as
//!   for a pane of the service's host switched on any other way: the same
//!   redaction, size limit, records and end.
//!
//! Nothing here writes to the log: the recording's own records (`recording
//! start`, `stop`, `truncated` and the gaps) are the recorder's.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::place::{self, Place, ServiceLink, ServicePane};
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelPeer, ClientRole, names};
use crabitty_plugin_rpc::value::{Bytes, Reader, Value, Writer};

use crate::service::Host;

/// The served channel's name.
pub const CHANNEL: &str = "record";
/// The first byte of every message.
pub const MAGIC: u8 = 0x52;
/// The protocol version.
pub const VERSION: u8 = 1;
/// The longest message, either way.
pub const MAX_MESSAGE: usize = 1024;
/// Toggles one channel may have waiting for their answer.
pub const MAX_OPEN: usize = 16;
/// The longest refusal sentence, in bytes.
pub const MAX_SENTENCE: usize = 512;
/// Channels the service keeps, and the administrator flags it remembers
/// for channels not opened yet.
pub const MAX_CHANNELS: usize = 16;
/// Panes one `ask` names at most.
pub const MAX_ASK: usize = 32;
/// The least time between two `ask`s of one window process.
pub const ASK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What the person reads when recording starts (the same words as for a
/// pane of an ordinary window).
pub const STARTED: &str = "Recording this pane's output from now on. Input is never recorded.";
/// What the person reads when recording stops.
pub const STOPPED: &str = "Stopped recording this pane.";

/// Refusal: the pane runs on another computer.
pub const OTHER_COMPUTER: &str = "This pane runs in a session on another computer. Its output can be recorded only by the audit log on that computer.";
/// Refusal: the pane runs in another account's session.
pub const OTHER_ACCOUNT: &str =
    "This pane runs in another account's session. Only that account can record its output.";
/// Refusal: the window is attached read-only.
pub const READ_ONLY: &str =
    "This window is attached read-only, so it cannot switch recording on or off.";
/// Refusal: the session mirrors tmux.
pub const TMUX: &str = "This pane mirrors a tmux session. Its output cannot be recorded here.";
/// Refusal: the window does not know the service's ids of the pane yet.
pub const NOT_KNOWN: &str = "The background session service has not said which of its panes this is yet. Try again in a moment.";
/// Refusal: too many questions are open.
pub const BUSY: &str = "Too many recordings are being switched at once. Try again in a moment.";
/// Refusal: the service could not be asked.
pub const NOT_ASKED: &str =
    "The background session service could not be asked to record this pane.";
/// Refusal (service): the connection may not switch recording.
pub const NOT_ALLOWED: &str = "Only a window of this account on this computer that may change the session can switch recording on or off.";
/// Refusal (service): the pane is not in the session named.
pub const NO_PANE: &str = "This pane is no longer in the session.";
/// Refusal (service): a request it cannot read.
pub const MALFORMED: &str = "The request could not be read.";
/// Refusal (service): the audit log is not running there.
pub const NOT_LOGGING: &str =
    "The audit log of the background session service is not running, so it cannot record.";

/// One message of the `record` channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    /// op 1: switch recording of the pane on or off.
    Toggle {
        /// The session's id in the service.
        session: u64,
        /// The pane's id in the service.
        pane: u64,
    },
    /// op 0x81: the pane's recording is now on or off.
    State {
        /// The session.
        session: u64,
        /// The pane.
        pane: u64,
        /// Recording now.
        on: bool,
    },
    /// op 0x82: a recording this channel switched on stopped by itself
    /// (the pane closed, the recording could not be written).
    Ended {
        /// The session.
        session: u64,
        /// The pane.
        pane: u64,
    },
    /// op 2: which of these panes does the service record now (at most
    /// [`MAX_ASK`]: session, pane)?
    Ask {
        /// The panes asked about.
        panes: Vec<(u64, u64)>,
    },
    /// op 0x83: of the panes asked about, those it records now.
    Recorded {
        /// The panes.
        panes: Vec<(u64, u64)>,
    },
    /// op 0xFF: not done, and why (a sentence for the person).
    Refused {
        /// The session (0 when the refusal is not about a pane).
        session: u64,
        /// The pane (0 likewise).
        pane: u64,
        /// Why.
        sentence: String,
    },
}

impl Msg {
    /// The message's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = vec![MAGIC, VERSION];
        match self {
            Self::Toggle { session, pane } => {
                w.byte(1);
                session.encode(&mut w);
                pane.encode(&mut w);
            }
            Self::State { session, pane, on } => {
                w.byte(0x81);
                session.encode(&mut w);
                pane.encode(&mut w);
                on.encode(&mut w);
            }
            Self::Ended { session, pane } => {
                w.byte(0x82);
                session.encode(&mut w);
                pane.encode(&mut w);
            }
            Self::Ask { panes } | Self::Recorded { panes } => {
                w.byte(if matches!(self, Self::Ask { .. }) {
                    2
                } else {
                    0x83
                });
                let panes = &panes[..panes.len().min(MAX_ASK)];
                Writer::len(&mut w, panes.len());
                for (session, pane) in panes {
                    session.encode(&mut w);
                    pane.encode(&mut w);
                }
            }
            Self::Refused {
                session,
                pane,
                sentence,
            } => {
                w.byte(0xFF);
                session.encode(&mut w);
                pane.encode(&mut w);
                w.string(&clip(sentence, MAX_SENTENCE));
            }
        }
        w
    }

    /// Reads one message: `None` for anything else (a wrong first byte or
    /// version, an unknown op, a message over [`MAX_MESSAGE`], bytes left
    /// over).
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() > MAX_MESSAGE || b.len() < 3 || b[0] != MAGIC || b[1] != VERSION {
            return None;
        }
        let mut r = Reader::new(&b[3..]);
        let m = match b[2] {
            1 => Self::Toggle {
                session: r.u64().ok()?,
                pane: r.u64().ok()?,
            },
            0x81 => Self::State {
                session: r.u64().ok()?,
                pane: r.u64().ok()?,
                on: bool::decode(&mut r).ok()?,
            },
            0x82 => Self::Ended {
                session: r.u64().ok()?,
                pane: r.u64().ok()?,
            },
            op @ (2 | 0x83) => {
                let n = r.len(1).ok()?;
                if n > MAX_ASK {
                    return None;
                }
                let mut panes = Vec::with_capacity(n);
                for _ in 0..n {
                    panes.push((r.u64().ok()?, r.u64().ok()?));
                }
                if op == 2 {
                    Self::Ask { panes }
                } else {
                    Self::Recorded { panes }
                }
            }
            0xFF => Self::Refused {
                session: r.u64().ok()?,
                pane: r.u64().ok()?,
                sentence: r.string().ok()?,
            },
            _ => return None,
        };
        r.finish().ok()?;
        if let Self::Refused { sentence, .. } = &m
            && sentence.len() > MAX_SENTENCE
        {
            return None;
        }
        Some(m)
    }
}

/// At most `max` bytes of `s`, on a character boundary.
fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Shown to the person in a sentence: control and direction-changing
/// characters out.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

fn call<H: Host + ?Sized, T: Value>(host: &mut H, name: &str, args: &[u8]) -> Result<T, String> {
    let b = host.call(name, args)?;
    T::from_bytes(&b).map_err(|e| e.to_string())
}

fn send<H: Host + ?Sized>(host: &mut H, chan: u64, m: &Msg) -> bool {
    matches!(
        call::<H, Result<(), WitError>>(
            host,
            names::CHANNELS_SEND,
            &(chan, Bytes(m.encode())).to_bytes(),
        ),
        Ok(Ok(()))
    )
}

fn close<H: Host + ?Sized>(host: &mut H, chan: u64) {
    let _ = host.call(names::CHANNELS_CLOSE, &(chan,).to_bytes());
}

/// Where a pane runs, as the host says (`sessions3.pane-place`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Where {
    /// A pane of this process.
    Here,
    /// A pane of a session of a background session service.
    Session(ServicePane),
    /// The host does not know the service's ids of the pane yet.
    NotKnown,
    /// The host has no such call (older than API 1.4), or no such pane.
    Unanswered,
}

/// Asks the host where `pane` runs.
pub fn place_of<H: Host + ?Sized>(host: &mut H, pane: u64) -> Where {
    match call::<H, place::PanePlaceResult>(host, place::names::PANE_PLACE, &(pane,).to_bytes()) {
        Ok(Ok(Place::Here)) => Where::Here,
        Ok(Ok(Place::Session(s))) => Where::Session(s),
        Ok(Err(WitError::Unsupported(_))) => Where::NotKnown,
        _ => Where::Unanswered,
    }
}

/// Why a session pane cannot be recorded from this window, in the order a
/// person is told: another computer, another account, read-only, tmux.
/// `None`: it can be asked.
pub fn refusal(p: &ServicePane) -> Option<&'static str> {
    match p.link {
        ServiceLink::OtherComputer => Some(OTHER_COMPUTER),
        ServiceLink::OtherAccount => Some(OTHER_ACCOUNT),
        ServiceLink::ThisService if p.read_only => Some(READ_ONLY),
        ServiceLink::ThisService if p.tmux => Some(TMUX),
        ServiceLink::ThisService => None,
    }
}

/// What the window's side tells its caller after a channel event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A sentence for the person (a notification).
    Say(String),
    /// The number of panes recorded for this window changed.
    Count,
}

/// The window's side of the `record` channel.
#[derive(Debug, Default)]
pub struct Asker {
    chan: Option<u64>,
    opened: bool,
    /// Toggles waiting for the channel to open.
    queue: VecDeque<(u64, u64)>,
    /// Toggles sent and not answered: (session, pane) → the window's pane.
    asked: BTreeMap<(u64, u64), u64>,
    /// Panes the service says it records for this window process.
    on: BTreeMap<(u64, u64), u64>,
    /// This window process's session panes the service said it records
    /// at the last `ask`, however they were switched on.
    seen_on: BTreeMap<(u64, u64), u64>,
    /// The panes of the `ask` out: (session, pane) → the window's pane.
    asking: Option<BTreeMap<(u64, u64), u64>>,
    /// When the last `ask` went out.
    asked_at: Option<std::time::Instant>,
    /// The service cannot answer an `ask` (it is older): none is sent.
    no_ask: bool,
}

impl Asker {
    /// Panes the service records for this window process: those switched
    /// on from here, and those its last answer to `ask` named.
    pub fn count(&self) -> usize {
        self.on
            .keys()
            .chain(self.seen_on.keys())
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Asks the service, at most every [`ASK_EVERY`], which of `panes`
    /// (this window process's session panes of this machine's own
    /// service: the window's pane and the service's ids) it records now,
    /// however they were switched on; the answer changes [`count`]. No
    /// panes: what was seen is forgotten. Nothing is asked of a service
    /// that cannot answer.
    ///
    /// [`count`]: Self::count
    pub fn poll<H: Host + ?Sized>(&mut self, host: &mut H, panes: &[(u64, ServicePane)]) -> bool {
        if panes.is_empty() {
            let had = !self.seen_on.is_empty();
            self.seen_on.clear();
            return had;
        }
        if self.no_ask
            || self.asking.is_some()
            || self.asked_at.is_some_and(|t| t.elapsed() < ASK_EVERY)
        {
            return false;
        }
        if self.chan.is_none() && !self.open(host) {
            return false;
        }
        let asked: BTreeMap<(u64, u64), u64> = panes
            .iter()
            .filter(|(_, p)| refusal(p).is_none())
            .take(MAX_ASK)
            .map(|(w, p)| ((p.session, p.pane), *w))
            .collect();
        if asked.is_empty() {
            return false;
        }
        self.asked_at = Some(std::time::Instant::now());
        self.asking = Some(asked);
        if self.opened {
            self.send_ask(host);
        }
        false
    }

    fn send_ask<H: Host + ?Sized>(&mut self, host: &mut H) {
        let (Some(chan), Some(asked)) = (self.chan, self.asking.as_ref()) else {
            return;
        };
        let m = Msg::Ask {
            panes: asked.keys().copied().collect(),
        };
        if !send(host, chan, &m) {
            self.asking = None;
        }
    }

    /// Opens the channel to this machine's own service.
    fn open<H: Host + ?Sized>(&mut self, host: &mut H) -> bool {
        let opened = call::<H, Result<u64, WitError>>(
            host,
            crabitty_plugin_rpc::capture::names::OPEN_HOST,
            &(
                None::<String>,
                crate::remote::PLUGIN_ID.to_owned(),
                CHANNEL.to_owned(),
            )
                .to_bytes(),
        );
        match opened {
            Ok(Ok(c)) => {
                self.chan = Some(c);
                self.opened = false;
                true
            }
            _ => false,
        }
    }

    /// Whether `chan` is this side's channel.
    pub fn owns(&self, chan: u64) -> bool {
        self.chan == Some(chan)
    }

    /// Asks the service to switch recording of `pane` (the window's id;
    /// `p` the service's) on or off. The answer arrives on the channel.
    pub fn toggle<H: Host + ?Sized>(
        &mut self,
        host: &mut H,
        window_pane: u64,
        p: &ServicePane,
    ) -> Result<(), String> {
        let key = (p.session, p.pane);
        if self.asked.contains_key(&key) {
            // Asked already: its answer will say.
            return Ok(());
        }
        if self.asked.len() >= MAX_OPEN {
            return Err(BUSY.into());
        }
        if self.chan.is_none() && !self.open(host) {
            return Err(NOT_ASKED.into());
        }
        self.asked.insert(key, window_pane);
        if self.opened {
            self.send_toggle(host, key);
        } else {
            self.queue.push_back(key);
        }
        Ok(())
    }

    fn send_toggle<H: Host + ?Sized>(&mut self, host: &mut H, key: (u64, u64)) {
        let Some(chan) = self.chan else { return };
        let m = Msg::Toggle {
            session: key.0,
            pane: key.1,
        };
        if !send(host, chan, &m) {
            self.asked.remove(&key);
        }
    }

    /// The window's pane closed: the window no longer counts it (the
    /// service ends the recording itself when its pane ends).
    pub fn pane_closed(&mut self, window_pane: u64) -> bool {
        let before = self.count();
        self.on.retain(|_, w| *w != window_pane);
        self.seen_on.retain(|_, w| *w != window_pane);
        self.asked.retain(|_, w| *w != window_pane);
        self.count() != before
    }

    /// A channel event of this side's channel.
    pub fn on_channel<H: Host + ?Sized>(&mut self, host: &mut H, e: &ChannelEvent) -> Vec<Notice> {
        let mut out = Vec::new();
        match e {
            ChannelEvent::Opened(_) => {
                self.opened = true;
                while let Some(k) = self.queue.pop_front() {
                    self.send_toggle(host, k);
                }
                if self.asking.is_some() {
                    self.send_ask(host);
                }
            }
            ChannelEvent::Data(_, bytes) => match Msg::decode(bytes) {
                Some(Msg::State { session, pane, on }) => {
                    let key = (session, pane);
                    let Some(w) = self.asked.remove(&key) else {
                        return out;
                    };
                    if on {
                        self.on.insert(key, w);
                        out.push(Notice::Say(STARTED.into()));
                    } else {
                        self.on.remove(&key);
                        out.push(Notice::Say(STOPPED.into()));
                    }
                    out.push(Notice::Count);
                }
                Some(Msg::Ended { session, pane }) => {
                    if self.on.remove(&(session, pane)).is_some() {
                        out.push(Notice::Count);
                    }
                }
                Some(Msg::Recorded { panes }) => {
                    if let Some(asked) = self.asking.take() {
                        let seen: BTreeMap<(u64, u64), u64> = panes
                            .into_iter()
                            .filter_map(|k| Some((k, *asked.get(&k)?)))
                            .collect();
                        if seen != self.seen_on {
                            self.seen_on = seen;
                            out.push(Notice::Count);
                        }
                    }
                }
                // A service that cannot read `ask` says so as for any
                // message it cannot read: it is not asked again, and the
                // person is told nothing (they asked nothing).
                Some(Msg::Refused {
                    session: 0,
                    pane: 0,
                    sentence,
                }) if self.asking.is_some() && sentence == MALFORMED => {
                    self.asking = None;
                    self.no_ask = true;
                }
                Some(Msg::Refused {
                    session,
                    pane,
                    sentence,
                }) => {
                    self.asked.remove(&(session, pane));
                    out.push(Notice::Say(clean(&sentence)));
                }
                // The service sends nothing else; anything else is ignored.
                Some(Msg::Toggle { .. } | Msg::Ask { .. }) | None => {}
            },
            ChannelEvent::Closed(..) => {
                // The service stopped or refused the channel: its
                // recordings ended with it, and questions not answered
                // are not.
                let asked = !self.asked.is_empty() || !self.queue.is_empty();
                let had = self.count() > 0;
                let no_ask = self.no_ask;
                *self = Self::default();
                self.no_ask = no_ask;
                if asked {
                    out.push(Notice::Say(NOT_ASKED.into()));
                }
                if had {
                    out.push(Notice::Count);
                }
            }
        }
        // Nothing recorded and nothing asked: the channel goes (an `ask`
        // opens it again when it is due).
        if let Some(chan) = self.chan
            && self.opened
            && self.on.is_empty()
            && self.asked.is_empty()
            && self.queue.is_empty()
            && self.asking.is_none()
        {
            close(host, chan);
            self.chan = None;
            self.opened = false;
        }
        out
    }
}

/// What the service's side asks of its caller (the recorder lives there).
pub trait Recordings {
    /// Switches recording of `pane` on or off; the new state, or `None`
    /// when this instance cannot record (not running).
    fn toggle(&mut self, pane: u64) -> Option<bool>;
    /// The panes switched on.
    fn on(&self) -> BTreeSet<u64>;
}

/// The service's side of the `record` channel.
#[derive(Debug, Default)]
pub struct Server {
    /// Administrator flags of channels not opened yet (`on-channel-peer`).
    peers: VecDeque<(u64, bool)>,
    chans: BTreeSet<u64>,
    /// Panes switched on through a channel: pane → (session, channels).
    watched: BTreeMap<u64, (u64, BTreeSet<u64>)>,
}

impl Server {
    /// Whether `chan` is a channel this side serves.
    pub fn owns(&self, chan: u64) -> bool {
        self.chans.contains(&chan)
    }

    /// `channels2-guest.on-channel-peer`: kept until the channel opens.
    pub fn on_peer(&mut self, p: ChannelPeer) {
        self.peers.retain(|(c, _)| *c != p.chan);
        self.peers.push_back((p.chan, p.admin));
        while self.peers.len() > MAX_CHANNELS {
            self.peers.pop_front();
        }
    }

    /// A channel event; `false` when it is not this side's (another
    /// channel's name, or a channel it does not serve).
    pub fn on_channel<H: Host + ?Sized, R: Recordings + ?Sized>(
        &mut self,
        host: &mut H,
        rec: &mut R,
        e: &ChannelEvent,
    ) -> bool {
        match e {
            ChannelEvent::Opened(o) => {
                let admin = self
                    .peers
                    .iter()
                    .position(|(c, _)| *c == o.chan)
                    .and_then(|i| self.peers.remove(i))
                    .map(|(_, a)| a);
                if o.name != CHANNEL {
                    return false;
                }
                let ok = admin == Some(true)
                    && o.role == ClientRole::ReadWrite
                    && self.chans.len() < MAX_CHANNELS;
                if !ok {
                    let m = Msg::Refused {
                        session: 0,
                        pane: 0,
                        sentence: NOT_ALLOWED.into(),
                    };
                    let _ = send(host, o.chan, &m);
                    close(host, o.chan);
                    return true;
                }
                self.chans.insert(o.chan);
                true
            }
            ChannelEvent::Data(chan, bytes) => {
                if !self.chans.contains(chan) {
                    return false;
                }
                self.request(host, rec, *chan, bytes);
                true
            }
            ChannelEvent::Closed(chan, _) => {
                if !self.chans.remove(chan) {
                    return false;
                }
                // The recordings go on: they are the pane's, not the
                // window's, and end with the pane or the service.
                for (_, chans) in self.watched.values_mut() {
                    chans.remove(chan);
                }
                true
            }
        }
    }

    fn request<H: Host + ?Sized, R: Recordings + ?Sized>(
        &mut self,
        host: &mut H,
        rec: &mut R,
        chan: u64,
        bytes: &[u8],
    ) {
        let refuse = |host: &mut H, session: u64, pane: u64, s: &str| {
            let _ = send(
                host,
                chan,
                &Msg::Refused {
                    session,
                    pane,
                    sentence: s.into(),
                },
            );
        };
        let (session, pane) = match Msg::decode(bytes) {
            Some(Msg::Toggle { session, pane }) => (session, pane),
            // Which of these panes are recorded now, however they were
            // switched on: only panes its own host places in the session
            // named, as for a toggle.
            Some(Msg::Ask { panes }) => {
                let on = rec.on();
                let recorded = panes
                    .into_iter()
                    .filter(|(session, pane)| {
                        on.contains(pane)
                            && matches!(
                                place_of(host, *pane),
                                Where::Session(p) if p.session == *session && p.pane == *pane
                            )
                    })
                    .collect();
                let _ = send(host, chan, &Msg::Recorded { panes: recorded });
                return;
            }
            _ => return refuse(host, 0, 0, MALFORMED),
        };
        // The service decides: its own host says where the pane is.
        match place_of(host, pane) {
            Where::Session(p) if p.session == session && p.pane == pane => {
                if p.tmux {
                    return refuse(host, session, pane, TMUX);
                }
            }
            _ => return refuse(host, session, pane, NO_PANE),
        }
        let Some(on) = rec.toggle(pane) else {
            return refuse(host, session, pane, NOT_LOGGING);
        };
        if on {
            let w = self
                .watched
                .entry(pane)
                .or_insert_with(|| (session, BTreeSet::new()));
            w.1.insert(chan);
        } else {
            self.watched.remove(&pane);
        }
        let _ = send(host, chan, &Msg::State { session, pane, on });
    }

    /// After the recorder handled events: a pane switched on through a
    /// channel and no longer on (it closed, its recording could not be
    /// written, it was switched off another way) is told as `ended`.
    pub fn sync<H: Host + ?Sized, R: Recordings + ?Sized>(&mut self, host: &mut H, rec: &R) {
        if self.watched.is_empty() {
            return;
        }
        let on = rec.on();
        let gone: Vec<u64> = self
            .watched
            .keys()
            .filter(|p| !on.contains(p))
            .copied()
            .collect();
        for pane in gone {
            if let Some((session, chans)) = self.watched.remove(&pane) {
                for chan in chans {
                    let _ = send(host, chan, &Msg::Ended { session, pane });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_and_odd_ones_are_refused() {
        for m in [
            Msg::Toggle {
                session: 1,
                pane: u64::MAX,
            },
            Msg::State {
                session: 2,
                pane: 3,
                on: true,
            },
            Msg::Ended {
                session: 2,
                pane: 3,
            },
            Msg::Refused {
                session: 0,
                pane: 0,
                sentence: NOT_ALLOWED.into(),
            },
            Msg::Ask {
                panes: vec![(1, 2), (3, u64::MAX)],
            },
            Msg::Recorded {
                panes: vec![(1, 2)],
            },
            Msg::Recorded { panes: Vec::new() },
        ] {
            assert_eq!(Msg::decode(&m.encode()), Some(m));
        }
        // An ask names at most its bound.
        let mut many = vec![0x52, 1, 2];
        Writer::len(&mut many, MAX_ASK + 1);
        for _ in 0..=MAX_ASK {
            many.extend([1, 1]);
        }
        assert_eq!(Msg::decode(&many), None);
        let t = Msg::Toggle {
            session: 1,
            pane: 2,
        }
        .encode();
        assert_eq!(t, vec![0x52, 1, 1, 1, 2]);
        let mut extra = t.clone();
        extra.push(0);
        assert_eq!(Msg::decode(&extra), None);
        assert_eq!(Msg::decode(&[0x52, 2, 1, 1, 2]), None);
        assert_eq!(Msg::decode(&[0x41, 1, 1, 1, 2]), None);
        assert_eq!(Msg::decode(&[0x52, 1, 9, 1, 2]), None);
        assert_eq!(Msg::decode(&vec![0x52; MAX_MESSAGE + 1]), None);
        // A refusal's sentence is cut to its bound when written.
        let long = Msg::Refused {
            session: 0,
            pane: 0,
            sentence: "é".repeat(600),
        }
        .encode();
        let Some(Msg::Refused { sentence, .. }) = Msg::decode(&long) else {
            panic!("not read")
        };
        assert!(sentence.len() <= MAX_SENTENCE);
    }

    #[test]
    fn refusals_come_in_the_order_a_person_is_told() {
        let p = |link, read_only, tmux| ServicePane {
            session: 1,
            pane: 2,
            link,
            read_only,
            tmux,
        };
        assert_eq!(
            refusal(&p(ServiceLink::OtherComputer, true, true)),
            Some(OTHER_COMPUTER)
        );
        assert_eq!(
            refusal(&p(ServiceLink::OtherAccount, true, true)),
            Some(OTHER_ACCOUNT)
        );
        assert_eq!(
            refusal(&p(ServiceLink::ThisService, true, true)),
            Some(READ_ONLY)
        );
        assert_eq!(
            refusal(&p(ServiceLink::ThisService, false, true)),
            Some(TMUX)
        );
        assert_eq!(refusal(&p(ServiceLink::ThisService, false, false)), None);
    }

    #[test]
    fn a_sentence_from_the_service_is_shown_without_control_characters() {
        assert_eq!(clean("a\u{1b}[31mb\u{202e}c\n"), "a[31mbc");
    }
}
