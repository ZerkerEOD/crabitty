//! The event envelope (spec 12.1, 12.2). [`EventKind`] is complete; the
//! JSON form is WP-NOTIFY's.

/// Every event type of spec 12.2.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventKind {
    /// `client.reattached`.
    ClientReattached,
    /// `client.detached`.
    ClientDetached,
    /// `transport.lost` (client-side).
    TransportLost,
    /// `transport.restored` (client-side).
    TransportRestored,
    /// `host.unreachable` (watcher, from a relay notice).
    HostUnreachable,
    /// `host.recovered` (watcher).
    HostRecovered,
    /// `session.created`.
    SessionCreated,
    /// `session.exited`.
    SessionExited,
    /// `pane.exited`.
    PaneExited,
    /// `command.finished`.
    CommandFinished,
    /// `output.matched`.
    OutputMatched,
    /// `activity`.
    Activity,
    /// `silence`.
    Silence,
    /// `bell`.
    Bell,
    /// `osc.notify`.
    OscNotify,
    /// `device.paired` (supporter-services 15: a device paired with this
    /// daemon).
    DevicePaired,
    /// `device.revoked` (supporter-services 4.4, 15; mobile spec 18.3: a
    /// device was removed from this daemon's registry by `DeviceRevoke` or
    /// its expiry).
    DeviceRevoked,
    /// `device.auth_failed` (supporter-services 6.3, 15; mobile spec 18.3:
    /// with the 10-minute access-log summary of failed authentications,
    /// never one event per attempt).
    DeviceAuthFailed,
    /// `service.grant_failed` (supporter-services 9.6, 15).
    ServiceGrantFailed,
    /// `service.ending` (supporter-services 9.8, 15: a service refused this
    /// daemon's subject; what it granted runs out).
    ServiceEnding,
    /// `sync.conflict` (supporter-services 11, 15: a synced file changed on
    /// two devices; this device's version was kept as a copy).
    SyncConflict,
    /// `device.left` (mobile spec 18.3: a paired device left the registry
    /// for itself with `DeviceLeave`).
    DeviceLeft,
    /// `shell.prompt`: the pane's shell reported a prompt after not being
    /// at one. Quiet ([`EventKind::QUIET`]).
    ShellPrompt,
    /// `shell.command_started`: the pane's shell reported the start of a
    /// command's output. Quiet.
    ShellCommandStarted,
    /// `shell.command_ended`: a command's record was closed. Quiet.
    ShellCommandEnded,
    /// `plugin:<id>/<name>`.
    Plugin {
        /// Plugin id.
        id: String,
        /// Event name within the plugin's namespace.
        name: String,
    },
}

impl EventKind {
    /// Every built-in kind (not `Plugin`), in spec 12.2's order.
    pub const BUILTIN: [Self; 22] = [
        Self::ClientReattached,
        Self::ClientDetached,
        Self::TransportLost,
        Self::TransportRestored,
        Self::HostUnreachable,
        Self::HostRecovered,
        Self::SessionCreated,
        Self::SessionExited,
        Self::PaneExited,
        Self::CommandFinished,
        Self::OutputMatched,
        Self::Activity,
        Self::Silence,
        Self::Bell,
        Self::OscNotify,
        Self::DevicePaired,
        Self::DeviceRevoked,
        Self::DeviceAuthFailed,
        Self::ServiceGrantFailed,
        Self::ServiceEnding,
        Self::SyncConflict,
        Self::DeviceLeft,
    ];

    /// The quiet kinds (session-control spec 3.1). They are raised for
    /// every prompt and command of a pane whose shell reports them, so
    /// they are in no rule's reach: a rule cannot name one, `*` in a rule
    /// does not match one, and none is written to the outbox or the event
    /// log. They go to live listeners that asked for them by name.
    ///
    /// What they carry comes from marks the pane's output held. Any
    /// program can print those marks, so a receiver treats the exit code,
    /// the command text and the event itself as a claim.
    pub const QUIET: [Self; 3] = [
        Self::ShellPrompt,
        Self::ShellCommandStarted,
        Self::ShellCommandEnded,
    ];

    /// The prefix every quiet type string starts with.
    pub const QUIET_PREFIX: &'static str = "shell.";

    /// Whether this kind is quiet.
    #[must_use]
    pub fn is_quiet(&self) -> bool {
        matches!(
            self,
            Self::ShellPrompt | Self::ShellCommandStarted | Self::ShellCommandEnded
        )
    }

    /// Whether `ty` is the type string of a quiet kind.
    #[must_use]
    pub fn is_quiet_type(ty: &str) -> bool {
        Self::QUIET.iter().any(|k| k.as_type() == ty)
    }

    /// The `type` string.
    #[must_use]
    pub fn as_type(&self) -> String {
        let s = match self {
            Self::ClientReattached => "client.reattached",
            Self::ClientDetached => "client.detached",
            Self::TransportLost => "transport.lost",
            Self::TransportRestored => "transport.restored",
            Self::HostUnreachable => "host.unreachable",
            Self::HostRecovered => "host.recovered",
            Self::SessionCreated => "session.created",
            Self::SessionExited => "session.exited",
            Self::PaneExited => "pane.exited",
            Self::CommandFinished => "command.finished",
            Self::OutputMatched => "output.matched",
            Self::Activity => "activity",
            Self::Silence => "silence",
            Self::Bell => "bell",
            Self::OscNotify => "osc.notify",
            Self::DevicePaired => "device.paired",
            Self::DeviceRevoked => "device.revoked",
            Self::DeviceAuthFailed => "device.auth_failed",
            Self::ServiceGrantFailed => "service.grant_failed",
            Self::ServiceEnding => "service.ending",
            Self::SyncConflict => "sync.conflict",
            Self::DeviceLeft => "device.left",
            Self::ShellPrompt => "shell.prompt",
            Self::ShellCommandStarted => "shell.command_started",
            Self::ShellCommandEnded => "shell.command_ended",
            Self::Plugin { id, name } => return format!("plugin:{id}/{name}"),
        };
        s.to_string()
    }

    /// Parses a `type` string. Plugin ids and names are checked loosely
    /// here (non-empty, at most 255 and 64 bytes, no `/` in the id, printable
    /// ASCII); WP-NOTIFY applies the plugin-id grammar.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        if let Some(rest) = s.strip_prefix("plugin:") {
            let (id, name) = rest.split_once('/')?;
            let ok = |v: &str, max: usize| {
                !v.is_empty() && v.len() <= max && v.bytes().all(|b| b.is_ascii_graphic())
            };
            return (ok(id, 255) && ok(name, 64) && !name.contains('/')).then(|| Self::Plugin {
                id: id.into(),
                name: name.into(),
            });
        }
        Self::BUILTIN
            .into_iter()
            .chain(Self::QUIET)
            .find(|k| k.as_type() == s)
    }
}

/// Who raised an event (spec 12.1 `origin`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The daemon.
    Daemon,
    /// A client (`transport.*`; the GUI for local panes).
    Client,
    /// A watcher, from a relay notice.
    Relay,
    /// A plugin (`plugin:<id>`).
    Plugin(String),
}

/// `host` of the envelope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HostRef {
    /// 16 lowercase hex digits.
    pub id: String,
    /// Label.
    pub label: String,
    /// Tags.
    pub tags: Vec<String>,
}

/// `session` of the envelope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionRef {
    /// Wire id.
    pub id: u64,
    /// Name.
    pub name: String,
}

/// `tab` of the envelope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TabRef {
    /// Wire id.
    pub id: u64,
    /// Title (untrusted).
    pub title: String,
}

/// `pane` of the envelope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PaneRef {
    /// Wire id.
    pub id: u64,
    /// Title (untrusted).
    pub title: String,
    /// Working directory (untrusted).
    pub cwd: Option<String>,
    /// Parked.
    pub parked: bool,
}

/// One event (spec 12.1): the same fields as its JSON form.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// 26-character ULID; the deduplication key everywhere.
    pub id: String,
    /// Type.
    pub kind: EventKind,
    /// Milliseconds since the Unix epoch (`time` is RFC 3339 in JSON).
    pub time_ms: u64,
    /// Origin.
    pub origin: Origin,
    /// Host.
    pub host: HostRef,
    /// Session.
    pub session: Option<SessionRef>,
    /// Tab.
    pub tab: Option<TabRef>,
    /// Pane.
    pub pane: Option<PaneRef>,
    /// Type-specific data (spec 12.2), a JSON object.
    pub data: serde_json::Map<String, serde_json::Value>,
    /// Paths of fields whose text a program controls.
    pub untrusted: Vec<String>,
}

/// Caps applied when parsing an event's JSON (relay payloads,
/// `events tail`, test channels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventLimits {
    /// Whole JSON text.
    pub max_bytes: usize,
    /// `data` of a plugin event.
    pub plugin_data_bytes: usize,
    /// An untrusted text field after sanitising.
    pub text_bytes: usize,
}

impl Default for EventLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 << 10,
            plugin_data_bytes: 4 << 10,
            text_bytes: 256,
        }
    }
}

/// Why an event's JSON was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventError {
    /// Not JSON, a missing or mistyped field, or over a cap.
    Invalid(String),
    /// A schema version this build does not read.
    Version(u64),
    /// Not implemented by this build (WP-0 skeleton).
    Unsupported,
}

impl std::fmt::Display for EventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => write!(f, "invalid event: {m}"),
            Self::Version(v) => write!(f, "event schema version {v} is not supported"),
            Self::Unsupported => f.write_str("event JSON is not implemented yet"),
        }
    }
}

impl std::error::Error for EventError {}

/// Most host tags kept (our choice).
pub const HOST_TAGS_MAX: usize = 32;
/// Longest host tag, bytes (our choice).
pub const HOST_TAG_BYTES: usize = 64;
/// Longest session name, host label, or trusted text field, bytes.
pub const NAME_BYTES: usize = 256;
/// Most entries of an incoming `untrusted` list.
const UNTRUSTED_MAX: usize = 64;
/// Deepest nesting of a plugin event's `data`.
const PLUGIN_DATA_DEPTH: usize = 16;

/// Whether `id` is a plugin id (plugins spec 5.2: reverse DNS, at least
/// three parts of `[a-z0-9][a-z0-9-]*`, 5 to 64 bytes).
#[must_use]
pub fn is_plugin_id(id: &str) -> bool {
    (5..=64).contains(&id.len())
        && id.split('.').count() >= 3
        && id.split('.').all(|p| {
            let b = p.as_bytes();
            !b.is_empty()
                && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
                && b.iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        })
}

/// Whether `k` is a well-formed kind: built in, or a plugin kind whose id
/// follows the plugin-id grammar.
#[must_use]
pub fn kind_is_valid(k: &EventKind) -> bool {
    match k {
        EventKind::Plugin { id, name } => {
            is_plugin_id(id)
                && !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && b != b'/' && b != b'*')
        }
        _ => true,
    }
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitises program-controlled text (spec 12.1): line breaks and other
/// whitespace control characters become spaces, every other control
/// character and every bidirectional formatting character is removed, and
/// the result is clipped to `max` bytes at a character boundary.
/// Idempotent.
#[must_use]
pub fn sanitize(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    for c in s.chars() {
        let c = if c.is_control() {
            if c.is_whitespace() { ' ' } else { continue }
        } else if is_bidi_control(c) {
            continue;
        } else {
            c
        };
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// Sanitises every string (and object key) of a JSON value.
fn sanitize_value(v: &mut serde_json::Value, max: usize) {
    match v {
        serde_json::Value::String(s) => *s = sanitize(s, max),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| sanitize_value(x, max)),
        serde_json::Value::Object(o) => {
            let old = std::mem::take(o);
            for (k, mut x) in old {
                sanitize_value(&mut x, max);
                o.insert(sanitize(&k, max), x);
            }
        }
        _ => {}
    }
}

fn depth(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
        serde_json::Value::Object(o) => 1 + o.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// The JSON type a known `data` field of a built-in kind must have.
#[derive(Clone, Copy)]
enum Ty {
    Str,
    Bool,
    /// An integer or `null`.
    IntOrNull,
    /// A non-negative integer.
    Uint,
}

/// Known `data` fields of spec 12.2 and their types; unknown fields are
/// kept (a type's `data` gains fields only).
fn data_schema(k: &EventKind) -> &'static [(&'static str, Ty)] {
    use Ty::{Bool, IntOrNull, Str, Uint};
    match k {
        EventKind::ClientReattached => &[("client_kind", Str), ("role", Str), ("transport", Str)],
        EventKind::ClientDetached => &[("client_kind", Str), ("reason", Str)],
        EventKind::TransportLost => &[("transport", Str), ("host_alias", Str)],
        EventKind::TransportRestored | EventKind::HostRecovered => &[("down_ms", Uint)],
        EventKind::HostUnreachable => &[("deadline_s", Uint)],
        EventKind::SessionCreated => &[("resurrected", Bool)],
        EventKind::SessionExited => &[("reason", Str)],
        EventKind::PaneExited => &[
            ("exit_code", IntOrNull),
            ("signal", IntOrNull),
            ("parked", Bool),
        ],
        EventKind::CommandFinished => &[
            ("exit_code", IntOrNull),
            ("duration_ms", Uint),
            ("command", Str),
            ("parked", Bool),
        ],
        EventKind::OutputMatched => &[("trigger", Str), ("excerpt", Str)],
        EventKind::Activity => &[("quiet_ms", Uint)],
        EventKind::Silence => &[("seconds", Uint)],
        EventKind::OscNotify => &[("title", Str), ("body", Str)],
        // Supporter-services 15 (J3).
        EventKind::DevicePaired => &[("name", Str), ("platform", Str), ("role", Str)],
        // Mobile spec 18.3.
        EventKind::DeviceRevoked => &[("key_id", Str), ("name", Str), ("by", Str)],
        EventKind::DeviceAuthFailed => &[("path", Str), ("count", Uint), ("window_s", Uint)],
        EventKind::ServiceGrantFailed => &[("service", Str), ("reason", Str)],
        EventKind::ServiceEnding => &[("service", Str), ("ends_ms", Uint)],
        EventKind::SyncConflict => &[("file", Str), ("copy", Str)],
        // Mobile spec 18.3.
        EventKind::DeviceLeft => &[("key_id", Str), ("name", Str)],
        // Session-control spec 3.2. `dropped`: events of this pane that
        // were over the rate since the last one delivered (3.3).
        EventKind::ShellPrompt => &[("after", IntOrNull), ("dropped", Uint)],
        EventKind::ShellCommandStarted => &[
            ("record", Uint),
            ("command", Str),
            ("started_ms", Uint),
            ("dropped", Uint),
        ],
        EventKind::ShellCommandEnded => &[
            ("record", Uint),
            ("end", Str),
            ("exit_code", IntOrNull),
            ("duration_ms", Uint),
            ("alt_screen", Bool),
            ("command", Str),
            ("dropped", Uint),
        ],
        EventKind::Bell | EventKind::Plugin { .. } => &[],
    }
}

/// `data` fields a program controls, per kind (spec 12.2).
fn untrusted_data(k: &EventKind) -> &'static [&'static str] {
    match k {
        EventKind::OutputMatched => &["excerpt"],
        EventKind::OscNotify => &["title", "body"],
        EventKind::CommandFinished
        | EventKind::ShellCommandStarted
        | EventKind::ShellCommandEnded => &["command"],
        // Supporter-services 15: the device name and a service's reason.
        EventKind::DevicePaired | EventKind::DeviceRevoked | EventKind::DeviceLeft => &["name"],
        EventKind::ServiceGrantFailed => &["reason"],
        _ => &[],
    }
}

/// Crockford's base 32 alphabet (ULID).
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Whether `s` is a canonical ULID: 26 upper-case Crockford characters,
/// the first at most `7` (128 bits).
#[must_use]
pub fn is_ulid(s: &str) -> bool {
    s.len() == 26 && s.as_bytes()[0] <= b'7' && s.bytes().all(|b| CROCKFORD.contains(&b))
}

fn random_bytes() -> [u8; 10] {
    let mut r = [0u8; 10];
    if getrandom::getrandom(&mut r).is_err() {
        // Never expected; fall back to the standard library's per-process
        // random hash keys so ids stay unique.
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64),
        );
        let a = h.finish().to_le_bytes();
        h.write_u8(1);
        let b = h.finish().to_le_bytes();
        r[..8].copy_from_slice(&a);
        r[8..].copy_from_slice(&b[..2]);
    }
    r
}

/// A new ULID: 48 bits of `time_ms` then 80 random bits (spec 12.1).
#[must_use]
pub fn new_ulid(time_ms: u64) -> String {
    let r = random_bytes();
    let mut v: u128 = u128::from(time_ms & ((1 << 48) - 1)) << 80;
    for (i, b) in r.iter().enumerate() {
        v |= u128::from(*b) << (8 * (9 - i));
    }
    (0..26)
        .map(|i| char::from(CROCKFORD[((v >> (5 * (25 - i))) & 31) as usize]))
        .collect()
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Daemon => f.write_str("daemon"),
            Self::Client => f.write_str("client"),
            Self::Relay => f.write_str("relay"),
            Self::Plugin(id) => write!(f, "plugin:{id}"),
        }
    }
}

impl Origin {
    /// Parses `daemon`, `client`, `relay` or `plugin:<plugin id>`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "daemon" => Some(Self::Daemon),
            "client" => Some(Self::Client),
            "relay" => Some(Self::Relay),
            _ => s
                .strip_prefix("plugin:")
                .filter(|id| is_plugin_id(id))
                .map(|id| Self::Plugin(id.into())),
        }
    }
}

fn invalid(m: impl Into<String>) -> EventError {
    EventError::Invalid(m.into())
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

type Obj = serde_json::Map<String, serde_json::Value>;

fn obj<'a>(o: &'a Obj, k: &str) -> Result<&'a Obj, EventError> {
    o.get(k)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| invalid(format!("`{k}` must be an object")))
}

fn opt_obj<'a>(o: &'a Obj, k: &str) -> Result<Option<&'a Obj>, EventError> {
    match o.get(k) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(x)) => Ok(Some(x)),
        Some(_) => Err(invalid(format!("`{k}` must be an object"))),
    }
}

fn get_str<'a>(o: &'a Obj, k: &str, path: &str) -> Result<&'a str, EventError> {
    o.get(k)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid(format!("`{path}` must be a string")))
}

fn get_u64(o: &Obj, k: &str, path: &str) -> Result<u64, EventError> {
    o.get(k)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid(format!("`{path}` must be a non-negative integer")))
}

impl Event {
    /// A new event with a fresh id, no session, tab or pane and empty
    /// `data` (the raiser fills them; [`Event::to_json`] sanitises).
    #[must_use]
    pub fn new(kind: EventKind, origin: Origin, host: HostRef, time_ms: u64) -> Self {
        Self {
            id: new_ulid(time_ms),
            kind,
            time_ms: time_ms.min(crate::time::MAX_TIME_MS),
            origin,
            host,
            session: None,
            tab: None,
            pane: None,
            data: serde_json::Map::new(),
            untrusted: Vec::new(),
        }
    }

    /// The canonical `untrusted` paths of this event: the pane's title
    /// and working directory, the tab's title, the kind's
    /// program-controlled `data` fields (12.2), all of `data` for a
    /// plugin event, plus any other well-formed path already listed (a
    /// newer sender may mark more fields).
    #[must_use]
    pub fn untrusted_paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(p) = &self.pane {
            out.push("pane.title".to_string());
            if p.cwd.is_some() {
                out.push("pane.cwd".into());
            }
        }
        if self.tab.is_some() {
            out.push("tab.title".into());
        }
        if matches!(self.kind, EventKind::Plugin { .. }) {
            out.push("data".into());
        } else {
            for k in untrusted_data(&self.kind) {
                if self.data.contains_key(*k) {
                    out.push(format!("data.{k}"));
                }
            }
        }
        for p in self.untrusted.iter().take(UNTRUSTED_MAX) {
            let known = match p.split_once('.') {
                Some(("data", k)) => self.data.contains_key(k) && !k.is_empty(),
                _ => matches!(p.as_str(), "session.name" | "host.label") || p == "data",
            };
            if known && !out.contains(p) {
                out.push(p.clone());
            }
        }
        out
    }

    /// This event with every text field sanitised and capped (untrusted
    /// fields to `l.text_bytes`, spec 12.1) and the canonical `untrusted`
    /// list. A plugin event's `data` over `l.plugin_data_bytes` becomes
    /// `{"truncated": true}`.
    #[must_use]
    pub fn normalized(&self, l: &EventLimits) -> Self {
        let mut e = self.clone();
        e.time_ms = e.time_ms.min(crate::time::MAX_TIME_MS);
        e.host.label = sanitize(&e.host.label, NAME_BYTES);
        e.host.tags.truncate(HOST_TAGS_MAX);
        for t in &mut e.host.tags {
            *t = sanitize(t, HOST_TAG_BYTES);
        }
        if let Some(s) = &mut e.session {
            s.name = sanitize(&s.name, NAME_BYTES);
        }
        if let Some(t) = &mut e.tab {
            t.title = sanitize(&t.title, l.text_bytes);
        }
        if let Some(p) = &mut e.pane {
            p.title = sanitize(&p.title, l.text_bytes);
            p.cwd = p.cwd.as_ref().map(|c| sanitize(c, l.text_bytes));
        }
        e.untrusted = e.untrusted_paths();
        if matches!(e.kind, EventKind::Plugin { .. }) {
            let mut v = serde_json::Value::Object(std::mem::take(&mut e.data));
            sanitize_value(&mut v, l.text_bytes);
            let fits = depth(&v) <= PLUGIN_DATA_DEPTH
                && serde_json::to_string(&v).is_ok_and(|s| s.len() <= l.plugin_data_bytes);
            e.data = match v {
                serde_json::Value::Object(o) if fits => o,
                _ => {
                    let mut o = serde_json::Map::new();
                    o.insert("truncated".into(), true.into());
                    o
                }
            };
        } else {
            let all = e.untrusted.iter().any(|p| p == "data");
            for (k, v) in &mut e.data {
                let cap = if all
                    || e.untrusted
                        .iter()
                        .any(|p| p.strip_prefix("data.") == Some(k))
                {
                    l.text_bytes
                } else {
                    NAME_BYTES * 4
                };
                sanitize_value(v, cap);
            }
        }
        e
    }

    /// The stable JSON form (spec 12.1): compact, keys in the order of
    /// the spec's example (`data` keys sorted), absent `session`, `tab`,
    /// `pane` and `pane.cwd` left out, every text field sanitised (the
    /// default [`EventLimits`]).
    #[must_use]
    pub fn to_json(&self) -> String {
        let e = self.normalized(&EventLimits::default());
        let mut s = String::with_capacity(512);
        s.push_str(&format!(
            "{{\"v\":{},\"id\":{},\"type\":{},\"time\":\"{}\",\"origin\":{}",
            crate::EVENT_SCHEMA_VERSION,
            json_str(&e.id),
            json_str(&e.kind.as_type()),
            crate::time::format_rfc3339(e.time_ms),
            json_str(&e.origin.to_string()),
        ));
        let tags: Vec<String> = e.host.tags.iter().map(|t| json_str(t)).collect();
        s.push_str(&format!(
            ",\"host\":{{\"id\":{},\"label\":{},\"tags\":[{}]}}",
            json_str(&e.host.id),
            json_str(&e.host.label),
            tags.join(",")
        ));
        if let Some(x) = &e.session {
            s.push_str(&format!(
                ",\"session\":{{\"id\":{},\"name\":{}}}",
                x.id,
                json_str(&x.name)
            ));
        }
        if let Some(x) = &e.tab {
            s.push_str(&format!(
                ",\"tab\":{{\"id\":{},\"title\":{}}}",
                x.id,
                json_str(&x.title)
            ));
        }
        if let Some(x) = &e.pane {
            s.push_str(&format!(
                ",\"pane\":{{\"id\":{},\"title\":{}",
                x.id,
                json_str(&x.title)
            ));
            if let Some(c) = &x.cwd {
                s.push_str(&format!(",\"cwd\":{}", json_str(c)));
            }
            s.push_str(&format!(",\"parked\":{}}}", x.parked));
        }
        let mut keys: Vec<&String> = e.data.keys().collect();
        keys.sort();
        let fields: Vec<String> = keys
            .iter()
            .map(|k| {
                format!(
                    "{}:{}",
                    json_str(k),
                    serde_json::to_string(&e.data[*k]).unwrap_or_else(|_| "null".into())
                )
            })
            .collect();
        s.push_str(&format!(",\"data\":{{{}}}", fields.join(",")));
        let un: Vec<String> = e.untrusted.iter().map(|u| json_str(u)).collect();
        s.push_str(&format!(",\"untrusted\":[{}]}}", un.join(",")));
        s
    }

    /// Parses and checks an event's JSON: every envelope field present and
    /// typed (`session`, `tab`, `pane` and `pane.cwd` may be absent or
    /// `null`), the id a ULID, the type known (a plugin type with a valid
    /// plugin id), `time` RFC 3339, known `data` fields typed, the text
    /// sanitised and capped and `untrusted` recomputed. Unknown fields are
    /// ignored (12.1 versioning).
    pub fn from_json(s: &str, l: &EventLimits) -> Result<Self, EventError> {
        if s.len() > l.max_bytes {
            return Err(invalid(format!("longer than {} bytes", l.max_bytes)));
        }
        let v: serde_json::Value =
            serde_json::from_str(s).map_err(|e| invalid(format!("not JSON: {e}")))?;
        let o = v.as_object().ok_or_else(|| invalid("not an object"))?;
        let ver = o
            .get("v")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| invalid("`v` must be a non-negative integer"))?;
        if ver != u64::from(crate::EVENT_SCHEMA_VERSION) {
            return Err(EventError::Version(ver));
        }
        let id = get_str(o, "id", "id")?;
        if !is_ulid(id) {
            return Err(invalid("`id` is not a ULID"));
        }
        let kind = EventKind::parse(get_str(o, "type", "type")?)
            .filter(kind_is_valid)
            .ok_or_else(|| invalid("unknown `type`"))?;
        let time_ms = crate::time::parse_rfc3339(get_str(o, "time", "time")?)
            .ok_or_else(|| invalid("`time` is not an RFC 3339 date-time"))?;
        let origin = Origin::parse(get_str(o, "origin", "origin")?)
            .ok_or_else(|| invalid("bad `origin`"))?;

        let h = obj(o, "host")?;
        let host_id = get_str(h, "id", "host.id")?;
        if host_id.len() != 16
            || !host_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid("`host.id` must be 16 lowercase hex digits"));
        }
        let tags = h
            .get("tags")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| invalid("`host.tags` must be an array"))?;
        if tags.len() > HOST_TAGS_MAX {
            return Err(invalid("too many `host.tags`"));
        }
        let tags = tags
            .iter()
            .map(|t| {
                t.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid("`host.tags` must hold strings"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let host = HostRef {
            id: host_id.into(),
            label: get_str(h, "label", "host.label")?.into(),
            tags,
        };
        let session = opt_obj(o, "session")?
            .map(|x| {
                Ok::<_, EventError>(SessionRef {
                    id: get_u64(x, "id", "session.id")?,
                    name: get_str(x, "name", "session.name")?.into(),
                })
            })
            .transpose()?;
        let tab = opt_obj(o, "tab")?
            .map(|x| {
                Ok::<_, EventError>(TabRef {
                    id: get_u64(x, "id", "tab.id")?,
                    title: get_str(x, "title", "tab.title")?.into(),
                })
            })
            .transpose()?;
        let pane = opt_obj(o, "pane")?
            .map(|x| {
                let cwd = match x.get("cwd") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(c)) => Some(c.clone()),
                    Some(_) => return Err(invalid("`pane.cwd` must be a string")),
                };
                Ok(PaneRef {
                    id: get_u64(x, "id", "pane.id")?,
                    title: get_str(x, "title", "pane.title")?.into(),
                    cwd,
                    parked: x
                        .get("parked")
                        .and_then(serde_json::Value::as_bool)
                        .ok_or_else(|| invalid("`pane.parked` must be a boolean"))?,
                })
            })
            .transpose()?;
        let data = obj(o, "data")?.clone();
        if matches!(kind, EventKind::Plugin { .. }) {
            let raw = serde_json::to_string(&data).map_err(|e| invalid(e.to_string()))?;
            if raw.len() > l.plugin_data_bytes {
                return Err(invalid(format!(
                    "plugin `data` longer than {} bytes",
                    l.plugin_data_bytes
                )));
            }
            if depth(&serde_json::Value::Object(data.clone())) > PLUGIN_DATA_DEPTH {
                return Err(invalid("plugin `data` nested too deeply"));
            }
        }
        for (k, ty) in data_schema(&kind) {
            let Some(v) = data.get(*k) else { continue };
            let ok = match ty {
                Ty::Str => v.is_string(),
                Ty::Bool => v.is_boolean(),
                Ty::IntOrNull => v.is_null() || v.is_i64() || v.is_u64(),
                Ty::Uint => v.is_u64(),
            };
            if !ok {
                return Err(invalid(format!("`data.{k}` has the wrong type")));
            }
        }
        let untrusted = match o.get("untrusted") {
            Some(serde_json::Value::Array(a)) if a.len() <= UNTRUSTED_MAX => a
                .iter()
                .map(|x| {
                    x.as_str()
                        .filter(|p| p.len() <= 128)
                        .map(str::to_string)
                        .ok_or_else(|| invalid("`untrusted` must hold short strings"))
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(invalid("`untrusted` must be an array of at most 64 paths")),
        };
        let e = Self {
            id: id.into(),
            kind,
            time_ms,
            origin,
            host,
            session,
            tab,
            pane,
            data,
            untrusted,
        };
        Ok(e.normalized(l))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_their_type_strings() {
        for k in EventKind::BUILTIN.into_iter().chain(EventKind::QUIET) {
            assert_eq!(EventKind::parse(&k.as_type()), Some(k));
        }
        let p = EventKind::Plugin {
            id: "io.example.agents".into(),
            name: "waiting".into(),
        };
        assert_eq!(p.as_type(), "plugin:io.example.agents/waiting");
        assert_eq!(EventKind::parse(&p.as_type()), Some(p));
        for bad in [
            "",
            "bell.x",
            "plugin:",
            "plugin:a",
            "plugin:/x",
            "plugin:a/",
            "plugin:a/b/c",
        ] {
            assert_eq!(EventKind::parse(bad), None, "{bad}");
        }
    }
}
