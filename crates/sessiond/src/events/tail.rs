//! `events tail` (spec 8.1, 12.3): a client subscribes with
//! `EventsSubscribe { filter }` (rule patterns of 13.1, at most 64; empty
//! unsubscribes); the bus hands every event to the actor as
//! [`EventsMsg::Notice`](crate::msg::EventsMsg::Notice) with its type and
//! 12.1 JSON, and the actor sends `EventNotice { json }` to each
//! subscribed connection whose [`TailFilter`] matches. Events are shown,
//! never evaluated, on the client (no double delivery). [`tail_line`]
//! renders the human form of `events tail` (without `--json`).

use crabitty_notify::{Event, EventKind, EventLimits, kind_is_valid, sanitize};

/// Most patterns (`EventsSubscribe`).
pub const MAX_PATTERNS: usize = 64;
/// Longest pattern, bytes.
pub const PATTERN_MAX: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pat {
    All,
    Prefix(String),
    Exact(String),
}

/// A subscription's filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TailFilter {
    pats: Vec<Pat>,
}

impl TailFilter {
    /// Parses the patterns: exact types, `*`, or a prefix ending in one
    /// trailing `*` after `.`, `plugin:` or `plugin:<id>/` (13.1).
    pub fn new(patterns: &[String]) -> Result<Self, String> {
        if patterns.len() > MAX_PATTERNS {
            return Err(format!("at most {MAX_PATTERNS} patterns"));
        }
        let mut pats = Vec::with_capacity(patterns.len());
        for p in patterns {
            if p.len() > PATTERN_MAX {
                return Err(format!("a pattern is longer than {PATTERN_MAX} bytes"));
            }
            let bad = || format!("`{}` is not an event type pattern", sanitize(p, 64));
            if p == "*" {
                pats.push(Pat::All);
            } else if let Some(pre) = p.strip_suffix('*') {
                let ok = !pre.contains('*')
                    && (pre.ends_with('.') || pre == "plugin:" || pre.ends_with('/'))
                    && pre.bytes().all(|b| b.is_ascii_graphic());
                if !ok {
                    return Err(bad());
                }
                pats.push(Pat::Prefix(pre.to_string()));
            } else {
                let k = EventKind::parse(p).filter(kind_is_valid).ok_or_else(bad)?;
                pats.push(Pat::Exact(k.as_type()));
            }
        }
        Ok(Self { pats })
    }

    /// Whether nothing is subscribed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pats.is_empty()
    }

    /// Whether an event of type `ty` passes. A quiet type (`shell.*`, one
    /// event for every prompt and command) passes only a pattern that
    /// names it, its exact type or `shell.*`: `*` asks for what it asked
    /// for before those types existed.
    #[must_use]
    pub fn matches(&self, ty: &str) -> bool {
        self.pats.iter().any(|p| match p {
            Pat::All => !EventKind::is_quiet_type(ty),
            Pat::Prefix(pre) => ty.starts_with(pre.as_str()),
            Pat::Exact(t) => t == ty,
        })
    }
}

/// One line of `events tail`: time, type, where, and the type's data, all
/// sanitised (program text cannot move the cursor or reorder the line).
/// `None` for JSON that is not a valid event.
#[must_use]
pub fn tail_line(json: &str) -> Option<String> {
    let e = Event::from_json(json, &EventLimits::default()).ok()?;
    let mut out = format!(
        "{} {}",
        crabitty_notify::format_rfc3339(e.time_ms),
        e.kind.as_type()
    );
    if let Some(s) = &e.session {
        out.push_str(&format!(" {}", s.name));
        if let Some(p) = &e.pane {
            out.push_str(&format!("/{}", p.id));
        }
    }
    out.push_str(&format!(" @{}", e.host.label));
    let mut keys: Vec<&String> = e.data.keys().collect();
    keys.sort();
    for k in keys {
        let v = match &e.data[k] {
            serde_json::Value::String(s) => sanitize(s, 256),
            other => other.to_string(),
        };
        out.push_str(&format!(" {k}={v}"));
    }
    Some(sanitize(&out, 4096))
}
