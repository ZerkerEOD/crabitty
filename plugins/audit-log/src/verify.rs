//! The offline verifier (FORMAT.md section 5): checks a chain (a log
//! folder or an export), or every chain of a data folder and the link
//! between them, and reports the first break with its position. Two
//! writers on one chain are reported as a fork with both branches, and
//! the verification goes on.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use crate::chain::{self, GENESIS, Hash};
use crate::folder;
use crate::log::{SegmentName, segments};
use crate::record::{self, ParseError, Record};
use crate::store::{DirStore, Store};

/// How many records back a fork is recognised (older ones are reported as
/// out of order).
pub const FORK_WINDOW: usize = 1 << 16;
/// Branches followed at once.
pub const MAX_BRANCHES: usize = 16;

/// What kind of break.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakKind {
    /// The last line has no line feed.
    Torn,
    /// A line is not a valid record.
    Malformed,
    /// An unsupported format version.
    Version,
    /// A segment is missing (an index gap, or leading segments no
    /// retention record accounts for).
    RemovedSegment,
    /// Records out of order or duplicated.
    Reordered,
    /// Records missing.
    Removed,
    /// A record's `prev` does not match the previous record.
    Tampered,
    /// A checkpoint's signature does not verify.
    BadSignature,
    /// A checkpoint signed by an unexpected key.
    WrongKey,
    /// The log ends before the anchor.
    Truncated,
    /// An unsigned checkpoint where signatures are required.
    Unsigned,
    /// Two writers continued the chain from the same record.
    Forked,
}

impl BreakKind {
    /// The name FORMAT.md uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Torn => "torn",
            Self::Malformed => "malformed",
            Self::Version => "version",
            Self::RemovedSegment => "removed-segment",
            Self::Reordered => "reordered",
            Self::Removed => "removed",
            Self::Tampered => "tampered",
            Self::BadSignature => "bad-signature",
            Self::WrongKey => "wrong-key",
            Self::Truncated => "truncated",
            Self::Unsigned => "unsigned",
            Self::Forked => "forked",
        }
    }
}

impl BreakKind {
    /// What it means, as a sentence start.
    pub fn words(self) -> &'static str {
        match self {
            Self::Torn => "The last record is incomplete",
            Self::Malformed => "A record cannot be read",
            Self::Version => "A record is in a format this version does not know",
            Self::RemovedSegment => "A log file is missing",
            Self::Reordered => "Records are out of order or repeated",
            Self::Removed => "Records are missing",
            Self::Tampered => "A record was changed",
            Self::BadSignature => "A checkpoint's signature does not match",
            Self::WrongKey => "A checkpoint is signed by another key",
            Self::Truncated => "The end of the log was cut off",
            Self::Unsigned => "A checkpoint is not signed",
            Self::Forked => "Two processes wrote the log at the same time",
        }
    }
}

/// The first break.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Break {
    /// What.
    pub kind: BreakKind,
    /// Segment file (or `export`).
    pub segment: String,
    /// Line, from 1 (0: the segment itself, or the end of the log).
    pub line: usize,
    /// The record's sequence number, when known.
    pub seq: Option<u64>,
    /// Explanation.
    pub detail: String,
}

/// Verification options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Every signed record must carry this key.
    pub expected_key: Option<[u8; 32]>,
    /// A checkpoint known from outside the log (seq, hash).
    pub anchor: Option<(u64, Hash)>,
    /// Unsigned checkpoints are breaks.
    pub require_signed: bool,
}

/// Directory or export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Segment files of a `log/` directory.
    Directory,
    /// One export file.
    Export,
}

/// Where a record is.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// Segment file (or `export`).
    pub segment: String,
    /// Line, from 1.
    pub line: usize,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} line {}", self.segment, self.line)
    }
}

/// One side of a fork, from the fork's sequence number on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branch {
    /// First and last sequence numbers.
    pub first_seq: u64,
    /// See `first_seq`.
    pub last_seq: u64,
    /// Where its first and last records are.
    pub first: Place,
    /// See `first`.
    pub last: Place,
    /// Records (by sequence numbers).
    pub records: u64,
}

/// Two branches from one record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fork {
    /// The sequence number both branches start with.
    pub seq: u64,
    /// The branch that was there first.
    pub existing: Branch,
    /// The branch that went back to `seq`.
    pub new: Branch,
    /// The log's last record continues the new branch (else the existing
    /// one).
    pub new_continues: bool,
}

impl Fork {
    /// The branch the end of the log does not continue: written by
    /// another process.
    pub fn foreign(&self) -> &Branch {
        if self.new_continues {
            &self.existing
        } else {
            &self.new
        }
    }

    /// The branch the end of the log continues.
    pub fn main(&self) -> &Branch {
        if self.new_continues {
            &self.new
        } else {
            &self.existing
        }
    }
}

/// A version 2 chain's `chain` record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChainStart {
    /// The chain's id.
    pub id: String,
    /// The previous log's folder.
    pub previous: Option<String>,
    /// Its last record's sequence number and hash.
    pub previous_seq: Option<u64>,
    /// See `previous_seq` (hex).
    pub previous_hash: Option<String>,
    /// Its state as the writer found it.
    pub previous_state: String,
}

/// Most findings listed (all are counted).
pub const MAX_FINDINGS: usize = 64;
/// Commands started and not ended that the `remote` check follows.
pub const MAX_OPEN_COMMANDS: usize = 1 << 16;

/// What a finding is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindingKind {
    /// A `remote` record whose `cmd` names no command of its run and pane
    /// that had started (a `begin`) and not ended (its `command`).
    OrphanRemote,
}

impl FindingKind {
    /// The name the report uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::OrphanRemote => "orphan-remote",
        }
    }

    /// What it means, as a sentence start.
    pub fn words(self) -> &'static str {
        match self {
            Self::OrphanRemote => "A connection record names a command that is not running",
        }
    }
}

/// Something found in a chain that verifies: the chain is intact, but a
/// record says something the records around it do not bear out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// What.
    pub kind: FindingKind,
    /// Where.
    pub place: Place,
    /// The record's sequence number.
    pub seq: u64,
}

/// The outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Findings (at most [`MAX_FINDINGS`]); they are not breaks.
    pub findings: Vec<Finding>,
    /// Findings in all.
    pub findings_total: u64,
    /// Records checked (up to the break).
    pub records: u64,
    /// Segments seen.
    pub segments: u64,
    /// First and last sequence numbers.
    pub first_seq: Option<u64>,
    /// See `first_seq`.
    pub last_seq: Option<u64>,
    /// Signed records (segment headers and checkpoints) with signatures.
    pub signed: u64,
    /// Signed kinds without signatures.
    pub unsigned: u64,
    /// The first key seen.
    pub key: Option<String>,
    /// Gap records by reason.
    pub gaps: BTreeMap<String, u64>,
    /// Records of kinds this verifier does not know.
    pub unknown_kinds: u64,
    /// Records after the last signed record.
    pub unsigned_tail: u64,
    /// The log ends with a shutdown or export checkpoint.
    pub sealed: bool,
    /// The log starts after removed records (retention, or a partial
    /// export): the first sequence number.
    pub starts_after: Option<u64>,
    /// The last signed record (seq, hash): the anchor to keep.
    pub last_signed: Option<(u64, String)>,
    /// The last record (seq, hash).
    pub last: Option<(u64, String)>,
    /// The first break, if any (a fork only when nothing else broke).
    pub broken: Option<Break>,
    /// Forks, in the order they were found.
    pub forks: Vec<Fork>,
    /// The chain's format version.
    pub version: Option<u64>,
    /// A version 2 chain's `chain` record.
    pub chain: Option<ChainStart>,
    /// The time of a version 2 `retention` record saying the previous
    /// log was removed whole (its `log` field), if the chain holds one.
    pub previous_removed: Option<u64>,
}

impl Report {
    /// No break.
    pub fn ok(&self) -> bool {
        self.broken.is_none()
    }

    /// Where the records of the branches the log's end does not continue
    /// are (first and last place of each).
    pub fn foreign(&self) -> Vec<(Place, Place)> {
        self.forks
            .iter()
            .map(|f| (f.foreign().first.clone(), f.foreign().last.clone()))
            .collect()
    }

    /// The state of this chain in a few machine-readable words, for the
    /// `chain` record of the chain after it: `ok`, or what is wrong.
    pub fn state_words(&self) -> String {
        let mut parts = Vec::new();
        if let Some(f) = self.forks.first() {
            parts.push(format!(
                "forked at {}: {} records by a second writer",
                f.seq,
                f.foreign().records
            ));
            if self.forks.len() > 1 {
                parts.push(format!("{} more forks", self.forks.len() - 1));
            }
        }
        if let Some(b) = &self.broken
            && b.kind != BreakKind::Forked
        {
            parts.push(format!(
                "{} at {} line {}",
                b.kind.name(),
                b.segment,
                b.line
            ));
        }
        if parts.is_empty() {
            "ok".to_owned()
        } else {
            record::clip(&parts.join("; "), 512)
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.broken {
            None => writeln!(f, "OK: the chain verifies")?,
            Some(b) => writeln!(
                f,
                "BROKEN ({}) at {} line {}{}: {}",
                b.kind.name(),
                b.segment,
                b.line,
                b.seq.map(|s| format!(" (seq {s})")).unwrap_or_default(),
                b.detail
            )?,
        }
        for k in &self.forks {
            for (b, which) in [(&k.existing, "first"), (&k.new, "second")] {
                let note = if std::ptr::eq(b, k.foreign()) {
                    "written by a second process at the same time"
                } else {
                    "continued by the end of the log"
                };
                writeln!(
                    f,
                    "fork at seq {}, {which} branch: seq {} to {}, {} to {} ({} records; {note})",
                    k.seq, b.first_seq, b.last_seq, b.first, b.last, b.records
                )?;
            }
        }
        if let Some(v) = self.version {
            writeln!(f, "format version: {v}")?;
        }
        if let Some(c) = &self.chain {
            match (&c.previous, c.previous_seq, &c.previous_hash) {
                (Some(p), Some(s), Some(h)) => writeln!(
                    f,
                    "follows {p} at seq {s} ({h}); its state then: {}",
                    c.previous_state
                )?,
                (Some(p), _, _) => {
                    writeln!(f, "follows {p}; its state then: {}", c.previous_state)?;
                }
                _ => writeln!(f, "starts a new log")?,
            }
        }
        writeln!(f, "records: {}, segments: {}", self.records, self.segments)?;
        if let (Some(a), Some(b)) = (self.first_seq, self.last_seq) {
            writeln!(f, "sequence: {a} to {b}")?;
        }
        if let Some(s) = self.starts_after {
            writeln!(
                f,
                "starts at seq {s}: earlier records were removed or not exported"
            )?;
        }
        writeln!(
            f,
            "signed checkpoints: {}, unsigned: {}",
            self.signed, self.unsigned
        )?;
        writeln!(
            f,
            "key: {}",
            self.key.as_deref().unwrap_or("none (no signed checkpoint)")
        )?;
        if let Some((s, h)) = &self.last_signed {
            writeln!(f, "anchor (last signed record): {s}:{h}")?;
        }
        writeln!(
            f,
            "records after the last signed record: {}{}",
            self.unsigned_tail,
            if self.unsigned_tail > 0 {
                " (not covered by a signature: their removal from the end is not detectable)"
            } else {
                ""
            }
        )?;
        writeln!(
            f,
            "sealed: {}",
            if self.sealed {
                "yes (ends with a shutdown or export checkpoint)"
            } else {
                "no (the writer is running, or crashed, or the end was cut)"
            }
        )?;
        for (r, n) in &self.gaps {
            writeln!(f, "gap records ({r}): {n}")?;
        }
        if self.unknown_kinds > 0 {
            writeln!(f, "records of unknown kinds: {}", self.unknown_kinds)?;
        }
        if self.findings_total > 0 {
            writeln!(
                f,
                "findings (the chain still verifies): {}",
                self.findings_total
            )?;
            for x in &self.findings {
                writeln!(
                    f,
                    "{} at {} (seq {}): {}",
                    x.kind.name(),
                    x.place,
                    x.seq,
                    x.kind.words()
                )?;
            }
        }
        Ok(())
    }
}

/// Lines of a segment; the second value says whether the last line is
/// torn (no line feed).
fn lines(data: &[u8]) -> (Vec<&[u8]>, bool) {
    let mut v: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    let torn = !data.is_empty() && !data.ends_with(b"\n");
    if !torn {
        v.pop();
    }
    (v, torn)
}

#[derive(Clone, Debug)]
struct Seen {
    hash: Hash,
    branch: usize,
    seg: usize,
    line: usize,
}

#[derive(Clone, Copy, Debug)]
struct Head {
    next: u64,
    hash: Hash,
    branch: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Track {
    last_seq: u64,
    seg: usize,
    line: usize,
}

#[derive(Clone, Copy, Debug)]
struct ForkAt {
    seq: u64,
    old: usize,
    old_first: (usize, usize),
    new: usize,
    new_first: (usize, usize),
}

struct State<'a> {
    opts: &'a Options,
    mode: Mode,
    report: Report,
    started: bool,
    genesis: bool,
    heads: Vec<Head>,
    cur: usize,
    tracks: Vec<Track>,
    recent: BTreeMap<u64, Vec<Seen>>,
    seg_names: Vec<String>,
    forks: Vec<ForkAt>,
    current_key: Option<[u8; 32]>,
    pending_key: Option<[u8; 32]>,
    last_index: Option<u64>,
    retained_through: Option<(u64, Hash)>,
    referenced: BTreeMap<u64, Hash>,
    seen: BTreeMap<u64, Vec<Hash>>,
    anchor_found: bool,
    anchor_mismatch: Option<(String, usize, u64)>,
    max_seq: u64,
    last: Option<Record>,
    /// The format revision whose kinds are known.
    rev: u32,
    /// Commands started and not ended: (run, pane, cmd).
    open_cmds: std::collections::HashSet<(String, u64, u64)>,
    open_order: std::collections::VecDeque<(String, u64, u64)>,
    /// Runs whose `session` start is in the part verified.
    runs_started: std::collections::HashSet<String>,
}

impl State<'_> {
    /// A `remote` record whose command is not running is a finding, when
    /// its run started within what is verified (else its `begin` may be in
    /// a part removed or not exported).
    fn check_remote(&mut self, r: &Record, seg: &str, n: usize) {
        let (Some(run), Some(pane), Some(cmd)) = (r.str("run"), r.u64("pane"), r.u64("cmd")) else {
            return;
        };
        if cmd == 0 || !self.runs_started.contains(run) {
            return;
        }
        if self.open_cmds.contains(&(run.to_owned(), pane, cmd)) {
            return;
        }
        self.report.findings_total += 1;
        if self.report.findings.len() < MAX_FINDINGS {
            self.report.findings.push(Finding {
                kind: FindingKind::OrphanRemote,
                place: Place {
                    segment: seg.to_owned(),
                    line: n,
                },
                seq: r.seq,
            });
        }
    }

    /// Follows commands started and ended, and runs started.
    fn follow(&mut self, r: &Record) {
        match r.kind.as_str() {
            "session" if r.str("event") == Some("start") => {
                if let Some(run) = r.str("run")
                    && self.runs_started.len() < MAX_OPEN_COMMANDS
                {
                    self.runs_started.insert(run.to_owned());
                }
            }
            "begin" => {
                if let (Some(run), Some(pane), Some(cmd)) =
                    (r.str("run"), r.u64("pane"), r.u64("cmd"))
                {
                    let k = (run.to_owned(), pane, cmd);
                    if self.open_cmds.insert(k.clone()) {
                        self.open_order.push_back(k);
                    }
                    // Ended commands leave their place in the order behind.
                    if self.open_order.len() > 2 * MAX_OPEN_COMMANDS {
                        let open = &self.open_cmds;
                        self.open_order.retain(|k| open.contains(k));
                    }
                    while self.open_cmds.len() > MAX_OPEN_COMMANDS {
                        let Some(old) = self.open_order.pop_front() else {
                            break;
                        };
                        self.open_cmds.remove(&old);
                    }
                }
            }
            "command" => {
                if let (Some(run), Some(pane), Some(cmd)) =
                    (r.str("run"), r.u64("pane"), r.u64("cmd"))
                {
                    self.open_cmds.remove(&(run.to_owned(), pane, cmd));
                }
            }
            _ => {}
        }
    }
    fn brk(&mut self, kind: BreakKind, seg: &str, line: usize, seq: Option<u64>, d: String) {
        if self.report.broken.is_none() {
            self.report.broken = Some(Break {
                kind,
                segment: seg.to_owned(),
                line,
                seq,
                detail: d,
            });
        }
    }

    fn place(&self, (seg, line): (usize, usize)) -> Place {
        Place {
            segment: self.seg_names.get(seg).cloned().unwrap_or_default(),
            line,
        }
    }

    fn remember(&mut self, seq: u64, s: Seen) {
        let v = self.recent.entry(seq).or_default();
        if v.len() < MAX_BRANCHES {
            v.push(s);
        }
        while self.recent.len() > FORK_WINDOW {
            self.recent.pop_first();
        }
    }

    /// The chain rules (4, 5 and the fork): false stops.
    fn link(&mut self, r: &Record, h: Hash, seg: &str, n: usize, ls: &[&[u8]], i: usize) -> bool {
        let seq = Some(r.seq);
        let at = (self.seg_names.len() - 1, n);
        if !self.started {
            self.started = true;
            self.heads.push(Head {
                next: r.seq.saturating_add(1),
                hash: h,
                branch: 0,
            });
            self.tracks.push(Track {
                last_seq: r.seq,
                seg: at.0,
                line: at.1,
            });
            self.cur = 0;
            self.remember(
                r.seq,
                Seen {
                    hash: h,
                    branch: 0,
                    seg: at.0,
                    line: at.1,
                },
            );
            return true;
        }
        let branch = if let Some(k) = self
            .heads
            .iter()
            .position(|hd| hd.next == r.seq && hd.hash == r.prev)
        {
            self.cur = k;
            self.heads[k].branch
        } else {
            let dup = self
                .recent
                .get(&r.seq)
                .is_some_and(|v| v.iter().any(|x| x.hash == h));
            let parent = (!dup && r.seq > 0)
                .then(|| self.recent.get(&(r.seq - 1)))
                .flatten()
                .and_then(|v| v.iter().find(|x| x.hash == r.prev))
                .cloned();
            let existing = self.recent.get(&r.seq).and_then(|v| v.first()).cloned();
            match (parent, existing) {
                (Some(_), Some(old)) if self.heads.len() < MAX_BRANCHES => {
                    let b = self.tracks.len();
                    self.tracks.push(Track::default());
                    self.heads.push(Head {
                        next: r.seq,
                        hash: r.prev,
                        branch: b,
                    });
                    self.cur = self.heads.len() - 1;
                    self.forks.push(ForkAt {
                        seq: r.seq,
                        old: old.branch,
                        old_first: (old.seg, old.line),
                        new: b,
                        new_first: at,
                    });
                    b
                }
                _ => {
                    let want = self.heads[self.cur].next;
                    if self.heads.iter().any(|hd| hd.next == r.seq) {
                        self.brk(
                            BreakKind::Tampered,
                            seg,
                            n,
                            seq,
                            format!(
                                "prev does not match the hash of the previous record (seq {}): that record or this one was changed",
                                r.seq.saturating_sub(1)
                            ),
                        );
                        return false;
                    }
                    let later = ls[i + 1..]
                        .iter()
                        .filter_map(|l| record::parse_line(l).ok())
                        .any(|x| x.seq == want);
                    let (kind, what) = if r.seq < want || later {
                        (BreakKind::Reordered, "out of order")
                    } else {
                        (BreakKind::Removed, "missing")
                    };
                    self.brk(
                        kind,
                        seg,
                        n,
                        seq,
                        format!("expected seq {want}, found {}: records {what}", r.seq),
                    );
                    return false;
                }
            }
        };
        let k = self.cur;
        self.heads[k].next = r.seq.saturating_add(1);
        self.heads[k].hash = h;
        self.tracks[branch] = Track {
            last_seq: r.seq,
            seg: at.0,
            line: at.1,
        };
        self.remember(
            r.seq,
            Seen {
                hash: h,
                branch,
                seg: at.0,
                line: at.1,
            },
        );
        true
    }

    /// Checks one record; false stops.
    #[allow(clippy::too_many_lines)]
    fn record(&mut self, seg: &str, seg_index: Option<u64>, ls: &[&[u8]], i: usize) -> bool {
        let line = ls[i];
        let n = i + 1;
        let r = match record::parse_line_rev(line, self.rev) {
            Ok(r) => r,
            Err(ParseError::Version(v)) => {
                self.brk(
                    BreakKind::Version,
                    seg,
                    n,
                    None,
                    format!("format version {v}"),
                );
                return false;
            }
            Err(e) => {
                self.brk(BreakKind::Malformed, seg, n, None, e.to_string());
                return false;
            }
        };
        let seq = Some(r.seq);
        // One version per chain.
        match self.report.version {
            None => self.report.version = Some(r.v),
            Some(v) if v != r.v => {
                self.brk(
                    BreakKind::Version,
                    seg,
                    n,
                    seq,
                    format!("a version {} record in a version {v} log", r.v),
                );
                return false;
            }
            Some(_) => {}
        }
        // Segment structure (rule 3).
        if r.kind == "segment" {
            let idx = r.u64("index").unwrap_or(u64::MAX);
            match (self.mode, seg_index) {
                (Mode::Directory, Some(fi)) if i != 0 || idx != fi => {
                    self.brk(
                        BreakKind::Malformed,
                        seg,
                        n,
                        seq,
                        format!("segment record with index {idx} where the file's header (index {fi}) belongs"),
                    );
                    return false;
                }
                (Mode::Export, _) => {
                    if let Some(l) = self.last_index
                        && idx != l + 1
                    {
                        self.brk(
                            BreakKind::RemovedSegment,
                            seg,
                            n,
                            seq,
                            format!("segment {idx} follows segment {l}"),
                        );
                        return false;
                    }
                    self.last_index = Some(idx);
                    self.report.segments += 1;
                }
                _ => {}
            }
        } else if self.mode == Mode::Directory && i == 0 {
            self.brk(
                BreakKind::Malformed,
                seg,
                n,
                seq,
                "the segment does not start with its header".into(),
            );
            return false;
        }
        let h = chain::hash(line);
        if !self.started {
            // Rule 7: the start.
            let genesis = r.seq == 0 && r.prev == GENESIS;
            if genesis {
                // The very first record.
                self.genesis = true;
            } else if r.kind != "segment" {
                self.brk(
                    BreakKind::Malformed,
                    seg,
                    n,
                    seq,
                    "the log neither starts at seq 0 nor with a segment header".into(),
                );
                return false;
            } else {
                self.report.starts_after = Some(r.seq);
                if self.mode == Mode::Directory {
                    let ok = match self.retained_through {
                        Some((s, hh)) => s + 1 > r.seq || (s + 1 == r.seq && hh == r.prev),
                        None => false,
                    };
                    if !ok {
                        self.brk(
                            BreakKind::RemovedSegment,
                            seg,
                            n,
                            seq,
                            format!(
                                "records before seq {} are missing and no retention record accounts for them",
                                r.seq
                            ),
                        );
                        return false;
                    }
                }
            }
        }
        if !self.link(&r, h, seg, n, ls, i) {
            return false;
        }
        // A version 2 chain starts with its segment header and its
        // `chain` record.
        if r.v == record::V2 {
            let second = self.genesis && r.seq == 1;
            if (r.kind == "chain") != second {
                self.brk(
                    BreakKind::Malformed,
                    seg,
                    n,
                    seq,
                    if second {
                        "the second record of a version 2 log is not its chain record".into()
                    } else {
                        "a chain record after the start of the log".into()
                    },
                );
                return false;
            }
            if r.kind == "chain" {
                self.report.chain = Some(ChainStart {
                    id: r.str("id").unwrap_or("").to_owned(),
                    previous: r.str("previous").map(str::to_owned),
                    previous_seq: r.u64("previous_seq"),
                    previous_hash: r.str("previous_hash").map(str::to_owned),
                    previous_state: r.str("previous_state").unwrap_or("").to_owned(),
                });
            }
        }
        // Signatures and keys (rule 6).
        if record::is_signed(&r.kind) {
            let key = r.str("key").and_then(chain::unhex::<32>);
            let sig = r.str("sig").and_then(chain::unhex::<64>);
            match (key, sig) {
                (Some(k), Some(s)) => {
                    if chain::verify_line(line, &k, &s).is_err() {
                        self.brk(
                            BreakKind::BadSignature,
                            seg,
                            n,
                            seq,
                            "the signature does not verify: the record was changed".into(),
                        );
                        return false;
                    }
                    if let Some(e) = self.opts.expected_key
                        && e != k
                    {
                        self.brk(
                            BreakKind::WrongKey,
                            seg,
                            n,
                            seq,
                            format!("signed by {}, expected {}", chain::hex(&k), chain::hex(&e)),
                        );
                        return false;
                    }
                    match self.current_key {
                        None => self.current_key = Some(k),
                        Some(c) if c == k => {}
                        Some(c) => {
                            if self.pending_key == Some(k) {
                                self.current_key = Some(k);
                                self.pending_key = None;
                            } else {
                                self.brk(
                                    BreakKind::WrongKey,
                                    seg,
                                    n,
                                    seq,
                                    format!(
                                        "signed by {} after {} without a key record",
                                        chain::hex(&k),
                                        chain::hex(&c)
                                    ),
                                );
                                return false;
                            }
                        }
                    }
                    if self.report.key.is_none() {
                        self.report.key = Some(chain::hex(&k));
                    }
                    self.report.signed += 1;
                    self.report.unsigned_tail = 0;
                    self.report.last_signed = Some((r.seq, chain::hex(&h)));
                }
                (None, None) => {
                    if self.opts.require_signed {
                        self.brk(
                            BreakKind::Unsigned,
                            seg,
                            n,
                            seq,
                            "an unsigned checkpoint".into(),
                        );
                        return false;
                    }
                    self.report.unsigned += 1;
                    self.report.unsigned_tail += 1;
                }
                _ => {
                    self.brk(
                        BreakKind::Malformed,
                        seg,
                        n,
                        seq,
                        "key and sig must both be present or both null".into(),
                    );
                    return false;
                }
            }
        } else {
            self.report.unsigned_tail += 1;
        }
        match r.kind.as_str() {
            "key" => self.pending_key = r.str("current").and_then(chain::unhex::<32>),
            "retention"
                if r.str("log").is_some()
                    && r.str("log")
                        == self
                            .report
                            .chain
                            .as_ref()
                            .and_then(|c| c.previous.as_deref()) =>
            {
                self.report.previous_removed = Some(r.t);
            }
            "gap" => {
                *self
                    .report
                    .gaps
                    .entry(r.str("reason").unwrap_or("").to_owned())
                    .or_default() += 1;
            }
            _ if record::schema_rev(r.v, &r.kind, self.rev).is_none() => {
                self.report.unknown_kinds += 1;
            }
            "remote" => self.check_remote(&r, seg, n),
            _ => self.follow(&r),
        }
        // Rule 8: with a fork two records can have the anchor's seq; one
        // of them must hash to it (checked at the end).
        if let Some((s, ah)) = self.opts.anchor
            && s == r.seq
        {
            if ah == h {
                self.anchor_found = true;
            } else {
                self.anchor_mismatch
                    .get_or_insert((seg.to_owned(), n, r.seq));
            }
        }
        if self.referenced.contains_key(&r.seq) {
            self.seen.entry(r.seq).or_default().push(h);
        }
        self.report.records += 1;
        self.report.first_seq.get_or_insert(r.seq);
        self.report.last_seq = Some(r.seq);
        self.max_seq = self.max_seq.max(r.seq);
        self.report.last = Some((r.seq, chain::hex(&h)));
        self.last = Some(r);
        true
    }
}

/// Verifies segments given as (name, bytes) in order.
pub fn verify_segments(segs: &[(String, Vec<u8>)], mode: Mode, opts: &Options) -> Report {
    verify_segments_as_of(segs, mode, opts, record::REVISION)
}

/// [`verify_segments`] by the rules of revision `rev` of the format: the
/// kinds a later revision added are unknown kinds, whose chain links are
/// still checked. What a verifier built before them does with a newer
/// chain.
pub fn verify_segments_as_of(
    segs: &[(String, Vec<u8>)],
    mode: Mode,
    opts: &Options,
    rev: u32,
) -> Report {
    let mut st = State {
        rev,
        open_cmds: std::collections::HashSet::new(),
        open_order: std::collections::VecDeque::new(),
        runs_started: std::collections::HashSet::new(),
        opts,
        mode,
        report: Report::default(),
        started: false,
        genesis: false,
        heads: Vec::new(),
        cur: 0,
        tracks: Vec::new(),
        recent: BTreeMap::new(),
        seg_names: Vec::new(),
        forks: Vec::new(),
        current_key: None,
        pending_key: None,
        last_index: None,
        retained_through: None,
        referenced: BTreeMap::new(),
        seen: BTreeMap::new(),
        anchor_found: false,
        anchor_mismatch: None,
        max_seq: 0,
        last: None,
    };
    // Pre-pass: retention records (rule 7).
    for (_, data) in segs {
        for l in data.split(|&b| b == b'\n') {
            // A retention record about the previous log removed whole
            // (`log`) names that log's records, not this chain's.
            if let Ok(r) = record::parse_line(l)
                && r.kind == "retention"
                && r.str("log").is_none()
                && let (Some(s), Some(h)) = (
                    r.u64("removed_through_seq"),
                    r.str("removed_through_hash").and_then(chain::unhex::<32>),
                )
            {
                st.referenced.insert(s, h);
                if st.retained_through.is_none_or(|(x, _)| s > x) {
                    st.retained_through = Some((s, h));
                }
            }
        }
    }
    'outer: for (name, data) in segs {
        let seg_index = match mode {
            Mode::Directory => {
                let Some(sn) = SegmentName::parse(name) else {
                    st.brk(
                        BreakKind::Malformed,
                        name,
                        0,
                        None,
                        "not a segment file name".into(),
                    );
                    break;
                };
                if let Some(l) = st.last_index
                    && sn.index != l + 1
                {
                    st.brk(
                        BreakKind::RemovedSegment,
                        name,
                        0,
                        None,
                        format!(
                            "segment {} follows segment {l}: {} segment(s) removed",
                            sn.index,
                            sn.index.saturating_sub(l + 1)
                        ),
                    );
                    break;
                }
                st.last_index = Some(sn.index);
                st.report.segments += 1;
                Some(sn.index)
            }
            Mode::Export => None,
        };
        st.seg_names.push(name.clone());
        let (ls, torn) = lines(data);
        if ls.is_empty() {
            st.brk(
                BreakKind::Malformed,
                name,
                0,
                None,
                "an empty segment".into(),
            );
            break;
        }
        for i in 0..ls.len() {
            if torn && i + 1 == ls.len() {
                st.brk(
                    BreakKind::Torn,
                    name,
                    i + 1,
                    None,
                    format!(
                        "the last line ({} bytes) has no line feed: a write was cut short",
                        ls[i].len()
                    ),
                );
                break 'outer;
            }
            if !st.record(name, seg_index, &ls, i) {
                break 'outer;
            }
        }
    }
    if st.report.broken.is_none() {
        for (s, h) in &st.referenced {
            if let Some(seen) = st.seen.get(s)
                && !seen.contains(h)
            {
                st.brk(
                    BreakKind::Tampered,
                    "retention",
                    0,
                    Some(*s),
                    "a retention record names a hash the retained record does not have".into(),
                );
                break;
            }
        }
    }
    if st.report.broken.is_none()
        && !st.anchor_found
        && let Some((seg, line, seq)) = st.anchor_mismatch.clone()
    {
        st.brk(
            BreakKind::Tampered,
            &seg,
            line,
            Some(seq),
            "the record at the anchor's seq does not hash to the anchor".into(),
        );
    }
    if st.report.broken.is_none()
        && let Some((s, _)) = opts.anchor
        && !st.anchor_found
        && (st.report.last_seq.is_none() || st.max_seq < s)
    {
        st.brk(
            BreakKind::Truncated,
            segs.last().map_or("", |(n, _)| n.as_str()),
            0,
            st.report.last_seq,
            format!(
                "the log ends at seq {}, before the anchor's seq {s}",
                st.report
                    .last_seq
                    .map_or_else(|| "(none)".into(), |l| l.to_string())
            ),
        );
    }
    let main = st.heads.get(st.cur).map_or(0, |h| h.branch);
    for f in std::mem::take(&mut st.forks) {
        let side = |first: (usize, usize), b: usize| {
            let t = st.tracks.get(b).copied().unwrap_or_default();
            Branch {
                first_seq: f.seq,
                last_seq: t.last_seq.max(f.seq),
                first: st.place(first),
                last: st.place((t.seg, t.line)),
                records: t.last_seq.saturating_sub(f.seq).saturating_add(1),
            }
        };
        let fork = Fork {
            seq: f.seq,
            existing: side(f.old_first, f.old),
            new: side(f.new_first, f.new),
            new_continues: f.new == main,
        };
        st.report.forks.push(fork);
    }
    if st.report.broken.is_none()
        && let Some(f) = st.report.forks.first().cloned()
    {
        let other = f.foreign();
        st.brk(
            BreakKind::Forked,
            &f.new.first.segment,
            f.new.first.line,
            Some(f.seq),
            format!(
                "records from seq {} were written twice: seq {} to {} at {} to {} were written by a second process at the same time",
                f.seq, other.first_seq, other.last_seq, other.first, other.last
            ),
        );
    }
    st.report.sealed = st.last.as_ref().is_some_and(|r| {
        r.kind == "checkpoint" && matches!(r.str("reason"), Some("shutdown" | "export"))
    });
    st.report
}

/// Verifies the segments of a store.
pub fn verify_store(store: &dyn Store, opts: &Options) -> io::Result<Report> {
    let mut segs = Vec::new();
    for s in segments(store)? {
        let n = s.file();
        let d = store.read(&n)?;
        segs.push((n, d));
    }
    if segs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no log segments"));
    }
    Ok(verify_segments(&segs, Mode::Directory, opts))
}

/// How a version 2 chain's link to the log before it checks out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    /// The previous log's last record is the one the link names.
    Matches,
    /// It is not: the previous log changed after the link was written.
    Differs {
        /// What the previous log ends with now (seq, hash), if anything.
        now: Option<(u64, String)>,
    },
    /// The previous log is not there (removed after the retention
    /// period, or deleted).
    Absent,
    /// The previous log is not there, and the chain says when retention
    /// removed it whole (ms: the time of its `retention` record).
    Removed {
        /// When.
        at: u64,
    },
}

/// The link check of one chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkCheck {
    /// The chain that links.
    pub chain: String,
    /// The folder it names.
    pub previous: String,
    /// Its result.
    pub state: LinkState,
}

/// One chain's result in a data folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainReport {
    /// Folder name (`log`, `log2`, `log2@<run>`), or the file name of an
    /// export or a folder given directly.
    pub name: String,
    /// The result.
    pub report: Report,
}

/// The frames of an export with output, checked against the records that
/// name them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FramesCheck {
    /// Frame lines whose bytes match their record's `out_hash`.
    pub matched: u64,
    /// Frame lines that do not (at most 64 listed): the frame id and why.
    pub bad: Vec<String>,
    /// How many did not, in all.
    pub bad_count: u64,
}

/// The result of a path: one chain, or every chain of a data folder and
/// their links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderReport {
    /// The chains, in folder order (`log`, `log2`, then `log2@…`).
    pub chains: Vec<ChainReport>,
    /// The link checks.
    pub links: Vec<LinkCheck>,
    /// An export with output: its frames.
    pub frames: Option<FramesCheck>,
}

impl FolderReport {
    /// Every chain verifies, no link differs, and every exported frame
    /// matches its record.
    pub fn ok(&self) -> bool {
        self.frames.as_ref().is_none_or(|f| f.bad_count == 0)
            && self.chains.iter().all(|c| c.report.ok())
            && !self
                .links
                .iter()
                .any(|l| matches!(l.state, LinkState::Differs { .. }))
    }

    /// The primary chain: `log2`, else the first.
    ///
    /// # Panics
    /// Never for a report [`verify_path`] returned (it has a chain).
    pub fn primary(&self) -> &Report {
        &self
            .chains
            .iter()
            .find(|c| c.name == folder::V2_CHAIN)
            .or(self.chains.first())
            .expect("at least one chain")
            .report
    }

    /// A chain by folder name.
    pub fn chain(&self, name: &str) -> Option<&Report> {
        self.chains
            .iter()
            .find(|c| c.name == name)
            .map(|c| &c.report)
    }
}

impl fmt::Display for FolderReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(fr) = &self.frames {
            write!(f, "{}", self.chains[0].report)?;
            writeln!(
                f,
                "frames: {} match their records' out_hash, {} do not",
                fr.matched, fr.bad_count
            )?;
            for b in &fr.bad {
                writeln!(f, "frame {b}")?;
            }
            return Ok(());
        }
        if self.chains.len() == 1 && self.links.is_empty() {
            return write!(f, "{}", self.chains[0].report);
        }
        writeln!(
            f,
            "{}: {} chain{}",
            if self.ok() { "OK" } else { "BROKEN" },
            self.chains.len(),
            if self.chains.len() == 1 { "" } else { "s" }
        )?;
        for c in &self.chains {
            writeln!(f, "\n== {} ==", c.name)?;
            write!(f, "{}", c.report)?;
        }
        for l in &self.links {
            match &l.state {
                LinkState::Matches => writeln!(
                    f,
                    "\nlink: {} follows the last record of {}: it matches",
                    l.chain, l.previous
                )?,
                LinkState::Differs { now } => writeln!(
                    f,
                    "\nlink: BROKEN: {} names a last record of {} that is not there (it ends with {})",
                    l.chain,
                    l.previous,
                    now.as_ref().map_or_else(
                        || "nothing readable".to_owned(),
                        |(s, h)| format!("seq {s}, {h}")
                    )
                )?,
                LinkState::Absent => writeln!(
                    f,
                    "\nlink: {} follows {}, which is not there any more (removed after the retention period, or deleted)",
                    l.chain, l.previous
                )?,
                LinkState::Removed { at } => writeln!(
                    f,
                    "\nlink: {} follows {}, which was removed whole after the retention period on {}",
                    l.chain,
                    l.previous,
                    crate::clock::format_utc(*at)
                )?,
            }
        }
        Ok(())
    }
}

fn link_state(data: &Path, previous: &str, c: &ChainStart) -> io::Result<LinkState> {
    let dir = data.join(previous);
    if !folder::is_chain_name(previous) || !dir.is_dir() {
        return Ok(LinkState::Absent);
    }
    let store = DirStore::open_existing(&dir)?;
    if segments(&store)?.is_empty() {
        return Ok(LinkState::Absent);
    }
    let now = crate::log::last_record(&store)?.map(|(r, h)| (r.seq, chain::hex(&h)));
    let named = c.previous_seq.zip(c.previous_hash.clone());
    if now.is_some() && now == named {
        return Ok(LinkState::Matches);
    }
    // Retention of the sealed log appends its own records after the one
    // the link names; they do not change what was sealed.
    if let Some((seq, hex)) = &named
        && let Some(hash) = chain::unhex::<32>(hex)
        && crate::log::sealed_at(&store, *seq, &hash)?
    {
        return Ok(LinkState::Matches);
    }
    Ok(LinkState::Differs { now })
}

/// Verifies every chain of a data folder (`opts_for` gives each chain's
/// options by folder name) and the links of its version 2 chains.
pub fn verify_folder(data: &Path, opts_for: &dyn Fn(&str) -> Options) -> io::Result<FolderReport> {
    let mut out = FolderReport {
        chains: Vec::new(),
        links: Vec::new(),
        frames: None,
    };
    for name in folder::chains(data)? {
        let store = DirStore::open_existing(&data.join(&name))?;
        let report = match verify_store(&store, &opts_for(&name)) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if let Some(c) = &report.chain
            && let Some(p) = &c.previous
        {
            let state = match (link_state(data, p, c)?, report.previous_removed) {
                (LinkState::Absent, Some(at)) => LinkState::Removed { at },
                (s, _) => s,
            };
            out.links.push(LinkCheck {
                chain: name.clone(),
                previous: p.clone(),
                state,
            });
        }
        out.chains.push(ChainReport { name, report });
    }
    if out.chains.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no log segments"));
    }
    Ok(out)
}

/// Verifies a path: a data folder (every chain and the links; the anchor
/// applies to the primary chain only), a chain's folder, or an export
/// file.
pub fn verify_path(path: &Path, opts: &Options) -> io::Result<FolderReport> {
    let single = |name: &str, report: Report| FolderReport {
        chains: vec![ChainReport {
            name: name.to_owned(),
            report,
        }],
        links: Vec::new(),
        frames: None,
    };
    if path.is_dir() {
        let names = folder::chains(path)?;
        if !names.is_empty() {
            let primary = if names.iter().any(|n| n == folder::V2_CHAIN) {
                folder::V2_CHAIN
            } else {
                names[0].as_str()
            }
            .to_owned();
            return verify_folder(path, &|name| Options {
                anchor: if name == primary { opts.anchor } else { None },
                ..opts.clone()
            });
        }
        let store = DirStore::open_existing(path)?;
        let name = path
            .file_name()
            .map_or_else(|| "log".to_owned(), |n| n.to_string_lossy().into_owned());
        Ok(single(&name, verify_store(&store, opts)?))
    } else {
        let data = std::fs::read(path)?;
        Ok(verify_export_file(&data, opts))
    }
}

/// Verifies an export file: the window's own part (a plain export or one
/// with output) with `opts`, then each part of another log it holds
/// (`crate::export::split_parts`: the session daemon's records
/// of a session window's export) as an export of that log's chain, against
/// the key its own records carry.
pub fn verify_export_file(data: &[u8], opts: &Options) -> FolderReport {
    let (own, parts) = crate::export::split_parts(data);
    let mut report = if own.starts_with(EXPORT_2) {
        verify_export_with_output(own, opts)
    } else {
        FolderReport {
            chains: vec![ChainReport {
                name: "export".into(),
                report: verify_segments(&[("export".into(), own.to_vec())], Mode::Export, opts),
            }],
            links: Vec::new(),
            frames: None,
        }
    };
    let theirs = Options {
        expected_key: None,
        anchor: None,
        require_signed: opts.require_signed,
    };
    for (name, bytes) in parts {
        report.chains.push(ChainReport {
            name: name.clone(),
            report: verify_segments(&[(name, bytes.to_vec())], Mode::Export, &theirs),
        });
    }
    report
}

/// How an export with output starts.
pub const EXPORT_2: &[u8] = b"{\"audit_export\":2";

/// Verifies an export with output (FORMAT.md 9.6): its chain lines as an
/// export, and each frame line against the `out_hash` of the record that
/// names its frame.
pub fn verify_export_with_output(data: &[u8], opts: &Options) -> FolderReport {
    let body = data
        .iter()
        .position(|&b| b == b'\n')
        .map_or(&data[data.len()..], |i| &data[i + 1..]);
    let split = body
        .windows(10)
        .position(|w| w == b"{\"frame\":\"")
        .filter(|&i| i == 0 || body[i - 1] == b'\n')
        .unwrap_or(body.len());
    let (chain, frames_part) = body.split_at(split);
    let report = verify_segments(&[("export".into(), chain.to_vec())], Mode::Export, opts);
    let mut named: BTreeMap<String, String> = BTreeMap::new();
    for l in chain.split(|&b| b == b'\n') {
        if let Ok(r) = record::parse_line(l)
            && let (Some(fr), Some(h)) = (r.str("out_frame"), r.str("out_hash"))
        {
            named.insert(fr.to_owned(), h.to_owned());
        }
    }
    let mut check = FramesCheck::default();
    let bad = |c: &mut FramesCheck, what: String| {
        c.bad_count += 1;
        if c.bad.len() < 64 {
            c.bad.push(record::clip(&what, 256));
        }
    };
    for l in frames_part.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(j) = serde_json::from_slice::<serde_json::Value>(l) else {
            bad(&mut check, "(a line that is not a frame)".into());
            continue;
        };
        let get = |k: &str| j.get(k).and_then(serde_json::Value::as_str).unwrap_or("");
        let (id, hash, data) = (get("frame"), get("hash"), get("data_b64"));
        let blind: Option<[u8; crate::frames::BLIND]> =
            crate::frames::b64::decode(get("blind_b64"), crate::frames::BLIND)
                .and_then(|b| b.try_into().ok());
        let Some(idb) = crate::frames::parse_id(id) else {
            bad(&mut check, "(a frame line without a valid frame id)".into());
            continue;
        };
        let Some(rh) = named.get(id) else {
            bad(
                &mut check,
                format!("{id}: no record of the export names it"),
            );
            continue;
        };
        if rh != hash {
            bad(
                &mut check,
                format!("{id}: its hash differs from its record's"),
            );
            continue;
        }
        let Some(plain) = crate::frames::b64::decode(data, crate::frames::MAX_PLAIN) else {
            bad(&mut check, format!("{id}: its data is not valid base64"));
            continue;
        };
        let Some(blind) = blind else {
            bad(
                &mut check,
                format!("{id}: its blind is missing or not 32 bytes"),
            );
            continue;
        };
        if crate::frames::hex(&crate::frames::out_hash(&idb, &blind, &plain)) != *rh {
            bad(
                &mut check,
                format!("{id}: its output does not match its record's out_hash"),
            );
            continue;
        }
        check.matched += 1;
    }
    FolderReport {
        chains: vec![ChainReport {
            name: "export".into(),
            report,
        }],
        links: Vec::new(),
        frames: Some(check),
    }
}

/// Parses an anchor `<seq>:<hash>`.
pub fn parse_anchor(s: &str) -> Option<(u64, Hash)> {
    let (a, b) = s.trim().split_once(':')?;
    Some((a.parse().ok()?, chain::unhex::<32>(b)?))
}
