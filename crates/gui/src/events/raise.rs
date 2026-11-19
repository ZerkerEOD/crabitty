//! Local events as `notify` events (`docs/specs/remote-sessions.md` 12.1,
//! 12.2, 13.3): the same types, fields and limits as the daemon raises for
//! its panes (`sessiond::events::raise`), never more.
//!
//! - Program-controlled text (titles, working directory, OSC notification
//!   text, excerpts, plugin data) is clipped to 256 bytes and sanitised on
//!   entry, listed in the envelope's `untrusted` and sanitised again by
//!   the envelope ([`Event::normalized`]).
//! - `command.finished` only past `notify.long_command` (zero: never);
//!   its command text (at most 1 KiB) reaches a channel only through a
//!   rule with `include_command` (`Delivery::shown_event`).
//! - `bell`: at most one per pane in 5 s.
//! - `plugin:<id>/<name>`: the plugin's own namespace only, data a JSON
//!   object of at most 4 KiB with every field untrusted, no pane or tab.
//! - Local panes are in no session: `session` is absent and a trigger's
//!   `session_name` filter sees the empty name.

use std::collections::HashMap;
use std::time::Duration;

use crabitty_core::session::{LocalEvent, LocalEventKind};
use crabitty_notify::{
    Cooldowns, Event, EventKind, HostRef, Origin, PaneRef, TabRef, TriggerSet, sanitize,
};
use serde_json::{Map, Value};

/// At most one `bell` per pane in this period (12.2; the daemon's).
pub const BELL_INTERVAL: Duration = Duration::from_secs(5);
/// Untrusted text fields are clipped to this many bytes (12.1).
pub const TEXT_MAX: usize = 256;
/// Command text kept for `command.finished`, bytes (the daemon's).
pub const COMMAND_MAX: usize = 1024;
/// Largest plugin event data, bytes (12.2).
pub const PLUGIN_DATA_MAX: usize = 4096;
/// Panes whose last bell is remembered (bounded state).
const BELLS_MAX: usize = 4096;

/// Per-pane raising state.
#[derive(Debug, Default)]
pub struct Raiser {
    last_bell: HashMap<u64, u64>,
}

fn pane_event(
    host: &HostRef,
    e: &LocalEvent,
    kind: EventKind,
    data: Map<String, Value>,
    now_ms: u64,
) -> Event {
    let mut ev = Event::new(kind, Origin::Client, host.clone(), now_ms);
    ev.tab = e.tab.map(|t| TabRef {
        id: t.0,
        title: sanitize(&e.tab_title, TEXT_MAX),
    });
    ev.pane = Some(PaneRef {
        id: e.pane.0,
        title: sanitize(&e.pane_title, TEXT_MAX),
        cwd: e.cwd.as_ref().map(|c| sanitize(c, TEXT_MAX)),
        parked: e.parked,
    });
    ev.data = data;
    ev.untrusted = ev.untrusted_paths();
    ev
}

impl Raiser {
    /// The events a local event raises (`OutputLine` runs `triggers`; a
    /// `Plugin` event goes through [`plugin_event`]).
    pub fn raise(
        &mut self,
        host: &HostRef,
        e: &LocalEvent,
        long_command: Duration,
        triggers: &TriggerSet,
        cooldowns: &mut Cooldowns,
        now: std::time::SystemTime,
    ) -> Vec<Event> {
        let now_ms = super::ms(now);
        let mut d = Map::new();
        let kind = match &e.kind {
            LocalEventKind::PaneExited { exit_code, signal } => {
                d.insert(
                    "exit_code".into(),
                    exit_code.map_or(Value::Null, Value::from),
                );
                d.insert("signal".into(), signal.map_or(Value::Null, Value::from));
                d.insert("parked".into(), e.parked.into());
                self.last_bell.remove(&e.pane.0);
                EventKind::PaneExited
            }
            LocalEventKind::CommandFinished {
                exit_code,
                duration_ms,
                command,
            } => {
                let min = u64::try_from(long_command.as_millis()).unwrap_or(u64::MAX);
                if min == 0 || *duration_ms < min {
                    return Vec::new();
                }
                d.insert(
                    "exit_code".into(),
                    exit_code.map_or(Value::Null, Value::from),
                );
                d.insert("duration_ms".into(), (*duration_ms).into());
                d.insert("parked".into(), e.parked.into());
                if let Some(c) = command {
                    d.insert("command".into(), sanitize(c, COMMAND_MAX).into());
                }
                EventKind::CommandFinished
            }
            LocalEventKind::OutputLine(line) => {
                let mut out = Vec::new();
                for m in triggers.matches("", line) {
                    if !cooldowns.allow_trigger(
                        &m.trigger,
                        e.pane.0,
                        triggers.cooldown(&m.trigger),
                        now,
                    ) {
                        continue;
                    }
                    let mut d = Map::new();
                    d.insert("trigger".into(), m.trigger.into());
                    d.insert("excerpt".into(), m.excerpt.into());
                    out.push(pane_event(host, e, EventKind::OutputMatched, d, now_ms));
                }
                return out;
            }
            LocalEventKind::Activity { quiet_ms } => {
                d.insert("quiet_ms".into(), (*quiet_ms).into());
                EventKind::Activity
            }
            LocalEventKind::Silence { seconds } => {
                d.insert("seconds".into(), (*seconds).into());
                EventKind::Silence
            }
            LocalEventKind::Bell => {
                let interval = BELL_INTERVAL.as_millis() as u64;
                if self
                    .last_bell
                    .get(&e.pane.0)
                    .is_some_and(|t| now_ms >= *t && now_ms - *t < interval)
                {
                    return Vec::new();
                }
                if self.last_bell.len() >= BELLS_MAX {
                    self.last_bell.clear();
                }
                self.last_bell.insert(e.pane.0, now_ms);
                EventKind::Bell
            }
            LocalEventKind::OscNotify { title, body } => {
                d.insert("title".into(), sanitize(title, TEXT_MAX).into());
                d.insert("body".into(), sanitize(body, TEXT_MAX).into());
                EventKind::OscNotify
            }
            LocalEventKind::Plugin {
                plugin,
                name,
                data_json,
            } => {
                let ty = format!("plugin:{plugin}/{name}");
                return plugin_event(host, plugin, None, &ty, data_json, now_ms)
                    .into_iter()
                    .collect();
            }
        };
        vec![pane_event(host, e, kind, d, now_ms)]
    }

    /// A pane is gone.
    pub fn forget(&mut self, pane: u64) {
        self.last_bell.remove(&pane);
    }
}

/// The bus event of an `events2.emit` (spec 12.1, 12.2): type
/// `plugin:<id>/<name>` in the plugin's own namespace, origin
/// `plugin:<id>`, `data` the plugin's JSON object (at most 4 KiB) with
/// every field marked untrusted, no session, tab or pane. `None` when
/// anything does not fit. The same rules as the daemon's
/// `sessiond::plugins::plugin_event` (a test compares the two); the
/// plugin host checked them already.
pub fn plugin_event(
    host: &HostRef,
    plugin: &str,
    id: Option<&str>,
    event_type: &str,
    data_json: &str,
    time_ms: u64,
) -> Option<Event> {
    let name = event_type
        .strip_prefix("plugin:")?
        .strip_prefix(plugin)?
        .strip_prefix('/')?;
    if data_json.len() > PLUGIN_DATA_MAX {
        return None;
    }
    let Value::Object(data) = serde_json::from_str(data_json).ok()? else {
        return None;
    };
    let mut e = Event::new(
        EventKind::Plugin {
            id: plugin.to_owned(),
            name: name.to_owned(),
        },
        Origin::Plugin(plugin.to_owned()),
        host.clone(),
        time_ms,
    );
    if let Some(id) = id
        && id.len() == 26
        && id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        e.id = id.to_owned();
    }
    e.data = data;
    e.untrusted = e.untrusted_paths();
    Some(e)
}

/// `transport.lost` (12.2): `transport` (`local`, `ssh`, `tls`,
/// `broker`) and `host_alias` (the SSH alias, untrusted only in that the
/// user typed it).
pub fn transport_lost(host: &HostRef, transport: &str, alias: Option<&str>, now_ms: u64) -> Event {
    let mut e = Event::new(
        EventKind::TransportLost,
        Origin::Client,
        host.clone(),
        now_ms,
    );
    e.data
        .insert("transport".into(), sanitize(transport, 16).into());
    e.data.insert(
        "host_alias".into(),
        alias.map_or(Value::Null, |a| sanitize(a, TEXT_MAX).into()),
    );
    e.untrusted = e.untrusted_paths();
    e
}

/// `transport.restored` (12.2).
pub fn transport_restored(host: &HostRef, down_ms: u64, now_ms: u64) -> Event {
    let mut e = Event::new(
        EventKind::TransportRestored,
        Origin::Client,
        host.clone(),
        now_ms,
    );
    e.data.insert("down_ms".into(), down_ms.into());
    e.untrusted = e.untrusted_paths();
    e
}
