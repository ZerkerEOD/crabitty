//! The offline verifier (FORMAT.md section 5): checks a log directory or
//! an export and reports the first break with its position.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use crate::chain::{self, GENESIS, Hash};
use crate::log::{SegmentName, segments};
use crate::record::{self, ParseError, Record};
use crate::store::{DirStore, Store};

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

/// The outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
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
    /// The first break, if any.
    pub broken: Option<Break>,
}

impl Report {
    /// No break.
    pub fn ok(&self) -> bool {
        self.broken.is_none()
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

struct State<'a> {
    opts: &'a Options,
    mode: Mode,
    report: Report,
    expected: Option<u64>,
    prev: Option<Hash>,
    current_key: Option<[u8; 32]>,
    pending_key: Option<[u8; 32]>,
    last_index: Option<u64>,
    retained_through: Option<(u64, Hash)>,
    referenced: BTreeMap<u64, Hash>,
    seen: BTreeMap<u64, Hash>,
    anchor_found: bool,
    last: Option<Record>,
}

impl State<'_> {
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

    /// Checks one record; false stops.
    #[allow(clippy::too_many_lines)]
    fn record(&mut self, seg: &str, seg_index: Option<u64>, ls: &[&[u8]], i: usize) -> bool {
        let line = ls[i];
        let n = i + 1;
        let r = match record::parse_line(line) {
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
        match self.expected {
            None => {
                // Rule 7: the start.
                let genesis = r.seq == 0 && r.prev == GENESIS;
                if genesis {
                    // The very first record.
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
            Some(want) if r.seq != want => {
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
            Some(_) => {
                if Some(r.prev) != self.prev {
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
            "gap" => {
                *self
                    .report
                    .gaps
                    .entry(r.str("reason").unwrap_or("").to_owned())
                    .or_default() += 1;
            }
            _ if !r.known() => self.report.unknown_kinds += 1,
            _ => {}
        }
        if let Some((s, ah)) = self.opts.anchor
            && s == r.seq
        {
            if ah != h {
                self.brk(
                    BreakKind::Tampered,
                    seg,
                    n,
                    seq,
                    "the record at the anchor's seq does not hash to the anchor".into(),
                );
                return false;
            }
            self.anchor_found = true;
        }
        if self.referenced.contains_key(&r.seq) {
            self.seen.insert(r.seq, h);
        }
        self.report.records += 1;
        self.report.first_seq.get_or_insert(r.seq);
        self.report.last_seq = Some(r.seq);
        self.expected = Some(r.seq + 1);
        self.prev = Some(h);
        self.last = Some(r);
        true
    }
}

/// Verifies segments given as (name, bytes) in order.
pub fn verify_segments(segs: &[(String, Vec<u8>)], mode: Mode, opts: &Options) -> Report {
    let mut st = State {
        opts,
        mode,
        report: Report::default(),
        expected: None,
        prev: None,
        current_key: None,
        pending_key: None,
        last_index: None,
        retained_through: None,
        referenced: BTreeMap::new(),
        seen: BTreeMap::new(),
        anchor_found: false,
        last: None,
    };
    // Pre-pass: retention records (rule 7).
    for (_, data) in segs {
        for l in data.split(|&b| b == b'\n') {
            if let Ok(r) = record::parse_line(l)
                && r.kind == "retention"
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
                && seen != h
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
        && let Some((s, _)) = opts.anchor
        && !st.anchor_found
        && st.report.last_seq.is_none_or(|l| l < s)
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

/// Verifies a path: a data directory (with `log/`), a `log/` directory,
/// or an export file.
pub fn verify_path(path: &Path, opts: &Options) -> io::Result<Report> {
    if path.is_dir() {
        let dir = if path.join("log").is_dir() {
            path.join("log")
        } else {
            path.to_path_buf()
        };
        let store = DirStore::open_existing(&dir)?;
        verify_store(&store, opts)
    } else {
        let data = std::fs::read(path)?;
        Ok(verify_segments(
            &[("export".into(), data)],
            Mode::Export,
            opts,
        ))
    }
}

/// Parses an anchor `<seq>:<hash>`.
pub fn parse_anchor(s: &str) -> Option<(u64, Hash)> {
    let (a, b) = s.trim().split_once(':')?;
    Some((a.parse().ok()?, chain::unhex::<32>(b)?))
}
