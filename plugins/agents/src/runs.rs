//! The kept record of agent runs (ADR 0167): one run is one agent program
//! from its start to its end.
//!
//! **On disk**, in the plugin's own data folder: `runs/<YYYYMM>.jsonl`,
//! readable by the account only, one JSON object per line. A `start` line
//! says everything known of a run, an `end` line when it ended; the run's
//! id joins them, and the last line of each kind counts, so a fact learnt
//! later (a better start time, another session id) is one more line. A
//! line is at most [`MAX_LINE`] bytes, all files together at most
//! [`MAX_TOTAL`] (the oldest month goes first), and a month whose last day
//! is older than the setting goes whole. A last line without its newline
//! (the machine stopped while it was written) is cut when the record is
//! opened. `runs/alive` holds the last time the plugin was known to work
//! while a run was open: what a run that ended unseen is closed with.
//!
//! **In memory**, folded from the files at the start: at most
//! [`MAX_KEPT`] runs, the newest. The files are only read at the start.
//!
//! A line never holds a command line's arguments or anything of a
//! conversation. The files are the plugin's own, but they are read as if
//! anyone had written them: every field is checked ([`fold_line`]).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::runs_schema::{MAX_SESSION_IDS, StartFrom};
use crate::sanitize;
use crate::time::{DAY_MS, MAX_MS, month_end_ms, month_of};

/// The record's folder in the plugin's data folder (its working folder).
pub const FOLDER: &str = "runs";
/// Longest line, its newline included.
pub const MAX_LINE: usize = 8 << 10;
/// Most bytes of all files together.
pub const MAX_TOTAL: u64 = 8 << 20;
/// Most runs in memory.
pub const MAX_KEPT: usize = 20_000;
/// How often [`Record::alive`] writes its time.
pub const ALIVE_MS: u64 = 60_000;
/// The file of [`Record::alive`].
const ALIVE: &str = "alive";
/// The file a month is written to again in.
const AGAIN: &str = "again.tmp";

/// One kept run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// Its id (1 to 64 of `[A-Za-z0-9_-]`).
    pub id: String,
    /// The agent's name, or a program of the `also_count` setting.
    pub agent: String,
    /// The folder it was started in (absolute).
    pub cwd: String,
    /// Start (ms since the epoch).
    pub started_ms: u64,
    /// How the start is known.
    pub start_from: StartFrom,
    /// End, when it ended.
    pub ended_ms: Option<u64>,
    /// False: the end was not seen, `ended_ms` is the last time it ran.
    pub end_known: bool,
    /// The agent's session ids, oldest first, each once.
    pub sessions: Vec<String>,
    /// The pane it runs, or ran, in.
    pub pane: Option<u64>,
    /// The session of that pane.
    pub session: Option<u64>,
    /// Its process id, when the process list showed it.
    pub pid: Option<u32>,
    /// Its start time in the system's own unit (0: not known). With the
    /// process id it tells the program from every other one.
    pub raw_start: u64,
    /// The last time anything of it changed.
    pub changed_ms: u64,
    /// The month file its newest `start` line is in (0: in none).
    month: u32,
}

impl Kept {
    /// Whether it still runs, as far as the record knows.
    pub fn open(&self) -> bool {
        self.ended_ms.is_none()
    }

    /// A session id it uses now: the newest of the list.
    fn use_session(&mut self, id: &str) -> bool {
        if self.sessions.last().is_some_and(|s| s == id) || !sanitize::valid_session_id(id) {
            return false;
        }
        self.sessions.retain(|s| s != id);
        self.sessions.push(id.to_owned());
        if self.sessions.len() > MAX_SESSION_IDS {
            self.sessions.remove(0);
        }
        true
    }
}

/// What a run starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Begin {
    /// [`Kept::agent`].
    pub agent: String,
    /// [`Kept::cwd`].
    pub cwd: String,
    /// [`Kept::started_ms`].
    pub started_ms: u64,
    /// [`Kept::start_from`].
    pub start_from: StartFrom,
    /// [`Kept::pane`].
    pub pane: Option<u64>,
    /// [`Kept::session`].
    pub session: Option<u64>,
    /// [`Kept::pid`].
    pub pid: Option<u32>,
    /// [`Kept::raw_start`].
    pub raw_start: u64,
}

/// What was learnt of an open run; `None` changes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Learnt {
    /// A better start.
    pub start: Option<(u64, StartFrom)>,
    /// The agent's session it uses now.
    pub session_id: Option<String>,
    /// The pane and its session.
    pub place: Option<(u64, Option<u64>)>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    Start {
        v: u32,
        id: String,
        at: u64,
        agent: String,
        cwd: String,
        started: u64,
        from: StartFrom,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sessions: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default)]
        raw: u64,
    },
    End {
        v: u32,
        id: String,
        at: u64,
        ended: u64,
        known: bool,
    },
}

/// How good a start's source is (0 is best).
pub fn rank(from: StartFrom) -> u8 {
    match from {
        StartFrom::Command => 0,
        StartFrom::Hook => 1,
        StartFrom::File => 2,
        StartFrom::Seen => 3,
    }
}

fn valid_id(s: &str) -> bool {
    s.len() <= 64 && sanitize::valid_session_id(s)
}

/// Takes one line of the file of `month` into `runs`; `false` when the
/// line is not one this version wrote (it is passed over).
pub fn fold_line(runs: &mut BTreeMap<String, Kept>, line: &[u8], month: u32) -> bool {
    if line.len() >= MAX_LINE {
        return false;
    }
    match serde_json::from_slice::<Line>(line) {
        Ok(Line::Start {
            v: 1,
            id,
            at,
            agent,
            cwd,
            started,
            from,
            sessions,
            pane,
            session,
            pid,
            raw,
        }) => {
            let ok = valid_id(&id)
                && crate::cmdline::valid_program(&agent)
                && sanitize::valid_agent_path(&cwd)
                && at <= MAX_MS
                && started <= MAX_MS
                && sessions.len() <= MAX_SESSION_IDS
                && sessions.iter().all(|s| sanitize::valid_session_id(s));
            if !ok {
                return false;
            }
            let before = runs.get(&id);
            let ended_ms = before.and_then(|b| b.ended_ms).map(|e| e.max(started));
            let end_known = before.is_none_or(|b| b.end_known);
            runs.insert(
                id.clone(),
                Kept {
                    id,
                    agent,
                    cwd,
                    started_ms: started,
                    start_from: from,
                    ended_ms,
                    end_known,
                    sessions,
                    pane,
                    session,
                    pid,
                    raw_start: raw,
                    changed_ms: at.max(started),
                    month,
                },
            );
            true
        }
        Ok(Line::End {
            v: 1,
            id,
            at,
            ended,
            known,
        }) if ended <= MAX_MS && at <= MAX_MS => match runs.get_mut(&id) {
            Some(r) => {
                let ended = ended.max(r.started_ms);
                r.ended_ms = Some(ended);
                r.end_known = known;
                r.changed_ms = at.max(ended);
                true
            }
            None => false,
        },
        _ => false,
    }
}

fn start_line(r: &Kept) -> Option<Vec<u8>> {
    let make = |sessions: Vec<String>| {
        let mut b = serde_json::to_vec(&Line::Start {
            v: 1,
            id: r.id.clone(),
            at: r.changed_ms,
            agent: r.agent.clone(),
            cwd: r.cwd.clone(),
            started: r.started_ms,
            from: r.start_from,
            sessions,
            pane: r.pane,
            session: r.session,
            pid: r.pid,
            raw: r.raw_start,
        })
        .ok()?;
        b.push(b'\n');
        (b.len() <= MAX_LINE).then_some(b)
    };
    // A very long folder leaves room for the newest session only.
    make(r.sessions.clone()).or_else(|| make(r.sessions.last().cloned().into_iter().collect()))
}

fn end_line(r: &Kept) -> Option<Vec<u8>> {
    let mut b = serde_json::to_vec(&Line::End {
        v: 1,
        id: r.id.clone(),
        at: r.changed_ms,
        ended: r.ended_ms?,
        known: r.end_known,
    })
    .ok()?;
    b.push(b'\n');
    Some(b)
}

// ---------------------------------------------------------------- files

/// Makes `dir` a folder of this account only (0700 on Linux and macOS; on
/// Windows the plugin's data folder is private already).
fn private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        if !std::fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

/// Opens a file of the record for writing: 0600 on Linux and macOS, an
/// older one with wider rights included.
fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let f = o.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if f.metadata()?.permissions().mode() & 0o077 != 0 {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(f)
}

/// The month a file of the record is for.
fn month_of_name(name: &str) -> Option<u32> {
    let m = name.strip_suffix(".jsonl")?;
    if m.len() != 6 || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let m = m.parse().ok()?;
    month_end_ms(m).map(|_| m)
}

#[derive(Debug)]
struct Files {
    dir: PathBuf,
    /// Bytes of each month's file.
    sizes: BTreeMap<u32, u64>,
    /// The last write failed and may have left half a line.
    torn: bool,
}

impl Files {
    fn open(dir: &Path) -> io::Result<Self> {
        private_dir(dir)?;
        let mut sizes = BTreeMap::new();
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            // Never through a link.
            if !e.file_type()?.is_file() {
                continue;
            }
            if let Some(m) = e.file_name().to_str().and_then(month_of_name) {
                sizes.insert(m, e.metadata()?.len());
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            sizes,
            torn: false,
        })
    }

    fn path(&self, month: u32) -> PathBuf {
        self.dir.join(format!("{month:06}.jsonl"))
    }

    fn total(&self) -> u64 {
        self.sizes.values().sum()
    }

    /// The bytes of a month's file (its last [`MAX_TOTAL`] when it is
    /// larger); a last line without its newline is cut from the file.
    fn read(&mut self, month: u32) -> io::Result<Vec<u8>> {
        let path = self.path(month);
        let mut f = OpenOptions::new().read(true).write(true).open(&path)?;
        let size = f.metadata()?.len();
        let from = size.saturating_sub(MAX_TOTAL);
        f.seek(SeekFrom::Start(from))?;
        let mut b = Vec::new();
        Read::by_ref(&mut f).take(MAX_TOTAL).read_to_end(&mut b)?;
        if b.last().is_some_and(|l| *l != b'\n') {
            let keep = b.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
            b.truncate(keep);
            f.set_len(from + keep as u64)?;
        }
        self.sizes.insert(month, from + b.len() as u64);
        if from > 0 {
            // The first line is cut off at its start.
            let first = b
                .iter()
                .position(|c| *c == b'\n')
                .map_or(b.len(), |i| i + 1);
            b.drain(..first);
        }
        Ok(b)
    }

    fn append(&mut self, month: u32, line: &[u8]) -> io::Result<()> {
        let mut out = Vec::with_capacity(line.len() + 1);
        if self.torn {
            // Whatever the failed write left becomes a line of its own.
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        let r = open_private(&self.path(month), true).and_then(|mut f| f.write_all(&out));
        self.torn = r.is_err();
        if r.is_ok() {
            *self.sizes.entry(month).or_default() += out.len() as u64;
        }
        r
    }

    fn remove(&mut self, month: u32) -> io::Result<()> {
        self.sizes.remove(&month);
        match std::fs::remove_file(self.path(month)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Writes a month's file anew.
    fn replace(&mut self, month: u32, bytes: &[u8]) -> io::Result<()> {
        let tmp = self.dir.join(AGAIN);
        open_private(&tmp, false)?.write_all(bytes)?;
        std::fs::rename(&tmp, self.path(month))?;
        self.sizes.insert(month, bytes.len() as u64);
        self.torn = false;
        Ok(())
    }

    fn read_alive(&self) -> Option<u64> {
        let mut s = String::new();
        File::open(self.dir.join(ALIVE))
            .ok()?
            .take(32)
            .read_to_string(&mut s)
            .ok()?;
        s.trim().parse().ok().filter(|t| *t <= MAX_MS)
    }

    fn write_alive(&self, now: u64) -> io::Result<()> {
        open_private(&self.dir.join(ALIVE), false)?.write_all(format!("{now}\n").as_bytes())
    }
}

// --------------------------------------------------------------- record

/// The record.
#[derive(Debug)]
pub struct Record {
    files: Option<Files>,
    keep_days: u32,
    /// Most bytes on disk ([`MAX_TOTAL`]; tests take less).
    cap: u64,
    runs: BTreeMap<String, Kept>,
    made: u64,
    alive_ms: u64,
    /// The first write that failed, for the service to log.
    problem: Option<String>,
}

impl Record {
    /// A record in memory only (nothing is written).
    pub fn in_memory(keep_days: u32) -> Self {
        Self {
            files: None,
            keep_days,
            cap: MAX_TOTAL,
            runs: BTreeMap::new(),
            made: 0,
            alive_ms: 0,
            problem: None,
        }
    }

    /// Opens the record in `dir`: reads it, cuts torn last lines and
    /// removes what the setting and the size cap do not keep. When the
    /// folder cannot be used the record is in memory only and
    /// [`Self::take_problem`] says why.
    pub fn open(dir: &Path, keep_days: u32, now: u64) -> Self {
        Self::open_capped(dir, keep_days, now, MAX_TOTAL)
    }

    /// [`Self::open`] with another size cap (tests).
    #[doc(hidden)]
    pub fn open_capped(dir: &Path, keep_days: u32, now: u64, cap: u64) -> Self {
        let mut r = Self::in_memory(keep_days);
        r.cap = cap;
        match Files::open(dir) {
            Ok(f) => r.files = Some(f),
            Err(e) => {
                r.problem = Some(e.to_string());
                return r;
            }
        }
        if keep_days > 0 {
            r.load();
            r.trim_memory();
        }
        r.retain(now);
        r.make_room(0, now);
        r
    }

    fn load(&mut self) {
        let Some(files) = &mut self.files else { return };
        let months: Vec<u32> = files.sizes.keys().copied().collect();
        for m in months {
            match files.read(m) {
                Ok(b) => {
                    for line in b.split(|c| *c == b'\n').filter(|l| !l.is_empty()) {
                        fold_line(&mut self.runs, line, m);
                    }
                }
                Err(e) => {
                    self.problem.get_or_insert(e.to_string());
                }
            }
        }
        self.alive_ms = files.read_alive().unwrap_or(0);
    }

    /// The first write that failed since the last call.
    pub fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    fn note<T>(&mut self, r: io::Result<T>) {
        if let Err(e) = r {
            self.problem.get_or_insert(e.to_string());
        }
    }

    /// How many days are kept.
    pub fn keep_days(&self) -> u32 {
        self.keep_days
    }

    /// The runs, by id.
    pub fn runs(&self) -> &BTreeMap<String, Kept> {
        &self.runs
    }

    /// The runs without an end.
    pub fn open_runs(&self) -> impl Iterator<Item = &Kept> {
        self.runs.values().filter(|r| r.open())
    }

    /// The last time the plugin was known to work while a run was open.
    pub fn last_alive(&self) -> u64 {
        self.alive_ms
    }

    /// Notes that the plugin works, once a minute while a run is open (or
    /// at once with `force`).
    pub fn alive(&mut self, now: u64, force: bool) {
        if self.open_runs().next().is_none()
            || (!force && now.saturating_sub(self.alive_ms) < ALIVE_MS)
        {
            return;
        }
        self.alive_ms = now;
        if self.keep_days > 0
            && let Some(f) = &self.files
        {
            let r = f.write_alive(now);
            self.note(r);
        }
    }

    /// Opens a run; its id. `None` when its agent or folder is not one the
    /// record takes.
    pub fn begin(&mut self, now: u64, b: Begin) -> Option<String> {
        if !crate::cmdline::valid_program(&b.agent) || !sanitize::valid_agent_path(&b.cwd) {
            return None;
        }
        let id = loop {
            self.made += 1;
            let id = format!("{now:x}-{:x}", self.made);
            if !self.runs.contains_key(&id) {
                break id;
            }
        };
        let started_ms = b.started_ms.min(now);
        self.runs.insert(
            id.clone(),
            Kept {
                id: id.clone(),
                agent: b.agent,
                cwd: b.cwd,
                started_ms,
                start_from: b.start_from,
                ended_ms: None,
                end_known: true,
                sessions: Vec::new(),
                pane: b.pane,
                session: b.session,
                pid: b.pid,
                raw_start: b.raw_start,
                changed_ms: now,
                month: 0,
            },
        );
        self.write_start(&id, now);
        self.trim_memory();
        Some(id)
    }

    /// Takes in what was learnt of an open run; a line is written only
    /// when something changed.
    pub fn learn(&mut self, now: u64, id: &str, l: Learnt) {
        let Some(r) = self.runs.get_mut(id).filter(|r| r.open()) else {
            return;
        };
        let mut changed = false;
        if let Some((at, from)) = l.start
            && rank(from) < rank(r.start_from)
        {
            r.started_ms = at;
            r.start_from = from;
            changed = true;
        }
        if let Some(s) = &l.session_id {
            changed |= r.use_session(s);
        }
        if let Some((pane, session)) = l.place
            && (r.pane, r.session) != (Some(pane), session.or(r.session))
        {
            r.pane = Some(pane);
            r.session = session.or(r.session);
            changed = true;
        }
        if changed {
            r.changed_ms = r.changed_ms.max(now);
            self.write_start(id, now);
        }
    }

    /// Ends a run at `ended`, or corrects the end of one that ended.
    pub fn end(&mut self, now: u64, id: &str, ended: u64, known: bool) {
        let Some(r) = self.runs.get_mut(id) else {
            return;
        };
        let ended = ended.min(now).max(r.started_ms);
        if r.ended_ms == Some(ended) && r.end_known == known {
            return;
        }
        r.ended_ms = Some(ended);
        r.end_known = known;
        // When it became known, not when it ended: whoever asks for what
        // changed since the last answer must hear of it.
        r.changed_ms = r.changed_ms.max(now);
        let away = r.month != month_of(now);
        if self.keep_days == 0 {
            self.runs.remove(id);
            return;
        }
        // The two lines of a run stay in one file, so that a month that
        // goes takes whole runs.
        if away {
            self.write_start(id, now);
        }
        if let Some(line) = self.runs.get(id).and_then(end_line) {
            self.write(&line, now);
        }
    }

    fn write_start(&mut self, id: &str, now: u64) {
        let Some(line) = self.runs.get(id).and_then(start_line) else {
            return;
        };
        // The month is set first: making room may write the file anew
        // from the runs in memory.
        if self.keep_days > 0
            && self.files.is_some()
            && let Some(r) = self.runs.get_mut(id)
        {
            r.month = month_of(now);
        }
        self.write(&line, now);
    }

    fn write(&mut self, line: &[u8], now: u64) {
        if self.keep_days == 0 || self.files.is_none() {
            return;
        }
        self.make_room(line.len() as u64, now);
        if let Some(f) = &mut self.files {
            let r = f.append(month_of(now), line);
            self.note(r);
        }
    }

    /// Makes the files small enough for `more` bytes: the oldest month
    /// goes first; when only this month is left it is written anew with
    /// its newest runs, half the cap at most.
    fn make_room(&mut self, more: u64, now: u64) {
        let this = month_of(now);
        loop {
            let Some(f) = &self.files else { return };
            if f.total() + more <= self.cap {
                return;
            }
            let oldest = f.sizes.keys().copied().find(|m| *m != this);
            match oldest {
                Some(m) => self.drop_month(m, now),
                None => return self.write_anew(this),
            }
        }
    }

    /// Removes a month's file and its runs that ended; its open runs are
    /// written to this month's.
    fn drop_month(&mut self, month: u32, now: u64) {
        if let Some(f) = &mut self.files {
            let r = f.remove(month);
            self.note(r);
        }
        self.runs.retain(|_, r| r.open() || r.month != month);
        let this = month_of(now);
        let open: Vec<String> = self
            .open_runs()
            .filter(|r| r.month == month)
            .map(|r| r.id.clone())
            .collect();
        for id in open {
            let Some(line) = self.runs.get(&id).and_then(start_line) else {
                continue;
            };
            if let Some(f) = &mut self.files {
                let r = f.append(this, &line);
                self.note(r);
            }
            if let Some(r) = self.runs.get_mut(&id) {
                r.month = this;
            }
        }
    }

    fn write_anew(&mut self, month: u32) {
        let mut order: Vec<&Kept> = self.runs.values().filter(|r| r.month == month).collect();
        order.sort_by(|a, b| {
            b.open()
                .cmp(&a.open())
                .then(b.changed_ms.cmp(&a.changed_ms))
                .then(a.id.cmp(&b.id))
        });
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut size = 0u64;
        let mut gone: Vec<String> = Vec::new();
        for r in order {
            let mut b = start_line(r).unwrap_or_default();
            b.extend(end_line(r).unwrap_or_default());
            if !gone.is_empty() || size + b.len() as u64 > self.cap / 2 {
                gone.push(r.id.clone());
                continue;
            }
            size += b.len() as u64;
            parts.push(b);
        }
        for id in gone {
            self.runs.remove(&id);
        }
        // Oldest first, as they were written.
        parts.reverse();
        if let Some(f) = &mut self.files {
            let r = f.replace(month, &parts.concat());
            self.note(r);
        }
    }

    /// Removes what is older than the setting: whole months on disk, runs
    /// in memory. With 0 days everything on disk goes, and only what runs
    /// now stays in memory.
    pub fn retain(&mut self, now: u64) {
        if self.keep_days == 0 {
            self.runs.retain(|_, r| r.open());
            for r in self.runs.values_mut() {
                r.month = 0;
            }
            if let Some(f) = &mut self.files {
                let months: Vec<u32> = f.sizes.keys().copied().collect();
                let mut bad = None;
                for m in months {
                    bad = f.remove(m).err().or(bad);
                }
                for name in [ALIVE, AGAIN] {
                    let _ = std::fs::remove_file(f.dir.join(name));
                }
                if let Some(e) = bad {
                    self.note::<()>(Err(e));
                }
            }
            return;
        }
        let cut = now.saturating_sub(u64::from(self.keep_days) * DAY_MS);
        self.runs.retain(|_, r| r.open() || r.changed_ms >= cut);
        let old: Vec<u32> = self
            .files
            .iter()
            .flat_map(|f| f.sizes.keys().copied())
            .filter(|m| month_end_ms(*m).is_some_and(|e| e <= cut))
            .collect();
        for m in old {
            self.drop_month(m, now);
        }
    }

    /// Another number of days, applied at once.
    pub fn set_keep_days(&mut self, days: u32, now: u64) {
        let was = std::mem::replace(&mut self.keep_days, days);
        if was == days {
            return;
        }
        self.retain(now);
        if was == 0 {
            // What runs now is written from here on.
            let open: Vec<String> = self.open_runs().map(|r| r.id.clone()).collect();
            for id in open {
                self.write_start(&id, now);
            }
        }
    }

    /// Keeps the newest [`MAX_KEPT`] runs in memory (and every open one).
    fn trim_memory(&mut self) {
        if self.runs.len() <= MAX_KEPT {
            return;
        }
        let mut ended: Vec<(u64, String)> = self
            .runs
            .values()
            .filter(|r| !r.open())
            .map(|r| (r.changed_ms, r.id.clone()))
            .collect();
        ended.sort();
        for (_, id) in ended.into_iter().take(self.runs.len() - MAX_KEPT) {
            self.runs.remove(&id);
        }
    }
}

// --------------------------------------------------------------- folders

/// A folder as its components, for comparing: `None` when it is not
/// absolute or has a `..`. `.`, doubled and trailing separators and the
/// `\\?\` of Windows are dropped; a drive path compares without regard to
/// case and to `/` against `\`.
pub fn components(p: &str) -> Option<Vec<String>> {
    use crate::service::{Root, absolute};
    if p.len() > 4096 || p.chars().any(sanitize::is_hidden) {
        return None;
    }
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    let drive = match absolute(p)? {
        Root::Drive => true,
        Root::Slash => false,
    };
    let parts: Vec<String> = if drive {
        p.split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != ".")
            .map(str::to_lowercase)
            .collect()
    } else {
        std::iter::once("/")
            .chain(p.split('/').filter(|c| !c.is_empty() && *c != "."))
            .map(str::to_owned)
            .collect()
    };
    (!parts.iter().any(|c| c == "..")).then_some(parts)
}

/// Whether the folder `p` is the folder of `under` (from [`components`])
/// or below it: whole components, never a pattern.
pub fn is_under(p: &str, under: &[String]) -> bool {
    components(p).is_some_and(|c| c.starts_with(under))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const T0: u64 = 1_800_000_000_000;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir() -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "agents-runs-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn begin(cwd: &str, started_ms: u64) -> Begin {
        Begin {
            agent: "claude".into(),
            cwd: cwd.into(),
            started_ms,
            start_from: StartFrom::Seen,
            pane: Some(7),
            session: Some(3),
            pid: Some(70),
            raw_start: 9,
        }
    }

    fn month_file(d: &Dir, ms: u64) -> PathBuf {
        d.0.join(FOLDER).join(format!("{}.jsonl", month_of(ms)))
    }

    /// Broken, a run would be lost or changed by a restart, a better start
    /// time would not replace a worse one, or a worse one would.
    #[test]
    fn what_is_written_is_read_again() {
        let d = dir();
        let at = d.0.join(FOLDER);
        let mut r = Record::open(&at, 90, T0);
        assert_eq!(r.take_problem(), None);
        let id = r.begin(T0, begin("/w/p", T0 - 10)).unwrap();
        r.learn(
            T0 + 1,
            &id,
            Learnt {
                start: Some((T0 - 500, StartFrom::Command)),
                session_id: Some("s1".into()),
                place: Some((8, None)),
            },
        );
        r.learn(
            T0 + 2,
            &id,
            Learnt {
                start: Some((T0 - 900, StartFrom::File)),
                session_id: Some("s2".into()),
                place: None,
            },
        );
        let open = r.begin(T0 + 3, begin(r"C:\w", T0 + 3)).unwrap();
        r.end(T0 + 50, &id, T0 + 40, true);
        let again = Record::open(&at, 90, T0 + 100);
        assert_eq!(again.runs(), r.runs());
        let k = &again.runs()[&id];
        assert_eq!((k.started_ms, k.start_from), (T0 - 500, StartFrom::Command));
        assert_eq!(k.sessions, ["s1", "s2"]);
        assert_eq!((k.pane, k.session), (Some(8), Some(3)));
        assert_eq!((k.ended_ms, k.end_known), (Some(T0 + 40), true));
        assert!(again.runs()[&open].open());
    }

    /// Broken, other accounts could read which folders a person works in.
    #[cfg(unix)]
    #[test]
    fn the_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir();
        let at = d.0.join(FOLDER);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        std::fs::create_dir_all(&at).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(month_file(&d, T0), "").unwrap();
        std::fs::set_permissions(month_file(&d, T0), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let mut r = Record::open(&at, 90, T0);
        r.begin(T0, begin("/w", T0));
        r.alive(T0, true);
        assert_eq!(mode(&at), 0o700);
        assert_eq!(mode(&month_file(&d, T0)), 0o600);
        assert_eq!(mode(&at.join(ALIVE)), 0o600);
    }

    /// Broken, a machine that stopped in the middle of a write would make
    /// the next run unreadable, or lose the ones before.
    #[test]
    fn a_torn_last_line_is_cut() {
        let d = dir();
        let at = d.0.join(FOLDER);
        let mut r = Record::open(&at, 90, T0);
        let a = r.begin(T0, begin("/a", T0)).unwrap();
        let file = month_file(&d, T0);
        let whole = std::fs::read(&file).unwrap();
        let mut torn = whole.clone();
        torn.extend_from_slice(&whole[..whole.len() / 2]);
        std::fs::write(&file, &torn).unwrap();
        let mut r = Record::open(&at, 90, T0 + 5);
        assert_eq!(std::fs::read(&file).unwrap(), whole);
        let b = r.begin(T0 + 6, begin("/b", T0 + 6)).unwrap();
        let r = Record::open(&at, 90, T0 + 7);
        assert_eq!(r.runs().len(), 2);
        assert!(r.runs().contains_key(&a) && r.runs().contains_key(&b));
    }

    /// Broken, a record someone wrote into would bring in a folder that is
    /// no folder, an id with a path in it, or stop the plugin.
    #[test]
    fn a_hostile_record_is_passed_over() {
        let d = dir();
        let at = d.0.join(FOLDER);
        std::fs::create_dir_all(at.join("202701.jsonl.d")).unwrap();
        std::fs::write(
            month_file(&d, T0),
            include_bytes!("../tests/fixtures/runs/hostile.jsonl"),
        )
        .unwrap();
        std::fs::write(at.join("../x.jsonl"), "x").unwrap();
        std::fs::write(at.join("999999.jsonl"), "x").unwrap();
        std::fs::write(at.join(ALIVE), "99999999999999999999").unwrap();
        let mut r = Record::open(&at, 3650, T0);
        assert_eq!(
            r.runs().keys().collect::<Vec<_>>(),
            ["good"],
            "{:?}",
            r.runs()
        );
        let g = &r.runs()["good"];
        assert_eq!(g.ended_ms, Some(g.started_ms), "never before its start");
        assert_eq!(r.last_alive(), 0);
        assert!(r.begin(T0, begin("/w", T0)).is_some());
        assert!(r.begin(T0, begin("relative", T0)).is_none());
    }

    /// Broken, runs older than the setting would stay on disk, a month
    /// would go while part of it is still kept, or a run that still goes
    /// on would be forgotten with its month.
    #[test]
    fn old_months_go_and_open_runs_stay() {
        let d = dir();
        let at = d.0.join(FOLDER);
        let mut r = Record::open(&at, 30, T0);
        let old = r.begin(T0, begin("/old", T0)).unwrap();
        r.end(T0 + 1, &old, T0 + 1, true);
        let long = r.begin(T0 + 2, begin("/long", T0 + 2)).unwrap();
        let first = month_file(&d, T0);
        // Within the month's own time plus 30 days nothing goes.
        let end = month_end_ms(month_of(T0)).unwrap();
        r.retain(end + 30 * DAY_MS - 1);
        assert!(first.exists());
        let later = end + 30 * DAY_MS;
        r.retain(later);
        assert!(!first.exists());
        assert_eq!(r.runs().keys().collect::<Vec<_>>(), [&long]);
        let again = Record::open(&at, 30, later);
        assert!(again.runs()[&long].open(), "written to the new month");
        // 0 days: what is there goes, nothing new is written.
        r.set_keep_days(0, later);
        r.begin(later, begin("/x", later));
        r.alive(later, true);
        assert_eq!(std::fs::read_dir(&at).unwrap().count(), 0);
        assert_eq!(r.runs().len(), 2, "what runs now is still known");
        r.end(later, &long, later, true);
        assert_eq!(r.runs().len(), 1);
        // Back on: what runs is written again.
        r.set_keep_days(30, later);
        assert_eq!(Record::open(&at, 30, later).runs().len(), 1);
    }

    /// Broken, the record would grow without an end, or the newest runs
    /// would go before the oldest.
    #[test]
    fn the_size_cap_drops_the_oldest_month_then_the_oldest_runs() {
        let d = dir();
        let at = d.0.join(FOLDER);
        let cap = 8 << 10;
        let mut r = Record::open_capped(&at, 3650, T0, cap);
        let size = |at: &Path| -> u64 {
            std::fs::read_dir(at)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum()
        };
        let one = r.begin(T0, begin("/one", T0)).unwrap();
        r.end(T0, &one, T0, true);
        let next = month_end_ms(month_of(T0)).unwrap();
        let mut ids = Vec::new();
        for i in 0..100 {
            let t = next + i;
            let id = r.begin(t, begin("/w", t)).unwrap();
            r.end(t, &id, t, true);
            assert!(size(&at) <= cap, "{} bytes", size(&at));
            ids.push(id);
        }
        assert!(!month_file(&d, T0).exists(), "the oldest month went first");
        assert!(!r.runs().contains_key(&one));
        assert!(r.runs().contains_key(ids.last().unwrap()));
        assert!(!r.runs().contains_key(&ids[0]));
        let again = Record::open_capped(&at, 3650, next + 100, cap);
        assert_eq!(again.runs(), r.runs());
    }

    /// Broken, a folder's name that starts like another's would count as
    /// below it, `*` would match anything, or Windows folders would not
    /// compare.
    #[test]
    fn folders_compare_by_whole_components() {
        let under = |p: &str, u: &str| is_under(p, &components(u).unwrap());
        assert!(under("/w/p", "/w/p/"));
        assert!(under("/w/p/a/b", "/w//./p"));
        assert!(!under("/w/pq", "/w/p"));
        assert!(!under("/w", "/w/p"));
        assert!(!under("/w/x", "/w/*"));
        assert!(!under("/W/p", "/w"));
        assert!(under("/anything", "/"));
        assert!(under(r"C:\Work\P\src", "c:/work/p"));
        assert!(under(r"\\?\C:\Work", r"C:\"));
        assert!(!under(r"D:\Work", r"C:\"));
        assert!(!under(r"C:\w", "/"));
        for bad in ["", "w", "~", "/a/../b", "C:x", "/a\u{202e}"] {
            assert_eq!(components(bad), None, "{bad:?}");
        }
    }
}
