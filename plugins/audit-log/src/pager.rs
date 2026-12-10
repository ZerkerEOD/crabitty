//! The record list, a page at a time, newest first, read backwards from a
//! cursor so a page never re-reads the segments of the pages before it.
//! At most one segment's bytes per chain are held while a page is built.
//!
//! Every chain of the data folder is read (the sealed version 1 log, the
//! main chain, the chains of secondary instances), each in its own order,
//! and the rows are merged by record time. The records of a fork's foreign
//! branch are read as a stream of their own, so their runs fold apart from
//! the runs of the main branch, and they are labelled. A row's id is the
//! record's position: `local|<chain>|<segment index>|<line>`.
//!
//! Unless housekeeping is shown, each app run folds into one row: its
//! `session start`, the settings and signing gap written at start, its
//! `session end` and a `plugin-disabled` gap right after the end. The
//! `unclean-shutdown` gap the next run writes marks the run before it as
//! not shut down cleanly. Checkpoints and pane records are housekeeping.
//!
//! A command or slice of a pane this terminal opened with ssh has a
//! `remote` record beside it: that record is not a row of its own (it is
//! housekeeping), its row carries the badge "{alias} via ssh" instead when
//! both are in the same segment.

use std::collections::{HashMap, VecDeque};
use std::io;

use crate::clock::LocalTime;
use crate::describe::{self, GapReason};
use crate::log::{SegmentName, segments};
use crate::record::{self, Record};
use crate::service::Filter;
use crate::store::Store;
use crate::verify::Place;
use crate::wit::{ListRow, Tone};

/// Rows on one page.
pub const PAGE_ROWS: usize = 500;

/// The source of every row this version shows.
pub const SOURCE: &str = "local";

/// The detail of a row written by a second process into the same chain.
pub const FOREIGN: &str = "Written by a second process at the same time";

/// `remote` records of one segment looked at for the badges, at most.
pub const MAX_SEGMENT_VIAS: usize = 65_536;

/// The badge of a command or slice of a pane this terminal opened with
/// ssh: what it knows (the alias it connected to), never what the host
/// said.
pub fn via_badge(alias: &str) -> String {
    format!("{} via ssh", record::clip(alias, 255))
}

/// What a `remote` record labels: (run, pane, command count, slice start);
/// a command's has start 0, a slice's count 0.
type ViaKey = (String, u64, u64, u64);

/// A record's position, as a row id names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowId {
    /// The chain's folder.
    pub chain: String,
    /// Segment index.
    pub seg: u64,
    /// Line, from 1.
    pub line: u64,
}

impl RowId {
    /// `local|<chain>|<segment index>|<line>`.
    pub fn to_id(&self) -> String {
        format!("{SOURCE}|{}|{}|{}", self.chain, self.seg, self.line)
    }

    /// Parses a row id; `None` for anything else (ids come back from the
    /// host and are checked like input).
    pub fn parse(id: &str) -> Option<Self> {
        if id.len() > 128 {
            return None;
        }
        let mut it = id.split('|');
        let (src, chain, seg, line) = (it.next()?, it.next()?, it.next()?, it.next()?);
        if it.next().is_some() || src != SOURCE || !crate::folder::is_chain_name(chain) {
            return None;
        }
        let digits =
            |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(seg) || !digits(line) {
            return None;
        }
        let line: u64 = line.parse().ok()?;
        (line > 0).then_some(Self {
            chain: chain.to_owned(),
            seg: seg.parse().ok()?,
            line,
        })
    }
}

/// One chain to read.
#[derive(Clone, Copy)]
pub struct Chain<'a> {
    /// Its folder name.
    pub name: &'a str,
    /// Its segments.
    pub store: &'a dyn Store,
    /// Where its foreign branches are (first and last place each), from
    /// [`crate::verify::Report::foreign`].
    pub foreign: &'a [(Place, Place)],
}

impl std::fmt::Debug for Chain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chain")
            .field("name", &self.name)
            .field("foreign", &self.foreign)
            .finish_non_exhaustive()
    }
}

/// Which records of a chain a stream reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// All (no fork).
    All,
    /// All but the foreign branches.
    Main,
    /// Only the foreign branches.
    Foreign,
}

/// Where reading continues: the segment, the byte offset in it before
/// which lines are still to be read, and the number of lines before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pos {
    /// Segment index.
    pub seg: u64,
    /// Byte offset (a line start).
    pub end: usize,
    /// Complete lines before `end`.
    pub line: u64,
}

/// How rows are written.
#[derive(Clone, Debug)]
pub struct View<'a> {
    /// The filter.
    pub filter: &'a Filter,
    /// Local time.
    pub local: &'a LocalTime,
    /// Now (ms), for "today".
    pub now: u64,
    /// The running session's chain and `session start` sequence number.
    pub running: Option<(&'a str, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Run {
    /// Any record of the run besides checkpoints was seen.
    seen: bool,
    /// The time and position of the newest record of the run.
    last_t: Option<u64>,
    last_at: Option<(u64, u64)>,
    /// The `session end` time.
    end_t: Option<u64>,
    commands: u64,
    /// From the newest checkpoint of the run.
    signed: Option<bool>,
    /// That `unclean-shutdown` gap's row (shown when the run is not in the
    /// log any more).
    crash_row: Option<Keyed>,
}

/// A row and the time it sorts by.
type Keyed = (u64, ListRow);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// Folded when a `session start` follows (settings, signing gap).
    Start,
    /// Folded when a `session end` follows (`plugin-disabled`).
    End,
    /// Shown either way, kept for order (a checkpoint row).
    Pass,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Held {
    hold: Hold,
    row: Option<Keyed>,
    /// A signing gap that means "not signed": why.
    unsigned_why: Option<String>,
    /// Shown even when folding (a signing gap about a new key).
    keep: bool,
}

/// What reading carries from one page to the next.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanState {
    run: Run,
    held: Vec<Held>,
    out: VecDeque<Keyed>,
    done: bool,
}

/// Where one stream continues.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PartCursor {
    chain: String,
    part: Part,
    /// `None`: from the newest record.
    pos: Option<Pos>,
    /// Nothing is left to read from the files (what `state` holds is).
    read_out: bool,
    state: ScanState,
}

/// Where the next page continues, for every stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor(Vec<PartCursor>);

/// One page.
#[derive(Clone, Debug, Default)]
pub struct Page {
    /// Rows, newest first.
    pub rows: Vec<ListRow>,
    /// The time each row sorts by (ms), one per row.
    pub times: Vec<u64>,
    /// Where the next (older) page starts; `None` when there is none.
    pub next: Option<Cursor>,
}

struct Scanner<'a> {
    chain: &'a str,
    part: Part,
    foreign: Vec<((u64, u64), (u64, u64))>,
    store: &'a dyn Store,
    segs: Vec<SegmentName>,
    /// Index into `segs` of the loaded segment.
    at: Option<usize>,
    data: Vec<u8>,
    end: usize,
    /// Complete lines in `data[..end]`.
    line: u64,
    read_out: bool,
    state: ScanState,
    view: &'a View<'a>,
    /// The aliases of the loaded segment's `remote` records, by what they
    /// label (at most [`MAX_SEGMENT_VIAS`]).
    vias: HashMap<ViaKey, String>,
}

/// Whether run rows pass the filter: only filters on time do.
fn runs_shown(f: &Filter) -> bool {
    f.exit.is_empty() && f.pane.is_none() && f.text.is_empty()
}

/// The previous `settings` record in `data[..end]`.
fn prev_settings(data: &[u8], end: usize) -> Option<Record> {
    let mut e = end;
    while e > 0 {
        let s = data[..e - 1]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
        let line = &data[s..e - 1];
        if line.windows(17).any(|w| w == b"\"kind\":\"settings\"")
            && let Ok(r) = record::parse_line(line)
            && r.kind == "settings"
        {
            return Some(r);
        }
        e = s;
    }
    None
}

/// A located record: the record, its line's offset, segment and line.
struct At {
    off: usize,
    seg: u64,
    line: u64,
}

/// The `remote` records of a segment's bytes, by what they label. Each is
/// read strictly ([`record::body2::Remote::decode`]); one that does not
/// decode labels nothing.
fn segment_vias(data: &[u8]) -> HashMap<ViaKey, String> {
    const NEEDLE: &[u8] = b"\"kind\":\"remote\"";
    let mut out = HashMap::new();
    for line in data.split(|&b| b == b'\n') {
        if out.len() >= MAX_SEGMENT_VIAS {
            break;
        }
        if !line.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            continue;
        }
        if let Ok(x) = record::body2::Remote::from_line(line) {
            out.insert((x.run, x.pane, x.cmd, x.from.unwrap_or(0)), x.via.alias);
        }
    }
    out
}

/// What a `remote` record of `r` would label: a command's or a slice's.
fn via_key(r: &Record) -> Option<ViaKey> {
    let run = r.str("run")?.to_owned();
    let pane = r.u64("pane")?;
    match r.kind.as_str() {
        "command" => Some((run, pane, r.u64("cmd").filter(|c| *c > 0)?, 0)),
        "output" => Some((run, pane, 0, r.u64("from")?)),
        _ => None,
    }
}

impl<'a> Scanner<'a> {
    fn row(&self, r: &Record, prev: Option<&Record>, at: &At) -> Keyed {
        let mut row = record_row(r, prev, self.view.local, self.view.now);
        row.id = self.id(at.seg, at.line);
        if let Some(alias) = via_key(r).and_then(|k| self.vias.get(&k)) {
            row.badges.push(via_badge(alias));
        }
        if self.part == Part::Foreign {
            label_foreign(&mut row);
        }
        (r.t, row)
    }

    fn id(&self, seg: u64, line: u64) -> String {
        RowId {
            chain: self.chain.to_owned(),
            seg,
            line,
        }
        .to_id()
    }

    fn in_foreign(&self, seg: u64, line: u64) -> bool {
        self.foreign
            .iter()
            .any(|(a, b)| *a <= (seg, line) && (seg, line) <= *b)
    }

    fn load(&mut self, i: usize) {
        self.at = Some(i);
        let name = self.segs[i].clone();
        self.data = self.store.read(&name.file()).unwrap_or_default();
        // A torn last line is not read.
        self.end = self
            .data
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
        self.line = self.data[..self.end]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as u64;
        self.vias = segment_vias(&self.data[..self.end]);
    }

    /// The next record of this stream backwards, with where it is.
    fn next_record(&mut self) -> Option<(Record, At)> {
        if self.read_out {
            return None;
        }
        loop {
            while self.end > 0 {
                let e = self.end - 1;
                let s = self.data[..e]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |p| p + 1);
                self.end = s;
                let line = self.line;
                self.line = self.line.saturating_sub(1);
                let seg = self.at.map_or(0, |i| self.segs[i].index);
                let wanted = match self.part {
                    Part::All => true,
                    Part::Main => !self.in_foreign(seg, line),
                    Part::Foreign => self.in_foreign(seg, line),
                };
                if !wanted {
                    continue;
                }
                if let Ok(r) = record::parse_line(&self.data[s..e]) {
                    return Some((r, At { off: s, seg, line }));
                }
            }
            match self.at {
                Some(i) if i > 0 => self.load(i - 1),
                _ => {
                    self.read_out = true;
                    return None;
                }
            }
        }
    }

    fn pos(&self) -> Option<Pos> {
        self.at.map(|i| Pos {
            seg: self.segs[i].index,
            end: self.end,
            line: self.line,
        })
    }

    fn emit(&mut self, row: Keyed) {
        if self.state.held.is_empty() {
            self.state.out.push_back(row);
        } else {
            self.state.held.push(Held {
                hold: Hold::Pass,
                row: Some(row),
                unsigned_why: None,
                keep: true,
            });
        }
    }

    /// Shows every held row (nothing folds).
    fn flush(&mut self) {
        for h in std::mem::take(&mut self.state.held) {
            if let Some(r) = h.row {
                self.state.out.push_back(r);
            }
        }
    }

    fn accepts(&self, r: &Record) -> bool {
        self.view.filter.accepts(r)
    }

    fn process(&mut self, r: Record, at: &At) {
        let f = self.view.filter;
        if f.housekeeping {
            if self.accepts(&r) {
                let prev = (r.kind == "settings")
                    .then(|| prev_settings(&self.data, at.off))
                    .flatten();
                let row = self.row(&r, prev.as_ref(), at);
                self.state.out.push_back(row);
            }
            return;
        }
        let pos = (at.seg, at.line);
        match r.kind.as_str() {
            "checkpoint" | "segment" | "chain" => {
                if r.kind == "checkpoint" {
                    self.state.run.last_t.get_or_insert(r.t);
                    self.state.run.last_at.get_or_insert(pos);
                    self.state.run.signed.get_or_insert(r.str("sig").is_some());
                }
                if self.accepts(&r) {
                    let row = self.row(&r, None, at);
                    self.emit(row);
                }
            }
            "session" if r.str("event") == Some("end") => {
                if self.state.run.seen {
                    // Records after an end without a start of their own.
                    self.flush();
                    self.finish_run(None, None);
                }
                let held = std::mem::take(&mut self.state.held);
                for h in held {
                    if h.hold != Hold::End
                        && let Some(row) = h.row
                    {
                        self.state.out.push_back(row);
                    }
                }
                let run = &mut self.state.run;
                run.seen = true;
                run.end_t = Some(r.t);
                run.last_t.get_or_insert(r.t);
                run.last_at.get_or_insert(pos);
            }
            "session" => {
                let mut why = None;
                let held = std::mem::take(&mut self.state.held);
                for h in held {
                    if h.hold == Hold::Start && !h.keep {
                        why = why.or(h.unsigned_why);
                    } else if let Some(row) = h.row {
                        self.state.out.push_back(row);
                    }
                }
                self.state.run.seen = true;
                self.finish_run(Some((&r, pos)), why);
            }
            "settings" => {
                self.state.run.seen = true;
                let prev = prev_settings(&self.data, at.off);
                let row = self.accepts(&r).then(|| self.row(&r, prev.as_ref(), at));
                self.state.held.push(Held {
                    hold: Hold::Start,
                    row,
                    unsigned_why: None,
                    keep: false,
                });
            }
            "gap" => {
                let reason = GapReason::parse(r.str("reason").unwrap_or(""));
                let detail = r.str("detail").unwrap_or("").to_owned();
                let row = self.accepts(&r).then(|| self.row(&r, None, at));
                match reason {
                    Some(GapReason::SigningUnavailable) => {
                        let g = GapReason::SigningUnavailable;
                        let why = g
                            .means_unsigned(&detail)
                            .then(|| g.text(None, &[], &detail).title);
                        let keep = why.is_none();
                        self.state.held.push(Held {
                            hold: Hold::Start,
                            row,
                            unsigned_why: why,
                            keep,
                        });
                    }
                    Some(GapReason::PluginDisabled) => {
                        self.flush();
                        self.state.held.push(Held {
                            hold: Hold::End,
                            row,
                            unsigned_why: None,
                            keep: false,
                        });
                    }
                    Some(GapReason::UncleanShutdown) if !self.state.run.seen => {
                        self.flush();
                        self.state.run.crash_row = row;
                    }
                    // Written by the next run before its start: not part
                    // of the run read now.
                    Some(GapReason::UncleanShutdown | GapReason::TornRecord) => {
                        self.flush();
                        if let Some(row) = row {
                            self.state.out.push_back(row);
                        }
                    }
                    _ => {
                        self.flush();
                        self.state.run.seen = true;
                        self.state.run.last_t.get_or_insert(r.t);
                        self.state.run.last_at.get_or_insert(pos);
                        if let Some(row) = row {
                            self.state.out.push_back(row);
                        }
                    }
                }
            }
            kind => {
                self.flush();
                let run = &mut self.state.run;
                run.seen = true;
                run.last_t.get_or_insert(r.t);
                run.last_at.get_or_insert(pos);
                if kind == "command" {
                    run.commands += 1;
                }
                // A command's start is in its `command` record, and what
                // this terminal knows of its connection is the row's
                // badge; only the full list (housekeeping) shows `begin`,
                // `remote` and `nested` rows.
                if kind != "pane"
                    && kind != "begin"
                    && kind != "remote"
                    && kind != "nested"
                    && self.accepts(&r)
                {
                    let row = self.row(&r, None, at);
                    self.state.out.push_back(row);
                }
            }
        }
    }

    /// The row of the run read so far; `start` is its `session start`
    /// (`None` when it is not in the log), `unsigned_why` the folded
    /// signing gap's words.
    fn finish_run(&mut self, start: Option<(&Record, (u64, u64))>, unsigned_why: Option<String>) {
        let start_at = start.map(|(_, p)| p);
        let start = start.map(|(r, _)| r);
        let run = std::mem::take(&mut self.state.run);
        if !run.seen {
            if let Some(r) = run.crash_row {
                self.state.out.push_back(r);
            }
            return;
        }
        let f = self.view.filter;
        let t = start.map_or(run.last_t.unwrap_or(0), |r| r.t);
        if !runs_shown(f) || f.from.is_some_and(|x| t < x) || f.to.is_some_and(|x| t >= x) {
            return;
        }
        let (local, now) = (self.view.local, self.view.now);
        let commands = match run.commands {
            1 => "1 command".to_owned(),
            n => format!("{n} commands"),
        };
        let signed = match (run.signed, &unsigned_why) {
            (_, Some(_)) | (Some(false), _) => "not signed",
            _ => "signed",
        };
        let running = start.is_some_and(|r| Some((self.chain, r.seq)) == self.view.running)
            && run.end_t.is_none();
        let mut tone = Tone::Normal;
        let mut detail = Vec::new();
        let title = match (start, running, run.end_t) {
            (Some(r), true, _) => format!(
                "Running since {} · {commands} · {signed}",
                local.short(r.t, now)
            ),
            (Some(r), false, Some(end)) => format!(
                "Ran {} to {} · {commands} · {signed}",
                local.short(r.t, now),
                local.short_after(end, r.t, now)
            ),
            (Some(r), false, None) => {
                tone = Tone::Warning;
                detail.push(format!(
                    "The end of this run may be missing. It is {signed}."
                ));
                let last = run.last_t.unwrap_or(r.t);
                format!(
                    "Ran {} to {} · {commands} · not shut down cleanly",
                    local.short(r.t, now),
                    local.short_after(last, r.t, now)
                )
            }
            (None, _, end) => {
                detail.push("Its start is no longer in the log".to_owned());
                format!(
                    "Run ended {} · {commands}",
                    local.short(end.or(run.last_t).unwrap_or(0), now)
                )
            }
        };
        if let Some(w) = unsigned_why {
            detail.push(w);
        }
        if self.part == Part::Foreign {
            detail.push(FOREIGN.to_owned());
        }
        let (seg, line) = start_at.or(run.last_at).unwrap_or((0, 1));
        let id = self.id(seg, line);
        self.state.out.push_back((
            t,
            ListRow {
                id,
                title: record::clip(&title, 512),
                detail: (!detail.is_empty()).then(|| record::clip(&detail.join(" · "), 512)),
                group: Some(local.day(t, now)),
                badges: Vec::new(),
                tone,
            },
        ));
    }

    /// The start of the log: what is held is shown.
    fn finish(&mut self) {
        let held = std::mem::take(&mut self.state.held);
        for h in held {
            if let Some(r) = h.row {
                self.state.out.push_back(r);
            }
        }
        if !self.view.filter.housekeeping {
            self.finish_run(None, None);
        }
        self.state.done = true;
    }

    /// Reads until a row is ready or the stream is done; the row stays
    /// in the state.
    fn fill(&mut self) -> Option<u64> {
        loop {
            if let Some((t, _)) = self.state.out.front() {
                return Some(*t);
            }
            if self.state.done {
                return None;
            }
            match self.next_record() {
                Some((r, at)) => self.process(r, &at),
                None => self.finish(),
            }
        }
    }

    fn cursor(&self, from: Option<&Pos>) -> PartCursor {
        PartCursor {
            chain: self.chain.to_owned(),
            part: self.part,
            pos: self.pos().or_else(|| from.cloned()),
            read_out: self.read_out,
            state: self.state.clone(),
        }
    }
}

/// Appends the foreign-branch note to a row's detail.
fn label_foreign(row: &mut ListRow) {
    let d = match row.detail.take() {
        Some(d) if !d.is_empty() => format!("{d} \u{b7} {FOREIGN}"),
        _ => FOREIGN.to_owned(),
    };
    row.detail = Some(record::clip(&d, 512));
}

/// The row of one record (housekeeping shown, or a record that is not
/// folded).
///
/// The id is the record's sequence number until the caller sets the
/// position.
pub fn record_row(r: &Record, prev: Option<&Record>, local: &LocalTime, now: u64) -> ListRow {
    let d = describe::describe(r, prev);
    let mut detail = vec![local.short(r.t, now)];
    if r.kind == "command" {
        if let Some(e) = r.i64("exit") {
            detail.push(format!("exit {e}"));
        }
        if let Some(ms) = r.u64("duration_ms") {
            detail.push(describe::duration(ms));
        }
        if let Some(c) = r.str("cwd") {
            detail.push(describe::folder(c).to_owned());
        }
        if let Some(h) = r.str("host") {
            detail.push(format!("on {h}"));
        }
        if let Some(e) = describe::elevated(r.str("elevated"), r.str("elevated_by")) {
            detail.push(e);
        }
        if let Some(n) = r.str("session_name") {
            detail.push(format!("session {n}"));
        }
        if let Some(t) = r.str("tab_title") {
            detail.push(format!("tab {t}"));
        }
        if let Some(p) = r.u64("pane") {
            detail.push(format!("pane {p}"));
        }
        if let Some(o) = describe::output_short(r) {
            detail.push(o);
        }
    } else if let Some(m) = &d.text.more {
        detail.push(m.clone());
    }
    ListRow {
        id: format!("seq:{}", r.seq),
        title: record::clip(&d.text.title, 512),
        detail: Some(record::clip(&detail.join(" · "), 512)),
        group: Some(local.day(r.t, now)),
        badges: d.badges,
        tone: d.tone,
    }
}

fn place_key(segs: &[SegmentName], p: &Place) -> (u64, u64) {
    let seg = segs
        .iter()
        .find(|s| s.file() == p.segment)
        .map_or(u64::MAX, |s| s.index);
    (seg, p.line as u64)
}

/// Reads one page of every chain from `from` (`None`: the newest
/// records), merged by record time, newest first.
pub fn page(
    chains: &[Chain<'_>],
    from: Option<&Cursor>,
    view: &View<'_>,
    limit: usize,
) -> io::Result<Page> {
    let mut scanners = Vec::new();
    let mut starts = Vec::new();
    for c in chains {
        let segs = segments(c.store)?;
        let foreign: Vec<((u64, u64), (u64, u64))> = c
            .foreign
            .iter()
            .map(|(a, b)| (place_key(&segs, a), place_key(&segs, b)))
            .filter(|(a, _)| a.0 != u64::MAX)
            .collect();
        let parts: &[Part] = if foreign.is_empty() {
            &[Part::All]
        } else {
            &[Part::Main, Part::Foreign]
        };
        for &part in parts {
            let saved = from.and_then(|cur| {
                cur.0
                    .iter()
                    .find(|p| p.chain == c.name && p.part == part)
                    .cloned()
            });
            let mut sc = Scanner {
                chain: c.name,
                part,
                foreign: foreign.clone(),
                store: c.store,
                segs: segs.clone(),
                at: None,
                data: Vec::new(),
                end: 0,
                line: 0,
                read_out: false,
                state: ScanState::default(),
                view,
                vias: HashMap::new(),
            };
            match saved {
                None if from.is_some() => {
                    // A chain that appeared after the first page: its rows
                    // are newer than the page shown; they come with Refresh.
                    sc.read_out = true;
                    sc.state.done = true;
                }
                None => {
                    if !sc.segs.is_empty() {
                        sc.load(sc.segs.len() - 1);
                    }
                }
                Some(p) => {
                    sc.state = p.state;
                    sc.read_out = p.read_out;
                    if let Some(pos) = &p.pos
                        && !p.read_out
                    {
                        if let Some(i) = sc.segs.iter().position(|s| s.index == pos.seg) {
                            sc.load(i);
                            if pos.end <= sc.end {
                                sc.end = pos.end;
                                sc.line = pos.line;
                            }
                        } else {
                            // The segment was removed by retention, and
                            // every older one with it: only what the state
                            // holds is left.
                            sc.read_out = true;
                        }
                    }
                }
            }
            starts.push(saved_pos(from, c.name, part));
            scanners.push(sc);
        }
    }
    let mut rows = Vec::new();
    let mut times = Vec::new();
    loop {
        let mut best: Option<(usize, u64)> = None;
        for (i, sc) in scanners.iter_mut().enumerate() {
            if let Some(t) = sc.fill()
                && best.is_none_or(|(_, bt)| t > bt)
            {
                best = Some((i, t));
            }
        }
        let Some((i, _)) = best else {
            return Ok(Page {
                rows,
                times,
                next: None,
            });
        };
        if rows.len() == limit {
            break;
        }
        if let Some((t, row)) = scanners[i].state.out.pop_front() {
            rows.push(row);
            times.push(t);
        }
    }
    let next = Cursor(
        scanners
            .iter()
            .zip(&starts)
            .map(|(sc, from)| sc.cursor(from.as_ref()))
            .collect(),
    );
    Ok(Page {
        rows,
        times,
        next: Some(next),
    })
}

/// Where the forks' foreign branches of the sealed version 1 log in the
/// data folder `data` are (bounded like the link at the first start: a log
/// too large to read gives none).
pub fn foreign_of_v1(data: &std::path::Path) -> Vec<(Place, Place)> {
    use crate::store::DirStore;
    let dir = data.join(crate::folder::V1_CHAIN);
    DirStore::open_existing(&dir)
        .ok()
        .and_then(|st| {
            let segs = segments(&st).ok()?;
            let mut total = 0u64;
            let mut all = Vec::new();
            for s in segs {
                let d = st.read(&s.file()).ok()?;
                total += d.len() as u64;
                if total > crate::folder::MAX_BRIDGE_BYTES {
                    return None;
                }
                all.push((s.file(), d));
            }
            Some(
                crate::verify::verify_segments(
                    &all,
                    crate::verify::Mode::Directory,
                    &crate::verify::Options::default(),
                )
                .foreign(),
            )
        })
        .unwrap_or_default()
}

fn saved_pos(from: Option<&Cursor>, chain: &str, part: Part) -> Option<Pos> {
    from?
        .0
        .iter()
        .find(|p| p.chain == chain && p.part == part)?
        .pos
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_previous_settings() {
        let a = Record::new(
            0,
            1,
            [0; 32],
            &record::body::settings(true, 90, 0, 0, 64, 0),
        );
        let b = Record::new(1, 2, [0; 32], &record::body::session("end", "x", "y", true));
        let data = format!("{}\n{}\n", a.to_line(), b.to_line());
        let at = a.to_line().len() + 1;
        assert_eq!(prev_settings(data.as_bytes(), at), Some(a));
        assert_eq!(prev_settings(data.as_bytes(), 0), None);
    }
}
