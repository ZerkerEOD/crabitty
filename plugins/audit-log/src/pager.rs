//! The record list, a page at a time, newest first, read backwards from a
//! cursor so a page never re-reads the segments of the pages before it.
//! At most one segment's bytes are held while a page is built.
//!
//! Unless housekeeping is shown, each app run folds into one row: its
//! `session start`, the settings and signing gap written at start, its
//! `session end` and a `plugin-disabled` gap right after the end. The
//! `unclean-shutdown` gap the next run writes marks the run before it as
//! not shut down cleanly. Checkpoints and pane records are housekeeping.

use std::collections::{BTreeMap, VecDeque};
use std::io;

use crate::clock::LocalTime;
use crate::describe::{self, GapReason};
use crate::log::{SegmentName, segments};
use crate::record::{self, Record};
use crate::service::Filter;
use crate::store::Store;
use crate::wit::{ListRow, Tone};

/// Rows on one page.
pub const PAGE_ROWS: usize = 500;

/// Where reading continues: the segment, and the byte offset in it before
/// which lines are still to be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pos {
    /// Segment index.
    pub seg: u64,
    /// Byte offset (a line start).
    pub end: usize,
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
    /// The running session's `session start` sequence number.
    pub running: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Run {
    /// Any record of the run besides checkpoints was seen.
    seen: bool,
    /// The time and sequence number of the newest record of the run.
    last_t: Option<u64>,
    last_seq: Option<u64>,
    /// The `session end` time.
    end_t: Option<u64>,
    commands: u64,
    /// From the newest checkpoint of the run.
    signed: Option<bool>,
    /// That `unclean-shutdown` gap's row (shown when the run is not in the
    /// log any more).
    crash_row: Option<ListRow>,
}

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
    row: Option<ListRow>,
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
    out: VecDeque<ListRow>,
    done: bool,
}

/// One page.
#[derive(Clone, Debug, Default)]
pub struct Page {
    /// Rows, newest first.
    pub rows: Vec<ListRow>,
    /// Where the next (older) page starts; `None` when there is none.
    pub next: Option<(Option<Pos>, ScanState)>,
}

struct Scanner<'a> {
    store: &'a dyn Store,
    segs: Vec<SegmentName>,
    /// Index into `segs` of the loaded segment.
    at: Option<usize>,
    data: Vec<u8>,
    end: usize,
    state: ScanState,
    view: &'a View<'a>,
    first_seqs: &'a mut BTreeMap<u64, u64>,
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

impl<'a> Scanner<'a> {
    fn row(&self, r: &Record, prev: Option<&Record>) -> ListRow {
        record_row(r, prev, self.view.local, self.view.now)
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
        if !self.first_seqs.contains_key(&name.index) {
            let first = self.data.split(|&b| b == b'\n').next().unwrap_or(&[]);
            if let Ok(r) = record::parse_line(first) {
                if self.first_seqs.len() >= 4096 {
                    self.first_seqs.clear();
                }
                self.first_seqs.insert(name.index, r.seq);
            }
        }
    }

    /// The next record backwards, and the offset of its line.
    fn next_record(&mut self) -> Option<(Record, usize)> {
        loop {
            while self.end > 0 {
                let e = self.end - 1;
                let s = self.data[..e]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |p| p + 1);
                self.end = s;
                if let Ok(r) = record::parse_line(&self.data[s..e]) {
                    return Some((r, s));
                }
            }
            match self.at {
                Some(i) if i > 0 => self.load(i - 1),
                _ => return None,
            }
        }
    }

    fn pos(&self) -> Option<Pos> {
        self.at.map(|i| Pos {
            seg: self.segs[i].index,
            end: self.end,
        })
    }

    fn emit(&mut self, row: ListRow) {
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

    fn process(&mut self, r: Record, at: usize) {
        let f = self.view.filter;
        if f.housekeeping {
            if self.accepts(&r) {
                let prev = (r.kind == "settings")
                    .then(|| prev_settings(&self.data, at))
                    .flatten();
                let row = self.row(&r, prev.as_ref());
                self.state.out.push_back(row);
            }
            return;
        }
        match r.kind.as_str() {
            "checkpoint" | "segment" => {
                if r.kind == "checkpoint" {
                    self.state.run.last_t.get_or_insert(r.t);
                    self.state.run.last_seq.get_or_insert(r.seq);
                    self.state.run.signed.get_or_insert(r.str("sig").is_some());
                }
                if self.accepts(&r) {
                    let row = self.row(&r, None);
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
                run.last_seq.get_or_insert(r.seq);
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
                self.finish_run(Some(&r), why);
            }
            "settings" => {
                self.state.run.seen = true;
                let prev = prev_settings(&self.data, at);
                let row = self.accepts(&r).then(|| self.row(&r, prev.as_ref()));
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
                let row = self.accepts(&r).then(|| self.row(&r, None));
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
                        self.state.run.last_seq.get_or_insert(r.seq);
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
                run.last_seq.get_or_insert(r.seq);
                if kind == "command" {
                    run.commands += 1;
                }
                if kind != "pane" && self.accepts(&r) {
                    let row = self.row(&r, None);
                    self.state.out.push_back(row);
                }
            }
        }
    }

    /// The row of the run read so far; `start` is its `session start`
    /// (`None` when it is not in the log), `unsigned_why` the folded
    /// signing gap's words.
    fn finish_run(&mut self, start: Option<&Record>, unsigned_why: Option<String>) {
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
        let running =
            start.is_some_and(|r| Some(r.seq) == self.view.running) && run.end_t.is_none();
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
        let seq = start.map_or(run.last_seq.unwrap_or(0), |r| r.seq);
        self.state.out.push_back(ListRow {
            id: format!("seq:{seq}"),
            title: record::clip(&title, 512),
            detail: (!detail.is_empty()).then(|| record::clip(&detail.join(" · "), 512)),
            group: Some(local.day(t, now)),
            badges: Vec::new(),
            tone,
        });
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

    fn next_row(&mut self) -> Option<ListRow> {
        loop {
            if let Some(r) = self.state.out.pop_front() {
                return Some(r);
            }
            if self.state.done {
                return None;
            }
            match self.next_record() {
                Some((r, at)) => self.process(r, at),
                None => self.finish(),
            }
        }
    }
}

/// The row of one record (housekeeping shown, or a record that is not
/// folded).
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
        if let Some(p) = r.u64("pane") {
            detail.push(format!("pane {p}"));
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

/// Reads one page from `from` (`None`: the newest record) with the state
/// the previous page left.
pub fn page(
    store: &dyn Store,
    from: Option<&Pos>,
    state: ScanState,
    view: &View<'_>,
    limit: usize,
    first_seqs: &mut BTreeMap<u64, u64>,
) -> io::Result<Page> {
    let segs = segments(store)?;
    let mut sc = Scanner {
        store,
        segs,
        at: None,
        data: Vec::new(),
        end: 0,
        state,
        view,
        first_seqs,
    };
    match from {
        None => {
            if !sc.segs.is_empty() {
                sc.load(sc.segs.len() - 1);
            }
        }
        Some(p) => {
            if let Some(i) = sc.segs.iter().position(|s| s.index == p.seg) {
                sc.load(i);
                sc.end = p.end.min(sc.end);
            }
            // Else the segment was removed by retention, and every older
            // one with it: only what the state holds is left.
        }
    }
    let mut rows = Vec::new();
    while rows.len() < limit {
        match sc.next_row() {
            Some(r) => rows.push(r),
            None => return Ok(Page { rows, next: None }),
        }
    }
    let mark = (sc.pos().or_else(|| from.cloned()), sc.state.clone());
    let next = sc.next_row().is_some().then_some(mark);
    Ok(Page { rows, next })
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
