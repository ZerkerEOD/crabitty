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
//!   item counts them).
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
}

impl Asker {
    /// Panes the service records for this window process.
    pub fn count(&self) -> usize {
        self.on.len()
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
        if self.chan.is_none() {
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
                }
                _ => return Err(NOT_ASKED.into()),
            }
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
        let before = self.on.len();
        self.on.retain(|_, w| *w != window_pane);
        self.asked.retain(|_, w| *w != window_pane);
        self.on.len() != before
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
                Some(Msg::Refused {
                    session,
                    pane,
                    sentence,
                }) => {
                    self.asked.remove(&(session, pane));
                    out.push(Notice::Say(clean(&sentence)));
                }
                // The service sends nothing else; anything else is ignored.
                Some(Msg::Toggle { .. }) | None => {}
            },
            ChannelEvent::Closed(..) => {
                // The service stopped or refused the channel: its
                // recordings ended with it, and questions not answered
                // are not.
                let asked = !self.asked.is_empty() || !self.queue.is_empty();
                let had = !self.on.is_empty();
                *self = Self::default();
                if asked {
                    out.push(Notice::Say(NOT_ASKED.into()));
                }
                if had {
                    out.push(Notice::Count);
                }
            }
        }
        // Nothing recorded and nothing asked: the channel goes.
        if let Some(chan) = self.chan
            && self.opened
            && self.on.is_empty()
            && self.asked.is_empty()
            && self.queue.is_empty()
        {
            close(host, chan);
            *self = Self::default();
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
        let Some(Msg::Toggle { session, pane }) = Msg::decode(bytes) else {
            return refuse(host, 0, 0, MALFORMED);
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
        ] {
            assert_eq!(Msg::decode(&m.encode()), Some(m));
        }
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
