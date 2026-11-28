//! A rebuildable index beside each chain (FORMAT.md section 11): one
//! fixed-width row per `command`, `begin`, `session` and `gap` record and a
//! text file with each row's searchable fields, so a search over months of
//! commands reads two files instead of parsing every record.
//!
//! The log is the truth. The index holds nothing the log does not (the
//! command line is the redacted one the record holds), is built and
//! appended only by the reader thread from complete lines it reads with
//! read-only handles, and is thrown away and built again whenever its
//! header no longer matches the chain. A row is only a pointer: whoever
//! shows it reads the record back at the row's position and checks it
//! against the row's hash ([`ChainIndex::read_record`]).

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::chain::{self, Hash};
use crate::log::{SegmentName, segments};
use crate::record::{self, Record};
use crate::store::{self, DirStore};

/// The folder of the index files, in the data folder.
pub const INDEX_DIR: &str = "index";
/// First bytes of a rows file.
pub const MAGIC: &[u8; 8] = b"auditidx";
/// Layout version of the rows and text files.
pub const VERSION: u32 = 1;
/// Bytes of one row.
pub const ROW: usize = 96;
/// Bytes of the header.
pub const HEADER: usize = 192;
/// Rows kept loaded (the newest).
pub const TAIL_ROWS: usize = 65_536;
/// Rows read from the file at once (1 MiB).
pub const BLOCK_ROWS: usize = (1 << 20) / ROW;
/// Runs tabled per chain.
pub const MAX_RUNS: usize = 65_536;
/// Commands started and not ended that are tracked per chain.
pub const MAX_OPEN: usize = 4096;
/// Longest command line kept in the text file.
pub const MAX_COMMAND: usize = 4096;
/// Longest other field kept in the text file.
pub const MAX_FIELD: usize = 256;

/// Row kinds (the low two bits of the flags).
pub mod kind {
    /// A `command` record.
    pub const COMMAND: u32 = 0;
    /// A `begin` record.
    pub const BEGIN: u32 = 1;
    /// A `session` record.
    pub const SESSION: u32 = 2;
    /// A `gap` record.
    pub const GAP: u32 = 3;
}

/// Row flags.
pub mod flag {
    /// The kind (see [`super::kind`]).
    pub const KIND: u32 = 3;
    /// `exit` is known.
    pub const EXIT: u32 = 1 << 2;
    /// Seen elevated (any mark).
    pub const ELEVATED: u32 = 1 << 3;
    /// The only mark is `requested`.
    pub const REQUESTED: u32 = 1 << 4;
    /// A `begin` whose command ended (its `command` record came, or its run
    /// ended without one: then [`LOST`] too).
    pub const ENDED: u32 = 1 << 5;
    /// Output is stored.
    pub const OUTPUT: u32 = 1 << 6;
    /// Some output was cut.
    pub const CUT: u32 = 1 << 7;
    /// `state` is `superseded`.
    pub const SUPERSEDED: u32 = 1 << 8;
    /// `state` is `interrupted`.
    pub const INTERRUPTED: u32 = 1 << 9;
    /// `state` is `pane-exited`.
    pub const PANE_EXITED: u32 = 1 << 10;
    /// `run` is set.
    pub const RUN: u32 = 1 << 11;
    /// A `session` `end`.
    pub const END_EVENT: u32 = 1 << 12;
    /// A version 1 record.
    pub const V1: u32 = 1 << 13;
    /// A `begin` whose run ended before its `command` came.
    pub const LOST: u32 = 1 << 14;
}

/// One row (96 bytes, little-endian; FORMAT.md section 11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IRow {
    /// Start (ms); a `session` or `gap` record's time.
    pub started: u64,
    /// End (ms), 0 when not ended.
    pub finished: u64,
    /// Exit status (clamped to 32 bits) when [`flag::EXIT`].
    pub exit: i32,
    /// [`flag`]s and [`kind`].
    pub flags: u32,
    /// Pane.
    pub pane: u64,
    /// Run (16 hex digits as a number) when [`flag::RUN`].
    pub run: u64,
    /// The pane's command count.
    pub cmd: u64,
    /// Segment index.
    pub seg: u32,
    /// Line in the segment, from 1.
    pub line: u32,
    /// Byte offset of the line in the segment.
    pub offset: u64,
    /// Where its text is in the text file.
    pub text_off: u64,
    /// Its text's length.
    pub text_len: u32,
    /// The line's length, without its line feed.
    pub line_len: u32,
    /// The first 16 bytes of the record's hash.
    pub hash: [u8; 16],
}

impl IRow {
    /// The row's bytes.
    pub fn to_bytes(&self) -> [u8; ROW] {
        let mut b = [0u8; ROW];
        b[0..8].copy_from_slice(&self.started.to_le_bytes());
        b[8..16].copy_from_slice(&self.finished.to_le_bytes());
        b[16..20].copy_from_slice(&self.exit.to_le_bytes());
        b[20..24].copy_from_slice(&self.flags.to_le_bytes());
        b[24..32].copy_from_slice(&self.pane.to_le_bytes());
        b[32..40].copy_from_slice(&self.run.to_le_bytes());
        b[40..48].copy_from_slice(&self.cmd.to_le_bytes());
        b[48..52].copy_from_slice(&self.seg.to_le_bytes());
        b[52..56].copy_from_slice(&self.line.to_le_bytes());
        b[56..64].copy_from_slice(&self.offset.to_le_bytes());
        b[64..72].copy_from_slice(&self.text_off.to_le_bytes());
        b[72..76].copy_from_slice(&self.text_len.to_le_bytes());
        b[76..80].copy_from_slice(&self.line_len.to_le_bytes());
        b[80..96].copy_from_slice(&self.hash);
        b
    }

    /// A row from its bytes (exactly [`ROW`]).
    pub fn from_bytes(b: &[u8]) -> Self {
        let u64_at = |i: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[i..i + 8]);
            u64::from_le_bytes(a)
        };
        let u32_at = |i: usize| {
            let mut a = [0u8; 4];
            a.copy_from_slice(&b[i..i + 4]);
            u32::from_le_bytes(a)
        };
        let mut hash = [0u8; 16];
        hash.copy_from_slice(&b[80..96]);
        Self {
            started: u64_at(0),
            finished: u64_at(8),
            exit: u32_at(16) as i32,
            flags: u32_at(20),
            pane: u64_at(24),
            run: u64_at(32),
            cmd: u64_at(40),
            seg: u32_at(48),
            line: u32_at(52),
            offset: u64_at(56),
            text_off: u64_at(64),
            text_len: u32_at(72),
            line_len: u32_at(76),
            hash,
        }
    }

    /// The kind ([`kind`]).
    pub fn kind(&self) -> u32 {
        self.flags & flag::KIND
    }

    /// Whether a flag is set.
    pub fn has(&self, f: u32) -> bool {
        self.flags & f != 0
    }

    /// The time rows are merged by: a command's end, else its start (a
    /// running command, a session or gap record): about when the record
    /// was written, so it follows the chain's own order.
    pub fn time(&self) -> u64 {
        if self.finished != 0 {
            self.finished
        } else {
            self.started
        }
    }

    /// Its position (segment, line).
    pub fn pos(&self) -> (u64, u64) {
        (u64::from(self.seg), u64::from(self.line))
    }

    /// The run as 16 hex digits, or empty.
    pub fn run_text(&self) -> String {
        if self.has(flag::RUN) {
            format!("{:016x}", self.run)
        } else {
            String::new()
        }
    }
}

/// The run id as a number.
pub fn run_number(run: &str) -> Option<u64> {
    crate::runinfo::is_run_id(run)
        .then(|| u64::from_str_radix(run, 16).ok())
        .flatten()
}

/// The header (FORMAT.md section 11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    /// The segment the index starts at.
    pub first_seg: u64,
    /// Hash of that segment's first record.
    pub first_hash: Hash,
    /// Lines read (records and lines that are not records).
    pub records: u64,
    /// Hash of the last line read.
    pub last_hash: Hash,
    /// Its segment.
    pub last_seg: u64,
    /// The offset after it (where reading goes on).
    pub last_end: u64,
    /// Where it starts.
    pub last_start: u64,
    /// Lines read in `last_seg`.
    pub last_line: u64,
    /// Rows.
    pub rows: u64,
    /// Bytes of the text file.
    pub text: u64,
    /// The run of the chain's newest `session` `start`, when it has one.
    pub cur_run: Option<u64>,
    /// Something was read (else the chain was empty).
    pub started: bool,
}

impl Header {
    fn to_bytes(self) -> [u8; HEADER] {
        let mut b = [0u8; HEADER];
        b[0..8].copy_from_slice(MAGIC);
        b[8..12].copy_from_slice(&VERSION.to_le_bytes());
        b[12..16].copy_from_slice(&(ROW as u32).to_le_bytes());
        b[16..24].copy_from_slice(&self.first_seg.to_le_bytes());
        b[24..56].copy_from_slice(&self.first_hash);
        b[56..64].copy_from_slice(&self.records.to_le_bytes());
        b[64..96].copy_from_slice(&self.last_hash);
        b[96..104].copy_from_slice(&self.last_seg.to_le_bytes());
        b[104..112].copy_from_slice(&self.last_end.to_le_bytes());
        b[112..120].copy_from_slice(&self.last_start.to_le_bytes());
        b[120..128].copy_from_slice(&self.last_line.to_le_bytes());
        b[128..136].copy_from_slice(&self.rows.to_le_bytes());
        b[136..144].copy_from_slice(&self.text.to_le_bytes());
        b[144..152].copy_from_slice(&self.cur_run.unwrap_or(0).to_le_bytes());
        b[152] = u8::from(self.cur_run.is_some()) | (u8::from(self.started) << 1);
        b
    }

    fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < HEADER || &b[0..8] != MAGIC {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        if u32_at(8) != VERSION || u32_at(12) != ROW as u32 {
            return None;
        }
        let u64_at = |i: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[i..i + 8]);
            u64::from_le_bytes(a)
        };
        let h = |i: usize| {
            let mut a = [0u8; 32];
            a.copy_from_slice(&b[i..i + 32]);
            a
        };
        Some(Self {
            first_seg: u64_at(16),
            first_hash: h(24),
            records: u64_at(56),
            last_hash: h(64),
            last_seg: u64_at(96),
            last_end: u64_at(104),
            last_start: u64_at(112),
            last_line: u64_at(120),
            rows: u64_at(128),
            text: u64_at(136),
            cur_run: (b[152] & 1 != 0).then(|| u64_at(144)),
            started: b[152] & 2 != 0,
        })
    }
}

/// Why a row could not be shown.
#[derive(Debug)]
pub enum ReadError {
    /// Its segment is gone (retention).
    Removed,
    /// The record at its position is not the one the row names: the index
    /// is wrong and is built again.
    Mismatch,
    /// Reading failed.
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The searchable fields of a row, in the text file's order.
pub const TEXT_FIELDS: [&str; 7] = [
    "command",
    "cwd",
    "host",
    "user",
    "session_name",
    "window_title",
    "tab_title",
];

/// The text of a record: its searchable fields cut to their bounds, joined
/// by a zero byte (a gap: its reason and detail).
pub fn text_of(r: &Record) -> Vec<u8> {
    let mut out = Vec::new();
    if r.kind == "gap" {
        out.extend_from_slice(r.str("reason").unwrap_or("").as_bytes());
        out.push(0);
        out.extend_from_slice(record::clip(r.str("detail").unwrap_or(""), MAX_FIELD).as_bytes());
        return out;
    }
    for (i, f) in TEXT_FIELDS.iter().enumerate() {
        if i > 0 {
            out.push(0);
        }
        let max = if i == 0 { MAX_COMMAND } else { MAX_FIELD };
        if let Some(s) = r.str(f) {
            // A zero byte would shift the fields; JSON text may hold one.
            let s = record::clip(s, max).replace('\0', " ");
            out.extend_from_slice(s.as_bytes());
        }
    }
    out
}

/// A field of a row's text (`i` in [`TEXT_FIELDS`] order).
pub fn text_field(text: &[u8], i: usize) -> &[u8] {
    text.split(|&b| b == 0).nth(i).unwrap_or(&[])
}

/// The rows a record makes (none for most kinds).
fn row_of(r: &Record, v1: bool) -> Option<IRow> {
    let mut row = IRow::default();
    let k = match r.kind.as_str() {
        "command" => kind::COMMAND,
        "begin" => kind::BEGIN,
        "session" => kind::SESSION,
        "gap" => kind::GAP,
        _ => return None,
    };
    row.flags = k;
    if v1 {
        row.flags |= flag::V1;
    }
    if let Some(run) = r.str("run").and_then(run_number) {
        row.run = run;
        row.flags |= flag::RUN;
    }
    match k {
        kind::COMMAND | kind::BEGIN => {
            row.pane = r.u64("pane").unwrap_or(0);
            row.cmd = r.u64("cmd").unwrap_or(0);
            row.started = r
                .u64("started")
                .or_else(|| r.u64("finished"))
                .unwrap_or(r.t);
            if k == kind::COMMAND {
                row.finished = r.u64("finished").unwrap_or(r.t).max(1);
                if let Some(e) = r.i64("exit") {
                    row.exit = e.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                    row.flags |= flag::EXIT;
                }
                match r.str("state") {
                    Some("superseded") => row.flags |= flag::SUPERSEDED,
                    Some("interrupted") => row.flags |= flag::INTERRUPTED,
                    Some("pane-exited") => row.flags |= flag::PANE_EXITED,
                    _ => {}
                }
                match r.str("elevated") {
                    Some("requested") => row.flags |= flag::ELEVATED | flag::REQUESTED,
                    Some(_) => row.flags |= flag::ELEVATED,
                    None => {}
                }
                if r.str("out_state") == Some("stored") {
                    row.flags |= flag::OUTPUT;
                }
                if r.u64("out_cut").is_some_and(|c| c > 0) {
                    row.flags |= flag::CUT;
                }
            }
        }
        _ => {
            row.started = r.t;
            if k == kind::SESSION && r.str("event") == Some("end") {
                row.flags |= flag::END_EVENT;
            }
        }
    }
    Some(row)
}

/// Reads the complete lines of a file from `from`, a block at a time: each
/// line (without its line feed) with its start offset. A last line without
/// a line feed is left for the next read.
fn for_lines(
    path: &Path,
    from: u64,
    mut each: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut carry: Vec<u8> = Vec::new();
    let mut pos = from;
    let mut end = from;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let mut start = 0;
        while let Some(i) = carry[start..].iter().position(|&b| b == b'\n') {
            let line = &carry[start..start + i];
            each(pos, line)?;
            pos += i as u64 + 1;
            start += i + 1;
            end = pos;
        }
        carry.drain(..start);
        // A line over the format's limit is never a record: skip what is
        // held so memory stays bounded; the next line feed ends it.
        if carry.len() > record::MAX_LINE + 2 {
            pos += carry.len() as u64;
            carry.clear();
            let mut b = [0u8; 1];
            loop {
                if f.read(&mut b)? == 0 {
                    return Ok(end);
                }
                pos += 1;
                if b[0] == b'\n' {
                    end = pos;
                    break;
                }
            }
        }
    }
    Ok(end)
}

/// The line at `[start, end)` of a file (the line feed not included).
fn read_span(path: &Path, start: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut b = vec![0u8; usize::try_from(len).unwrap_or(0)];
    f.read_exact(&mut b)?;
    Ok(b)
}

/// The index of one chain.
#[derive(Debug)]
pub struct ChainIndex {
    name: String,
    chain_dir: PathBuf,
    rows_path: PathBuf,
    text_path: PathBuf,
    hdr: Header,
    /// The newest rows, from row `tail_start` on.
    tail: Vec<IRow>,
    tail_start: u64,
    /// Segment files present, by index.
    files: BTreeMap<u64, String>,
    /// `begin` rows not ended, by (run, pane, count).
    open: HashMap<(u64, u64, u64), u64>,
    open_order: std::collections::VecDeque<(u64, u64, u64)>,
    /// Runs: first and last row.
    runs: HashMap<u64, (u64, u64)>,
    /// Times the index was built from scratch (tests, diagnosis).
    pub rebuilds: u64,
}

impl ChainIndex {
    /// The index of chain `name` of the data folder `data`, loaded when
    /// its files are sound, else built.
    pub fn open(data: &Path, name: &str) -> io::Result<Self> {
        let dir = data.join(INDEX_DIR);
        store::private_dir(&dir)?;
        let mut me = Self {
            name: name.to_owned(),
            chain_dir: data.join(name),
            rows_path: dir.join(format!("{name}.rows")),
            text_path: dir.join(format!("{name}.text")),
            hdr: Header::default(),
            tail: Vec::new(),
            tail_start: 0,
            files: BTreeMap::new(),
            open: HashMap::new(),
            open_order: std::collections::VecDeque::new(),
            runs: HashMap::new(),
            rebuilds: 0,
        };
        for p in [&me.rows_path, &me.text_path] {
            if p.exists() {
                store::tighten(p)?;
            }
        }
        if !me.load()? {
            me.reset()?;
        }
        Ok(me)
    }

    /// The chain's folder name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The header.
    pub fn header(&self) -> &Header {
        &self.hdr
    }

    /// Rows.
    pub fn rows(&self) -> u64 {
        self.hdr.rows
    }

    /// The run of the chain's newest `session` start.
    pub fn current_run(&self) -> Option<u64> {
        self.hdr.cur_run
    }

    /// The oldest segment still present.
    pub fn first_present(&self) -> Option<u64> {
        self.files.keys().next().copied()
    }

    /// The first and last row of `run`, when tabled.
    pub fn run_rows(&self, run: u64) -> Option<(u64, u64)> {
        self.runs.get(&run).copied()
    }

    fn list(&mut self) -> io::Result<()> {
        self.files.clear();
        if !self.chain_dir.is_dir() {
            return Ok(());
        }
        let st = DirStore::open_existing(&self.chain_dir)?;
        for s in segments(&st)? {
            self.files.insert(s.index, s.file());
        }
        Ok(())
    }

    fn seg_path(&self, seg: u64) -> Option<PathBuf> {
        self.files.get(&seg).map(|f| self.chain_dir.join(f))
    }

    /// Loads the files when they match the chain; `false` when they must
    /// be built again.
    fn load(&mut self) -> io::Result<bool> {
        self.list()?;
        let mut hb = [0u8; HEADER];
        let Ok(mut f) = File::open(&self.rows_path) else {
            return Ok(false);
        };
        if f.read_exact(&mut hb).is_err() {
            return Ok(false);
        }
        let Some(h) = Header::from_bytes(&hb) else {
            return Ok(false);
        };
        let rows_len = f.metadata()?.len();
        let text_len = std::fs::metadata(&self.text_path).map_or(0, |m| m.len());
        let want_rows = (HEADER as u64).saturating_add(h.rows.saturating_mul(ROW as u64));
        if rows_len < want_rows || text_len < h.text {
            return Ok(false);
        }
        self.hdr = h;
        if !self.matches()? {
            return Ok(false);
        }
        // Bytes past the header's counts (a crash between a row and the
        // header) are cut.
        if rows_len > want_rows {
            OpenOptions::new()
                .write(true)
                .open(&self.rows_path)?
                .set_len(want_rows)?;
        }
        if text_len > h.text {
            OpenOptions::new()
                .write(true)
                .open(&self.text_path)?
                .set_len(h.text)?;
        }
        self.load_tables()?;
        Ok(true)
    }

    /// Whether the header still describes the chain: the last line read
    /// hashes as recorded, and the first segment, while present, starts
    /// with the recorded record.
    fn matches(&self) -> io::Result<bool> {
        let h = &self.hdr;
        if !h.started {
            // Nothing read yet: the chain must still be empty, or start
            // where we will start.
            return Ok(true);
        }
        if let Some(newest) = self.files.keys().next_back()
            && *newest < h.last_seg
        {
            return Ok(false);
        }
        let Some(p) = self.seg_path(h.last_seg) else {
            // The segment we stopped in is gone: retention went past it,
            // which retention does not do to the newest segments. Built
            // again.
            return Ok(false);
        };
        let len = std::fs::metadata(&p)?.len();
        if len < h.last_end || h.last_end < h.last_start + 1 {
            return Ok(false);
        }
        let line = read_span(&p, h.last_start, h.last_end - h.last_start - 1)?;
        if chain::hash(&line) != h.last_hash {
            return Ok(false);
        }
        if let Some(p) = self.seg_path(h.first_seg) {
            let mut first = None;
            let _ = for_lines(&p, 0, |_, l| {
                if first.is_none() {
                    first = Some(chain::hash(l));
                }
                Err(io::Error::other("first line only"))
            });
            if first.is_some_and(|f| f != h.first_hash) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The tail, the run table and the open `begin` rows, from the files.
    fn load_tables(&mut self) -> io::Result<()> {
        self.tail.clear();
        self.runs.clear();
        self.open.clear();
        self.open_order.clear();
        let n = self.hdr.rows;
        self.tail_start = n.saturating_sub(TAIL_ROWS as u64);
        let mut i = 0;
        let mut block = Vec::new();
        while i < n {
            let end = (i + BLOCK_ROWS as u64).min(n);
            block.clear();
            self.read_file_rows(i, end, &mut block)?;
            for (k, r) in block.iter().enumerate() {
                let idx = i + k as u64;
                self.note_run(r, idx);
                if r.kind() == kind::BEGIN
                    && !r.has(flag::ENDED)
                    && r.has(flag::RUN)
                    && Some(r.run) == self.hdr.cur_run
                {
                    self.track_open(r, idx);
                }
                if idx >= self.tail_start {
                    self.tail.push(*r);
                }
            }
            i = end;
        }
        Ok(())
    }

    fn note_run(&mut self, r: &IRow, idx: u64) {
        if !r.has(flag::RUN) {
            return;
        }
        if let Some(e) = self.runs.get_mut(&r.run) {
            e.1 = idx;
        } else if self.runs.len() < MAX_RUNS {
            self.runs.insert(r.run, (idx, idx));
        }
    }

    fn track_open(&mut self, r: &IRow, idx: u64) {
        let key = (r.run, r.pane, r.cmd);
        if self.open.insert(key, idx).is_none() {
            self.open_order.push_back(key);
        }
        while self.open.len() > MAX_OPEN {
            let Some(k) = self.open_order.pop_front() else {
                break;
            };
            if let Some(i) = self.open.remove(&k) {
                // Forgotten: its run's later end could not mark it. A
                // search tells a running command by its run too.
                let _ = self.set_flags(i, flag::ENDED | flag::LOST);
            }
        }
    }

    /// Throws the files away and starts again from the chain's start.
    fn reset(&mut self) -> io::Result<()> {
        self.rebuilds += 1;
        self.list()?;
        self.hdr = Header {
            first_seg: self.files.keys().next().copied().unwrap_or(0),
            ..Header::default()
        };
        self.tail.clear();
        self.tail_start = 0;
        self.runs.clear();
        self.open.clear();
        self.open_order.clear();
        for p in [&self.rows_path, &self.text_path] {
            let mut o = OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o.open(p)?;
            if *p == self.rows_path {
                f.write_all(&self.hdr.to_bytes())?;
            }
        }
        Ok(())
    }

    /// Builds the index again from the chain (a lying or stale index).
    pub fn rebuild(&mut self) -> io::Result<()> {
        self.reset()?;
        self.catch_up()
    }

    /// Checks the files against the chain (building them again when they
    /// do not match) and reads what the chain gained.
    pub fn refresh(&mut self) -> io::Result<()> {
        self.list()?;
        if !self.matches()? {
            self.reset()?;
        }
        self.catch_up()
    }

    fn write_header(&mut self) -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).open(&self.rows_path)?;
        f.write_all(&self.hdr.to_bytes())
    }

    fn set_flags(&mut self, idx: u64, add: u32) -> io::Result<()> {
        let mut r = self.row(idx)?;
        r.flags |= add;
        if idx >= self.tail_start
            && let Some(t) = self.tail.get_mut((idx - self.tail_start) as usize)
        {
            *t = r;
        }
        let mut f = OpenOptions::new().write(true).open(&self.rows_path)?;
        f.seek(SeekFrom::Start(HEADER as u64 + idx * ROW as u64))?;
        f.write_all(&r.to_bytes())
    }

    /// Reads the lines the chain gained since the last read: per segment,
    /// the rows and texts are appended first, then `begin` rows are matched
    /// with their ends, then the header is written.
    fn catch_up(&mut self) -> io::Result<()> {
        let segs: Vec<u64> = self.files.keys().copied().collect();
        let v1 = self.name == crate::folder::V1_CHAIN;
        for seg in segs {
            if seg < self.hdr.last_seg || (!self.hdr.started && seg < self.hdr.first_seg) {
                continue;
            }
            let Some(path) = self.seg_path(seg) else {
                continue;
            };
            let (from, mut line_no) = if self.hdr.started && seg == self.hdr.last_seg {
                (self.hdr.last_end, self.hdr.last_line)
            } else {
                (0, 0)
            };
            let started = self.hdr.started;
            let base_text = self.hdr.text;
            let mut new_rows: Vec<IRow> = Vec::new();
            let mut text_buf: Vec<u8> = Vec::new();
            let mut last: Option<(u64, u64, Hash)> = None;
            let mut first_hash = None;
            let mut records = 0u64;
            for_lines(&path, from, |start, line| {
                line_no += 1;
                records += 1;
                let h = chain::hash(line);
                if !started && first_hash.is_none() {
                    first_hash = Some(h);
                }
                last = Some((start, start + line.len() as u64 + 1, h));
                let Ok(r) = record::parse_line(line) else {
                    return Ok(());
                };
                let Some(mut row) = row_of(&r, v1) else {
                    return Ok(());
                };
                row.seg = u32::try_from(seg).unwrap_or(u32::MAX);
                row.line = u32::try_from(line_no).unwrap_or(u32::MAX);
                row.offset = start;
                row.line_len = line.len() as u32;
                row.hash.copy_from_slice(&h[..16]);
                let t = text_of(&r);
                row.text_off = base_text + text_buf.len() as u64;
                row.text_len = t.len() as u32;
                text_buf.extend_from_slice(&t);
                new_rows.push(row);
                Ok(())
            })?;
            if last.is_none() {
                continue;
            }
            let mut rows_buf = Vec::with_capacity(new_rows.len() * ROW);
            for r in &new_rows {
                rows_buf.extend_from_slice(&r.to_bytes());
            }
            OpenOptions::new()
                .append(true)
                .open(&self.rows_path)?
                .write_all(&rows_buf)?;
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.text_path)?
                .write_all(&text_buf)?;
            let base_rows = self.hdr.rows;
            self.hdr.rows += new_rows.len() as u64;
            self.hdr.text += text_buf.len() as u64;
            for (k, row) in new_rows.iter().enumerate() {
                self.tail_push(base_rows + k as u64, *row);
            }
            for (k, row) in new_rows.iter().enumerate() {
                let idx = base_rows + k as u64;
                self.note_run(row, idx);
                match row.kind() {
                    kind::BEGIN if row.has(flag::RUN) => self.track_open(row, idx),
                    kind::COMMAND if row.has(flag::RUN) && row.cmd > 0 => {
                        if let Some(b) = self.open.remove(&(row.run, row.pane, row.cmd)) {
                            self.set_flags(b, flag::ENDED)?;
                        }
                    }
                    kind::SESSION => {
                        let run = row.has(flag::RUN).then_some(row.run);
                        let end = row.has(flag::END_EVENT);
                        let gone: Vec<((u64, u64, u64), u64)> = self
                            .open
                            .iter()
                            .filter(|((r, _, _), _)| (Some(*r) == run) == end)
                            .map(|(k, v)| (*k, *v))
                            .collect();
                        for (k, b) in gone {
                            self.open.remove(&k);
                            self.set_flags(b, flag::ENDED | flag::LOST)?;
                        }
                        if !end {
                            self.hdr.cur_run = run;
                        }
                    }
                    _ => {}
                }
            }
            self.hdr.records += records;
            if let Some(h) = first_hash {
                self.hdr.first_hash = h;
                self.hdr.first_seg = seg;
            }
            if let Some((start, end, h)) = last {
                self.hdr.started = true;
                self.hdr.last_seg = seg;
                self.hdr.last_start = start;
                self.hdr.last_end = end;
                self.hdr.last_hash = h;
                self.hdr.last_line = line_no;
            }
            self.write_header()?;
        }
        Ok(())
    }

    fn tail_push(&mut self, idx: u64, row: IRow) {
        if idx != self.tail_start + self.tail.len() as u64 {
            return;
        }
        self.tail.push(row);
        if self.tail.len() > TAIL_ROWS + BLOCK_ROWS {
            let drop = self.tail.len() - TAIL_ROWS;
            self.tail.drain(..drop);
            self.tail_start += drop as u64;
        }
    }

    fn read_file_rows(&self, from: u64, to: u64, out: &mut Vec<IRow>) -> io::Result<()> {
        if to <= from {
            return Ok(());
        }
        let mut f = File::open(&self.rows_path)?;
        f.seek(SeekFrom::Start(HEADER as u64 + from * ROW as u64))?;
        let mut b = vec![0u8; ((to - from) as usize) * ROW];
        f.read_exact(&mut b)?;
        out.extend(b.as_chunks::<ROW>().0.iter().map(|c| IRow::from_bytes(c)));
        Ok(())
    }

    /// Rows `[from, to)` appended to `out`.
    pub fn rows_range(&self, from: u64, to: u64, out: &mut Vec<IRow>) -> io::Result<()> {
        let to = to.min(self.hdr.rows);
        if from >= to {
            return Ok(());
        }
        let split = self.tail_start.max(from).min(to);
        self.read_file_rows(from, split, out)?;
        let a = (split - self.tail_start) as usize;
        let b = (to - self.tail_start) as usize;
        out.extend_from_slice(&self.tail[a.min(self.tail.len())..b.min(self.tail.len())]);
        Ok(())
    }

    /// One row.
    pub fn row(&self, idx: u64) -> io::Result<IRow> {
        let mut v = Vec::with_capacity(1);
        self.rows_range(idx, idx + 1, &mut v)?;
        v.pop()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such row"))
    }

    /// The texts of `rows` (in order), read in one span when they are
    /// close together.
    pub fn texts(&self, rows: &[IRow]) -> io::Result<Vec<Vec<u8>>> {
        let (Some(lo), Some(hi)) = (
            rows.iter().map(|r| r.text_off).min(),
            rows.iter()
                .map(|r| r.text_off + u64::from(r.text_len))
                .max(),
        ) else {
            return Ok(Vec::new());
        };
        if hi > self.hdr.text {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "text beyond the file",
            ));
        }
        if hi - lo <= 8 << 20 {
            let span = read_span(&self.text_path, lo, hi - lo)?;
            return Ok(rows
                .iter()
                .map(|r| {
                    let a = (r.text_off - lo) as usize;
                    span[a..a + r.text_len as usize].to_vec()
                })
                .collect());
        }
        rows.iter()
            .map(|r| read_span(&self.text_path, r.text_off, u64::from(r.text_len)))
            .collect()
    }

    /// The first row at or after position `(seg, line)` (rows are in
    /// position order).
    pub fn find_pos(&self, seg: u64, line: u64) -> io::Result<u64> {
        let (mut lo, mut hi) = (0u64, self.hdr.rows);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.row(mid)?.pos() < (seg, line) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// The record a row points at, read from the log and checked against
    /// the row's hash, with its line.
    pub fn read_record(&self, r: &IRow) -> Result<(Record, Vec<u8>), ReadError> {
        let Some(p) = self.seg_path(u64::from(r.seg)) else {
            return Err(ReadError::Removed);
        };
        let line = read_span(&p, r.offset, u64::from(r.line_len))?;
        if chain::hash(&line)[..16] != r.hash {
            return Err(ReadError::Mismatch);
        }
        let rec = record::parse_line(&line).map_err(|_| ReadError::Mismatch)?;
        Ok((rec, line))
    }

    /// Lines of the chain from the one after `r`, in order, across
    /// segments, until `each` says stop (`false`); each with its hash.
    pub fn lines_after(&self, r: &IRow, mut each: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
        let start = r.offset + u64::from(r.line_len) + 1;
        let mut stop = false;
        for (seg, f) in self.files.range(u64::from(r.seg)..) {
            let from = if *seg == u64::from(r.seg) { start } else { 0 };
            let res = for_lines(&self.chain_dir.join(f), from, |_, l| {
                if each(l) {
                    Ok(())
                } else {
                    stop = true;
                    Err(io::Error::other("stop"))
                }
            });
            if stop {
                return Ok(());
            }
            res?;
        }
        Ok(())
    }

    /// The segment file name of an index.
    pub fn segment_file(&self, seg: u64) -> Option<&str> {
        self.files.get(&seg).map(String::as_str)
    }

    /// Whether a row's segment is still present.
    pub fn present(&self, r: &IRow) -> bool {
        self.files.contains_key(&u64::from(r.seg))
    }
}

/// A segment's day from its file name (diagnosis).
pub fn segment_day(file: &str) -> Option<u64> {
    SegmentName::parse(file).map(|s| s.day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_headers_round_trip() {
        let r = IRow {
            started: 1,
            finished: 2,
            exit: -3,
            flags: kind::BEGIN | flag::RUN,
            pane: 4,
            run: 0xabcdef,
            cmd: 5,
            seg: 6,
            line: 7,
            offset: 8,
            text_off: 9,
            text_len: 10,
            line_len: 11,
            hash: [12; 16],
        };
        assert_eq!(IRow::from_bytes(&r.to_bytes()), r);
        let h = Header {
            first_seg: 1,
            first_hash: [2; 32],
            records: 3,
            last_hash: [4; 32],
            last_seg: 5,
            last_end: 6,
            last_start: 7,
            last_line: 8,
            rows: 9,
            text: 10,
            cur_run: Some(11),
            started: true,
        };
        assert_eq!(Header::from_bytes(&h.to_bytes()), Some(h));
        let mut b = h.to_bytes();
        b[8] = 2;
        assert_eq!(Header::from_bytes(&b), None);
        assert_eq!(run_number("00000000000000aa"), Some(0xaa));
        assert_eq!(run_number("00000000000000AA"), None);
    }
}
