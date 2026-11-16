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
    pub const BUILTIN: [Self; 15] = [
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
    ];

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
        Self::BUILTIN.into_iter().find(|k| k.as_type() == s)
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

impl Event {
    /// The stable JSON form (spec 12.1).
    ///
    /// WP-0 skeleton: an empty string (WP-NOTIFY).
    #[must_use]
    pub fn to_json(&self) -> String {
        String::new()
    }

    /// Parses and checks an event's JSON.
    ///
    /// WP-0 skeleton: refused (WP-NOTIFY).
    pub fn from_json(s: &str, l: &EventLimits) -> Result<Self, EventError> {
        let _ = (s, l);
        Err(EventError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_their_type_strings() {
        for k in EventKind::BUILTIN {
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
