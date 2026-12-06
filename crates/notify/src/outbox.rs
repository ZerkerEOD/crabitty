//! Delivery: the outbox journal, the channel trait and templates (spec
//! 14.1, 14.3). The daemon's delivery workers, the desktop channel and the
//! `test`/`log` channels are WP-EVENTS'; they drive an [`Outbox`] with
//! [`Outbox::take_due`] and [`Outbox::complete`] (or [`Outbox::run_due`]).
//!
//! # Journal format (`<state>/sessiond/outbox/`, ours; spec 14.3)
//!
//! The directory (0700) holds segments named `<16 lowercase hex>.seg`
//! (0600), read in name order. A segment is `b"HOB1"` followed by records;
//! a record is `len: u32 LE`, `crc: u32 LE` (CRC-32/ISO-HDLC of the
//! payload), then `len` bytes of payload (at most 256 KiB): one JSON
//! object with an `op`:
//!
//! - `{"op":"enq","seq":N,"at":ms,"next":ms,"attempt":A,"ch":…,"kind":…,
//!   "rule":…,"tpl":"short"|"full"|"json","cmd":bool,"e":{event 12.1}}`:
//!   a delivery written before its first attempt (`at` is when it was
//!   enqueued, `next` when it is due).
//! - `{"op":"retry","seq":N,"attempt":A,"next":ms}`: an attempt failed.
//! - `{"op":"done","seq":N,"at":ms,"ok":bool}`: settled (delivered, or
//!   given up); `(event id, channel)` is never sent again.
//! - `{"op":"key","id":…,"ch":…,"at":ms}`: a settled pair carried over by
//!   compaction (kept 7 days).
//!
//! Replay is idempotent (a later `enq` of a known `seq` replaces it), so a
//! crash at any point of a compaction leaves a readable journal. A record
//! with a bad length or checksum ends its segment (a torn write); a
//! well-framed record that does not parse is skipped. The newest segment
//! is appended to until it reaches 1 MiB; when every delivery enqueued in
//! an older segment has settled, the journal is compacted: the pending
//! deliveries and the settled pairs are written to a new segment
//! (`.tmp`, synced, renamed) and the older segments removed. Opening the
//! journal compacts it too. Symbolic links are refused.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::{Event, EventKind, EventLimits, RateLimit};

/// How a delivery's text is rendered (spec 14.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Template {
    /// `"<type> · <session>/<pane title> · <host label>"` plus the key
    /// `data` field.
    #[default]
    Short,
    /// `short` plus `cwd` and every `data` field.
    Full,
    /// The 12.1 envelope.
    Json,
}

impl Template {
    fn as_str(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Full => "full",
            Self::Json => "json",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "short" => Some(Self::Short),
            "full" => Some(Self::Full),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// One (event, channel) delivery.
#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    /// The event.
    pub event: Event,
    /// The channel's name (`[[notify.channel]] name`).
    pub channel: String,
    /// The channel's kind (`desktop`, `log`, `push`, `test`, or a plugin kind).
    pub kind: String,
    /// The rule that matched.
    pub rule: String,
    /// Rendering.
    pub template: Template,
    /// The rule asked for command text (`include_command`).
    pub include_command: bool,
    /// Attempts so far.
    pub attempt: u32,
}

/// The key `data` field `short` shows, per type (14.3).
fn key_field(k: &EventKind) -> Option<&'static str> {
    Some(match k {
        EventKind::ClientReattached => "client_kind",
        EventKind::ClientDetached | EventKind::SessionExited => "reason",
        EventKind::TransportLost => "transport",
        EventKind::TransportRestored | EventKind::HostRecovered => "down_ms",
        EventKind::HostUnreachable => "deadline_s",
        EventKind::SessionCreated => "resurrected",
        EventKind::PaneExited | EventKind::CommandFinished | EventKind::ShellCommandEnded => {
            "exit_code"
        }
        EventKind::ShellCommandStarted => "command",
        EventKind::OutputMatched => "excerpt",
        EventKind::Activity => "quiet_ms",
        EventKind::Silence => "seconds",
        EventKind::OscNotify => "body",
        EventKind::DevicePaired | EventKind::DeviceRevoked => "name",
        EventKind::DeviceAuthFailed => "count",
        EventKind::ServiceGrantFailed => "reason",
        EventKind::ServiceEnding => "service",
        EventKind::SyncConflict => "file",
        EventKind::DeviceLeft => "name",
        EventKind::Bell | EventKind::ShellPrompt | EventKind::Plugin { .. } => return None,
    })
}

fn plain(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Delivery {
    /// The event as this delivery may show it: sanitised (12.1), and
    /// without `data.command` unless the rule set `include_command`.
    #[must_use]
    pub fn shown_event(&self) -> Event {
        let mut e = self.event.normalized(&EventLimits::default());
        if !self.include_command && e.data.remove("command").is_some() {
            e.untrusted.retain(|p| p != "data.command");
        }
        e
    }

    /// `"<type> · <session>/<pane title> · <host label>"` (parts that
    /// do not apply left out).
    #[must_use]
    pub fn headline(&self) -> String {
        let e = self.shown_event();
        let mut parts = vec![e.kind.as_type()];
        match (&e.session, &e.pane) {
            (Some(s), Some(p)) => parts.push(format!("{}/{}", s.name, p.title)),
            (Some(s), None) => parts.push(s.name.clone()),
            (None, Some(p)) => parts.push(p.title.clone()),
            (None, None) => {}
        }
        parts.push(if e.host.label.is_empty() {
            e.host.id.clone()
        } else {
            e.host.label.clone()
        });
        parts.join(" · ")
    }

    /// The text for this delivery's template (14.3): plain text, one item
    /// per line, every program-controlled field sanitised; a channel must
    /// escape it for its own format and never render it as markup.
    /// `json` is [`Delivery::envelope`].
    #[must_use]
    pub fn render(&self) -> String {
        let e = self.shown_event();
        let mut out = self.headline();
        match self.template {
            Template::Json => return self.envelope(),
            Template::Short => {
                if let Some(k) = key_field(&e.kind)
                    && let Some(v) = e.data.get(k)
                {
                    out.push_str(&format!("\n{k}: {}", plain(v)));
                }
            }
            Template::Full => {
                if let Some(c) = e.pane.as_ref().and_then(|p| p.cwd.as_ref()) {
                    out.push_str(&format!("\ncwd: {c}"));
                }
                let mut keys: Vec<&String> = e.data.keys().collect();
                keys.sort();
                for k in keys {
                    out.push_str(&format!("\n{k}: {}", plain(&e.data[k])));
                }
            }
        }
        out
    }

    /// The 12.1 envelope this delivery may send (`data.command` only with
    /// `include_command`).
    #[must_use]
    pub fn envelope(&self) -> String {
        self.shown_event().to_json()
    }
}

/// Why a delivery failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryError {
    /// Worth retrying (spec 14.3's backoff).
    pub retryable: bool,
    /// For the event log (never contains the secret).
    pub message: String,
}

/// Delivers to one channel kind; implemented by the daemon (built-in kinds
/// and plugin channels through its plugin host) and by the GUI for local
/// rules.
pub trait ChannelSink: Send + Sync {
    /// Delivers; called on a delivery worker with a 10 s budget.
    fn deliver(&self, d: &Delivery) -> Result<(), DeliveryError>;
}

/// The outbox's limits (spec 14.3 defaults).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutboxLimits {
    /// Pending deliveries (10 000).
    pub max_entries: usize,
    /// Bytes of pending deliveries' records (16 MiB).
    pub max_bytes: usize,
    /// A segment is closed at this size (1 MiB).
    pub segment_bytes: usize,
    /// First retry delay (5 s), doubling.
    pub retry_first: Duration,
    /// Longest retry delay (1 h).
    pub retry_cap: Duration,
    /// A delivery is given up this long after it was enqueued (24 h).
    pub give_up_after: Duration,
    /// Attempts after which a delivery is given up whatever the clock
    /// says (ours: 64; 24 h of the backoff is about 33).
    pub max_attempts: u32,
    /// Settled pairs are remembered this long (7 days).
    pub settled_keep: Duration,
    /// Most settled pairs remembered (ours: 16 384; the oldest go first).
    pub settled_max: usize,
}

impl Default for OutboxLimits {
    fn default() -> Self {
        Self {
            max_entries: 10_000,
            max_bytes: 16 << 20,
            segment_bytes: 1 << 20,
            retry_first: Duration::from_secs(5),
            retry_cap: Duration::from_secs(3600),
            give_up_after: Duration::from_secs(24 * 3600),
            max_attempts: 64,
            settled_keep: Duration::from_secs(7 * 86_400),
            settled_max: 16_384,
        }
    }
}

/// What [`Outbox::enqueue`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enqueued {
    /// Journalled; its sequence number.
    Queued(u64),
    /// This (event, channel) is pending or was settled already.
    Duplicate,
    /// Not journalled.
    Dropped {
        /// Why.
        reason: DropReason,
        /// The first drop since the last delivery was queued: the caller
        /// writes one `log` entry for the whole run of drops.
        first: bool,
    },
}

/// Why a delivery was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// The channel's token bucket was empty.
    RateLimited,
    /// The outbox's entry or byte cap was reached.
    Full,
}

/// The outcome of one attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settlement {
    /// Delivered and settled.
    Delivered,
    /// Failed; tried again at this time.
    Retry {
        /// When.
        at: SystemTime,
    },
    /// Failed for good and settled (`gave_up`: after 24 h or the attempt
    /// cap; else the error was not retryable); log `delivery.failed`.
    Failed {
        /// Retries were exhausted.
        gave_up: bool,
    },
    /// Not a delivery this outbox has in flight.
    Unknown,
}

/// A delivery handed to a worker.
#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    /// Its sequence number (for [`Outbox::complete`]).
    pub seq: u64,
    /// The delivery (`attempt`: attempts before this one).
    pub delivery: Delivery,
}

/// Counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutboxStats {
    /// Pending deliveries (including in flight).
    pub pending: usize,
    /// Handed to workers and not completed.
    pub in_flight: usize,
    /// Bytes of pending deliveries' records.
    pub bytes: usize,
    /// Settled pairs remembered.
    pub settled: usize,
    /// Dropped by a channel's token bucket.
    pub dropped_rate_limited: u64,
    /// Dropped by the global caps.
    pub dropped_full: u64,
    /// Refused as duplicates.
    pub duplicates: u64,
    /// Pending deliveries recovered when the journal was opened.
    pub recovered: usize,
    /// Records skipped or segments cut short while reading the journal.
    pub damaged: usize,
    /// Compactions.
    pub compactions: u64,
}

const MAGIC: &[u8; 4] = b"HOB1";
const RECORD_MAX: usize = 256 << 10;
/// Largest segment read (a compaction snapshot can exceed 1 MiB).
const SEGMENT_READ_MAX: u64 = 64 << 20;

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

/// CRC-32/ISO-HDLC (the zlib and PNG checksum; a torn-write check, not a
/// security measure).
fn crc32(b: &[u8]) -> u32 {
    !b.iter().fold(!0u32, |c, &x| {
        CRC[((c ^ u32::from(x)) & 0xff) as usize] ^ (c >> 8)
    })
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 8);
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(&crc32(payload).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// One journal record.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
enum Record {
    Enq {
        seq: u64,
        at: u64,
        next: u64,
        d: Delivery,
    },
    Retry {
        seq: u64,
        attempt: u32,
        next: u64,
    },
    Done {
        seq: u64,
        at: u64,
    },
    Key {
        id: String,
        ch: String,
        at: u64,
    },
}

fn record_json(r: &Record) -> String {
    use serde_json::json;
    let v = match r {
        Record::Enq { seq, at, next, d } => {
            let e: serde_json::Value =
                serde_json::from_str(&d.event.to_json()).unwrap_or(serde_json::Value::Null);
            json!({"op": "enq", "seq": seq, "at": at, "next": next, "attempt": d.attempt,
                   "ch": d.channel, "kind": d.kind, "rule": d.rule, "tpl": d.template.as_str(),
                   "cmd": d.include_command, "e": e})
        }
        Record::Retry { seq, attempt, next } => {
            json!({"op": "retry", "seq": seq, "attempt": attempt, "next": next})
        }
        Record::Done { seq, at } => json!({"op": "done", "seq": seq, "at": at}),
        Record::Key { id, ch, at } => json!({"op": "key", "id": id, "ch": ch, "at": at}),
    };
    v.to_string()
}

fn short_str(
    o: &serde_json::Map<String, serde_json::Value>,
    k: &str,
    max: usize,
) -> Option<String> {
    o.get(k)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= max)
        .map(str::to_string)
}

fn parse_record(payload: &[u8]) -> Option<Record> {
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    let o = v.as_object()?;
    let u = |k: &str| o.get(k).and_then(serde_json::Value::as_u64);
    Some(match o.get("op")?.as_str()? {
        "enq" => {
            let e = o.get("e")?;
            let event = Event::from_json(&e.to_string(), &EventLimits::default()).ok()?;
            Record::Enq {
                seq: u("seq")?,
                at: u("at")?,
                next: u("next")?,
                d: Delivery {
                    event,
                    channel: short_str(o, "ch", 64)?,
                    kind: short_str(o, "kind", 64)?,
                    rule: short_str(o, "rule", 128)?,
                    template: Template::parse(o.get("tpl")?.as_str()?)?,
                    include_command: o.get("cmd")?.as_bool()?,
                    attempt: u32::try_from(u("attempt")?).ok()?,
                },
            }
        }
        "retry" => Record::Retry {
            seq: u("seq")?,
            attempt: u32::try_from(u("attempt")?).ok()?,
            next: u("next")?,
        },
        "done" => Record::Done {
            seq: u("seq")?,
            at: u("at")?,
        },
        "key" => Record::Key {
            id: short_str(o, "id", 26).filter(|s| crate::event::is_ulid(s))?,
            ch: short_str(o, "ch", 64)?,
            at: u("at")?,
        },
        _ => return None,
    })
}

/// Reads a segment's records; also returns how many records were skipped
/// or whether the segment was cut short (counted as damage).
fn scan(b: &[u8]) -> (Vec<Record>, usize) {
    if b.len() < 4 || &b[..4] != MAGIC {
        return (Vec::new(), 1);
    }
    let mut out = Vec::new();
    let mut damaged = 0;
    let mut i = 4;
    while i < b.len() {
        let Some(h) = b.get(i..i + 8) else {
            damaged += 1;
            break;
        };
        let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let crc = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        if len > RECORD_MAX {
            damaged += 1;
            break;
        }
        let Some(p) = b.get(i + 8..i + 8 + len) else {
            damaged += 1;
            break;
        };
        if crc32(p) != crc {
            damaged += 1;
            break;
        }
        match parse_record(p) {
            Some(r) => out.push(r),
            None => damaged += 1,
        }
        i += 8 + len;
    }
    (out, damaged)
}

#[derive(Clone, Debug)]
struct Entry {
    delivery: Delivery,
    enq_at: u64,
    next_at: u64,
    bytes: usize,
    segment: u64,
    in_flight: bool,
}

/// The journal's meaning: pending deliveries and settled pairs.
#[derive(Clone, Debug, Default)]
struct State {
    entries: BTreeMap<u64, Entry>,
    pending_keys: HashSet<(String, String)>,
    settled: HashMap<(String, String), u64>,
    next_seq: u64,
    bytes: usize,
}

fn key_of(d: &Delivery) -> (String, String) {
    (d.event.id.clone(), d.channel.clone())
}

impl State {
    fn apply(&mut self, r: Record, segment: u64, bytes: usize) {
        match r {
            Record::Enq { seq, at, next, d } => {
                let key = key_of(&d);
                self.next_seq = self.next_seq.max(seq.saturating_add(1));
                if let Some(old) = self.entries.get_mut(&seq) {
                    if key_of(&old.delivery) == key {
                        self.bytes = self.bytes - old.bytes + bytes;
                        *old = Entry {
                            delivery: d,
                            enq_at: at,
                            next_at: next,
                            bytes,
                            segment,
                            in_flight: false,
                        };
                    }
                    return;
                }
                if self.settled.contains_key(&key) || self.pending_keys.contains(&key) {
                    return;
                }
                self.pending_keys.insert(key);
                self.bytes += bytes;
                self.entries.insert(
                    seq,
                    Entry {
                        delivery: d,
                        enq_at: at,
                        next_at: next,
                        bytes,
                        segment,
                        in_flight: false,
                    },
                );
            }
            Record::Retry { seq, attempt, next } => {
                if let Some(e) = self.entries.get_mut(&seq) {
                    e.delivery.attempt = attempt;
                    e.next_at = next;
                }
            }
            Record::Done { seq, at } => {
                if let Some(e) = self.entries.remove(&seq) {
                    let key = key_of(&e.delivery);
                    self.pending_keys.remove(&key);
                    self.bytes -= e.bytes;
                    self.settled.insert(key, at);
                }
            }
            Record::Key { id, ch, at } => {
                let key = (id, ch);
                if !self.pending_keys.contains(&key) {
                    let t = self.settled.entry(key).or_insert(at);
                    *t = (*t).max(at);
                }
            }
        }
    }

    fn prune_settled(&mut self, now: u64, l: &OutboxLimits) {
        let keep = l.settled_keep.as_millis() as u64;
        self.settled.retain(|_, t| *t > now || now - *t < keep);
        if self.settled.len() > l.settled_max {
            let mut ts: Vec<u64> = self.settled.values().copied().collect();
            ts.sort_unstable();
            // Drop the oldest eighth beyond the cap at once.
            let drop = self.settled.len() - l.settled_max + l.settled_max / 8;
            let cut = ts[drop.min(ts.len()) - 1];
            self.settled.retain(|_, t| *t > cut);
        }
    }
}

/// Replays one segment's bytes into an empty journal state (the fuzz
/// target's body); returns the pending deliveries found.
#[doc(hidden)]
#[must_use]
pub fn replay_segment(b: &[u8]) -> usize {
    let mut s = State::default();
    let (recs, _) = scan(b);
    for r in recs {
        let n = record_json(&r).len() + 8;
        s.apply(r, 0, n);
    }
    s.prune_settled(0, &OutboxLimits::default());
    s.entries.len()
}

/// A channel's token bucket (one token is `per` in milliseconds units).
#[derive(Clone, Copy, Debug)]
struct Bucket {
    units: u128,
    last: u64,
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX / 2)) as u64)
}

fn at(ms: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
}

fn seg_name(id: u64) -> String {
    format!("{id:016x}.seg")
}

fn seg_id(name: &str) -> Option<u64> {
    let hex = name.strip_suffix(".seg")?;
    (hex.len() == 16
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| u64::from_str_radix(hex, 16).ok())
    .flatten()
    // Planted names near the top of the range are ignored, so the next id
    // can never overflow.
    .filter(|id| *id < 1 << 60)
}

fn create_private(p: &Path) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)
}

fn sync_dir(dir: &Path) {
    // Directories cannot be opened for syncing on every platform.
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// The append-only delivery journal (`<state>/sessiond/outbox/`) with its
/// per-channel deduplication, retries, rate limits and caps (spec 14.3).
/// Every method takes the current time, so tests drive the clock.
#[derive(Debug)]
pub struct Outbox {
    dir: PathBuf,
    limits: OutboxLimits,
    state: State,
    /// Current segment: id, file, size.
    cur: Option<(u64, File, usize)>,
    /// Highest segment id used.
    last_seg: u64,
    /// Pending entries per segment of their latest `enq` record.
    seg_live: BTreeMap<u64, usize>,
    rates: HashMap<String, RateLimit>,
    buckets: HashMap<String, Bucket>,
    stats: OutboxStats,
    dropping: bool,
}

fn io(e: std::io::Error, what: &str) -> String {
    format!("outbox: {what}: {e}")
}

impl Outbox {
    /// Opens (or creates) the journal in `dir` and recovers unsettled
    /// deliveries (default limits, the system clock).
    pub fn open(dir: &Path) -> Result<Self, String> {
        Self::open_with(dir, OutboxLimits::default(), SystemTime::now())
    }

    /// Opens (or creates) the journal with explicit limits and time.
    pub fn open_with(dir: &Path, limits: OutboxLimits, now: SystemTime) -> Result<Self, String> {
        match fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(format!("outbox: {} is not a directory", dir.display()));
            }
            Ok(_) => {}
            Err(_) => {
                fs::create_dir_all(dir).map_err(|e| io(e, "creating the directory"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                        .map_err(|e| io(e, "setting the directory's mode"))?;
                }
            }
        }
        let mut segs: Vec<u64> = Vec::new();
        for ent in fs::read_dir(dir).map_err(|e| io(e, "listing"))? {
            let ent = ent.map_err(|e| io(e, "listing"))?;
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.ends_with(".seg.tmp") {
                let _ = fs::remove_file(ent.path());
            } else if let Some(id) = seg_id(name) {
                segs.push(id);
            }
        }
        segs.sort_unstable();
        let mut o = Self {
            dir: dir.to_path_buf(),
            limits,
            state: State::default(),
            cur: None,
            last_seg: segs.last().copied().unwrap_or(0),
            seg_live: BTreeMap::new(),
            rates: HashMap::new(),
            buckets: HashMap::new(),
            stats: OutboxStats::default(),
            dropping: false,
        };
        for &id in &segs {
            let p = dir.join(seg_name(id));
            let ok =
                fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() <= SEGMENT_READ_MAX);
            if !ok {
                o.stats.damaged += 1;
                continue;
            }
            let b = fs::read(&p).map_err(|e| io(e, "reading a segment"))?;
            let (recs, damaged) = scan(&b);
            o.stats.damaged += damaged;
            for r in recs {
                let n = record_json(&r).len() + 8;
                o.state.apply(r, id, n);
            }
        }
        o.state.prune_settled(ms(now), &o.limits);
        o.stats.recovered = o.state.entries.len();
        o.compact()?;
        Ok(o)
    }

    /// Sets a channel's token bucket (default 30 per hour, burst 10).
    pub fn set_rate_limit(&mut self, channel: &str, r: RateLimit) {
        self.rates.insert(channel.to_string(), r);
        self.buckets.remove(channel);
    }

    /// Sets every channel's token bucket from a rule set's channels.
    pub fn configure(&mut self, channels: &[crate::rules::ChannelSpec]) {
        for c in channels {
            self.set_rate_limit(&c.name, c.rate_limit);
        }
    }

    fn take_token(&mut self, ch: &str, now: u64) -> bool {
        let r = self.rates.get(ch).copied().unwrap_or_default();
        // One token is `per` milliseconds' worth of units; a millisecond
        // adds `count` units, so refilling is exact.
        let per = r.per.as_millis().clamp(1, u128::from(u64::MAX)) as u64;
        let cap = u128::from(r.burst) * u128::from(per);
        let b = self.buckets.entry(ch.to_string()).or_insert(Bucket {
            units: cap,
            last: now,
        });
        if now > b.last {
            b.units = (b.units + u128::from(now - b.last) * u128::from(r.count)).min(cap);
        }
        // A clock that went back restarts refilling from the new time.
        b.last = now;
        if b.units >= u128::from(per) {
            b.units -= u128::from(per);
            true
        } else {
            false
        }
    }

    fn append(&mut self, r: &Record, sync: bool) -> Result<(u64, usize), String> {
        let rec = frame(record_json(r).as_bytes());
        if rec.len() - 8 > RECORD_MAX {
            return Err("outbox: record too large".into());
        }
        if self
            .cur
            .as_ref()
            .is_some_and(|(_, _, size)| *size >= self.limits.segment_bytes)
        {
            self.cur = None;
        }
        if self.cur.is_none() {
            self.last_seg += 1;
            let id = self.last_seg;
            let p = self.dir.join(seg_name(id));
            let mut f = create_private(&p).map_err(|e| io(e, "creating a segment"))?;
            f.write_all(MAGIC).map_err(|e| io(e, "writing"))?;
            self.cur = Some((id, f, MAGIC.len()));
            sync_dir(&self.dir);
        }
        let (id, f, size) = self.cur.as_mut().expect("current segment");
        f.write_all(&rec).map_err(|e| io(e, "writing"))?;
        if sync {
            f.sync_data().map_err(|e| io(e, "syncing"))?;
        }
        *size += rec.len();
        Ok((*id, rec.len()))
    }

    /// Writes a delivery before its first attempt (14.3), unless its
    /// (event id, channel) is pending or settled, its channel's bucket is
    /// empty, or the caps are reached.
    pub fn enqueue(&mut self, d: Delivery, now: SystemTime) -> Result<Enqueued, String> {
        let now = ms(now);
        let key = key_of(&d);
        if self.state.pending_keys.contains(&key) || self.state.settled.contains_key(&key) {
            self.stats.duplicates += 1;
            return Ok(Enqueued::Duplicate);
        }
        let first = !self.dropping;
        if self.state.entries.len() >= self.limits.max_entries
            || self.state.bytes >= self.limits.max_bytes
        {
            self.stats.dropped_full += 1;
            self.dropping = true;
            return Ok(Enqueued::Dropped {
                reason: DropReason::Full,
                first,
            });
        }
        if !self.take_token(&d.channel, now) {
            self.stats.dropped_rate_limited += 1;
            self.dropping = true;
            return Ok(Enqueued::Dropped {
                reason: DropReason::RateLimited,
                first,
            });
        }
        let seq = self.state.next_seq;
        let rec = Record::Enq {
            seq,
            at: now,
            next: now,
            d,
        };
        let (seg, n) = self.append(&rec, true)?;
        self.state.apply(rec, seg, n);
        *self.seg_live.entry(seg).or_default() += 1;
        self.dropping = false;
        Ok(Enqueued::Queued(seq))
    }

    /// Hands out up to `max` due deliveries, oldest first, marking them in
    /// flight (not journalled: after a crash they are due again).
    pub fn take_due(&mut self, now: SystemTime, max: usize) -> Vec<Lease> {
        let now = ms(now);
        let cap = self.limits.retry_cap.as_millis() as u64;
        let mut out = Vec::new();
        for (seq, e) in &mut self.state.entries {
            if out.len() >= max {
                break;
            }
            if e.in_flight {
                continue;
            }
            // A retry further away than the longest delay means the clock
            // went back: it is due now.
            if e.next_at > now.saturating_add(cap) {
                e.next_at = now;
            }
            if e.next_at <= now {
                e.in_flight = true;
                out.push(Lease {
                    seq: *seq,
                    delivery: e.delivery.clone(),
                });
            }
        }
        out
    }

    /// When the next delivery that is not in flight is due.
    #[must_use]
    pub fn next_due(&self) -> Option<SystemTime> {
        self.state
            .entries
            .values()
            .filter(|e| !e.in_flight)
            .map(|e| e.next_at)
            .min()
            .map(at)
    }

    fn backoff(&self, failures: u32) -> u64 {
        let first = self.limits.retry_first.as_millis() as u64;
        let cap = self.limits.retry_cap.as_millis() as u64;
        let shift = failures.saturating_sub(1).min(40);
        first.saturating_mul(1u64 << shift).min(cap)
    }

    /// Records the outcome of an attempt of `seq`.
    pub fn complete(
        &mut self,
        seq: u64,
        r: &Result<(), DeliveryError>,
        now: SystemTime,
    ) -> Result<Settlement, String> {
        let now = ms(now);
        let Some((failures, enq_at, seg)) = self
            .state
            .entries
            .get(&seq)
            .filter(|e| e.in_flight)
            .map(|e| (e.delivery.attempt + 1, e.enq_at, e.segment))
        else {
            return Ok(Settlement::Unknown);
        };
        let age = now.saturating_sub(enq_at);
        let outcome = match r {
            Ok(()) => Settlement::Delivered,
            Err(err)
                if err.retryable
                    && age < self.limits.give_up_after.as_millis() as u64
                    && failures < self.limits.max_attempts =>
            {
                let next = now + self.backoff(failures);
                let rec = Record::Retry {
                    seq,
                    attempt: failures,
                    next,
                };
                self.append(&rec, false)?;
                self.state.apply(rec, 0, 0);
                if let Some(e) = self.state.entries.get_mut(&seq) {
                    e.in_flight = false;
                }
                return Ok(Settlement::Retry { at: at(next) });
            }
            Err(err) => Settlement::Failed {
                gave_up: err.retryable,
            },
        };
        let rec = Record::Done { seq, at: now };
        self.append(&rec, false)?;
        self.state.apply(rec, 0, 0);
        if let Some(n) = self.seg_live.get_mut(&seg) {
            *n = n.saturating_sub(1);
        }
        self.state.prune_settled(now, &self.limits);
        // Compact once every delivery enqueued in an older segment has
        // settled.
        let cur = self.cur.as_ref().map(|c| c.0);
        if self
            .seg_live
            .iter()
            .any(|(s, n)| *n == 0 && cur != Some(*s))
        {
            self.compact()?;
        }
        Ok(outcome)
    }

    /// Delivers every due delivery through `sink` on this thread (tests
    /// and simple callers; the daemon uses workers).
    pub fn run_due(
        &mut self,
        sink: &dyn ChannelSink,
        now: SystemTime,
    ) -> Result<Vec<(Delivery, Settlement)>, String> {
        let mut out = Vec::new();
        for l in self.take_due(now, usize::MAX) {
            let r = sink.deliver(&l.delivery);
            out.push((l.delivery, self.complete(l.seq, &r, now)?));
        }
        Ok(out)
    }

    /// Whether `(event id, channel)` was settled (and is remembered).
    #[must_use]
    pub fn is_settled(&self, event_id: &str, channel: &str) -> bool {
        self.state
            .settled
            .contains_key(&(event_id.to_string(), channel.to_string()))
    }

    /// Counters.
    #[must_use]
    pub fn stats(&self) -> OutboxStats {
        OutboxStats {
            pending: self.state.entries.len(),
            in_flight: self.state.entries.values().filter(|e| e.in_flight).count(),
            bytes: self.state.bytes,
            settled: self.state.settled.len(),
            ..self.stats
        }
    }

    /// Rewrites the journal as one segment holding the pending deliveries
    /// and the settled pairs, then removes the older segments.
    fn compact(&mut self) -> Result<(), String> {
        self.cur = None;
        let id = self.last_seg + 1;
        let tmp = self.dir.join(format!("{}.tmp", seg_name(id)));
        let _ = fs::remove_file(&tmp);
        let mut buf = MAGIC.to_vec();
        let mut sizes = Vec::with_capacity(self.state.entries.len());
        for (seq, e) in &self.state.entries {
            let r = Record::Enq {
                seq: *seq,
                at: e.enq_at,
                next: e.next_at,
                d: e.delivery.clone(),
            };
            let f = frame(record_json(&r).as_bytes());
            sizes.push((*seq, f.len()));
            buf.extend_from_slice(&f);
        }
        for ((eid, ch), t) in &self.state.settled {
            let r = Record::Key {
                id: eid.clone(),
                ch: ch.clone(),
                at: *t,
            };
            buf.extend_from_slice(&frame(record_json(&r).as_bytes()));
        }
        let mut f = create_private(&tmp).map_err(|e| io(e, "creating a segment"))?;
        f.write_all(&buf).map_err(|e| io(e, "writing"))?;
        f.sync_all().map_err(|e| io(e, "syncing"))?;
        let path = self.dir.join(seg_name(id));
        fs::rename(&tmp, &path).map_err(|e| io(e, "renaming a segment"))?;
        sync_dir(&self.dir);
        for ent in fs::read_dir(&self.dir).map_err(|e| io(e, "listing"))? {
            let ent = ent.map_err(|e| io(e, "listing"))?;
            if let Some(old) = ent.file_name().to_str().and_then(seg_id)
                && old < id
            {
                fs::remove_file(ent.path()).map_err(|e| io(e, "removing a segment"))?;
            }
        }
        sync_dir(&self.dir);
        self.last_seg = id;
        self.state.bytes = 0;
        for (seq, n) in sizes {
            if let Some(e) = self.state.entries.get_mut(&seq) {
                e.segment = id;
                e.bytes = n;
                self.state.bytes += n;
            }
        }
        self.seg_live.clear();
        if !self.state.entries.is_empty() {
            self.seg_live.insert(id, self.state.entries.len());
        }
        // The snapshot is appended to until it is full.
        let f = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(|e| io(e, "opening a segment"))?;
        self.cur = Some((id, f, buf.len()));
        self.stats.compactions += 1;
        Ok(())
    }
}
