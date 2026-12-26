//! The host side of API 1.1 (remote-sessions spec 16.2, plugins spec
//! 12.2.1): the imports `events2`, `hooks`, `channels`, `sessions` and
//! `terminal2` for both tiers. One implementation: the component host's
//! `Host` traits and the service RPC ([`dispatch`],
//! `plugin_rpc::remote::names::HOST_1_1`) call the same [`PluginCtx`]
//! methods, with the same capability checks, limits and capability-log
//! lines as the 1.0 interfaces.
//!
//! Security rules (each with a test): only declared hooks and served
//! channels exist; a plugin answers only its own hook calls and writes only
//! to its own channels; read-only clients' channel messages never reach a
//! plugin; subscriptions need an `events.read` grant covering every
//! pattern; `emit` raises only `plugin:<own id>/<name>`, with a JSON object
//! of at most 4 KiB marked untrusted, at most 10 per second; the 1.1
//! `terminal2` kinds need their capabilities; the capability summary goes
//! only to holders of `plugins.capability-log`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crabitty_core::layout::PaneId;
use crabitty_core::plugins::{ChannelEnd, HookReplier, RemoteRequest};
use crabitty_plugin_api::Capability;
use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote as r;
use crabitty_plugin_rpc::value::Value;

use crate::bindings::plugin::crabitty::plugin::{
    channels, events2, hooks, sessions, sessions3, terminal, terminal2, types,
};
use crate::ctx::{OPEN_WAIT, PluginCtx};
use crate::env::{HostEnv, lock};
use crate::events::EventQueue;
use crate::hostloop::HostMsg;
use crate::limits::RateLimiter;

type Error = types::Error;
type R<T> = Result<T, Error>;

/// Hook calls waiting for one plugin's answer at most (spec 16.3).
pub const MAX_PENDING_HOOKS: usize = 16;
/// Largest hook payload and reply (spec 16.3).
pub const MAX_HOOK_BYTES: usize = 1 << 20;
/// Largest channel message (spec 6.12).
pub const MAX_CHANNEL_MESSAGE: usize = 64 << 10;
/// Bytes a plugin may have queued on one channel (spec 6.12: 256 KiB of
/// credit). The process takes queued messages promptly; a plugin that
/// outruns it gets `limited`.
pub const CHANNEL_CREDIT: usize = 256 << 10;
/// Channels open to one daemon plugin at most (spec 6.12 caps a client at
/// 16; our choice for a plugin: 256).
pub const MAX_PLUGIN_CHANNELS: usize = 256;
/// Channels one GUI plugin may open (spec 6.12).
pub const MAX_OPENED_CHANNELS: usize = 16;
/// Sentences `channels3.close-detail` keeps for one instance at most (the
/// oldest goes first), and their length in characters.
pub const MAX_CLOSE_DETAILS: usize = 16;
/// Longest sentence `channels3.close-detail` gives (characters).
pub const MAX_CLOSE_DETAIL: usize = 256;
/// `events2.emit` rate (spec 16.2).
pub const EMITS_PER_SECOND: u32 = 10;
/// Largest bus envelope delivered (spec 16.2).
pub const MAX_ENVELOPE: usize = 64 << 10;
/// Longest command line in a `command-started` event (spec 16.2).
pub const MAX_COMMAND_LINE: usize = 4096;
/// Largest `recorded` chunk.
pub const MAX_RECORDED_CHUNK: usize = 64 << 10;
/// The capability summary is sent at most this often (spec 16.2).
pub const SUMMARY_INTERVAL: Duration = Duration::from_secs(10);
/// Remote requests queued for the process at most; beyond, data messages
/// are refused with `limited` and events dropped.
pub const MAX_REMOTE_QUEUE: usize = 4096;

/// Capabilities whose uses the capability summary counts (high risk,
/// plugins spec 7.1 and remote-sessions spec 16.2).
const HIGH_RISK: &[&str] = &[
    "scrollback.read",
    "pty.write",
    "terminal.commands",
    "terminal.record",
    "terminal.processes",
    "events.read",
    "fs.read",
    "fs.write",
    "process.spawn",
    "agent.sock",
    "net.connect",
    "clipboard.read",
];

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ------------------------------------------------------------ capability tally

#[derive(Clone, Copy, Debug, Default)]
struct UseCount {
    used: u32,
    denied: u32,
    first: u64,
    last: u64,
}

/// Uses and refusals of high-risk capabilities per plugin since the last
/// summary (`terminal2` kind `capability-use`).
#[derive(Debug, Default)]
pub struct Tally {
    inner: Mutex<BTreeMap<(String, String), UseCount>>,
}

impl Tally {
    fn add(&self, plugin: &str, cap: &str, denied: bool) {
        let now = now_ms();
        let mut m = lock(&self.inner);
        // A bounded map: a plugin cannot grow it beyond its capabilities.
        if m.len() >= 4096 && !m.contains_key(&(plugin.to_owned(), cap.to_owned())) {
            return;
        }
        let e = m.entry((plugin.to_owned(), cap.to_owned())).or_default();
        if e.used == 0 && e.denied == 0 {
            e.first = now;
        }
        e.last = now;
        if denied {
            e.denied = e.denied.saturating_add(1);
        } else {
            e.used = e.used.saturating_add(1);
        }
    }

    /// A use of `cap` (counted when it is high risk).
    pub fn used(&self, plugin: &str, cap: &str) {
        if HIGH_RISK.contains(&cap) {
            self.add(plugin, cap, false);
        }
    }

    /// A call refused for lack of `cap` (every capability counts).
    pub fn denied(&self, plugin: &str, cap: &str) {
        self.add(plugin, cap, true);
    }

    /// Everything counted since the last call, and resets.
    pub fn take(&self) -> Vec<r::CapabilityUse> {
        std::mem::take(&mut *lock(&self.inner))
            .into_iter()
            .map(|((plugin, capability), c)| r::CapabilityUse {
                plugin,
                capability,
                used: c.used,
                denied: c.denied,
                first: c.first,
                last: c.last,
            })
            .collect()
    }
}

/// The capability log as the host's services see it, counting into the
/// [`Tally`] as well.
pub struct TallyLog {
    /// The log of the application.
    pub inner: std::sync::Arc<dyn crate::seams::CapabilityLog>,
    /// The tally.
    pub tally: std::sync::Arc<Tally>,
}

impl crate::seams::CapabilityLog for TallyLog {
    fn record(&self, plugin: &str, capability: &str, target: &str) {
        self.tally.used(plugin, capability);
        self.inner.record(plugin, capability, target);
    }

    fn denied(&self, plugin: &str, capability: &str, target: &str) {
        self.tally.denied(plugin, capability);
        self.inner.denied(plugin, capability, target);
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

// ------------------------------------------------------------ requests to the process

#[derive(Debug, Default)]
struct RemoteInner {
    queue: Vec<RemoteRequest>,
    /// Bytes of channel data queued per channel (the credit in use).
    in_flight: HashMap<u64, usize>,
}

/// [`RemoteRequest`]s waiting for the process.
#[derive(Debug, Default)]
pub struct RemoteQueue {
    inner: Mutex<RemoteInner>,
}

impl RemoteQueue {
    /// Queues a request (closes and opens always; others while there is
    /// room). `false` when dropped.
    pub fn push(&self, r: RemoteRequest) -> bool {
        let mut i = lock(&self.inner);
        let essential = matches!(
            r,
            RemoteRequest::ChannelClosed { .. } | RemoteRequest::ChannelOpened { .. }
        );
        if !essential && i.queue.len() >= MAX_REMOTE_QUEUE {
            return false;
        }
        i.queue.push(r);
        true
    }

    /// Queues channel data within the channel's credit.
    pub fn push_data(&self, chan: u64, bytes: Vec<u8>) -> R<()> {
        let mut i = lock(&self.inner);
        let used = i.in_flight.get(&chan).copied().unwrap_or(0);
        if used + bytes.len() > CHANNEL_CREDIT || i.queue.len() >= MAX_REMOTE_QUEUE {
            return Err(Error::Limited);
        }
        i.in_flight.insert(chan, used + bytes.len());
        i.queue.push(RemoteRequest::ChannelData { chan, bytes });
        Ok(())
    }

    /// Everything queued, oldest first; the credit is returned.
    pub fn take(&self) -> Vec<RemoteRequest> {
        let mut i = lock(&self.inner);
        i.in_flight.clear();
        std::mem::take(&mut i.queue)
    }
}

/// The suffix that keeps the session daemon's instance of a plugin apart
/// from the GUI's on the same machine (`@` cannot occur in a plugin id).
pub const DAEMON_SUFFIX: &str = "@sessiond";

impl HostEnv {
    /// A plugin's own data directory. The session daemon's instance gets a
    /// sibling of the GUI's (`<plugins>/<id>/data@sessiond`), outside the
    /// GUI instance's sandbox: two processes never write one audit log or
    /// one storage at once.
    pub fn data_dir(&self, id: &crabitty_plugin_api::PluginId) -> std::path::PathBuf {
        let d = self.layout.data_dir(id);
        if self.mode.is_headless() {
            let mut name = d.file_name().unwrap_or_default().to_os_string();
            name.push(DAEMON_SUFFIX);
            d.with_file_name(name)
        } else {
            d
        }
    }

    /// The keychain service of a plugin's secrets; the daemon's instance
    /// has its own (its signing key and anchor are its own log's).
    pub fn secret_service(&self, plugin: &str) -> String {
        let s = crate::seams::secret_service(plugin);
        if self.mode.is_headless() {
            format!("{s}{DAEMON_SUFFIX}")
        } else {
            s
        }
    }

    /// Queues a remote request and wakes the process.
    pub fn push_remote(&self, r: RemoteRequest) -> bool {
        let ok = self.remote.push(r);
        self.requests.wake();
        ok
    }
}

// ------------------------------------------------------------ per-instance state

/// A hook call waiting for the plugin (`pending`).
#[derive(Debug)]
pub struct PendingHook {
    /// Where the answer goes.
    pub reply: HookReplier,
    /// The hook's declared timeout ends here; then the host answers "no
    /// decision" and `reply` gets `gone`.
    pub deadline: Instant,
}

/// One channel of a plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChanState {
    /// Declared name.
    pub name: String,
    /// Client id (0 for a channel a GUI plugin opened).
    pub client: u64,
    /// The client is read-only: its messages never reach the plugin.
    pub read_only: bool,
    /// The client is an admin peer of the daemon (mobile spec 18.3; told
    /// to a service plugin with `channels2-guest.on-channel-peer`).
    pub admin: bool,
    /// Opened by this (GUI) plugin through `channels.open`.
    pub opened_here: bool,
    /// The plugin has seen `opened`.
    pub open: bool,
}

/// `terminal2` subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct T2Sub {
    /// [`r::Kinds2`] bits.
    pub kinds: u8,
    /// Pane filter for `command-started` and `recording-resized`.
    pub panes: Option<Vec<u64>>,
}

impl T2Sub {
    /// Whether an event of `kind` about `pane` is wanted.
    pub fn wants(&self, kind: u8, pane: Option<u64>) -> bool {
        if self.kinds & kind == 0 {
            return false;
        }
        match (&self.panes, pane) {
            (Some(list), Some(p)) => list.contains(&p),
            _ => true,
        }
    }
}

/// The API 1.1 state of one instance.
#[derive(Debug)]
pub struct ExtState {
    /// `events2.subscribe` patterns.
    pub bus_patterns: Mutex<Vec<String>>,
    /// Bus events waiting for `on-bus-events`.
    pub bus: Mutex<EventQueue<r::BusEvent>>,
    /// `events2.emit` limiter.
    pub emits: Mutex<RateLimiter>,
    /// Emits refused by the rate limit (reported in the plugin's log).
    pub emits_dropped: AtomicU64,
    /// Hook calls waiting for `hooks.reply` or `hooks.release`.
    pub hooks: Mutex<HashMap<u64, PendingHook>>,
    /// Open channels.
    pub channels: Mutex<HashMap<u64, ChanState>>,
    /// `terminal2.subscribe`.
    pub t2: Mutex<T2Sub>,
    /// 1.1 terminal events waiting for `on-terminal-events`.
    pub t2_events: Mutex<EventQueue<r::TerminalEvent>>,
    /// The channel's `allow_private` host and its own endpoint during a
    /// `deliver` call (spec 14.1): `net.fetch` and `net-connect.connect`
    /// may reach exactly that endpoint, and private addresses of exactly
    /// that host, while the call runs. Shared with a service's broker.
    pub net_call: Arc<Mutex<crate::net::CallNet>>,
    /// The plugin does not export `events2-guest` (stop queueing).
    pub no_bus_export: AtomicBool,
    /// The plugin does not export `terminal2-guest`.
    pub no_t2_export: AtomicBool,
    /// API 1.3 capture events waiting for `capture-guest.on-capture-events`.
    pub capture: Mutex<EventQueue<crabitty_plugin_rpc::capture::CaptureEvent>>,
    /// The plugin does not export `capture-guest` (stop queueing).
    pub no_capture_export: AtomicBool,
    /// Windows (API 1.2): rate limits, the windows the plugin opened, and
    /// its window events.
    pub windows: crate::window_calls::PluginWindows,
    /// Why channels to a host closed (`channels3.close-detail`), oldest
    /// first, at most [`MAX_CLOSE_DETAILS`].
    pub close_details: Mutex<std::collections::VecDeque<(u64, String)>>,
    /// API 1.6: close kinds, and the `pane-via` and `ssh-marks-failed`
    /// events waiting for delivery.
    pub ext6: crate::calls_1_6::Ext6,
}

impl Default for ExtState {
    fn default() -> Self {
        Self {
            bus_patterns: Mutex::new(Vec::new()),
            bus: Mutex::new(EventQueue::default()),
            emits: Mutex::new(RateLimiter::new(EMITS_PER_SECOND)),
            emits_dropped: AtomicU64::new(0),
            hooks: Mutex::new(HashMap::new()),
            channels: Mutex::new(HashMap::new()),
            t2: Mutex::new(T2Sub::default()),
            t2_events: Mutex::new(EventQueue::default()),
            net_call: Arc::default(),
            no_bus_export: AtomicBool::new(false),
            no_t2_export: AtomicBool::new(false),
            capture: Mutex::new(EventQueue::default()),
            no_capture_export: AtomicBool::new(false),
            windows: crate::window_calls::PluginWindows::default(),
            close_details: Mutex::default(),
            ext6: crate::calls_1_6::Ext6::default(),
        }
    }
}

impl ExtState {
    /// Whether anything keeps the plugin loaded (subscriptions, pending
    /// hooks, open channels).
    pub fn pinned(&self) -> bool {
        !lock(&self.bus_patterns).is_empty()
            || lock(&self.t2).kinds != 0
            || !lock(&self.hooks).is_empty()
            || !lock(&self.channels).is_empty()
    }

    /// Losses are reported in detail (`terminal2` kind `detailed-loss`).
    pub fn detailed_loss(&self) -> bool {
        lock(&self.t2).kinds & r::Kinds2::DETAILED_LOSS != 0
    }

    /// Queues a 1.1 terminal event (dropped and counted when full).
    pub fn push_t2(&self, e: r::TerminalEvent, kind: u8) {
        if self.no_t2_export.load(Ordering::Acquire) {
            return;
        }
        let size = match &e {
            r::TerminalEvent::CommandStarted(c) => {
                96 + c.command_line.as_ref().map_or(0, String::len)
                    + c.cwd.as_ref().map_or(0, String::len)
            }
            r::TerminalEvent::CapabilitySummary(l) => 64 * (l.len() + 1),
            _ => 48,
        };
        lock(&self.t2_events).push_kind(e, size, kind);
    }

    /// Queues an API 1.3 capture event (dropped and counted when full;
    /// the count is told as a `commands` loss at the next delivery).
    pub fn push_capture(&self, e: crabitty_plugin_rpc::capture::CaptureEvent) {
        if self.no_capture_export.load(Ordering::Acquire) {
            return;
        }
        let size = crate::guest_ext::capture_size(&e);
        lock(&self.capture).push(e, size);
    }

    /// Reports a loss of 1.0 kinds (`kinds` bits of `events.kinds`) in
    /// detail.
    pub fn push_loss(&self, kinds: u8, count: u64, reason: r::LossReason) {
        self.push_t2(
            r::TerminalEvent::Lost(r::LostDetail {
                kinds: r::Kinds(kinds),
                kinds2: r::Kinds2(0),
                count,
                reason,
            }),
            r::Kinds2::DETAILED_LOSS,
        );
    }

    /// Keeps why channel `chan` closed for `channels3.close-detail` (cleaned,
    /// at most [`MAX_CLOSE_DETAIL`] characters; the oldest kept goes when
    /// [`MAX_CLOSE_DETAILS`] are kept).
    pub fn keep_close_detail(&self, chan: u64, why: &str) {
        let mut d = lock(&self.close_details);
        d.retain(|(c, _)| *c != chan);
        if d.len() >= MAX_CLOSE_DETAILS {
            d.pop_front();
        }
        d.push_back((chan, crate::sanitize::line(why, MAX_CLOSE_DETAIL)));
    }

    /// The sentence kept for `chan`, forgotten as it is given.
    pub fn take_close_detail(&self, chan: u64) -> Option<String> {
        let mut d = lock(&self.close_details);
        let i = d.iter().position(|(c, _)| *c == chan)?;
        d.remove(i).map(|(_, s)| s)
    }

    /// Ends every pending hook call with "no decision" and forgets the
    /// channels (the instance stopped). Returns the channels that were
    /// open.
    pub fn close_all(&self) -> Vec<u64> {
        for (_, h) in lock(&self.hooks).drain() {
            h.reply.send(None);
        }
        lock(&self.channels).drain().map(|(c, _)| c).collect()
    }
}

// ------------------------------------------------------------ the host calls

/// A 26-character ULID (Crockford base32 of 48 bits of milliseconds and 80
/// random bits), the event id format of remote-sessions spec 12.1.
pub fn ulid() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut rand = [0u8; 10];
    if getrandom::getrandom(&mut rand).is_err() {
        // A clock-derived fallback keeps ids unique within the process.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        rand[..8].copy_from_slice(&n.to_be_bytes());
    }
    let mut v: u128 = u128::from(now_ms() & 0xffff_ffff_ffff) << 80;
    for (i, b) in rand.iter().enumerate() {
        v |= u128::from(*b) << (72 - 8 * i);
    }
    (0..26)
        .rev()
        .map(|i| ALPHABET[((v >> (5 * i)) & 31) as usize] as char)
        .collect()
}

/// Whether `data` is a JSON object of at most `bus::MAX_EMIT_DATA` bytes.
pub fn valid_emit_data(data: &str) -> bool {
    data.len() <= crabitty_plugin_api::bus::MAX_EMIT_DATA
        && matches!(
            serde_json::from_str::<serde_json::Value>(data),
            Ok(serde_json::Value::Object(_))
        )
}

impl PluginCtx {
    fn headless(&self) -> bool {
        self.shared.env.mode.is_headless()
    }

    // ---------------------------------------------------- events2

    /// `events2.subscribe`.
    pub(crate) fn bus_subscribe(&mut self, patterns: Vec<String>) -> R<()> {
        use crabitty_plugin_api::bus;
        if patterns.len() > bus::MAX_PATTERNS {
            return Err(Error::Invalid(format!(
                "at most {} patterns",
                bus::MAX_PATTERNS
            )));
        }
        for p in &patterns {
            if !bus::valid_pattern(p) {
                return Err(Error::Invalid(format!("bad pattern {:?}", clip(p))));
            }
            if !self.shared.grants.admits_events(p) {
                self.shared.env.tally.denied(&self.shared.id, "events.read");
                return Err(Error::Denied(format!("events.read:{p}")));
            }
        }
        let high = patterns.iter().any(|p| bus::sensitive(p));
        if !patterns.is_empty() {
            if high {
                self.used_high("events.read", &patterns.join(","));
            } else {
                self.used("events.read", &patterns.join(","));
            }
        }
        if patterns.is_empty() {
            lock(&self.shared.ext.bus).clear();
        }
        *lock(&self.shared.ext.bus_patterns) = patterns;
        Ok(())
    }

    /// `events2.emit`.
    pub(crate) fn bus_emit(&mut self, name: String, data_json: String) -> R<String> {
        self.need(Capability::EventsEmit)?;
        if !crabitty_plugin_api::bus::valid_emit_name(&name) {
            return Err(Error::Invalid(
                "name: 1 to 64 bytes of a-z, 0-9, '-', '_', '.'".into(),
            ));
        }
        if !valid_emit_data(&data_json) {
            return Err(Error::Invalid(
                "data: a JSON object of at most 4 KiB".into(),
            ));
        }
        if !lock(&self.shared.ext.emits).allow() {
            let n = self
                .shared
                .ext
                .emits_dropped
                .fetch_add(1, Ordering::Relaxed);
            if n.is_power_of_two() {
                self.shared.log.host(&format!(
                    "events2.emit: over 10 events per second; {} refused so far",
                    n + 1
                ));
            }
            return Err(Error::Limited);
        }
        let id = ulid();
        let event_type =
            crabitty_plugin_api::bus::plugin_event_type(&self.shared.manifest.id, &name);
        self.used("events.emit", &event_type);
        let queued = self.shared.env.push_remote(RemoteRequest::Emit {
            plugin: self.shared.id.clone(),
            id: id.clone(),
            event_type,
            data_json,
            time_ms: now_ms(),
        });
        if !queued {
            return Err(Error::Limited);
        }
        Ok(id)
    }

    // ---------------------------------------------------- hooks

    fn need_hooks(&self) -> R<()> {
        if self.shared.manifest.hooks.is_empty() {
            self.shared.env.tally.denied(&self.shared.id, "hooks");
            return Err(Error::Denied("a declared [[hook]]".into()));
        }
        Ok(())
    }

    /// `hooks.reply`.
    pub(crate) fn hook_reply(&mut self, call_id: u64, reply: Vec<u8>) -> R<()> {
        self.need_hooks()?;
        if reply.len() > MAX_HOOK_BYTES {
            return Err(Error::Invalid("a reply is at most 1 MiB".into()));
        }
        let pending = lock(&self.shared.ext.hooks).remove(&call_id);
        match pending {
            Some(h) if h.deadline > Instant::now() => {
                h.reply.send(Some(reply));
                Ok(())
            }
            Some(h) => {
                h.reply.send(None);
                Err(Error::Gone)
            }
            None => Err(Error::Gone),
        }
    }

    /// `hooks.release`.
    pub(crate) fn hook_release(&mut self, call_id: u64) {
        if self.need_hooks().is_err() {
            return;
        }
        if let Some(h) = lock(&self.shared.ext.hooks).remove(&call_id) {
            h.reply.send(None);
        }
    }

    // ---------------------------------------------------- channels

    /// `channels.send`.
    pub(crate) fn channel_send(&mut self, chan: u64, data: Vec<u8>) -> R<()> {
        if data.len() > MAX_CHANNEL_MESSAGE {
            return Err(Error::Invalid("a message is at most 64 KiB".into()));
        }
        let ok = lock(&self.shared.ext.channels)
            .get(&chan)
            .is_some_and(|c| c.open || c.opened_here);
        if !ok {
            return Err(Error::Gone);
        }
        self.shared.env.remote.push_data(chan, data)?;
        self.shared.env.requests.wake();
        Ok(())
    }

    /// `channels.close`.
    pub(crate) fn channel_close(&mut self, chan: u64) {
        if lock(&self.shared.ext.channels).remove(&chan).is_some() {
            self.shared.env.push_remote(RemoteRequest::ChannelClosed {
                chan,
                reason: ChannelEnd::Normal,
            });
        }
    }

    /// `channels.open` (GUI side only).
    pub(crate) fn channel_open(&mut self, session: u64, plugin: String, name: String) -> R<u64> {
        if self.headless() {
            return Err(Error::Unsupported(
                "in the session daemon, clients open channels".into(),
            ));
        }
        if !self.shared.manifest.may_open_channel(&plugin, &name) {
            self.shared.env.tally.denied(&self.shared.id, "channels");
            return Err(Error::Denied(format!(
                "a [[channel]] {:?} with plugin {:?}",
                clip(&name),
                clip(&plugin)
            )));
        }
        let chan = {
            let mut chans = lock(&self.shared.ext.channels);
            if chans.values().filter(|c| c.opened_here).count() >= MAX_OPENED_CHANNELS {
                return Err(Error::Limited);
            }
            let chan = self.shared.env.next_id();
            chans.insert(
                chan,
                ChanState {
                    name: name.clone(),
                    client: 0,
                    read_only: false,
                    admin: false,
                    opened_here: true,
                    open: false,
                },
            );
            chan
        };
        self.used("channels", &format!("{plugin}/{name}"));
        self.shared
            .env
            .push_remote(RemoteRequest::OpenRemoteChannel {
                chan,
                opener: self.shared.id.clone(),
                session,
                plugin,
                name,
            });
        Ok(chan)
    }

    // ---------------------------------------------------- sessions

    /// `sessions.list-sessions`.
    pub(crate) fn sessions_list(&mut self) -> R<Vec<r::SessionInfo>> {
        self.need(Capability::TerminalInfo)?;
        self.used("terminal.info", "sessions");
        let host = self.shared.env.panes.host_label().unwrap_or_default();
        Ok(self
            .shared
            .env
            .panes
            .sessions()
            .into_iter()
            .map(|s| r::SessionInfo {
                id: s.id,
                name: s.name,
                host: if s.host.is_empty() {
                    host.clone()
                } else {
                    s.host
                },
                created: s.created_ms,
                panes: s.panes.iter().map(|p| p.0).collect(),
                clients: s.clients,
            })
            .collect())
    }

    /// `sessions.pane-info2`.
    pub(crate) fn pane_info2(&mut self, pane: u64) -> R<sessions::PaneDetails> {
        self.need(Capability::TerminalInfo)?;
        self.used("terminal.info", &pane.to_string());
        let snap = self.snapshot(pane)?;
        let info = self.pane_info(snap);
        let session = self
            .shared
            .env
            .panes
            .sessions()
            .into_iter()
            .find(|s| s.panes.contains(&PaneId(pane)));
        let host = session
            .as_ref()
            .map(|s| s.host.clone())
            .filter(|h| !h.is_empty())
            .or_else(|| session.as_ref().and(self.shared.env.panes.host_label()));
        // The process id only with `terminal.processes` (high risk); a
        // plugin without the grant gets `none`, not an error.
        let pid = if self.shared.grants.check(&Capability::TerminalProcesses)
            == crate::caps::Check::Granted
        {
            let pid = self.shared.env.panes.pane_pid(PaneId(pane));
            if pid.is_some() {
                self.used_high("terminal.processes", &pane.to_string());
            }
            pid
        } else {
            None
        };
        Ok(sessions::PaneDetails {
            info,
            session: session.map(|s| s.id),
            host,
            pid,
        })
    }

    /// `sessions3.pane-place` (API 1.4): where a pane runs, in the ids of
    /// the service that runs it. Ids and the kind of link only; logged as a
    /// `terminal.info` use with the pane.
    pub(crate) fn pane_place(&mut self, pane: u64) -> R<sessions3::Place> {
        use crabitty_core::plugins::{PanePlace, ServiceLink};
        self.need(Capability::TerminalInfo)?;
        self.used("terminal.info", &pane.to_string());
        match self.shared.env.panes.pane_place(PaneId(pane)) {
            None => Err(Error::Gone),
            Some(PanePlace::Here) => Ok(sessions3::Place::Here),
            Some(PanePlace::Unknown) => Err(Error::Unsupported(
                "the session daemon's ids of this pane are not known yet".into(),
            )),
            Some(PanePlace::Session(s)) => Ok(sessions3::Place::Session(sessions3::ServicePane {
                session: s.session,
                pane: s.pane,
                link: match s.link {
                    ServiceLink::ThisService => sessions3::ServiceLink::ThisService,
                    ServiceLink::OtherComputer => sessions3::ServiceLink::OtherComputer,
                    ServiceLink::OtherAccount => sessions3::ServiceLink::OtherAccount,
                },
                read_only: s.read_only,
                tmux: s.tmux,
            })),
        }
    }

    /// `sessions.open-in-session`.
    pub(crate) fn open_in_session(
        &mut self,
        session: u64,
        launch: r::Launch,
        cwd: Option<String>,
    ) -> R<u64> {
        if !self.headless() {
            return Err(Error::Unsupported(
                "opening panes in sessions from the application window is not available yet".into(),
            ));
        }
        if !self
            .shared
            .env
            .panes
            .sessions()
            .iter()
            .any(|s| s.id == session)
        {
            return Err(Error::Gone);
        }
        let (profile, argv) = match launch {
            r::Launch::Profile(p) => (Some(p), None),
            r::Launch::Argv(a) => (None, Some(a)),
        };
        // `CoreEvent::PaneOpened` and `OpenPane` name the session where the
        // GUI names a window (spec 16.1): one id space.
        <Self as terminal::Host>::open(
            self,
            terminal::OpenRequest {
                profile,
                argv,
                cwd,
                placement: terminal::Placement::NewTab,
                window: Some(session),
            },
        )
    }

    // ---------------------------------------------------- terminal2

    /// `terminal2.set-recording`.
    pub(crate) fn set_recording(&mut self, pane: u64, on: bool) -> R<()> {
        self.need(Capability::TerminalRecord)?;
        self.snapshot(pane)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = self.shared.env.tx.send(HostMsg::SetRecording {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
            pane,
            on,
            reply: tx,
        });
        let start = Instant::now();
        let r = rx.recv_timeout(OPEN_WAIT);
        self.extend(start.elapsed());
        match r {
            Ok(r) => {
                if r.is_ok() && on {
                    self.used_high("terminal.record", &pane.to_string());
                }
                r
            }
            Err(_) => Err(Error::Other("the plugin host did not answer".into())),
        }
    }

    /// `terminal2.subscribe`.
    pub(crate) fn t2_subscribe(&mut self, kinds: u8, panes: Option<Vec<u64>>) -> R<()> {
        if kinds & r::Kinds2::COMMAND_STARTED != 0 {
            self.need(Capability::TerminalCommands)?;
        }
        if kinds & r::Kinds2::RECORDING_RESIZED != 0 {
            self.need(Capability::TerminalRecord)?;
        }
        if kinds & r::Kinds2::CAPABILITY_USE != 0 {
            self.need(Capability::PluginsCapabilityLog)?;
        }
        if panes.as_ref().is_some_and(|p| p.len() > 1024) {
            return Err(Error::Invalid("at most 1024 panes".into()));
        }
        if kinds & r::Kinds2::CAPABILITY_USE != 0 {
            self.used_high("plugins.capability-log", "");
        }
        *lock(&self.shared.ext.t2) = T2Sub { kinds, panes };
        if kinds == 0 {
            lock(&self.shared.ext.t2_events).clear();
        }
        let _ = self.shared.env.tx.send(HostMsg::Subscribed {
            plugin: self.shared.id.clone(),
            generation: self.shared.generation,
        });
        Ok(())
    }
}

fn clip(s: &str) -> String {
    crate::sanitize::line(s, 64)
}

// ------------------------------------------------------------ component `Host` impls

impl events2::Host for PluginCtx {
    fn subscribe(&mut self, patterns: Vec<String>) -> R<()> {
        self.bus_subscribe(patterns)
    }

    fn emit(&mut self, name: String, data_json: String) -> R<String> {
        self.bus_emit(name, data_json)
    }
}

impl hooks::Host for PluginCtx {
    fn reply(&mut self, call_id: u64, reply: Vec<u8>) -> R<()> {
        self.hook_reply(call_id, reply)
    }

    fn release(&mut self, call_id: u64) {
        self.hook_release(call_id);
    }
}

impl channels::Host for PluginCtx {
    fn send(&mut self, chan: u64, data: Vec<u8>) -> R<()> {
        self.channel_send(chan, data)
    }

    fn close(&mut self, chan: u64) {
        self.channel_close(chan);
    }

    fn open(&mut self, session: u64, plugin: String, name: String) -> R<u64> {
        self.channel_open(session, plugin, name)
    }
}

impl sessions3::Host for PluginCtx {
    fn pane_place(&mut self, pane: u64) -> R<sessions3::Place> {
        PluginCtx::pane_place(self, pane)
    }
}

/// The wire shape of a place (the service RPC).
fn place_wire(p: sessions3::Place) -> crabitty_plugin_rpc::place::Place {
    use crabitty_plugin_rpc::place as w;
    match p {
        sessions3::Place::Here => w::Place::Here,
        sessions3::Place::Session(s) => w::Place::Session(w::ServicePane {
            session: s.session,
            pane: s.pane,
            link: match s.link {
                sessions3::ServiceLink::ThisService => w::ServiceLink::ThisService,
                sessions3::ServiceLink::OtherComputer => w::ServiceLink::OtherComputer,
                sessions3::ServiceLink::OtherAccount => w::ServiceLink::OtherAccount,
            },
            read_only: s.read_only,
            tmux: s.tmux,
        }),
    }
}

impl sessions::Host for PluginCtx {
    fn list_sessions(&mut self) -> R<Vec<sessions::SessionInfo>> {
        Ok(self
            .sessions_list()?
            .into_iter()
            .map(|s| sessions::SessionInfo {
                id: s.id,
                name: s.name,
                host: s.host,
                created: s.created,
                panes: s.panes,
                clients: s.clients,
            })
            .collect())
    }

    fn pane_info2(&mut self, pane: u64) -> R<sessions::PaneDetails> {
        PluginCtx::pane_info2(self, pane)
    }

    fn open_in_session(
        &mut self,
        session: u64,
        launch: sessions::Launch,
        cwd: Option<String>,
    ) -> R<u64> {
        let launch = match launch {
            sessions::Launch::Profile(p) => r::Launch::Profile(p),
            sessions::Launch::Argv(a) => r::Launch::Argv(a),
        };
        PluginCtx::open_in_session(self, session, launch, cwd)
    }
}

/// `terminal2.kinds` to [`r::Kinds2`] bits.
pub fn kinds2_bits(k: terminal2::Kinds) -> u8 {
    let mut b = 0;
    if k.contains(terminal2::Kinds::COMMAND_STARTED) {
        b |= r::Kinds2::COMMAND_STARTED;
    }
    if k.contains(terminal2::Kinds::RECORDING_RESIZED) {
        b |= r::Kinds2::RECORDING_RESIZED;
    }
    if k.contains(terminal2::Kinds::DETAILED_LOSS) {
        b |= r::Kinds2::DETAILED_LOSS;
    }
    if k.contains(terminal2::Kinds::CAPABILITY_USE) {
        b |= r::Kinds2::CAPABILITY_USE;
    }
    b
}

impl terminal2::Host for PluginCtx {
    fn set_recording(&mut self, pane: u64, on: bool) -> R<()> {
        PluginCtx::set_recording(self, pane, on)
    }

    fn subscribe(&mut self, kinds: terminal2::Kinds, panes: Option<Vec<u64>>) -> R<()> {
        self.t2_subscribe(kinds2_bits(kinds), panes)
    }
}

// ------------------------------------------------------------ service RPC

fn pane_info_wire(p: terminal::PaneInfo) -> r::PaneInfo {
    r::PaneInfo {
        id: p.id,
        tab: p.tab,
        window: p.window,
        title: p.title,
        cwd: p.cwd,
        foreground: p.foreground,
        profile: p.profile,
        rows: p.rows,
        cols: p.cols,
        focused: p.focused,
        integrated: p.integrated,
        opened_by_caller: p.opened_by_caller,
    }
}

fn run<A: Value, T: Value>(name: &str, args: &[u8], f: impl FnOnce(A) -> T) -> Response {
    match A::from_bytes(args) {
        Ok(a) => Response::Returned(f(a).to_bytes()),
        Err(e) => Response::Failed(format!("{name}: {e}")),
    }
}

/// Runs one API 1.1 host call of a service (`HOST_1_1` except
/// `net-connect.connect`, which the broker serves), or the API 1.4 one
/// (`plugin_rpc::place::names::HOST`). `None` when `name` is not one of
/// them.
pub fn dispatch(c: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use r::names as n;
    Some(match name {
        n::EVENTS2_SUBSCRIBE => run(name, args, |(p,): r::Events2SubscribeArgs| {
            c.bus_subscribe(p)
        }),
        n::EVENTS2_EMIT => run(name, args, |(k, d): r::Events2EmitArgs| c.bus_emit(k, d)),
        n::HOOKS_REPLY => run(name, args, |(id, b): r::HooksReplyArgs| {
            c.hook_reply(id, b.0)
        }),
        n::HOOKS_RELEASE => run(name, args, |(id,): r::HooksReleaseArgs| c.hook_release(id)),
        n::CHANNELS_SEND => run(name, args, |(ch, b): r::ChannelsSendArgs| {
            c.channel_send(ch, b.0)
        }),
        n::CHANNELS_CLOSE => run(name, args, |(ch,): r::ChannelsCloseArgs| {
            c.channel_close(ch)
        }),
        n::CHANNELS_OPEN => run(name, args, |(s, p, nm): r::ChannelsOpenArgs| {
            c.channel_open(s, p, nm)
        }),
        n::SESSIONS_LIST => run(name, args, |()| c.sessions_list()),
        n::SESSIONS_PANE_INFO2 => run(name, args, |(p,): r::PaneInfo2Args| {
            PluginCtx::pane_info2(c, p).map(|d| r::PaneDetails {
                info: pane_info_wire(d.info),
                session: d.session,
                host: d.host,
                pid: d.pid,
            })
        }),
        crabitty_plugin_rpc::place::names::PANE_PLACE => run(
            name,
            args,
            |(p,): crabitty_plugin_rpc::place::PanePlaceArgs| {
                PluginCtx::pane_place(c, p).map(place_wire)
            },
        ),
        n::SESSIONS_OPEN_IN_SESSION => run(name, args, |(s, l, cwd): r::OpenInSessionArgs| {
            PluginCtx::open_in_session(c, s, l, cwd)
        }),
        n::TERMINAL2_SET_RECORDING => run(name, args, |(p, on): r::SetRecordingArgs| {
            PluginCtx::set_recording(c, p, on)
        }),
        n::TERMINAL2_SUBSCRIBE => run(name, args, |(k, p): r::Terminal2SubscribeArgs| {
            c.t2_subscribe(k.0, p)
        }),
        _ => return None,
    })
}
