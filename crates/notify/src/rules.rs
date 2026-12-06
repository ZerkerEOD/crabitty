//! Rules (spec 13.1, 13.2), channels' configuration (14.1) and cooldowns.
//!
//! `[notify]`'s `rule`, `channel` and `trigger` arrays arrive as a raw
//! `toml::Table` (spec 21). [`RuleSet::load`] parses them strictly: an
//! entry with an unknown key, a mistyped value or a limit exceeded is
//! reported and left out (a misspelt condition must not silently match
//! everything); a rule naming an unknown channel is kept and reported.
//! Evaluation is data-driven (no expressions, owner spec 5.4), bounded by
//! the limits of 13.2, and takes its clock and time zone from the caller.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::event::kind_is_valid;
use crate::glob::Glob;
use crate::time::{Zone, weekday};
use crate::triggers::TriggerSet;
use crate::{Delivery, Event, EventKind, Template};

/// Most rules (spec 13.2).
pub const MAX_RULES: usize = 256;
/// Most conditions in one rule, over `any`, `all` and `none` (13.2).
pub const MAX_CONDITIONS: usize = 32;
/// Most event patterns in one rule (13.2).
pub const MAX_PATTERNS: usize = 64;
/// Most channels (13.2), and most channels one rule names.
pub const MAX_CHANNELS: usize = 64;
/// Longest rule, channel or trigger name, bytes (our choice).
pub const NAME_MAX: usize = 64;
/// Longest cooldown (13.1).
pub const MAX_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
/// Most diagnostics one load reports (the rest are counted).
const MAX_DIAGNOSTICS: usize = 64;
/// Most cooldown entries kept (our choice; expired ones are pruned first).
const MAX_COOLDOWN_ENTRIES: usize = 4096;
/// Prefix of the built-in default rules' names (users may not use it).
pub const BUILTIN_PREFIX: &str = "builtin:";
/// The channels that exist without a `[[notify.channel]]` entry, each of
/// the kind of its name: the desktop's notifications, the event log, and
/// pushes to paired devices. A configured channel of the same name
/// replaces the built-in one.
pub const BUILTIN_CHANNELS: [&str; 3] = ["desktop", "log", "push"];
/// The channel kind of the email notifications that were removed.
pub const REMOVED_EMAIL_KIND: &str = "email";
/// What a channel of the removed kind `email` is told (one sentence; it
/// names every kind a person can choose instead).
pub const REMOVED_EMAIL: &str = "Email notifications were removed, so this channel sends nothing; \
     the channel kinds that exist are desktop, log and push, and ntfy, gotify, pushover, matrix, \
     discord, slack, telegram and webhook from the bundled Notification Channels plugin.";

/// What the daemon (or the GUI, for local panes) knows when an event is
/// evaluated (spec 12.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Facts {
    /// A following read-write client is focused and shows the pane.
    pub session_focused: bool,
    /// Some client shows the pane.
    pub pane_visible: bool,
    /// A client is attached to the event's session.
    pub client_attached: bool,
    /// A client is connected to this daemon.
    pub app_running: bool,
    /// Minimum idle minutes over attached clients; `None`: infinite (none
    /// attached).
    pub idle_minutes: Option<u32>,
}

/// A problem found while loading rules (shown in the settings screen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// The rule, channel or trigger it concerns (its `name`), if any.
    pub item: Option<String>,
    /// What is wrong.
    pub message: String,
}

/// Collects diagnostics up to [`MAX_DIAGNOSTICS`].
#[derive(Default)]
pub(crate) struct Diags {
    list: Vec<Diagnostic>,
    more: usize,
}

impl Diags {
    pub(crate) fn push(&mut self, item: Option<&str>, message: impl Into<String>) {
        if self.list.len() < MAX_DIAGNOSTICS {
            self.list.push(Diagnostic {
                item: item.map(str::to_string),
                message: message.into(),
            });
        } else {
            self.more += 1;
        }
    }
    pub(crate) fn finish(mut self) -> Vec<Diagnostic> {
        if self.more > 0 {
            self.list.push(Diagnostic {
                item: None,
                message: format!("{} more problems not shown", self.more),
            });
        }
        self.list
    }
}

/// Parses `"30s"`, `"5m"`, `"1h30m"`, `"250ms"`, `"2d"` (units `ms`, `s`,
/// `m`, `h`, `d`; at most 8 groups; at most 7 days).
#[must_use]
pub fn parse_duration(s: &str) -> Option<Duration> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 32 {
        return None;
    }
    let (mut i, mut total, mut groups) = (0, 0u64, 0);
    while i < b.len() {
        let start = i;
        let mut n = 0u64;
        while i < b.len() && b[i].is_ascii_digit() {
            n = n.checked_mul(10)?.checked_add(u64::from(b[i] - b'0'))?;
            i += 1;
        }
        if i == start || i - start > 9 {
            return None;
        }
        let unit_ms = if b[i..].starts_with(b"ms") {
            i += 2;
            1
        } else {
            let u = *b.get(i)?;
            i += 1;
            match u {
                b's' => 1000,
                b'm' => 60_000,
                b'h' => 3_600_000,
                b'd' => 86_400_000,
                _ => return None,
            }
        };
        total = total.checked_add(n.checked_mul(unit_ms)?)?;
        groups += 1;
        if groups > 8 {
            return None;
        }
    }
    (total <= 7 * 86_400_000).then(|| Duration::from_millis(total))
}

/// A channel's token bucket (spec 14.3: default 30 per hour, burst 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    /// Tokens added per `per`.
    pub count: u32,
    /// The refill period.
    pub per: Duration,
    /// Bucket size.
    pub burst: u32,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            count: 30,
            per: Duration::from_secs(3600),
            burst: 10,
        }
    }
}

impl RateLimit {
    /// Parses `"<n>/<unit>"` or `"<n>/<duration>"` (`"30/h"`, `"5/10m"`),
    /// `n` 1 to 10 000; the burst is the default's.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let (n, per) = s.split_once('/')?;
        if n.is_empty() || n.len() > 5 || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let count: u32 = n.parse().ok()?;
        let per = match per {
            "s" => Duration::from_secs(1),
            "m" => Duration::from_secs(60),
            "h" => Duration::from_secs(3600),
            "d" => Duration::from_secs(86_400),
            p => parse_duration(p)?,
        };
        ((1..=10_000).contains(&count) && per >= Duration::from_secs(1)).then_some(Self {
            count,
            per,
            burst: Self::default().burst,
        })
    }
}

/// One `[[notify.channel]]` (spec 14.1), or a built-in one.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelSpec {
    /// Name rules refer to.
    pub name: String,
    /// `desktop`, `log`, `push`, `test` or a plugin's channel kind.
    pub kind: String,
    /// Name of the secret in the secret store (never the value).
    pub secret: Option<String>,
    /// Token bucket.
    pub rate_limit: RateLimit,
    /// Rendering.
    pub template: Template,
    /// Kind-specific options, validated by the providing plugin.
    pub options: toml::Table,
    /// Per-channel private-address exception (14.1).
    pub allow_private: bool,
    /// Built in (not from the configuration).
    pub builtin: bool,
}

impl ChannelSpec {
    fn builtin(name: &str) -> Self {
        Self {
            name: name.into(),
            kind: name.into(),
            secret: None,
            rate_limit: RateLimit::default(),
            template: Template::Short,
            options: toml::Table::new(),
            allow_private: false,
            builtin: true,
        }
    }
}

/// An `events` entry (13.1).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pattern {
    Exact(String),
    /// `command.*`, `plugin:<id>/*`, `plugin:*`: the prefix including its
    /// separator.
    Prefix(String),
    All,
}

impl Pattern {
    fn parse(s: &str) -> Option<Self> {
        if s == "*" {
            return Some(Self::All);
        }
        if let Some(p) = s.strip_suffix('*') {
            if p.contains('*') {
                return None;
            }
            if p == "plugin:" {
                return Some(Self::Prefix(p.into()));
            }
            if let Some(id) = p.strip_prefix("plugin:").and_then(|r| r.strip_suffix('/')) {
                return crate::event::is_plugin_id(id).then(|| Self::Prefix(p.into()));
            }
            let known = p.ends_with('.')
                && EventKind::BUILTIN
                    .iter()
                    .any(|k| k.as_type().starts_with(p));
            return known.then(|| Self::Prefix(p.into()));
        }
        // A quiet type is no pattern: rules never see those events.
        EventKind::parse(s)
            .filter(|k| kind_is_valid(k) && !k.is_quiet())
            .map(|k| Self::Exact(k.as_type()))
    }

    /// Whether the pattern matches the event type `ty`. No pattern matches
    /// a quiet type, `*` included.
    fn matches(&self, ty: &str) -> bool {
        if EventKind::is_quiet_type(ty) {
            return false;
        }
        match self {
            Self::Exact(s) => s == ty,
            Self::Prefix(p) => ty.starts_with(p.as_str()),
            Self::All => true,
        }
    }
}

/// `time_window = { from, to, days, tz }`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TimeWindow {
    /// Minutes after midnight.
    from: u32,
    to: u32,
    /// Bit `d` set: weekday `d` (0 Sunday) allowed; 0: every day.
    days: u8,
    utc: bool,
}

impl TimeWindow {
    /// Whether the local instant `local_s` (seconds since the epoch in
    /// local wall-clock time) is inside. A window that wraps past
    /// midnight belongs to the day it started on; `from == to` is the
    /// whole day.
    fn holds(&self, local_s: i64) -> bool {
        let day = local_s.div_euclid(86_400);
        let minute = (local_s.rem_euclid(86_400) / 60) as u32;
        let start_day = if self.from < self.to {
            (self.from..self.to).contains(&minute).then_some(day)
        } else if self.from == self.to || minute >= self.from {
            Some(day)
        } else if minute < self.to {
            Some(day - 1)
        } else {
            None
        };
        start_day.is_some_and(|d| self.days == 0 || self.days & (1 << weekday(d)) != 0)
    }
}

/// One condition (13.1).
#[derive(Clone, Debug, PartialEq)]
enum Cond {
    SessionFocused(bool),
    PaneVisible(bool),
    ClientAttached(bool),
    AppRunning(bool),
    IdleMinutesGte(u32),
    HostTag(Glob),
    HostLabel(Glob),
    SessionName(Glob),
    TimeWindow(TimeWindow),
    ExitCodeEq(i64),
    ExitCodeNe(i64),
    ExitCodeIn(Vec<i64>),
    DurationGte(u64),
    Parked(bool),
    Origin(Glob),
    Data { key: String, equals: String },
}

/// What a condition sees.
struct Ctx<'a> {
    e: &'a Event,
    f: &'a Facts,
    /// Seconds since the epoch, UTC and local.
    utc_s: i64,
    local_s: i64,
}

impl Cond {
    fn holds(&self, c: &Ctx<'_>) -> bool {
        let e = c.e;
        let exit = || e.data.get("exit_code").and_then(serde_json::Value::as_i64);
        match self {
            Self::SessionFocused(b) => c.f.session_focused == *b,
            Self::PaneVisible(b) => c.f.pane_visible == *b,
            Self::ClientAttached(b) => c.f.client_attached == *b,
            Self::AppRunning(b) => c.f.app_running == *b,
            Self::IdleMinutesGte(n) => c.f.idle_minutes.is_none_or(|m| m >= *n),
            Self::HostTag(g) => e.host.tags.iter().any(|t| g.matches(t)),
            Self::HostLabel(g) => g.matches(&e.host.label),
            Self::SessionName(g) => e.session.as_ref().is_some_and(|s| g.matches(&s.name)),
            Self::TimeWindow(w) => w.holds(if w.utc { c.utc_s } else { c.local_s }),
            Self::ExitCodeEq(n) => exit() == Some(*n),
            Self::ExitCodeNe(n) => exit().is_some_and(|x| x != *n),
            Self::ExitCodeIn(v) => exit().is_some_and(|x| v.contains(&x)),
            Self::DurationGte(ms) => e
                .data
                .get("duration_ms")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|d| d >= *ms),
            Self::Parked(b) => {
                let parked = e.pane.as_ref().is_some_and(|p| p.parked)
                    || e.data.get("parked").and_then(serde_json::Value::as_bool) == Some(true);
                parked == *b
            }
            Self::Origin(g) => g.matches(&e.origin.to_string()),
            Self::Data { key, equals } => {
                e.data.get(key).and_then(serde_json::Value::as_str) == Some(equals.as_str())
            }
        }
    }

    fn needs_local_time(&self) -> bool {
        matches!(self, Self::TimeWindow(w) if !w.utc)
    }
}

/// One rule (13.1).
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    name: String,
    events: Vec<Pattern>,
    any: Vec<Vec<Cond>>,
    all: Vec<Vec<Cond>>,
    none: Vec<Vec<Cond>>,
    channels: Vec<String>,
    cooldown_ms: u64,
    include_command: bool,
    stop: bool,
    builtin: bool,
}

impl Rule {
    /// Its name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    /// A built-in default rule (shown read-only).
    #[must_use]
    pub fn is_builtin(&self) -> bool {
        self.builtin
    }
    /// The channels it names.
    #[must_use]
    pub fn channels(&self) -> &[String] {
        &self.channels
    }
    /// Its cooldown.
    #[must_use]
    pub fn cooldown(&self) -> Duration {
        Duration::from_millis(self.cooldown_ms)
    }

    fn conditions(&self) -> impl Iterator<Item = &Cond> {
        self.any.iter().chain(&self.all).chain(&self.none).flatten()
    }

    #[cfg(test)]
    fn when_holds(&self, c: &Ctx<'_>) -> bool {
        let set = |s: &Vec<Cond>| s.iter().all(|x| x.holds(c));
        (self.any.is_empty() || self.any.iter().any(set))
            && self.all.iter().all(set)
            && !self.none.iter().any(set)
    }
}

/// What a cooldown is counted per (13.1: per rule and pane, or per host
/// for `host.*` events).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Scope {
    Pane(u64),
    Session(u64),
    Host(String),
    Trigger(u64),
}

/// Per-rule (and pane or host) cooldown state (spec 13.1), and triggers'
/// per-pane cooldowns (13.3).
#[derive(Clone, Debug, Default)]
pub struct Cooldowns {
    last: HashMap<(Arc<str>, Scope), u64, BuildHasherDefault<KeyHasher>>,
}

/// A fast hasher for the cooldown keys (FxHash's multiply-rotate): their
/// parts are rule and trigger names from the configuration and the
/// daemon's own pane, session and host ids, and the table holds at most
/// [`MAX_COOLDOWN_ENTRIES`], so a slow keyed hash buys nothing there.
#[derive(Clone, Copy, Debug, Default)]
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.add(u64::from_le_bytes(*w));
        }
        for &b in rest {
            self.add(u64::from(b));
        }
    }

    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
}

impl KeyHasher {
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Cooldowns {
    /// Whether something keyed `(name, scope)` with `cooldown` may fire at
    /// `now_ms`; records the firing when it may. A clock that went back
    /// restarts the cooldown from the new time.
    fn allow(&mut self, name: &str, scope: Scope, cooldown: u64, now: u64) -> bool {
        if cooldown == 0 {
            return true;
        }
        self.allow_key(&Arc::from(name), &scope, cooldown, now)
    }

    /// [`Cooldowns::allow`] for a rule's shared name.
    fn allow_key(&mut self, name: &Arc<str>, scope: &Scope, cooldown: u64, now: u64) -> bool {
        if cooldown == 0 {
            return true;
        }
        let key = (Arc::clone(name), scope.clone());
        if let Some(t) = self.last.get_mut(&key) {
            return if now < *t {
                *t = now;
                false
            } else if now - *t < cooldown {
                false
            } else {
                *t = now;
                true
            };
        }
        if self.last.len() >= MAX_COOLDOWN_ENTRIES {
            self.prune(now);
        }
        self.last.insert(key, now);
        true
    }

    fn prune(&mut self, now: u64) {
        let max = MAX_COOLDOWN.as_millis() as u64;
        self.last.retain(|_, t| *t > now || now - *t < max);
        while self.last.len() >= MAX_COOLDOWN_ENTRIES {
            let Some(oldest) = self
                .last
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.last.remove(&oldest);
        }
    }

    /// Triggers' cooldown (13.3): whether trigger `name` may raise
    /// `output.matched` for `pane` at `now`; records it when it may.
    pub fn allow_trigger(
        &mut self,
        name: &str,
        pane: u64,
        cooldown: Duration,
        now: SystemTime,
    ) -> bool {
        self.allow(
            name,
            Scope::Trigger(pane),
            cooldown.as_millis() as u64,
            ms(now),
        )
    }

    /// Entries held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.last.len()
    }

    /// Whether none is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// A parsed rule set.
#[derive(Clone, Debug, Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
    channels: Vec<ChannelSpec>,
    /// Names of configured channels of the removed kind `email`, left out
    /// of `channels` without counting as rejected.
    removed_email: Vec<String>,
    triggers: TriggerSet,
    zone: Option<Arc<Zone>>,
    rejected: usize,
    /// The rules compiled for [`RuleSet::evaluate`] (built by
    /// [`RuleSet::load`]).
    index: Index,
}

/// The rules as [`RuleSet::evaluate`] runs them (spec 22: one event
/// against 256 rules in 50 µs): every distinct condition and every
/// distinct `when` (`any`, `all`, `none` together) once, since their
/// results are the same for every rule of one evaluation and are computed
/// at most once per event; the rules each built-in event type can match;
/// the channels by index; the names shared with the cooldowns.
#[derive(Clone, Debug, Default)]
struct Index {
    /// The distinct conditions of all rules.
    conds: Vec<Cond>,
    /// The distinct `when`s of all rules, over `conds`.
    whens: Vec<When>,
    rules: Vec<Compiled>,
    /// Built-in event types to the rules their patterns match, in order.
    by_type: HashMap<String, Vec<u32>>,
}

/// A rule's `when`, as sets of condition indices.
#[derive(Clone, Debug, PartialEq, Eq)]
struct When {
    any: Vec<Box<[u32]>>,
    all: Vec<Box<[u32]>>,
    none: Vec<Box<[u32]>>,
}

/// One rule, compiled.
#[derive(Clone, Debug)]
struct Compiled {
    name: Arc<str>,
    when: u32,
    needs_local: bool,
    /// Indices into the channels; unknown names are left out (evaluation
    /// skips them).
    channels: Vec<u32>,
}

fn index_u32(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

/// The index of `x` in `v`, added when absent.
fn intern<T: PartialEq + Clone>(v: &mut Vec<T>, x: &T) -> u32 {
    let i = v.iter().position(|y| y == x).unwrap_or_else(|| {
        v.push(x.clone());
        v.len() - 1
    });
    index_u32(i)
}

impl Index {
    fn build(rules: &[Rule], channels: &[ChannelSpec]) -> Self {
        let mut conds: Vec<Cond> = Vec::new();
        let mut whens: Vec<When> = Vec::new();
        let mut groups = |g: &[Vec<Cond>]| -> Vec<Box<[u32]>> {
            g.iter()
                .map(|set| set.iter().map(|c| intern(&mut conds, c)).collect())
                .collect()
        };
        let compiled = rules
            .iter()
            .map(|r| {
                let w = When {
                    any: groups(&r.any),
                    all: groups(&r.all),
                    none: groups(&r.none),
                };
                Compiled {
                    name: Arc::from(r.name.as_str()),
                    when: intern(&mut whens, &w),
                    needs_local: r.conditions().any(Cond::needs_local_time),
                    channels: r
                        .channels
                        .iter()
                        .filter_map(|c| channels.iter().position(|x| &x.name == c))
                        .map(index_u32)
                        .collect(),
                }
            })
            .collect();
        let by_type = EventKind::BUILTIN
            .iter()
            .map(|k| {
                let ty = k.as_type();
                let ix = matching(rules, &ty);
                (ty, ix)
            })
            .collect();
        Self {
            conds,
            whens,
            rules: compiled,
            by_type,
        }
    }
}

/// The rules whose patterns match event type `ty`, in order.
fn matching(rules: &[Rule], ty: &str) -> Vec<u32> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, r)| r.events.iter().any(|p| p.matches(ty)))
        .map(|(i, _)| index_u32(i))
        .collect()
}

/// One evaluation's results of conditions and `when`s (0 unknown, 1
/// false, 2 true).
struct Memo<'a> {
    ix: &'a Index,
    conds: Vec<u8>,
    whens: Vec<u8>,
}

impl<'a> Memo<'a> {
    fn new(ix: &'a Index) -> Self {
        Self {
            ix,
            conds: vec![0; ix.conds.len()],
            whens: vec![0; ix.whens.len()],
        }
    }

    fn cond(&mut self, i: u32, c: &Ctx<'_>) -> bool {
        let i = i as usize;
        match self.conds[i] {
            1 => false,
            2 => true,
            _ => {
                let v = self.ix.conds[i].holds(c);
                self.conds[i] = 1 + u8::from(v);
                v
            }
        }
    }

    fn set(&mut self, s: &[u32], c: &Ctx<'_>) -> bool {
        s.iter().all(|&i| self.cond(i, c))
    }

    /// Whether rule `r`'s `when` holds (13.1).
    fn when_holds(&mut self, r: &Compiled, c: &Ctx<'_>) -> bool {
        let i = r.when as usize;
        match self.whens[i] {
            1 => false,
            2 => true,
            _ => {
                let w = &self.ix.whens[i];
                let v = (w.any.is_empty() || w.any.iter().any(|s| self.set(s, c)))
                    && w.all.iter().all(|s| self.set(s, c))
                    && !w.none.iter().any(|s| self.set(s, c));
                self.whens[i] = 1 + u8::from(v);
                v
            }
        }
    }
}

type TomlTable = toml::Table;

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= NAME_MAX
        && s.chars().all(|c| {
            !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
}

fn valid_ident(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Reads an entry's `name` (for diagnostics, before anything else).
pub(crate) fn entry_name(t: &TomlTable) -> Result<String, String> {
    match t.get("name").and_then(toml::Value::as_str) {
        Some(n) if valid_name(n) => Ok(n.to_string()),
        Some(_) => Err(format!(
            "`name` must be 1 to {NAME_MAX} bytes without control characters"
        )),
        None => Err("`name` is missing".into()),
    }
}

fn check_keys(t: &TomlTable, allowed: &[&str]) -> Result<(), String> {
    match t.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown key `{}`", crate::event::sanitize(k, 64))),
        None => Ok(()),
    }
}

fn get_bool(t: &TomlTable, k: &str) -> Result<Option<bool>, String> {
    match t.get(k) {
        None => Ok(None),
        Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("`{k}` must be true or false")),
    }
}

fn get_str<'a>(t: &'a TomlTable, k: &str) -> Result<Option<&'a str>, String> {
    match t.get(k) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{k}` must be a string")),
    }
}

/// `cooldown`: `"0s"` to `"24h"`.
pub(crate) fn get_cooldown(t: &TomlTable) -> Result<u64, String> {
    match get_str(t, "cooldown")? {
        None => Ok(0),
        Some(s) => parse_duration(s)
            .filter(|d| *d <= MAX_COOLDOWN)
            .map(|d| d.as_millis() as u64)
            .ok_or_else(|| "`cooldown` must be a duration from \"0s\" to \"24h\"".into()),
    }
}

fn parse_hhmm(s: &str, allow_24: bool) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 || !(h.bytes().chain(m.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    if (h < 24 && m < 60) || (allow_24 && h == 24 && m == 0) {
        Some(h * 60 + m)
    } else {
        None
    }
}

fn parse_time_window(v: &toml::Value) -> Result<TimeWindow, String> {
    let t = v.as_table().ok_or("`time_window` must be a table")?;
    check_keys(t, &["from", "to", "days", "tz"])?;
    let from = get_str(t, "from")?
        .and_then(|s| parse_hhmm(s, false))
        .ok_or("`time_window.from` must be \"HH:MM\"")?;
    let to = get_str(t, "to")?
        .and_then(|s| parse_hhmm(s, true))
        .ok_or("`time_window.to` must be \"HH:MM\"")?;
    let to = if to == 24 * 60 { 0 } else { to };
    let mut days = 0u8;
    if let Some(d) = t.get("days") {
        let a = d.as_array().ok_or("`time_window.days` must be an array")?;
        if a.is_empty() || a.len() > 7 {
            return Err("`time_window.days` must name 1 to 7 days".into());
        }
        for x in a {
            let i = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"]
                .iter()
                .position(|n| Some(*n) == x.as_str())
                .ok_or("`time_window.days` holds \"mon\" … \"sun\"")?;
            days |= 1 << i;
        }
    }
    let utc = match get_str(t, "tz")? {
        None | Some("local") => false,
        Some("UTC") => true,
        Some(_) => return Err("`time_window.tz` must be \"local\" or \"UTC\"".into()),
    };
    Ok(TimeWindow {
        from,
        to,
        days,
        utc,
    })
}

fn parse_glob(v: &toml::Value, k: &str) -> Result<Glob, String> {
    v.as_str()
        .and_then(Glob::new)
        .ok_or_else(|| format!("`{k}` must be a glob of at most 256 bytes"))
}

fn parse_int(v: &toml::Value, k: &str) -> Result<i64, String> {
    v.as_integer()
        .ok_or_else(|| format!("`{k}` must be an integer"))
}

fn parse_cond(k: &str, v: &toml::Value) -> Result<Cond, String> {
    let b = || {
        v.as_bool()
            .ok_or_else(|| format!("`{k}` must be true or false"))
    };
    Ok(match k {
        "session_focused" => Cond::SessionFocused(b()?),
        "pane_visible" => Cond::PaneVisible(b()?),
        "client_attached" => Cond::ClientAttached(b()?),
        "app_running" => Cond::AppRunning(b()?),
        "parked" => Cond::Parked(b()?),
        "idle_minutes_gte" => Cond::IdleMinutesGte(
            v.as_integer()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n <= 100_000)
                .ok_or("`idle_minutes_gte` must be an integer from 0 to 100000")?,
        ),
        "host_tag" => Cond::HostTag(parse_glob(v, k)?),
        "host_label" => Cond::HostLabel(parse_glob(v, k)?),
        "session_name" => Cond::SessionName(parse_glob(v, k)?),
        "origin" => Cond::Origin(parse_glob(v, k)?),
        "time_window" => Cond::TimeWindow(parse_time_window(v)?),
        "exit_code_eq" => Cond::ExitCodeEq(parse_int(v, k)?),
        "exit_code_ne" => Cond::ExitCodeNe(parse_int(v, k)?),
        "exit_code_in" => {
            let a = v.as_array().ok_or("`exit_code_in` must be an array")?;
            if a.is_empty() || a.len() > 64 {
                return Err("`exit_code_in` must hold 1 to 64 codes".into());
            }
            Cond::ExitCodeIn(
                a.iter()
                    .map(|x| parse_int(x, k))
                    .collect::<Result<_, _>>()?,
            )
        }
        "duration_gte" => Cond::DurationGte(
            v.as_str()
                .and_then(parse_duration)
                .map(|d| d.as_millis() as u64)
                .ok_or("`duration_gte` must be a duration such as \"30s\"")?,
        ),
        "data" => {
            let t = v.as_table().ok_or("`data` must be a table")?;
            check_keys(t, &["key", "equals"])?;
            let key = get_str(t, "key")?
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .ok_or("`data.key` must be 1 to 64 bytes")?;
            let equals = get_str(t, "equals")?
                .filter(|s| s.len() <= 256)
                .ok_or("`data.equals` must be a string of at most 256 bytes")?;
            Cond::Data {
                key: key.into(),
                equals: equals.into(),
            }
        }
        other => {
            return Err(format!(
                "unknown condition `{}`",
                crate::event::sanitize(other, 64)
            ));
        }
    })
}

fn parse_cond_list(v: &toml::Value, k: &str, count: &mut usize) -> Result<Vec<Vec<Cond>>, String> {
    let a = v
        .as_array()
        .ok_or_else(|| format!("`when.{k}` must be an array of tables"))?;
    let mut out = Vec::with_capacity(a.len().min(MAX_CONDITIONS));
    for x in a {
        let t = x
            .as_table()
            .ok_or_else(|| format!("`when.{k}` must be an array of tables"))?;
        if t.is_empty() {
            return Err(format!("an element of `when.{k}` is empty"));
        }
        *count += t.len();
        if *count > MAX_CONDITIONS {
            return Err(format!("more than {MAX_CONDITIONS} conditions"));
        }
        out.push(
            t.iter()
                .map(|(ck, cv)| parse_cond(ck, cv))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(out)
}

fn parse_rule(t: &TomlTable, name: String) -> Result<Rule, String> {
    check_keys(
        t,
        &[
            "name",
            "events",
            "when",
            "channels",
            "cooldown",
            "include_command",
            "stop",
        ],
    )?;
    if name.starts_with(BUILTIN_PREFIX) {
        return Err(format!(
            "names starting with `{BUILTIN_PREFIX}` are reserved"
        ));
    }
    let ev = t
        .get("events")
        .and_then(toml::Value::as_array)
        .ok_or("`events` must be an array of event types")?;
    if ev.is_empty() || ev.len() > MAX_PATTERNS {
        return Err(format!("`events` must hold 1 to {MAX_PATTERNS} patterns"));
    }
    let events = ev
        .iter()
        .map(|p| {
            if let Some(ty) = p.as_str().filter(|s| EventKind::is_quiet_type(s)) {
                return Err(format!(
                    "`{ty}` cannot be used in a rule: it is raised for every command and prompt, and rules never see it"
                ));
            }
            p.as_str().and_then(Pattern::parse).ok_or_else(|| {
                format!(
                    "unknown event pattern `{}`",
                    crate::event::sanitize(p.as_str().unwrap_or("?"), 80)
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (mut any, mut all, mut none) = (Vec::new(), Vec::new(), Vec::new());
    if let Some(w) = t.get("when") {
        let w = w.as_table().ok_or("`when` must be a table")?;
        check_keys(w, &["any", "all", "none"])?;
        let mut n = 0;
        if let Some(v) = w.get("any") {
            any = parse_cond_list(v, "any", &mut n)?;
        }
        if let Some(v) = w.get("all") {
            all = parse_cond_list(v, "all", &mut n)?;
        }
        if let Some(v) = w.get("none") {
            none = parse_cond_list(v, "none", &mut n)?;
        }
    }
    let ch = t
        .get("channels")
        .and_then(toml::Value::as_array)
        .ok_or("`channels` must be an array of channel names")?;
    if ch.is_empty() || ch.len() > MAX_CHANNELS {
        return Err(format!("`channels` must name 1 to {MAX_CHANNELS} channels"));
    }
    let mut channels: Vec<String> = Vec::with_capacity(ch.len());
    for c in ch {
        let c = c
            .as_str()
            .filter(|c| valid_ident(c, NAME_MAX))
            .ok_or("`channels` must hold channel names")?;
        if !channels.iter().any(|x| x == c) {
            channels.push(c.into());
        }
    }
    Ok(Rule {
        name,
        events,
        any,
        all,
        none,
        channels,
        cooldown_ms: get_cooldown(t)?,
        include_command: get_bool(t, "include_command")?.unwrap_or(false),
        stop: get_bool(t, "stop")?.unwrap_or(false),
        builtin: false,
    })
}

fn parse_channel(t: &TomlTable, name: String) -> Result<ChannelSpec, String> {
    check_keys(
        t,
        &[
            "name",
            "kind",
            "secret",
            "rate_limit",
            "burst",
            "template",
            "options",
            "allow_private",
        ],
    )?;
    if !valid_ident(&name, NAME_MAX) {
        return Err("a channel's `name` may hold only letters, digits, `-`, `_` and `.`".into());
    }
    let kind = get_str(t, "kind")?
        .filter(|k| {
            valid_ident(k, NAME_MAX)
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .ok_or("`kind` must be a channel kind such as \"desktop\" or \"slack\"")?;
    let secret = get_str(t, "secret")?
        .map(|s| {
            valid_ident(s, 128)
                .then(|| s.to_string())
                .ok_or("`secret` must be the name of a secret, not its value")
        })
        .transpose()?;
    let mut rate_limit = match get_str(t, "rate_limit")? {
        None => RateLimit::default(),
        Some(s) => RateLimit::parse(s).ok_or("`rate_limit` must look like \"30/h\"")?,
    };
    if let Some(b) = t.get("burst") {
        rate_limit.burst = b
            .as_integer()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=1000).contains(n))
            .ok_or("`burst` must be an integer from 1 to 1000")?;
    }
    let template = match get_str(t, "template")? {
        None | Some("short") => Template::Short,
        Some("full") => Template::Full,
        Some("json") => Template::Json,
        Some(_) => return Err("`template` must be \"short\", \"full\" or \"json\"".into()),
    };
    let options = match t.get("options") {
        None => toml::Table::new(),
        Some(toml::Value::Table(o)) => o.clone(),
        Some(_) => return Err("`options` must be a table".into()),
    };
    Ok(ChannelSpec {
        name,
        kind: kind.into(),
        secret,
        rate_limit,
        template,
        options,
        allow_private: get_bool(t, "allow_private")?.unwrap_or(false),
        builtin: false,
    })
}

/// The array `k` of `t` as tables; a non-array, and each element that
/// is not a table, is reported and counted in `rejected`.
pub(crate) fn entries<'a>(
    t: &'a TomlTable,
    k: &str,
    d: &mut Diags,
    rejected: &mut usize,
) -> Vec<&'a TomlTable> {
    match t.get(k) {
        None => Vec::new(),
        Some(toml::Value::Array(a)) => a
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let t = v.as_table();
                if t.is_none() {
                    d.push(None, format!("`notify.{k}` entry {} is not a table", i + 1));
                    *rejected += 1;
                }
                t
            })
            .collect(),
        Some(_) => {
            d.push(None, format!("`notify.{k}` must be an array of tables"));
            *rejected += 1;
            Vec::new()
        }
    }
}

impl RuleSet {
    /// The built-in default rules (spec 21: the Phase 3 notifications;
    /// `notify.default_rules = true`). They name the built-in `desktop`
    /// channel and carry no conditions, because the desktop channel keeps
    /// the Phase 3 `[notifications]` policy (14.4: `enabled`, `when`,
    /// `osc`, `bell`, its rate limits), which decides exactly as Phase 3
    /// did; the long-command threshold is the raiser's
    /// (`notify.long_command`).
    #[must_use]
    pub fn default_rules() -> Vec<Rule> {
        let rule = |name: &str, ty: &str, all: Vec<Vec<Cond>>| Rule {
            name: format!("{BUILTIN_PREFIX}{name}"),
            events: vec![Pattern::Exact(ty.into())],
            any: Vec::new(),
            all,
            none: Vec::new(),
            channels: vec!["desktop".into()],
            cooldown_ms: 0,
            include_command: false,
            stop: false,
            builtin: true,
        };
        vec![
            rule("command-finished", "command.finished", Vec::new()),
            rule("bell", "bell", Vec::new()),
            rule("program-notification", "osc.notify", Vec::new()),
            rule(
                "parked-pane-exited",
                "pane.exited",
                vec![vec![Cond::Parked(true)]],
            ),
        ]
    }

    /// Parses `[notify]` (its `rule`, `channel` and `trigger` arrays as a
    /// raw table, spec 21; `default_rules` is read too, other scalar keys
    /// are the config crate's). Invalid entries are reported and left out
    /// ([`RuleSet::rejected`] counts them, so a hot reload can keep the
    /// previous set, 13.2); a rule naming an unknown channel is kept and
    /// reported. The [`BUILTIN_CHANNELS`] exist unless the configuration
    /// defines channels of those names. A channel of the removed kind
    /// `email` is left out with one sentence that says so
    /// ([`REMOVED_EMAIL`]); it is not rejected, so the rest of the file
    /// still applies, and a rule naming it is not reported again. The
    /// built-in default rules follow the user's rules.
    #[must_use]
    pub fn load(t: &toml::Table) -> (Self, Vec<Diagnostic>) {
        let mut d = Diags::default();
        let mut rejected = 0;
        let mut channels: Vec<ChannelSpec> = Vec::new();
        let mut removed_email: Vec<String> = Vec::new();
        for (i, c) in entries(t, "channel", &mut d, &mut rejected)
            .into_iter()
            .enumerate()
        {
            let name = match entry_name(c) {
                Ok(n) => n,
                Err(m) => {
                    d.push(None, format!("channel {}: {m}", i + 1));
                    rejected += 1;
                    continue;
                }
            };
            if channels.len() >= MAX_CHANNELS {
                d.push(Some(&name), format!("more than {MAX_CHANNELS} channels"));
                rejected += 1;
                continue;
            }
            if channels.iter().any(|x| x.name == name) || removed_email.contains(&name) {
                d.push(Some(&name), "a channel of this name is already defined");
                rejected += 1;
                continue;
            }
            match parse_channel(c, name.clone()) {
                Ok(spec) if spec.kind == REMOVED_EMAIL_KIND => {
                    d.push(Some(&name), REMOVED_EMAIL);
                    removed_email.push(name);
                }
                Ok(spec) => channels.push(spec),
                Err(m) => {
                    d.push(Some(&name), m);
                    rejected += 1;
                }
            }
        }
        for b in BUILTIN_CHANNELS {
            if !channels.iter().any(|c| c.name == b) {
                channels.push(ChannelSpec::builtin(b));
            }
        }

        let mut rules: Vec<Rule> = Vec::new();
        for (i, r) in entries(t, "rule", &mut d, &mut rejected)
            .into_iter()
            .enumerate()
        {
            let name = match entry_name(r) {
                Ok(n) => n,
                Err(m) => {
                    d.push(None, format!("rule {}: {m}", i + 1));
                    rejected += 1;
                    continue;
                }
            };
            if rules.len() >= MAX_RULES {
                d.push(Some(&name), format!("more than {MAX_RULES} rules"));
                rejected += 1;
                continue;
            }
            if rules.iter().any(|x| x.name == name) {
                d.push(Some(&name), "a rule of this name is already defined");
                rejected += 1;
                continue;
            }
            match parse_rule(r, name.clone()) {
                Ok(rule) => {
                    for c in &rule.channels {
                        if !channels.iter().any(|x| &x.name == c) && !removed_email.contains(c) {
                            d.push(Some(&name), format!("unknown channel `{c}`"));
                        }
                    }
                    rules.push(rule);
                }
                Err(m) => {
                    d.push(Some(&name), m);
                    rejected += 1;
                }
            }
        }
        match t.get("default_rules") {
            None | Some(toml::Value::Boolean(true)) => rules.extend(Self::default_rules()),
            Some(toml::Value::Boolean(false)) => {}
            Some(_) => {
                d.push(None, "`notify.default_rules` must be true or false");
                rules.extend(Self::default_rules());
            }
        }
        let (triggers, trejected) = TriggerSet::parse(t, &mut d);
        let index = Index::build(&rules, &channels);
        (
            Self {
                rules,
                channels,
                removed_email,
                triggers,
                zone: None,
                rejected: rejected + trejected,
                index,
            },
            d.finish(),
        )
    }

    /// Entries left out by [`RuleSet::load`] because they were invalid.
    #[must_use]
    pub fn rejected(&self) -> usize {
        self.rejected
    }

    /// The rules in evaluation order (user rules, then built-in ones).
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// The channels (configured and built in).
    #[must_use]
    pub fn channels(&self) -> &[ChannelSpec] {
        &self.channels
    }

    /// The channel named `name`.
    #[must_use]
    pub fn channel(&self, name: &str) -> Option<&ChannelSpec> {
        self.channels.iter().find(|c| c.name == name)
    }

    /// Whether the configuration declares a channel named `name` of the
    /// removed kind `email` (left out of [`RuleSet::channels`]).
    #[must_use]
    pub fn is_removed_email(&self, name: &str) -> bool {
        self.removed_email.iter().any(|n| n == name)
    }

    /// The compiled `[[notify.trigger]]` entries.
    #[must_use]
    pub fn triggers(&self) -> &TriggerSet {
        &self.triggers
    }

    /// Sets the zone `tz = "local"` windows use (default: the system's,
    /// read on every system, [`Zone::local_shared`]); tests inject one.
    pub fn set_zone(&mut self, z: Arc<Zone>) {
        self.zone = Some(z);
    }

    /// The deliveries an event causes, in rule order, honouring cooldowns
    /// and `stop`. An event is delivered at most once per channel (the
    /// first matching rule's settings apply); a rule that matches while in
    /// cooldown delivers nothing but still stops later rules when it has
    /// `stop = true`.
    #[must_use]
    pub fn evaluate(
        &self,
        e: &Event,
        f: &Facts,
        now: SystemTime,
        cd: &mut Cooldowns,
    ) -> Vec<Delivery> {
        // No rule sees a quiet event, whatever its patterns say.
        if e.kind.is_quiet() {
            return Vec::new();
        }
        let ty = e.kind.as_type();
        let now_ms = ms(now);
        let utc_s = (now_ms / 1000) as i64;
        let mut local: Option<i64> = None;
        let mut out: Vec<Delivery> = Vec::new();
        let ix = &self.index;
        let mut memo = Memo::new(ix);
        // The channels delivered to (an event goes to each once).
        let mut sent = vec![false; self.channels.len()];
        let scope = match (&e.kind, &e.pane, &e.session) {
            (EventKind::HostUnreachable | EventKind::HostRecovered, _, _) => {
                Scope::Host(e.host.id.clone())
            }
            (_, Some(p), _) => Scope::Pane(p.id),
            (_, None, Some(s)) => Scope::Session(s.id),
            _ => Scope::Host(e.host.id.clone()),
        };
        let other: Vec<u32>;
        let candidates: &[u32] = if let Some(v) = ix.by_type.get(&ty) {
            v
        } else {
            other = matching(&self.rules, &ty);
            &other
        };
        for &i in candidates {
            let i = i as usize;
            let (r, c) = (&self.rules[i], &ix.rules[i]);
            if local.is_none() && c.needs_local {
                let z = self.zone.clone().unwrap_or_else(Zone::local_shared);
                local = Some(utc_s + i64::from(z.offset_at(utc_s)));
            }
            let ctx = Ctx {
                e,
                f,
                utc_s,
                local_s: local.unwrap_or(utc_s),
            };
            if !memo.when_holds(c, &ctx) {
                continue;
            }
            if cd.allow_key(&c.name, &scope, r.cooldown_ms, now_ms) {
                for &ch in &c.channels {
                    let ch = ch as usize;
                    if std::mem::replace(&mut sent[ch], true) {
                        continue;
                    }
                    let spec = &self.channels[ch];
                    out.push(Delivery {
                        event: e.clone(),
                        channel: spec.name.clone(),
                        kind: spec.kind.clone(),
                        rule: r.name.clone(),
                        template: spec.template,
                        include_command: r.include_command,
                        attempt: 0,
                    });
                }
            }
            if r.stop {
                break;
            }
        }
        out
    }

    /// The evaluation before [`Index`] (each rule in turn, every condition
    /// evaluated where it appears): the oracle of the equivalence test.
    #[cfg(test)]
    fn evaluate_reference(
        &self,
        e: &Event,
        f: &Facts,
        now: SystemTime,
        cd: &mut Cooldowns,
    ) -> Vec<Delivery> {
        // No rule sees a quiet event, whatever its patterns say.
        if e.kind.is_quiet() {
            return Vec::new();
        }
        let ty = e.kind.as_type();
        let now_ms = ms(now);
        let utc_s = (now_ms / 1000) as i64;
        let mut local: Option<i64> = None;
        let mut out: Vec<Delivery> = Vec::new();
        for r in &self.rules {
            if !r.events.iter().any(|p| p.matches(&ty)) {
                continue;
            }
            if local.is_none() && r.conditions().any(Cond::needs_local_time) {
                let z = self.zone.clone().unwrap_or_else(Zone::local_shared);
                local = Some(utc_s + i64::from(z.offset_at(utc_s)));
            }
            let ctx = Ctx {
                e,
                f,
                utc_s,
                local_s: local.unwrap_or(utc_s),
            };
            if !r.when_holds(&ctx) {
                continue;
            }
            let scope = match (&e.kind, &e.pane, &e.session) {
                (EventKind::HostUnreachable | EventKind::HostRecovered, _, _) => {
                    Scope::Host(e.host.id.clone())
                }
                (_, Some(p), _) => Scope::Pane(p.id),
                (_, None, Some(s)) => Scope::Session(s.id),
                _ => Scope::Host(e.host.id.clone()),
            };
            if cd.allow(&r.name, scope, r.cooldown_ms, now_ms) {
                for c in &r.channels {
                    let Some(spec) = self.channel(c) else {
                        continue;
                    };
                    if out.iter().any(|d| &d.channel == c) {
                        continue;
                    }
                    out.push(Delivery {
                        event: e.clone(),
                        channel: c.clone(),
                        kind: spec.kind.clone(),
                        rule: r.name.clone(),
                        template: spec.template,
                        include_command: r.include_command,
                        attempt: 0,
                    });
                }
            }
            if r.stop {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod equivalence {
    //! The indexed evaluation equals the reference one (each rule in turn,
    //! every condition evaluated where it appears) on random rule sets,
    //! events, facts, times and cooldown histories.

    use super::*;
    use crate::event::{HostRef, Origin, PaneRef, SessionRef};

    /// xorshift64*: reproducible without a dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
            v[self.below(v.len())]
        }
        fn coin(&mut self) -> bool {
            self.next() & 1 == 1
        }
    }

    const PATTERNS: &[&str] = &[
        "*",
        "command.finished",
        "command.*",
        "session.*",
        "session.exited",
        "pane.exited",
        "host.*",
        "host.unreachable",
        "bell",
        "osc.notify",
        "plugin:*",
        "plugin:io.example.agents/*",
        "client.*",
        "output.matched",
    ];
    const GLOBS: &[&str] = &[
        "*", "pro*", "deploy*", "*a*", "?e*", "eu", "x", "*-api", "daemon",
    ];

    fn cond(r: &mut Rng) -> String {
        let b = |r: &mut Rng| if r.coin() { "true" } else { "false" };
        match r.below(15) {
            0 => format!("{{ session_focused = {} }}", b(r)),
            1 => format!("{{ pane_visible = {} }}", b(r)),
            2 => format!("{{ client_attached = {} }}", b(r)),
            3 => format!("{{ app_running = {} }}", b(r)),
            4 => format!("{{ parked = {} }}", b(r)),
            5 => format!("{{ idle_minutes_gte = {} }}", r.below(30)),
            6 => format!("{{ host_tag = \"{}\" }}", r.pick(GLOBS)),
            7 => format!("{{ host_label = \"{}\" }}", r.pick(GLOBS)),
            8 => format!("{{ session_name = \"{}\" }}", r.pick(GLOBS)),
            9 => format!("{{ origin = \"{}\" }}", r.pick(GLOBS)),
            10 => {
                let h = |r: &mut Rng| format!("{:02}:{:02}", r.below(24), r.below(2) * 30);
                let tz = if r.coin() { ", tz = \"utc\"" } else { "" };
                format!(
                    "{{ time_window = {{ from = \"{}\", to = \"{}\"{tz} }} }}",
                    h(r),
                    h(r)
                )
            }
            11 => format!("{{ exit_code_eq = {} }}", r.below(4)),
            12 => format!("{{ exit_code_ne = {} }}", r.below(4)),
            13 => format!("{{ duration_gte = \"{}s\" }}", r.below(1000)),
            _ => format!("{{ exit_code_in = [{}, {}] }}", r.below(4), r.below(4)),
        }
    }

    fn conds(r: &mut Rng, n: usize) -> String {
        (0..n).map(|_| cond(r)).collect::<Vec<_>>().join(", ")
    }

    fn rule_set(r: &mut Rng) -> RuleSet {
        let mut t = String::new();
        t.push_str(if r.coin() {
            "default_rules = false\n"
        } else {
            "default_rules = true\n"
        });
        let channels = 1 + r.below(8);
        for i in 0..channels {
            t.push_str(&format!("[[channel]]\nname = \"c{i}\"\nkind = \"test\"\n"));
        }
        for i in 0..r.below(40) {
            let events: Vec<String> = (0..1 + r.below(3))
                .map(|_| format!("\"{}\"", r.pick(PATTERNS)))
                .collect();
            t.push_str(&format!(
                "[[rule]]\nname = \"r{i}\"\nevents = [{}]\n",
                events.join(", ")
            ));
            for key in ["any", "all", "none"] {
                if r.below(3) == 0 {
                    let sets: Vec<String> = (0..1 + r.below(2))
                        .map(|_| {
                            if r.coin() {
                                cond(r)
                            } else {
                                // A set of several conditions (all must hold).
                                {
                                    let n = 1 + r.below(2);
                                    format!("[{}]", conds(r, n))
                                }
                            }
                        })
                        .collect();
                    t.push_str(&format!("when.{key} = [{}]\n", sets.join(", ")));
                }
            }
            // Unknown channel names are kept (and skipped) too.
            let chans: Vec<String> = (0..1 + r.below(3))
                .map(|_| format!("\"c{}\"", r.below(channels + 2)))
                .collect();
            t.push_str(&format!("channels = [{}]\n", chans.join(", ")));
            if r.coin() {
                t.push_str(&format!("cooldown = \"{}s\"\n", r.below(120)));
            }
            if r.below(6) == 0 {
                t.push_str("stop = true\n");
            }
            if r.below(4) == 0 {
                t.push_str("include_command = true\n");
            }
        }
        let table: toml::Table = t.parse().unwrap_or_else(|e| panic!("{e}\n{t}"));
        let (mut rs, _) = RuleSet::load(&table);
        rs.set_zone(Arc::new(
            Zone::from_posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("zone"),
        ));
        rs
    }

    fn event(r: &mut Rng, time_ms: u64) -> Event {
        let kind = match r.below(EventKind::BUILTIN.len() + 2) {
            n if n < EventKind::BUILTIN.len() => EventKind::BUILTIN[n].clone(),
            n if n == EventKind::BUILTIN.len() => EventKind::Plugin {
                id: "io.example.agents".into(),
                name: "waiting".into(),
            },
            _ => EventKind::Plugin {
                id: "org.other".into(),
                name: "x".into(),
            },
        };
        let origin = match r.below(3) {
            0 => Origin::Daemon,
            1 => Origin::Client,
            _ => Origin::Plugin("io.example.agents".into()),
        };
        let mut e = Event::new(
            kind,
            origin,
            HostRef {
                id: format!("host{}", r.below(2)),
                label: r.pick(&["prod1", "dev", "eu"]).into(),
                tags: (0..r.below(3))
                    .map(|_| r.pick(&["prod", "eu", "x"]).to_string())
                    .collect(),
            },
            time_ms,
        );
        if r.coin() {
            e.session = Some(SessionRef {
                id: r.below(3) as u64,
                name: r.pick(&["deploy-api", "work", "x"]).into(),
            });
        }
        if r.coin() {
            e.pane = Some(PaneRef {
                id: r.below(3) as u64,
                title: "t".into(),
                cwd: None,
                parked: r.coin(),
            });
        }
        if r.coin() {
            e.data
                .insert("exit_code".into(), (r.below(4) as i64).into());
        }
        if r.coin() {
            e.data
                .insert("duration_ms".into(), (r.below(2_000_000) as u64).into());
        }
        if r.below(4) == 0 {
            e.data.insert("parked".into(), true.into());
        }
        e
    }

    fn facts(r: &mut Rng) -> Facts {
        Facts {
            session_focused: r.coin(),
            pane_visible: r.coin(),
            client_attached: r.coin(),
            app_running: r.coin(),
            idle_minutes: r.coin().then(|| r.below(30) as u32),
        }
    }

    #[test]
    fn the_indexed_evaluation_equals_the_reference_on_random_rule_sets() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let mut delivered = 0;
        for _ in 0..300 {
            let rs = rule_set(&mut r);
            let (mut a, mut b) = (Cooldowns::default(), Cooldowns::default());
            let mut time_ms = 1_794_837_787_412 + r.below(86_400_000) as u64;
            for _ in 0..40 {
                time_ms += r.below(90_000) as u64;
                let e = event(&mut r, time_ms);
                let f = facts(&mut r);
                let now = SystemTime::UNIX_EPOCH + Duration::from_millis(time_ms);
                let new = rs.evaluate(&e, &f, now, &mut a);
                let old = rs.evaluate_reference(&e, &f, now, &mut b);
                assert_eq!(new, old, "{e:?} {f:?}");
                assert_eq!(a.last, b.last, "cooldowns");
                delivered += new.len();
            }
        }
        assert!(delivered > 1000, "the sets deliver: {delivered}");
    }
}
