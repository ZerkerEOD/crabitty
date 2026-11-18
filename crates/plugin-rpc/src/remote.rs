//! Rust shapes of the API 1.1 types the service RPC carries (the worlds
//! `plugin-ext` and `service-ext`: `crates/plugin-api/wit/remote.wit`,
//! `terminal2.wit` and `net-connect` in `service.wit`; remote-sessions spec
//! 16.2, plugins spec 12.2.1). Field and case order follow the WIT exactly;
//! the encoding is [`crate::value`]; `WIRE.md` 5.5 lists the functions and
//! `tests/fixtures/` pins one request and one response of each.
//!
//! Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: new functions are new names (WIRE.md 8).

use crate::api::WitError;
use crate::value::{Bytes, Reader, Value, ValueError, Writer};

/// Function names of API 1.1 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `net-connect.connect` (plugin → host; a descriptor with the reply).
    pub const NET_CONNECT: &str = "net-connect.connect";
    /// `events2.subscribe` (plugin → host).
    pub const EVENTS2_SUBSCRIBE: &str = "events2.subscribe";
    /// `events2.emit` (plugin → host).
    pub const EVENTS2_EMIT: &str = "events2.emit";
    /// `hooks.reply` (plugin → host).
    pub const HOOKS_REPLY: &str = "hooks.reply";
    /// `hooks.release` (plugin → host).
    pub const HOOKS_RELEASE: &str = "hooks.release";
    /// `channels.send` (plugin → host).
    pub const CHANNELS_SEND: &str = "channels.send";
    /// `channels.close` (plugin → host).
    pub const CHANNELS_CLOSE: &str = "channels.close";
    /// `channels.open` (plugin → host; GUI only).
    pub const CHANNELS_OPEN: &str = "channels.open";
    /// `sessions.list-sessions` (plugin → host).
    pub const SESSIONS_LIST: &str = "sessions.list-sessions";
    /// `sessions.pane-info2` (plugin → host).
    pub const SESSIONS_PANE_INFO2: &str = "sessions.pane-info2";
    /// `sessions.open-in-session` (plugin → host).
    pub const SESSIONS_OPEN_IN_SESSION: &str = "sessions.open-in-session";
    /// `terminal2.set-recording` (plugin → host).
    pub const TERMINAL2_SET_RECORDING: &str = "terminal2.set-recording";
    /// `terminal2.subscribe` (plugin → host).
    pub const TERMINAL2_SUBSCRIBE: &str = "terminal2.subscribe";
    /// `events2-guest.on-bus-events` (host → plugin).
    pub const ON_BUS_EVENTS: &str = "events2-guest.on-bus-events";
    /// `hooks-guest.on-hook` (host → plugin).
    pub const ON_HOOK: &str = "hooks-guest.on-hook";
    /// `channels-guest.on-channel` (host → plugin).
    pub const ON_CHANNEL: &str = "channels-guest.on-channel";
    /// `channels2-guest.on-channel-peer` (host → plugin; mobile spec 18.3):
    /// whether a channel's client is an admin peer, sent in the session
    /// daemon before that channel's `opened`. A plugin built before it
    /// answers `failed`, which the host ignores.
    pub const ON_CHANNEL_PEER: &str = "channels2-guest.on-channel-peer";
    /// `notify-channel.validate` (host → plugin).
    pub const NOTIFY_VALIDATE: &str = "notify-channel.validate";
    /// `notify-channel.deliver` (host → plugin).
    pub const NOTIFY_DELIVER: &str = "notify-channel.deliver";
    /// `terminal2-guest.on-terminal-events` (host → plugin).
    pub const ON_TERMINAL_EVENTS: &str = "terminal2-guest.on-terminal-events";

    /// The host functions a service may call in API 1.1 (WIRE.md 5.5), in
    /// WIT order. `net-connect.connect` is the only one with a descriptor.
    pub const HOST_1_1: &[&str] = &[
        EVENTS2_SUBSCRIBE,
        EVENTS2_EMIT,
        HOOKS_REPLY,
        HOOKS_RELEASE,
        CHANNELS_SEND,
        CHANNELS_CLOSE,
        CHANNELS_OPEN,
        SESSIONS_LIST,
        SESSIONS_PANE_INFO2,
        SESSIONS_OPEN_IN_SESSION,
        TERMINAL2_SET_RECORDING,
        TERMINAL2_SUBSCRIBE,
        NET_CONNECT,
    ];

    /// The optional exports of API 1.1 the host may call. A service that
    /// does not implement one answers `failed` (status 1), which the host
    /// treats as "not provided" (as for `links.on-uri`).
    pub const GUEST_1_1: &[&str] = &[
        ON_BUS_EVENTS,
        ON_HOOK,
        ON_CHANNEL,
        ON_CHANNEL_PEER,
        NOTIFY_VALIDATE,
        NOTIFY_DELIVER,
        ON_TERMINAL_EVENTS,
    ];
}

/// A `flags` value of at most 8 flags: one byte; bits beyond the type's
/// flags are refused.
fn flags(r: &mut Reader<'_>, count: u32) -> Result<u8, ValueError> {
    let b = r.byte()?;
    if u32::from(b) >> count != 0 {
        return Err(ValueError("unknown flag bits"));
    }
    Ok(b)
}

/// `events2-guest.bus-event`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BusEvent {
    /// `id` (ULID).
    pub id: String,
    /// `event-type`.
    pub event_type: String,
    /// `time` (ms since the epoch).
    pub time: u64,
    /// `origin`.
    pub origin: String,
    /// `envelope-json`.
    pub envelope_json: String,
}

impl Value for BusEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.id);
        w.string(&self.event_type);
        self.time.encode(w);
        w.string(&self.origin);
        w.string(&self.envelope_json);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            id: r.string()?,
            event_type: r.string()?,
            time: r.u64()?,
            origin: r.string()?,
            envelope_json: r.string()?,
        })
    }
}

/// `hooks-guest.hook-call`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookCall {
    /// `call-id`.
    pub call_id: u64,
    /// `hook`.
    pub hook: String,
    /// `args`.
    pub args: Vec<String>,
    /// `payload`.
    pub payload: Vec<u8>,
    /// `pane`.
    pub pane: Option<u64>,
    /// `verified`.
    pub verified: bool,
}

impl Value for HookCall {
    fn encode(&self, w: &mut Vec<u8>) {
        self.call_id.encode(w);
        w.string(&self.hook);
        self.args.encode(w);
        w.bytes(&self.payload);
        self.pane.encode(w);
        w.bool(self.verified);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            call_id: r.u64()?,
            hook: r.string()?,
            args: Vec::decode(r)?,
            payload: r.bytes()?,
            pane: Option::decode(r)?,
            verified: r.bool()?,
        })
    }
}

/// `hooks-guest.hook-reply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookReply {
    /// `done(list<u8>)`.
    Done(Vec<u8>),
    /// `pending`.
    Pending,
    /// `none`: no decision.
    None,
}

impl Value for HookReply {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Done(b) => {
                w.uleb(0);
                w.bytes(b);
            }
            Self::Pending => w.uleb(1),
            Self::None => w.uleb(2),
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Done(r.bytes()?),
            1 => Self::Pending,
            _ => Self::None,
        })
    }
}

/// `channels-guest.client-role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientRole {
    /// `read-write`.
    ReadWrite,
    /// `read-only`.
    ReadOnly,
}

impl Value for ClientRole {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::ReadWrite => 0,
            Self::ReadOnly => 1,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::ReadWrite,
            _ => Self::ReadOnly,
        })
    }
}

/// `channels-guest.close-reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// `normal`.
    Normal,
    /// `refused`.
    Refused,
    /// `plugin-gone`.
    PluginGone,
    /// `limit`.
    Limit,
    /// `detached`.
    Detached,
}

impl Value for CloseReason {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Normal => 0,
            Self::Refused => 1,
            Self::PluginGone => 2,
            Self::Limit => 3,
            Self::Detached => 4,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(5)? {
            0 => Self::Normal,
            1 => Self::Refused,
            2 => Self::PluginGone,
            3 => Self::Limit,
            _ => Self::Detached,
        })
    }
}

/// `channels-guest.channel-opened`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelOpened {
    /// `chan`.
    pub chan: u64,
    /// `client`.
    pub client: u64,
    /// `role`.
    pub role: ClientRole,
    /// `name`.
    pub name: String,
}

impl Value for ChannelOpened {
    fn encode(&self, w: &mut Vec<u8>) {
        self.chan.encode(w);
        self.client.encode(w);
        self.role.encode(w);
        w.string(&self.name);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            chan: r.u64()?,
            client: r.u64()?,
            role: ClientRole::decode(r)?,
            name: r.string()?,
        })
    }
}

/// `channels-guest.channel-event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelEvent {
    /// `opened(channel-opened)`.
    Opened(ChannelOpened),
    /// `data(tuple<u64, list<u8>>)`.
    Data(u64, Vec<u8>),
    /// `closed(tuple<u64, close-reason>)`.
    Closed(u64, CloseReason),
}

impl Value for ChannelEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Opened(o) => {
                w.uleb(0);
                o.encode(w);
            }
            Self::Data(c, b) => {
                w.uleb(1);
                c.encode(w);
                w.bytes(b);
            }
            Self::Closed(c, why) => {
                w.uleb(2);
                c.encode(w);
                why.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Opened(ChannelOpened::decode(r)?),
            1 => Self::Data(r.u64()?, r.bytes()?),
            _ => Self::Closed(r.u64()?, CloseReason::decode(r)?),
        })
    }
}

/// `channels2-guest.channel-peer` (mobile spec 18.3): who is on the other
/// end of a channel a client opened in the session daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelPeer {
    /// `chan` (the id the following `opened` names).
    pub chan: u64,
    /// `admin`: the client's connection is an admin peer of the daemon
    /// (the local desktop window, SSH, a device paired as admin).
    pub admin: bool,
}

impl Value for ChannelPeer {
    fn encode(&self, w: &mut Vec<u8>) {
        self.chan.encode(w);
        self.admin.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            chan: r.u64()?,
            admin: bool::decode(r)?,
        })
    }
}

/// `notify-channel.delivery`. Its `Debug` leaves the secret and the text
/// out (a token must never reach a log).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Delivery {
    /// `event-id`.
    pub event_id: String,
    /// `channel`.
    pub channel: String,
    /// `kind`.
    pub kind: String,
    /// `options-json`.
    pub options_json: String,
    /// `secret`.
    pub secret: Option<String>,
    /// `text`.
    pub text: String,
    /// `envelope-json`.
    pub envelope_json: String,
    /// `attempt`.
    pub attempt: u32,
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delivery")
            .field("event_id", &self.event_id)
            .field("channel", &self.channel)
            .field("kind", &self.kind)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl Value for Delivery {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.event_id);
        w.string(&self.channel);
        w.string(&self.kind);
        w.string(&self.options_json);
        self.secret.encode(w);
        w.string(&self.text);
        w.string(&self.envelope_json);
        self.attempt.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            event_id: r.string()?,
            channel: r.string()?,
            kind: r.string()?,
            options_json: r.string()?,
            secret: Option::decode(r)?,
            text: r.string()?,
            envelope_json: r.string()?,
            attempt: r.u32()?,
        })
    }
}

/// `notify-channel.delivered`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delivered {
    /// `receipt`.
    pub receipt: Option<String>,
}

impl Value for Delivered {
    fn encode(&self, w: &mut Vec<u8>) {
        self.receipt.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            receipt: Option::decode(r)?,
        })
    }
}

/// `notify-channel.delivery-error`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryError {
    /// `retryable`.
    pub retryable: bool,
    /// `message`.
    pub message: String,
}

impl Value for DeliveryError {
    fn encode(&self, w: &mut Vec<u8>) {
        w.bool(self.retryable);
        w.string(&self.message);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            retryable: r.bool()?,
            message: r.string()?,
        })
    }
}

/// `sessions.session-info`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    /// `id`.
    pub id: u64,
    /// `name`.
    pub name: String,
    /// `host`.
    pub host: String,
    /// `created` (ms since the epoch).
    pub created: u64,
    /// `panes`.
    pub panes: Vec<u64>,
    /// `clients`.
    pub clients: u32,
}

impl Value for SessionInfo {
    fn encode(&self, w: &mut Vec<u8>) {
        self.id.encode(w);
        w.string(&self.name);
        w.string(&self.host);
        self.created.encode(w);
        self.panes.encode(w);
        self.clients.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            id: r.u64()?,
            name: r.string()?,
            host: r.string()?,
            created: r.u64()?,
            panes: Vec::decode(r)?,
            clients: r.u32()?,
        })
    }
}

/// `terminal.pane-info` (API 1.0; carried by `sessions.pane-details`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneInfo {
    /// `id`.
    pub id: u64,
    /// `tab`.
    pub tab: u64,
    /// `window`.
    pub window: u64,
    /// `title`.
    pub title: String,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `foreground`.
    pub foreground: Option<String>,
    /// `profile`.
    pub profile: Option<String>,
    /// `rows`.
    pub rows: u16,
    /// `cols`.
    pub cols: u16,
    /// `focused`.
    pub focused: bool,
    /// `integrated`.
    pub integrated: bool,
    /// `opened-by-caller`.
    pub opened_by_caller: bool,
}

impl Value for PaneInfo {
    fn encode(&self, w: &mut Vec<u8>) {
        self.id.encode(w);
        self.tab.encode(w);
        self.window.encode(w);
        w.string(&self.title);
        self.cwd.encode(w);
        self.foreground.encode(w);
        self.profile.encode(w);
        self.rows.encode(w);
        self.cols.encode(w);
        w.bool(self.focused);
        w.bool(self.integrated);
        w.bool(self.opened_by_caller);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            id: r.u64()?,
            tab: r.u64()?,
            window: r.u64()?,
            title: r.string()?,
            cwd: Option::decode(r)?,
            foreground: Option::decode(r)?,
            profile: Option::decode(r)?,
            rows: r.u16()?,
            cols: r.u16()?,
            focused: r.bool()?,
            integrated: r.bool()?,
            opened_by_caller: r.bool()?,
        })
    }
}

/// `sessions.pane-details`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneDetails {
    /// `info`.
    pub info: PaneInfo,
    /// `session`.
    pub session: Option<u64>,
    /// `host`.
    pub host: Option<String>,
    /// `pid`.
    pub pid: Option<u32>,
}

impl Value for PaneDetails {
    fn encode(&self, w: &mut Vec<u8>) {
        self.info.encode(w);
        self.session.encode(w);
        self.host.encode(w);
        self.pid.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            info: PaneInfo::decode(r)?,
            session: Option::decode(r)?,
            host: Option::decode(r)?,
            pid: Option::decode(r)?,
        })
    }
}

/// `sessions.launch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// `profile(string)`.
    Profile(String),
    /// `argv(list<string>)`.
    Argv(Vec<String>),
}

impl Value for Launch {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Profile(p) => {
                w.uleb(0);
                w.string(p);
            }
            Self::Argv(a) => {
                w.uleb(1);
                a.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::Profile(r.string()?),
            _ => Self::Argv(Vec::decode(r)?),
        })
    }
}

/// `terminal2.kinds` and `terminal2-guest.kinds2` (the same four flags):
/// one byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds2(pub u8);

impl Kinds2 {
    /// `command-started`.
    pub const COMMAND_STARTED: u8 = 1;
    /// `recording-resized`.
    pub const RECORDING_RESIZED: u8 = 2;
    /// `detailed-loss`.
    pub const DETAILED_LOSS: u8 = 4;
    /// `capability-use`.
    pub const CAPABILITY_USE: u8 = 8;
}

impl Value for Kinds2 {
    fn encode(&self, w: &mut Vec<u8>) {
        w.byte(self.0);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self(flags(r, 4)?))
    }
}

/// `events.kinds` (API 1.0, eight flags: one byte; WIRE.md 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds(pub u8);

impl Value for Kinds {
    fn encode(&self, w: &mut Vec<u8>) {
        w.byte(self.0);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self(flags(r, 8)?))
    }
}

/// `terminal2-guest.command-start`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandStart {
    /// `pane`.
    pub pane: u64,
    /// `tab`.
    pub tab: u64,
    /// `window`.
    pub window: u64,
    /// `command-line`.
    pub command_line: Option<String>,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `started` (ms since the epoch).
    pub started: u64,
}

impl Value for CommandStart {
    fn encode(&self, w: &mut Vec<u8>) {
        self.pane.encode(w);
        self.tab.encode(w);
        self.window.encode(w);
        self.command_line.encode(w);
        self.cwd.encode(w);
        self.started.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            pane: r.u64()?,
            tab: r.u64()?,
            window: r.u64()?,
            command_line: Option::decode(r)?,
            cwd: Option::decode(r)?,
            started: r.u64()?,
        })
    }
}

/// `terminal2-guest.recording-resize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordingResize {
    /// `pane`.
    pub pane: u64,
    /// `offset-ms`.
    pub offset_ms: u64,
    /// `rows`.
    pub rows: u16,
    /// `cols`.
    pub cols: u16,
}

impl Value for RecordingResize {
    fn encode(&self, w: &mut Vec<u8>) {
        self.pane.encode(w);
        self.offset_ms.encode(w);
        self.rows.encode(w);
        self.cols.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            pane: r.u64()?,
            offset_ms: r.u64()?,
            rows: r.u16()?,
            cols: r.u16()?,
        })
    }
}

/// `terminal2-guest.loss-reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossReason {
    /// `queue-full`.
    QueueFull,
    /// `plugin-inactive`.
    PluginInactive,
    /// `host-limit`.
    HostLimit,
}

impl Value for LossReason {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::QueueFull => 0,
            Self::PluginInactive => 1,
            Self::HostLimit => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::QueueFull,
            1 => Self::PluginInactive,
            _ => Self::HostLimit,
        })
    }
}

/// `terminal2-guest.lost-detail`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LostDetail {
    /// `kinds` (`events.kinds`).
    pub kinds: Kinds,
    /// `kinds2`.
    pub kinds2: Kinds2,
    /// `count`.
    pub count: u64,
    /// `reason`.
    pub reason: LossReason,
}

impl Value for LostDetail {
    fn encode(&self, w: &mut Vec<u8>) {
        self.kinds.encode(w);
        self.kinds2.encode(w);
        self.count.encode(w);
        self.reason.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            kinds: Kinds::decode(r)?,
            kinds2: Kinds2::decode(r)?,
            count: r.u64()?,
            reason: LossReason::decode(r)?,
        })
    }
}

/// `terminal2-guest.capability-use`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapabilityUse {
    /// `plugin`.
    pub plugin: String,
    /// `capability`.
    pub capability: String,
    /// `used`.
    pub used: u32,
    /// `denied`.
    pub denied: u32,
    /// `first` (ms since the epoch).
    pub first: u64,
    /// `last` (ms since the epoch).
    pub last: u64,
}

impl Value for CapabilityUse {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.plugin);
        w.string(&self.capability);
        self.used.encode(w);
        self.denied.encode(w);
        self.first.encode(w);
        self.last.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            plugin: r.string()?,
            capability: r.string()?,
            used: r.u32()?,
            denied: r.u32()?,
            first: r.u64()?,
            last: r.u64()?,
        })
    }
}

/// `terminal2-guest.terminal-event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// `command-started(command-start)`.
    CommandStarted(CommandStart),
    /// `recording-resized(recording-resize)`.
    RecordingResized(RecordingResize),
    /// `lost(lost-detail)`.
    Lost(LostDetail),
    /// `capability-summary(list<capability-use>)`.
    CapabilitySummary(Vec<CapabilityUse>),
}

impl Value for TerminalEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::CommandStarted(c) => {
                w.uleb(0);
                c.encode(w);
            }
            Self::RecordingResized(x) => {
                w.uleb(1);
                x.encode(w);
            }
            Self::Lost(l) => {
                w.uleb(2);
                l.encode(w);
            }
            Self::CapabilitySummary(v) => {
                w.uleb(3);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(4)? {
            0 => Self::CommandStarted(CommandStart::decode(r)?),
            1 => Self::RecordingResized(RecordingResize::decode(r)?),
            2 => Self::Lost(LostDetail::decode(r)?),
            _ => Self::CapabilitySummary(Vec::decode(r)?),
        })
    }
}

/// Arguments of `net-connect.connect`: host, port.
pub type NetConnectArgs = (String, u16);
/// Result of `net-connect.connect` (a descriptor with the reply, WIRE.md 4.4).
pub type NetConnectResult = Result<u32, WitError>;
/// Arguments of `events2.subscribe`.
pub type Events2SubscribeArgs = (Vec<String>,);
/// Result of `events2.subscribe`, `hooks.reply`, `channels.send`,
/// `terminal2.set-recording` and `terminal2.subscribe`.
pub type UnitResult = Result<(), WitError>;
/// Arguments of `events2.emit`: name, data JSON.
pub type Events2EmitArgs = (String, String);
/// Result of `events2.emit`: the event id.
pub type Events2EmitResult = Result<String, WitError>;
/// Arguments of `hooks.reply`: call id, reply bytes.
pub type HooksReplyArgs = (u64, Bytes);
/// Arguments of `hooks.release`: call id (no result).
pub type HooksReleaseArgs = (u64,);
/// Arguments of `channels.send`: channel, bytes.
pub type ChannelsSendArgs = (u64, Bytes);
/// Arguments of `channels.close` (no result).
pub type ChannelsCloseArgs = (u64,);
/// Arguments of `channels.open`: session, plugin id, channel name.
pub type ChannelsOpenArgs = (u64, String, String);
/// Result of `channels.open`: the channel.
pub type ChannelsOpenResult = Result<u64, WitError>;
/// Result of `sessions.list-sessions` (no arguments).
pub type SessionsListResult = Result<Vec<SessionInfo>, WitError>;
/// Arguments of `sessions.pane-info2`.
pub type PaneInfo2Args = (u64,);
/// Result of `sessions.pane-info2`.
pub type PaneInfo2Result = Result<PaneDetails, WitError>;
/// Arguments of `sessions.open-in-session`: session, launch, cwd.
pub type OpenInSessionArgs = (u64, Launch, Option<String>);
/// Result of `sessions.open-in-session`: the new pane.
pub type OpenInSessionResult = Result<u64, WitError>;
/// Arguments of `terminal2.set-recording`: pane, on.
pub type SetRecordingArgs = (u64, bool);
/// Arguments of `terminal2.subscribe`: kinds, panes.
pub type Terminal2SubscribeArgs = (Kinds2, Option<Vec<u64>>);
/// Arguments of `events2-guest.on-bus-events`: batch, dropped (no result).
pub type OnBusEventsArgs = (Vec<BusEvent>, u64);
/// Arguments of `hooks-guest.on-hook`.
pub type OnHookArgs = (HookCall,);
/// Arguments of `channels-guest.on-channel` (no result).
pub type OnChannelArgs = (ChannelEvent,);
/// Arguments of `channels2-guest.on-channel-peer` (no result).
pub type OnChannelPeerArgs = (ChannelPeer,);
/// Arguments of `notify-channel.validate`: kind, options JSON.
pub type NotifyValidateArgs = (String, String);
/// Result of `notify-channel.validate`.
pub type NotifyValidateResult = Result<(), String>;
/// Arguments of `notify-channel.deliver`.
pub type NotifyDeliverArgs = (Delivery,);
/// Result of `notify-channel.deliver`.
pub type NotifyDeliverResult = Result<Delivered, DeliveryError>;
/// Arguments of `terminal2-guest.on-terminal-events` (no result).
pub type OnTerminalEventsArgs = (Vec<TerminalEvent>,);

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    #[test]
    fn a_deliverys_debug_never_shows_the_secret() {
        let d = Delivery {
            event_id: "01J".into(),
            channel: "phone".into(),
            kind: "telegram".into(),
            secret: Some("123456:SECRET-token".into()),
            text: "hello".into(),
            attempt: 2,
            ..Delivery::default()
        };
        let s = format!("{d:?} {d:#?}");
        assert!(!s.contains("SECRET"), "{s}");
        assert!(s.contains("phone") && s.contains("<redacted>"), "{s}");
        // The secret still crosses the wire.
        rt(d);
    }

    #[test]
    fn round_trips_and_refusals() {
        rt(HookReply::Done(vec![1, 2]));
        rt(HookReply::Pending);
        rt(HookReply::None);
        rt(ChannelEvent::Closed(3, CloseReason::Detached));
        rt(ChannelEvent::Data(1, b"x".to_vec()));
        rt(ChannelPeer {
            chan: 7,
            admin: true,
        });
        rt(ChannelPeer {
            chan: 0,
            admin: false,
        });
        rt(Launch::Profile("p".into()));
        rt(TerminalEvent::Lost(LostDetail {
            kinds: Kinds(0x80),
            kinds2: Kinds2(Kinds2::COMMAND_STARTED | Kinds2::CAPABILITY_USE),
            count: 9,
            reason: LossReason::PluginInactive,
        }));
        rt(TerminalEvent::CapabilitySummary(vec![CapabilityUse {
            plugin: "dev.example.x".into(),
            capability: "fs.read".into(),
            used: 2,
            denied: 1,
            first: 1,
            last: 2,
        }]));
        // Unknown cases and flag bits are refused.
        assert!(HookReply::from_bytes(&[3]).is_err());
        assert!(CloseReason::from_bytes(&[5]).is_err());
        assert!(TerminalEvent::from_bytes(&[4]).is_err());
        assert!(Kinds2::from_bytes(&[0x10]).is_err());
        assert!(Kinds2::from_bytes(&[0x0f]).is_ok());
        assert!(ClientRole::from_bytes(&[2]).is_err());
        assert!(LossReason::from_bytes(&[3]).is_err());
        // `bool` is one byte, 0 or 1.
        assert!(ChannelPeer::from_bytes(&[7, 2]).is_err());
    }

    /// The compatibility argument of mobile spec 18.3, at the codec: the
    /// admin flag cannot ride on `channel-opened` or `channel-event`,
    /// because a plugin decoding those with the previous shapes refuses
    /// trailing bytes and unknown cases (and would refuse the channel), so
    /// it is a function of its own, which such a plugin does not have.
    #[test]
    fn the_admin_flag_cannot_ride_on_the_old_shapes() {
        let mut opened = (ChannelEvent::Opened(ChannelOpened {
            chan: 5,
            client: 3,
            role: ClientRole::ReadWrite,
            name: "agents".into(),
        }),)
            .to_bytes();
        opened.push(1);
        assert!(OnChannelArgs::from_bytes(&opened).is_err());
        let mut case3 = Vec::new();
        case3.uleb(3);
        ChannelPeer {
            chan: 5,
            admin: true,
        }
        .encode(&mut case3);
        assert!(OnChannelArgs::from_bytes(&case3).is_err());
        assert!(names::GUEST_1_1.contains(&names::ON_CHANNEL_PEER));
    }
}
