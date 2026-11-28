//! The append-only writer (FORMAT.md sections 1, 4, 6 and 8): segments,
//! the chain, signed checkpoints, rotation by size and day, retention,
//! clock-jump and crash recovery, and the fsync policy.

use std::io;
use std::time::Duration;

use crate::chain::{self, GENESIS, Hash, Signer};
use crate::clock::{self, Clock};
use crate::describe::GapReason;
use crate::record::{self, Body, Record, Val, body, body2};
use crate::store::Store;

/// Writer settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogConfig {
    /// A segment is closed before it would grow past this.
    pub segment_max: u64,
    /// A checkpoint at least every this many records.
    pub checkpoint_records: u64,
    /// And at least this often while records arrive.
    pub checkpoint_interval: Duration,
    /// Unsynced records are synced at the end of a batch after this long.
    pub sync_interval: Duration,
    /// Segments older than this many days are removed.
    pub retention_days: u64,
    /// Wall and monotonic clocks drifting apart by more than this is a
    /// clock jump.
    pub clock_jump: Duration,
    /// The format version of a new chain (an existing chain keeps its
    /// own).
    pub version: u64,
}

/// Default segment size: 8 MiB.
pub const SEGMENT_MAX: u64 = 8 << 20;
/// Default retention (owner's open question, plugins spec 15.3 item 5).
pub const RETENTION_DAYS: u64 = 90;

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            segment_max: SEGMENT_MAX,
            checkpoint_records: 256,
            checkpoint_interval: Duration::from_secs(30),
            sync_interval: Duration::from_secs(1),
            retention_days: RETENTION_DAYS,
            clock_jump: Duration::from_secs(120),
            version: record::VERSION,
        }
    }
}

/// A segment file name's parts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SegmentName {
    /// Index.
    pub index: u64,
    /// Day number (UTC).
    pub day: u64,
}

impl SegmentName {
    /// `seg-<index>-<YYYYMMDD>.jsonl`.
    pub fn file(&self) -> String {
        format!("seg-{:010}-{}.jsonl", self.index, clock::yyyymmdd(self.day))
    }

    /// Parses a file name.
    pub fn parse(name: &str) -> Option<Self> {
        let rest = name.strip_prefix("seg-")?.strip_suffix(".jsonl")?;
        let (i, d) = rest.split_once('-')?;
        if i.len() != 10 || !i.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            index: i.parse().ok()?,
            day: clock::parse_yyyymmdd(d)?,
        })
    }
}

/// The segments in a store, by index.
pub fn segments(store: &dyn Store) -> io::Result<Vec<SegmentName>> {
    let mut v: Vec<SegmentName> = store
        .list()?
        .iter()
        .filter_map(|n| SegmentName::parse(n))
        .collect();
    v.sort();
    Ok(v)
}

/// What opening found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// A new log was started.
    pub fresh: bool,
    /// Bytes cut off the end of the last segment (a torn record).
    pub torn_bytes: u64,
    /// What was cut, for the gap record (lossy text, at most 256 bytes).
    pub torn_text: String,
    /// The last record was not a shutdown checkpoint.
    pub unclean: bool,
    /// Segments present.
    pub segments: usize,
    /// The `chain` record was written by this open (a new version 2
    /// chain, or one whose first start stopped before it).
    pub chained: bool,
}

/// The writer.
pub struct AuditLog {
    store: Box<dyn Store>,
    clock: Box<dyn Clock>,
    cfg: LogConfig,
    signer: Option<Signer>,
    seg: SegmentName,
    seg_len: u64,
    next_seq: u64,
    head: Hash,
    since_signed: u64,
    last_checkpoint: Duration,
    last_sync: Duration,
    unsynced: bool,
    last_wall: u64,
    last_mono: Duration,
    last_signed: Option<(u64, Hash)>,
    /// The key of the last signed record that had one (FORMAT.md 5 rule 6).
    log_key: Option<String>,
    writing: bool,
    /// The chain's format version.
    version: u64,
    /// Complete lines in the open segment.
    seg_lines: u64,
    /// A sealed chain before this one (version 1 `log/`) that retention
    /// trims first.
    sealed: Option<Box<dyn Store>>,
    /// The chain's id (its `chain` record), when known.
    chain_id: Option<String>,
    /// The previous log's last record as the `chain` record names it.
    previous: Option<(u64, String)>,
}

impl std::fmt::Debug for AuditLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLog")
            .field("version", &self.version)
            .field("segment", &self.seg)
            .field("next_seq", &self.next_seq)
            .finish_non_exhaustive()
    }
}

/// The last valid record of a segment and the clean length up to it.
struct Tail {
    valid_len: u64,
    lines: u64,
    last: Option<(Record, Hash)>,
    last_key: Option<String>,
}

fn scan_tail(data: &[u8]) -> Tail {
    // Complete lines only; then drop unreadable lines from the end (a torn
    // write may leave zeros); never cut a valid line.
    let complete = data.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let mut lines: Vec<(usize, &[u8])> = Vec::new();
    let mut start = 0;
    for (i, &b) in data[..complete].iter().enumerate() {
        if b == b'\n' {
            lines.push((start, &data[start..i]));
            start = i + 1;
        }
    }
    while let Some((_, l)) = lines.last() {
        if record::parse_line(l).is_ok() {
            break;
        }
        lines.pop();
    }
    let valid_len = lines.last().map_or(0, |(s, l)| (s + l.len() + 1) as u64);
    let n = lines.len() as u64;
    let last_key = lines.iter().rev().find_map(|(_, l)| {
        let r = record::parse_line(l).ok()?;
        match r.kind.as_str() {
            "segment" | "checkpoint" => r.str("key").map(str::to_owned),
            "key" => r.str("current").map(str::to_owned),
            _ => None,
        }
    });
    let last = lines
        .last()
        .and_then(|(_, l)| record::parse_line(l).ok().map(|r| (r, chain::hash(l))));
    Tail {
        valid_len,
        lines: n,
        last,
        last_key,
    }
}

/// The last complete, readable record of the newest segment that has one,
/// with its hash; nothing is changed (the link to a sealed log).
pub fn last_record(store: &dyn Store) -> io::Result<Option<(Record, Hash)>> {
    for s in segments(store)?.iter().rev() {
        let data = store.read(&s.file())?;
        if let Some(l) = scan_tail(&data).last {
            return Ok(Some(l));
        }
    }
    Ok(None)
}

/// Whether the record `seq` with hash `hash` is in the chain of `store`
/// and nothing follows it but version 1 `retention` records. Those are
/// what the keeper of a sealed log appends ([`sealed_retention`]), so a
/// sealed log that ends like this has not changed since it was sealed at
/// that record. A complete line that is not a record, or any other record
/// after it, answers no; an unfinished last line is not looked at.
pub fn sealed_at(store: &dyn Store, seq: u64, hash: &Hash) -> io::Result<bool> {
    for s in segments(store)?.iter().rev() {
        let data = store.read(&s.file())?;
        // Up to the last line end, without it.
        let Some(end) = data.iter().rposition(|&b| b == b'\n') else {
            continue;
        };
        for line in data[..end].split(|&b| b == b'\n').rev() {
            let Ok(r) = record::parse_line(line) else {
                return Ok(false);
            };
            if r.seq == seq && chain::hash(line) == *hash {
                return Ok(true);
            }
            if r.v != record::V1 || r.kind != "retention" {
                return Ok(false);
            }
        }
    }
    Ok(false)
}

/// Whether every segment of a sealed chain is past `days` (so
/// [`sealed_retention`] removes it whole); false when it has none.
pub fn sealed_all_expired(store: &dyn Store, days: u64, now_ms: u64) -> io::Result<bool> {
    let segs = segments(store)?;
    let today = clock::day_of(now_ms);
    Ok(!segs.is_empty() && segs.iter().all(|s| s.day + days.max(1) < today))
}

/// A chain's id and the previous log's last record (seq, hash) as its
/// `chain` record names them.
pub type ChainRecord = (String, Option<(u64, String)>);

/// The `chain` record of a version 2 chain (seq 1, the second line of
/// segment 0), when segment 0 is still there: (id, previous seq and hash).
pub fn chain_record(store: &dyn Store) -> io::Result<Option<ChainRecord>> {
    let first = SegmentName { index: 0, day: 0 };
    let Some(seg) = segments(store)?
        .into_iter()
        .find(|s| s.index == first.index)
    else {
        return Ok(None);
    };
    let head = store.read_at(&seg.file(), 0, 2 * (record::MAX_LINE as u64 + 1))?;
    let Some(line) = head.split(|&b| b == b'\n').nth(1) else {
        return Ok(None);
    };
    let Ok(r) = record::parse_line(line) else {
        return Ok(None);
    };
    if r.kind != "chain" || r.v != record::V2 {
        return Ok(None);
    }
    let prev = r
        .u64("previous_seq")
        .zip(r.str("previous_hash").map(str::to_owned));
    Ok(r.str("id").map(|id| (id.to_owned(), prev)))
}

/// Retention of a sealed version 1 chain (FORMAT.md section 6): whole
/// segments older than `days` are removed from the oldest end after a
/// version 1 `retention` record is appended to the newest segment and
/// synced; the newest segment stays while any segment is kept. When every
/// segment is past the period, all are removed (no record is left to say
/// so). Nothing is written when the newest segment ends in an unreadable
/// line: the sealed log is never cut. Returns the segments removed.
pub fn sealed_retention(store: &mut dyn Store, days: u64, now_ms: u64) -> io::Result<u64> {
    let segs = segments(store)?;
    let Some(newest) = segs.last().cloned() else {
        return Ok(0);
    };
    let today = clock::day_of(now_ms);
    let expired = |s: &SegmentName| s.day + days.max(1) < today;
    if segs.iter().all(expired) {
        for s in &segs {
            store.remove(&s.file())?;
        }
        store.sync_dir()?;
        return Ok(segs.len() as u64);
    }
    let doomed: Vec<SegmentName> = segs
        .iter()
        .take_while(|s| expired(s) && s.index < newest.index)
        .cloned()
        .collect();
    let Some(last_doomed) = doomed.last() else {
        return Ok(0);
    };
    let data = store.read(&newest.file())?;
    let tail = scan_tail(&data);
    let (Some((head, head_hash)), true) = (tail.last, tail.valid_len == data.len() as u64) else {
        return Ok(0);
    };
    if head.v != record::V1 {
        return Ok(0);
    }
    let dd = store.read(&last_doomed.file())?;
    let Some((through, through_hash)) = scan_tail(&dd).last else {
        return Ok(0);
    };
    let r = Record::new(
        head.seq + 1,
        now_ms,
        head_hash,
        &body::retention(
            through.seq,
            &chain::hex(&through_hash),
            doomed.len() as u64,
            days,
        ),
    );
    let mut line = r.to_line().into_bytes();
    line.push(b'\n');
    let name = newest.file();
    if let Err(e) = store.append(&name, &line) {
        let _ = store.truncate(&name, data.len() as u64);
        return Err(e);
    }
    store.sync(&name)?;
    for s in &doomed {
        store.remove(&s.file())?;
    }
    store.sync_dir()?;
    Ok(doomed.len() as u64)
}

impl AuditLog {
    /// Opens the log in `store`, recovering from a crash: a torn or
    /// unreadable end of the last segment is cut off (reported in
    /// [`Recovery`]; the caller writes the gap records with
    /// [`AuditLog::record_recovery`]).
    pub fn open(
        store: Box<dyn Store>,
        clock: Box<dyn Clock>,
        cfg: LogConfig,
        signer: Option<Signer>,
    ) -> io::Result<(Self, Recovery)> {
        Self::open_with(store, clock, cfg, signer, &body2::Link::none())
    }

    /// As [`AuditLog::open`]; a new version 2 chain links the log before
    /// it with `link` in its `chain` record.
    pub fn open_with(
        store: Box<dyn Store>,
        clock: Box<dyn Clock>,
        cfg: LogConfig,
        signer: Option<Signer>,
        link: &body2::Link,
    ) -> io::Result<(Self, Recovery)> {
        let (mut log, mut rec) = Self::open_inner(store, clock, cfg, signer)?;
        if log.version == record::V2 && log.next_seq == 1 {
            let id = crate::runinfo::random_id();
            log.write_raw(&body2::chain(&id, link))?;
            log.sync_now()?;
            rec.chained = true;
            log.chain_id = Some(id);
            log.previous = link.previous_seq.zip(link.previous_hash.clone());
        } else if log.version == record::V2
            && let Ok(Some((id, prev))) = chain_record(log.store.as_ref())
        {
            log.chain_id = Some(id);
            log.previous = prev;
        }
        Ok((log, rec))
    }

    fn open_inner(
        mut store: Box<dyn Store>,
        clock: Box<dyn Clock>,
        cfg: LogConfig,
        signer: Option<Signer>,
    ) -> io::Result<(Self, Recovery)> {
        let segs = segments(store.as_ref())?;
        let now = clock.now_ms();
        let mono = clock.mono();
        let mut rec = Recovery {
            segments: segs.len(),
            ..Recovery::default()
        };
        let version = cfg.version;
        let mut log = Self {
            store: Box::new(crate::store::MemStore::new()),
            clock,
            cfg,
            signer,
            seg: SegmentName {
                index: 0,
                day: clock::day_of(now),
            },
            seg_len: 0,
            next_seq: 0,
            head: GENESIS,
            since_signed: 0,
            last_checkpoint: mono,
            last_sync: mono,
            unsynced: false,
            last_wall: now,
            last_mono: mono,
            last_signed: None,
            log_key: None,
            writing: false,
            version,
            seg_lines: 0,
            sealed: None,
            chain_id: None,
            previous: None,
        };
        let Some(last) = segs.last().cloned() else {
            log.store = store;
            rec.fresh = true;
            log.start_segment(
                SegmentName {
                    index: 0,
                    day: clock::day_of(now),
                },
                "start",
            )?;
            return Ok((log, rec));
        };
        let data = store.read(&last.file())?;
        let tail = scan_tail(&data);
        if tail.valid_len < data.len() as u64 {
            let cut = &data[tail.valid_len as usize..];
            rec.torn_bytes = cut.len() as u64;
            rec.torn_text = String::from_utf8_lossy(&cut[..cut.len().min(256)]).into_owned();
            store.truncate(&last.file(), tail.valid_len)?;
        }
        log.seg = last.clone();
        log.seg_len = tail.valid_len;
        log.seg_lines = tail.lines;
        log.log_key = tail.last_key;
        match tail.last {
            Some((r, h)) => {
                rec.unclean = !(r.kind == "checkpoint" && r.str("reason") == Some("shutdown"));
                log.version = r.v;
                log.next_seq = r.seq + 1;
                log.head = h;
                log.store = store;
            }
            None => {
                // The segment has no valid record (a crash while opening
                // it): continue from the previous segment and write its
                // header again.
                rec.unclean = true;
                if let Some(prev) = segs.iter().rev().nth(1) {
                    let pd = store.read(&prev.file())?;
                    let pt = scan_tail(&pd);
                    if let Some((r, h)) = pt.last {
                        log.version = r.v;
                        log.next_seq = r.seq + 1;
                        log.head = h;
                    }
                    if log.log_key.is_none() {
                        log.log_key = pt.last_key;
                    }
                }
                log.store = store;
                log.seg_len = 0;
                log.seg_lines = 0;
                // Written unsigned: a segment's first record must be its
                // header, so a key change (which needs a `key` record
                // first) waits for the next record.
                let signer = log.signer.take();
                let r = log.write_raw(&body::segment(last.index, "recovered", None));
                log.signer = signer;
                r?;
                log.sync_now()?;
            }
        }
        Ok((log, rec))
    }

    /// Writes the gap records a [`Recovery`] calls for.
    pub fn record_recovery(&mut self, r: &Recovery) -> io::Result<()> {
        if r.torn_bytes > 0 {
            self.gap(
                GapReason::TornRecord,
                Some(r.torn_bytes),
                vec![],
                &format!("cut off at start: {}", r.torn_text),
            )?;
        }
        if r.unclean && !r.fresh {
            self.gap(
                GapReason::UncleanShutdown,
                None,
                vec![],
                "the previous session ended without a shutdown checkpoint; records of its last moments may be missing",
            )?;
        }
        Ok(())
    }

    /// The configuration.
    pub fn config(&self) -> &LogConfig {
        &self.cfg
    }

    /// Changes the retention (live setting).
    pub fn set_retention_days(&mut self, days: u64) {
        self.cfg.retention_days = days.max(1);
    }

    /// The signer's public key, if signing.
    pub fn public_key(&self) -> Option<String> {
        self.signer.as_ref().map(Signer::public_hex)
    }

    /// Next sequence number.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Hash of the last record.
    pub fn head(&self) -> Hash {
        self.head
    }

    /// The latest signed record (the anchor), if any in this session.
    pub fn last_signed(&self) -> Option<(u64, Hash)> {
        self.last_signed
    }

    /// The open segment.
    pub fn segment(&self) -> &SegmentName {
        &self.seg
    }

    /// The chain's format version.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Where the last record is: the open segment's index and its line
    /// (from 1); `None` before the first record of the segment.
    pub fn last_position(&self) -> Option<(u64, u64)> {
        (self.seg_lines > 0).then_some((self.seg.index, self.seg_lines))
    }

    /// The chain's id (its `chain` record), when known: version 2 chains
    /// whose first segment is still there.
    pub fn chain_id(&self) -> Option<&str> {
        self.chain_id.as_deref()
    }

    /// Makes what was written durable now (a record that must be on disk
    /// before what it announces happens, such as `output-retention`).
    pub fn sync(&mut self) -> io::Result<()> {
        self.sync_now()
    }

    /// Gives retention a sealed chain to trim before this one.
    pub fn set_sealed(&mut self, store: Box<dyn Store>) {
        self.sealed = Some(store);
    }

    /// Whether checkpoints are signed now.
    pub fn signing(&self) -> bool {
        self.signer.is_some()
    }

    /// Signing starts (again) with `signer`: a `key` record from the key
    /// the chain last used (or none) to this one, then a signed checkpoint,
    /// synced. Nothing is written when it already signs with that key.
    pub fn resume_signing(&mut self, signer: Signer) -> io::Result<()> {
        let current = signer.public_hex();
        if self.public_key().as_deref() == Some(current.as_str()) {
            return Ok(());
        }
        self.signer = Some(signer);
        if self.log_key.is_none() {
            // The chain was never signed: say from where it is.
            self.append(&body::key(None, Some(&current)))?;
            self.log_key = Some(current);
        }
        // Another key than the chain's last one: the checkpoint's append
        // writes the `key` record first (`note_key`).
        self.checkpoint("periodic")?;
        Ok(())
    }

    /// The store (read access for the UI and export).
    pub fn store(&self) -> &dyn Store {
        self.store.as_ref()
    }

    fn sync_now(&mut self) -> io::Result<()> {
        self.store.sync(&self.seg.file())?;
        self.unsynced = false;
        self.last_sync = self.clock.mono();
        Ok(())
    }

    /// Appends one record line; no rotation, no clock checks.
    fn write_raw(&mut self, b: &Body) -> io::Result<u64> {
        let now = self.clock.now_ms();
        let Some(mut b) = b.at(self.version) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a version {} {} record does not fit a version {} chain",
                    b.v, b.kind, self.version
                ),
            ));
        };
        let signed = record::is_signed(b.kind);
        let key = self.public_key();
        if signed {
            // `key` is the second to last field of signed kinds.
            let k = b.values.len() - 2;
            b.values[k] = key.clone().map_or(Val::Null, Val::S);
        }
        let r = Record::new(self.next_seq, now, self.head, &b);
        let mut line = r.to_line();
        if signed && let Some(s) = &self.signer {
            line = s.sign_line(&line);
        }
        let mut bytes = line.into_bytes();
        let h = chain::hash(&bytes);
        bytes.push(b'\n');
        let name = self.seg.file();
        if let Err(e) = self.store.append(&name, &bytes) {
            // Never leave a partial line before the next record.
            let _ = self.store.truncate(&name, self.seg_len);
            return Err(e);
        }
        let seq = self.next_seq;
        self.seg_len += bytes.len() as u64;
        self.seg_lines += 1;
        self.next_seq += 1;
        self.head = h;
        self.unsynced = true;
        self.last_wall = now;
        self.last_mono = self.clock.mono();
        if signed {
            self.since_signed = 0;
            self.last_checkpoint = self.last_mono;
            self.last_signed = Some((seq, h));
            if key.is_some() {
                self.log_key = key;
            }
        } else {
            self.since_signed += 1;
        }
        Ok(seq)
    }

    fn start_segment(&mut self, name: SegmentName, reason: &str) -> io::Result<()> {
        self.seg = name;
        self.seg_len = 0;
        self.seg_lines = 0;
        self.write_raw(&body::segment(self.seg.index, reason, None))?;
        self.sync_now()?;
        self.store.sync_dir()
    }

    fn rotate(&mut self, reason: &str, day: u64) -> io::Result<()> {
        self.write_raw(&body::checkpoint("seal", self.since_signed, None))?;
        self.sync_now()?;
        let next = SegmentName {
            index: self.seg.index + 1,
            day,
        };
        self.start_segment(next, reason)?;
        self.apply_retention()?;
        Ok(())
    }

    /// Writes a key-change record when the signing key differs from the
    /// key the log last used.
    fn note_key(&mut self) -> io::Result<()> {
        let current = self.public_key();
        if current.is_some() && self.log_key.is_some() && current != self.log_key {
            let prev = self.log_key.clone();
            self.write_raw(&body::key(prev.as_deref(), current.as_deref()))?;
            self.log_key = current;
        }
        Ok(())
    }

    /// Appends a record: checks the clock, rotates when the day changed or
    /// the segment is full, and syncs gap records at once.
    pub fn append(&mut self, b: &Body) -> io::Result<u64> {
        if self.writing {
            return self.write_raw(b);
        }
        self.writing = true;
        let r = self.append_inner(b);
        self.writing = false;
        r
    }

    fn append_inner(&mut self, b: &Body) -> io::Result<u64> {
        self.note_key()?;
        let now = self.clock.now_ms();
        let mono = self.clock.mono();
        let expected = self
            .last_wall
            .saturating_add((mono.saturating_sub(self.last_mono)).as_millis() as u64);
        let drift = now.abs_diff(expected);
        if drift > self.cfg.clock_jump.as_millis() as u64 {
            let delta = now as i128 - expected as i128;
            self.write_raw(&body::gap(
                GapReason::ClockJump.as_str(),
                None,
                vec![],
                &format!("wall clock moved {delta} ms against the monotonic clock"),
            ))?;
            self.sync_now()?;
        }
        let day = clock::day_of(now);
        let size = Record::new(self.next_seq, now, self.head, b)
            .to_line()
            .len() as u64
            + 131;
        if day != self.seg.day {
            self.rotate("day", day)?;
        } else if self.seg_len > 0 && self.seg_len + size + 400 > self.cfg.segment_max {
            self.rotate("size", day)?;
        }
        let seq = self.write_raw(b)?;
        if b.kind == "gap" {
            self.sync_now()?;
        }
        Ok(seq)
    }

    /// Appends a gap record.
    pub fn gap(
        &mut self,
        reason: GapReason,
        count: Option<u64>,
        kinds: Vec<String>,
        detail: &str,
    ) -> io::Result<u64> {
        self.append(&body::gap(
            reason.as_str(),
            count,
            kinds,
            &record::clip(detail, 1024),
        ))
    }

    /// Writes a checkpoint now (and syncs it).
    pub fn checkpoint(&mut self, reason: &str) -> io::Result<u64> {
        let seq = self.append(&body::checkpoint(reason, self.since_signed, None))?;
        self.sync_now()?;
        Ok(seq)
    }

    /// End of a batch of events: a checkpoint when due (256 records or 30
    /// s), else a sync when unsynced records are older than a second.
    pub fn end_batch(&mut self) -> io::Result<()> {
        let mono = self.clock.mono();
        let due_records = self.since_signed >= self.cfg.checkpoint_records;
        let due_time = self.since_signed > 0
            && mono.saturating_sub(self.last_checkpoint) >= self.cfg.checkpoint_interval;
        if due_records || due_time {
            self.checkpoint("periodic")?;
        } else if self.unsynced && mono.saturating_sub(self.last_sync) >= self.cfg.sync_interval {
            self.sync_now()?;
        }
        Ok(())
    }

    /// A timer tick: a checkpoint if any record is not covered yet, and a
    /// day rotation when the day changed while idle.
    pub fn tick(&mut self) -> io::Result<()> {
        if self.since_signed > 0 {
            self.checkpoint("periodic")?;
        } else if self.unsynced {
            self.sync_now()?;
        }
        Ok(())
    }

    /// Ends the session: a shutdown checkpoint, synced.
    pub fn close(&mut self) -> io::Result<()> {
        self.checkpoint("shutdown")?;
        Ok(())
    }

    /// Retention of the sealed chain; `whole`: every segment goes, and a
    /// version 2 `retention` record naming the old log (`log`) is written
    /// and synced first.
    fn trim_sealed(&mut self, sealed: &mut dyn Store, whole: bool, now: u64) -> io::Result<u64> {
        let days = self.cfg.retention_days;
        if whole {
            let named = match self.previous.clone() {
                Some(p) => Some(p),
                None => last_record(sealed)?.map(|(r, h)| (r.seq, chain::hex(&h))),
            };
            if let Some((seq, hash)) = named {
                let n = segments(sealed)?.len() as u64;
                self.write_raw(&body2::retention(seq, &hash, n, days, Some("log")))?;
                self.sync_now()?;
            }
        }
        sealed_retention(sealed, days, now)
    }

    /// Removes segments older than the retention from the oldest end
    /// (never the open one), after appending and syncing a `retention`
    /// record. Returns how many were removed.
    pub fn apply_retention(&mut self) -> io::Result<u64> {
        let now = self.clock.now_ms();
        let days = self.cfg.retention_days;
        if let Some(mut sealed) = self.sealed.take() {
            // The sealed log goes whole: the chain says so first (the v2
            // `retention` kind with `log`), synced, then it is removed.
            let whole = self.version == record::V2
                && sealed_all_expired(sealed.as_ref(), days, now).unwrap_or(false);
            let r = self.trim_sealed(sealed.as_mut(), whole, now);
            // Nothing is left of a sealed log removed whole.
            if !(whole && r.is_ok()) {
                self.sealed = Some(sealed);
            }
            r?;
        }
        let today = clock::day_of(now);
        let segs = segments(self.store.as_ref())?;
        let mut doomed = Vec::new();
        for s in &segs {
            if s.index >= self.seg.index || s.day + self.cfg.retention_days >= today {
                break;
            }
            doomed.push(s.clone());
        }
        let Some(last) = doomed.last() else {
            return Ok(0);
        };
        let data = self.store.read(&last.file())?;
        let tail = scan_tail(&data);
        let Some((r, h)) = tail.last else {
            return Ok(0);
        };
        let b = if self.version == record::V2 {
            body2::retention(r.seq, &chain::hex(&h), doomed.len() as u64, days, None)
        } else {
            body::retention(r.seq, &chain::hex(&h), doomed.len() as u64, days)
        };
        self.write_raw(&b)?;
        self.sync_now()?;
        for s in &doomed {
            self.store.remove(&s.file())?;
        }
        self.store.sync_dir()?;
        Ok(doomed.len() as u64)
    }

    /// Every segment's bytes, in order (export).
    pub fn read_all(&self, limit: usize) -> io::Result<(Vec<u8>, bool)> {
        let segs = segments(self.store.as_ref())?;
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut total = 0usize;
        let mut cut = false;
        for s in segs.iter().rev() {
            let d = self.store.read(&s.file())?;
            if total + d.len() > limit && !parts.is_empty() {
                cut = true;
                break;
            }
            total += d.len();
            parts.push(d);
        }
        parts.reverse();
        Ok((parts.concat(), cut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::store::MemStore;

    #[test]
    fn segment_names() {
        let n = SegmentName {
            index: 7,
            day: 20_773,
        };
        assert_eq!(n.file(), "seg-0000000007-20261116.jsonl");
        assert_eq!(SegmentName::parse(&n.file()), Some(n));
        assert_eq!(SegmentName::parse("seg-7-20261116.jsonl"), None);
        assert_eq!(SegmentName::parse("seg-0000000007-20261116.json"), None);
    }

    #[test]
    fn opens_appends_and_reopens() {
        let store = MemStore::new();
        let clock = ManualClock::new(20_773 * clock::DAY_MS);
        let (mut log, r) = AuditLog::open(
            Box::new(store.clone()),
            Box::new(clock.clone()),
            LogConfig::default(),
            Some(Signer::from_seed(&[1; 32])),
        )
        .unwrap();
        assert!(r.fresh);
        log.gap(GapReason::EventsLost, Some(3), vec!["commands".into()], "")
            .unwrap();
        log.close().unwrap();
        let n = log.next_seq();
        drop(log);
        let (log, r) =
            AuditLog::open(Box::new(store), Box::new(clock), LogConfig::default(), None).unwrap();
        assert!(!r.unclean && !r.fresh && r.torn_bytes == 0);
        assert_eq!(log.next_seq(), n);
    }
}
