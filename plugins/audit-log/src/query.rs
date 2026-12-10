//! Questions to one data folder's log (plugins spec section 29.2): search,
//! one pane's timeline, one command's details with the proof that it is in
//! the signed chain, its stored output in pages, the panes, and the
//! verifier's summary. [`Engine`] answers them from the index
//! ([`crate::index`]) and reads every row it shows back from the log.
//!
//! The engine runs on the reader thread ([`crate::reader`]); the types
//! here are also what the `audit` protocol carries ([`crate::proto`]) and
//! what [`crate::remote::QueryApi`] hands to the history view.
//!
//! Nothing here undoes redaction: a row's command line is the redacted
//! one the record holds, and output is what the store holds (redacted
//! before it was written).

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::bytes::{Regex, RegexBuilder};

use crate::chain;
use crate::folder;
use crate::index::{self, ChainIndex, IRow, ReadError, flag, kind};
use crate::pager::RowId;
use crate::record::{self, Record};
use crate::verify;

/// Most rows of a search page.
pub const MAX_LIMIT: usize = 500;
/// Most rows on either side of a timeline's anchor.
pub const MAX_AROUND: usize = 200;
/// Longest one ask runs before it answers what it has.
pub const SLICE: Duration = Duration::from_millis(200);
/// Longest cursor.
pub const MAX_CURSOR: usize = 512;
/// Most words of a text filter, and the longest word.
pub const MAX_WORDS: usize = 16;
/// See [`MAX_WORDS`].
pub const MAX_WORD: usize = 128;
/// Longest field filter (session, titles, host, user).
pub const MAX_FIELD_FILTER: usize = 256;
/// Longest row id.
pub const MAX_ROW_ID: usize = 128;
/// Chains a search reads (and a cursor names).
pub const MAX_CHAINS: usize = 16;
/// Most panes listed.
pub const MAX_PANES: usize = 500;
/// Most lines of a proof, and its bytes.
pub const MAX_PROOF_LINES: usize = 256;
/// See [`MAX_PROOF_LINES`].
pub const MAX_PROOF_BYTES: usize = 40 << 10;
/// Longest excerpt of a matching output line (characters).
pub const MAX_EXCERPT: usize = 512;
/// Output read at once while searching it.
pub const OUTPUT_PAGE: usize = 256 << 10;
/// The largest chain the verifier reads here (it reads a chain whole);
/// beyond it the summary says to use the offline verifier.
pub const MAX_VERIFY_BYTES: u64 = 128 << 20;

/// The note of a page whose cursor pointed at removed entries.
pub const NOTE_REMOVED: &str = "Older entries were removed after the time set for keeping logs.";

// ------------------------------------------------------------------ errors

/// Why a question has no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    /// The row id names no record of this log.
    NoSuchRow,
    /// The record was removed after the retention period.
    Removed,
    /// A field of the question is out of bounds (its words).
    Invalid(String),
    /// Reading failed.
    Io(String),
    /// The ask was dropped for a newer one.
    Cancelled,
    /// Too many asks wait.
    Busy,
    /// Stored output could not be given.
    Output(OutErr),
    /// The state of a record list's page is no longer kept.
    PageGone,
}

impl QueryError {
    /// One sentence for a person.
    pub fn sentence(&self) -> String {
        match self {
            Self::NoSuchRow => "This entry is not in the log.".into(),
            Self::Removed => "This entry was removed after the time set for keeping logs.".into(),
            Self::Invalid(w) => format!("The question could not be asked: {w}."),
            Self::Io(_) => "The log could not be read.".into(),
            Self::Cancelled => "A newer question replaced this one.".into(),
            Self::Busy => "Too many questions are waiting; ask again in a moment.".into(),
            Self::Output(e) => e.sentence(),
            Self::PageGone => crate::records::PAGE_GONE.into(),
        }
    }
}

impl From<io::Error> for QueryError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

// ------------------------------------------------------------- the filter

/// Which exit statuses a search wants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExitFilter {
    /// Any, and commands still running.
    #[default]
    Any,
    /// 0.
    Ok,
    /// Not 0.
    Failed,
    /// This one.
    Code(i32),
}

/// What a search looks for. Every part given must match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Words; each must be in the command line, folder, host, user, session
    /// name or a title (case-insensitive), or in the output when
    /// [`Filter::output`].
    pub words: Vec<String>,
    /// Also look for the words in stored output (slower).
    pub output: bool,
    /// Started at or after (ms).
    pub from: Option<u64>,
    /// Started before (ms).
    pub to: Option<u64>,
    /// Exit status.
    pub exit: ExitFilter,
    /// The session name has this (case-insensitive).
    pub session: Option<String>,
    /// The window title has this.
    pub window: Option<String>,
    /// The tab title has this.
    pub tab: Option<String>,
    /// The host the shell reported has this, or the connection this
    /// terminal opened with ssh does (its alias, target or group).
    pub host: Option<String>,
    /// The account has this.
    pub user: Option<String>,
    /// One pane of one run.
    pub pane: Option<(String, u64)>,
    /// Only commands seen elevated (or asking to be).
    pub elevated: bool,
    /// Only commands still running.
    pub running: bool,
    /// Only commands whose reported host is one of these names, or that ran
    /// over a connection this terminal opened with ssh to one of these
    /// aliases (whole names, without regard to case; at most
    /// [`MAX_HOSTS`]). Empty: any.
    pub hosts: Vec<String>,
    /// Only commands that ran over a connection this terminal opened with
    /// ssh to this alias (without regard to case).
    pub via: Option<String>,
    /// Only commands that ran over such a connection to a host of this
    /// SSH Manager group (without regard to case).
    pub group: Option<String>,
}

/// Most names of [`Filter::hosts`].
pub const MAX_HOSTS: usize = 64;
/// Longest name of [`Filter::hosts`] (bytes).
pub const MAX_HOST_NAME: usize = 255;

/// What a row says about the connection this terminal opened with ssh for
/// it (from the index's `via` field: what this terminal knew, never what
/// the host sent).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowVia {
    /// The ssh alias.
    pub alias: String,
    /// `user@hostname:port` as `ssh -G` gave it.
    pub target: Option<String>,
    /// The SSH Manager group.
    pub group: Option<String>,
}

/// The command a row's command ran under (a `nested` record): an entry
/// the terminal told apart inside it, such as a command on a host reached
/// with a typed `ssh`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowParent {
    /// The parent's count in its pane.
    pub cmd: u64,
    /// The parent's command line as its own row has it (after redaction;
    /// none when none was kept).
    pub command: Option<String>,
}

impl RowParent {
    /// From the index's `parent` field.
    pub fn parse(field: &[u8]) -> Option<Self> {
        let (cmd, command) = index::parse_parent(field)?;
        Some(Self {
            cmd,
            command: command.map(|c| clean(&c, index::MAX_FIELD)),
        })
    }
}

impl RowVia {
    /// From the facts of a `remote` record.
    pub fn of(v: &record::body2::Via) -> Self {
        Self {
            alias: v.alias.clone(),
            target: v.target.clone(),
            group: v.group.clone(),
        }
    }

    /// The index's `via` field of these facts.
    pub fn text(&self) -> Vec<u8> {
        let c = |s: Option<&str>| clean(s.unwrap_or(""), index::MAX_FIELD);
        let mut out = c(Some(&self.alias)).into_bytes();
        out.push(index::VIA_SEP);
        out.extend_from_slice(c(self.target.as_deref()).as_bytes());
        out.push(index::VIA_SEP);
        out.extend_from_slice(c(self.group.as_deref()).as_bytes());
        out
    }

    /// From the index's `via` field.
    pub fn parse(field: &[u8]) -> Option<Self> {
        let (alias, target, group) = index::parse_via(field)?;
        Some(Self {
            alias,
            target,
            group,
        })
    }
}

/// A `remote` record found beside a command or a slice: its line (what the
/// `audit` channel carries) and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFact {
    /// The record's line.
    pub line: String,
    /// Its facts.
    pub remote: record::body2::Remote,
}

impl RemoteFact {
    /// From a record's line (strictly; `None` when it is not a valid
    /// `remote` record).
    pub fn from_line(line: &str) -> Option<Self> {
        if line.len() > record::MAX_LINE {
            return None;
        }
        let remote = record::body2::Remote::from_line(line.as_bytes()).ok()?;
        Some(Self {
            line: line.to_owned(),
            remote,
        })
    }
}

/// Drops control and bidirectional characters, keeps at most `max` bytes.
pub fn clean(s: &str, max: usize) -> String {
    let t: String = s
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(*c,
                    '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                    | '\u{feff}' | '\u{061c}')
        })
        .collect();
    record::clip(&t, max)
}

impl Filter {
    /// Words of a query line: split at white space, cleaned and bounded.
    pub fn text(q: &str) -> Self {
        Self {
            words: q.split_whitespace().map(str::to_owned).collect(),
            ..Self::default()
        }
        .bounded()
    }

    /// The filter with every field cleaned and cut to its bound (what both
    /// ends of the protocol apply).
    pub fn bounded(mut self) -> Self {
        self.words = self
            .words
            .iter()
            .map(|w| clean(w, MAX_WORD))
            .filter(|w| !w.trim().is_empty())
            .take(MAX_WORDS)
            .collect();
        for f in [
            &mut self.session,
            &mut self.window,
            &mut self.tab,
            &mut self.host,
            &mut self.user,
        ] {
            *f = f
                .take()
                .map(|s| clean(&s, MAX_FIELD_FILTER))
                .filter(|s| !s.is_empty());
        }
        if let Some((run, _)) = &mut self.pane {
            *run = clean(run, 16);
        }
        self.hosts = self
            .hosts
            .iter()
            .map(|h| clean(h, MAX_HOST_NAME))
            .filter(|h| !h.trim().is_empty())
            .take(MAX_HOSTS)
            .collect();
        self.via = self
            .via
            .take()
            .map(|s| clean(&s, crate::remote::MAX_ALIAS))
            .filter(|s| !s.is_empty());
        self.group = self
            .group
            .take()
            .map(|s| clean(&s, record::body2::MAX_GROUP))
            .filter(|s| !s.is_empty());
        self
    }

    /// Whether a row passes this filter, from the row alone: the slow path
    /// over records, for rows that did not come through this log's index
    /// (an older log's answers filtered on this side). It agrees with
    /// [`Engine::search`] for rows with a start, except for words in stored
    /// output, which it does not read (a filter with [`Filter::output`]
    /// matches only by the row's own text here).
    pub fn matches_row(&self, r: &Row) -> bool {
        let m = Matcher::new(self);
        let f = &m.f;
        let running = r.kind == RowKind::Running;
        if !matches!(r.kind, RowKind::Command | RowKind::Running) {
            return false;
        }
        if f.running && !running {
            return false;
        }
        if f.elevated && r.elevated.is_none() {
            return false;
        }
        if f.from.is_some_and(|t| r.at < t) || f.to.is_some_and(|t| r.at >= t) {
            return false;
        }
        let ok = match f.exit {
            ExitFilter::Any => true,
            ExitFilter::Ok => r.exit == Some(0),
            ExitFilter::Failed => r.exit.is_some_and(|e| e != 0),
            ExitFilter::Code(c) => r.exit == Some(c),
        };
        if !ok {
            return false;
        }
        if let (Some((_, pane)), Some(run)) = (&f.pane, m.pane_run)
            && (index::run_number(&r.run) != run || r.pane != *pane)
        {
            return false;
        }
        if (f.via.is_some() || f.group.is_some()) && r.via.is_none() {
            return false;
        }
        if !m.needs_text() {
            return true;
        }
        // The text the index holds for the row (`index::text_of`).
        let fields: [(usize, &Option<String>); 7] = [
            (index::MAX_COMMAND, &r.command),
            (index::MAX_FIELD, &r.cwd),
            (index::MAX_FIELD, &r.host),
            (index::MAX_FIELD, &r.user),
            (index::MAX_FIELD, &r.session_name),
            (index::MAX_FIELD, &r.window_title),
            (index::MAX_FIELD, &r.tab_title),
        ];
        let mut text = Vec::new();
        for (i, (max, v)) in fields.iter().enumerate() {
            if i > 0 {
                text.push(0);
            }
            if let Some(s) = v {
                text.extend_from_slice(record::clip(s, *max).replace('\0', " ").as_bytes());
            }
        }
        if let Some(via) = &r.via {
            text.push(0);
            text.extend_from_slice(&via.text());
        }
        let (found, fields_ok) = m.text_passes(&text);
        fields_ok && found == m.all()
    }
}

/// A filter compiled once per ask.
struct Matcher {
    words: Vec<Regex>,
    fields: Vec<(usize, Regex)>,
    /// [`Filter::host`]: the reported host or the `via` field.
    host: Option<Regex>,
    /// [`Filter::hosts`], [`Filter::via`], [`Filter::group`] in lower case.
    hosts: Vec<String>,
    via: Option<String>,
    group: Option<String>,
    f: Filter,
    pane_run: Option<Option<u64>>,
}

fn word_re(w: &str) -> Option<Regex> {
    RegexBuilder::new(&regex::escape(w))
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .ok()
}

impl Matcher {
    fn new(f: &Filter) -> Self {
        let f = f.clone().bounded();
        let words = f.words.iter().filter_map(|w| word_re(w)).collect();
        let mut fields = Vec::new();
        for (i, v) in [(4, &f.session), (5, &f.window), (6, &f.tab), (3, &f.user)] {
            if let Some(re) = v.as_deref().and_then(word_re) {
                fields.push((i, re));
            }
        }
        let host = f.host.as_deref().and_then(word_re);
        let lower = |s: &String| s.to_lowercase();
        let pane_run = f.pane.as_ref().map(|(r, _)| {
            if r.is_empty() {
                None
            } else {
                index::run_number(r)
            }
        });
        Self {
            words,
            fields,
            host,
            hosts: f.hosts.iter().map(lower).collect(),
            via: f.via.as_ref().map(lower),
            group: f.group.as_ref().map(lower),
            f,
            pane_run,
        }
    }

    fn needs_text(&self) -> bool {
        !self.words.is_empty()
            || !self.fields.is_empty()
            || self.host.is_some()
            || !self.hosts.is_empty()
            || self.via.is_some()
            || self.group.is_some()
    }

    /// Whether the row's own facts pass (no text).
    fn row_passes(&self, r: &IRow, running: bool) -> bool {
        let f = &self.f;
        if f.running && !running {
            return false;
        }
        if (self.via.is_some() || self.group.is_some()) && !r.has(flag::VIA) {
            return false;
        }
        if f.elevated && !r.has(flag::ELEVATED) {
            return false;
        }
        if f.from.is_some_and(|t| r.started < t) || f.to.is_some_and(|t| r.started >= t) {
            return false;
        }
        let exit = r.has(flag::EXIT).then_some(r.exit);
        let ok = match f.exit {
            ExitFilter::Any => true,
            ExitFilter::Ok => exit == Some(0),
            ExitFilter::Failed => exit.is_some_and(|e| e != 0),
            ExitFilter::Code(c) => exit == Some(c),
        };
        if !ok {
            return false;
        }
        if let (Some((_, pane)), Some(run)) = (&f.pane, self.pane_run) {
            let rr = r.has(flag::RUN).then_some(r.run);
            if rr != run || r.pane != *pane {
                return false;
            }
        }
        true
    }

    /// Which words the text has (a bit per word), and whether the field
    /// filters pass.
    fn text_passes(&self, text: &[u8]) -> (u64, bool) {
        for (i, re) in &self.fields {
            if !re.is_match(index::text_field(text, *i)) {
                return (0, false);
            }
        }
        let via = index::text_field(text, index::VIA_FIELD);
        if let Some(re) = &self.host
            && !re.is_match(index::text_field(text, 2))
            && !re.is_match(via)
        {
            return (0, false);
        }
        if !self.hosts.is_empty() || self.via.is_some() || self.group.is_some() {
            let parsed = RowVia::parse(via);
            let alias = parsed.as_ref().map(|v| v.alias.to_lowercase());
            if !self.hosts.is_empty() {
                let host = String::from_utf8_lossy(index::text_field(text, 2)).to_lowercase();
                let hit = self
                    .hosts
                    .iter()
                    .any(|h| *h == host || alias.as_ref() == Some(h));
                if !hit {
                    return (0, false);
                }
            }
            if let Some(w) = &self.via
                && alias.as_ref() != Some(w)
            {
                return (0, false);
            }
            if let Some(g) = &self.group
                && parsed
                    .as_ref()
                    .and_then(|v| v.group.as_ref())
                    .map(|x| x.to_lowercase())
                    .as_ref()
                    != Some(g)
            {
                return (0, false);
            }
        }
        let mut found = 0u64;
        // Not the parent's line: an entry is not found by the words of the
        // command it ran under.
        let own = index::searchable(text);
        for (i, re) in self.words.iter().enumerate() {
            if re.is_match(own) {
                found |= 1 << i;
            }
        }
        (found, true)
    }

    fn all(&self) -> u64 {
        if self.words.is_empty() {
            0
        } else {
            (1u64 << self.words.len()) - 1
        }
    }
}

// ------------------------------------------------------------------- rows

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// A command that ended (or whose end the log lost: `state` says).
    Command,
    /// A command still running.
    Running,
    /// The audit log started or stopped (a timeline's own row).
    Session,
    /// Something was lost (a timeline's own row).
    Gap,
}

/// Where a command's output is, in short.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutSummary {
    /// `stored`, `none`, `off`, `not-matched`, `lost`, `removed`.
    pub state: String,
    /// What the program wrote.
    pub bytes: Option<u64>,
    /// What is stored.
    pub stored: Option<u64>,
    /// Cut between head and tail.
    pub cut: Option<u64>,
    /// Lost.
    pub lost: Option<u64>,
}

/// One row of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The record's position (`local|<chain>|<segment>|<line>`), unique in
    /// its source.
    pub id: String,
    /// What it is.
    pub kind: RowKind,
    /// When it started (a command), else when it was written (ms).
    pub at: u64,
    /// When it ended.
    pub ended: Option<u64>,
    /// Exit status.
    pub exit: Option<i32>,
    /// The run (16 hex digits; empty for a version 1 record).
    pub run: String,
    /// Pane.
    pub pane: u64,
    /// The pane's command count.
    pub cmd: u64,
    /// How it ended (`finished`, `superseded`, `pane-exited`,
    /// `interrupted`, or `lost` when the log lost its end).
    pub state: Option<String>,
    /// The command line after redaction.
    pub command: Option<String>,
    /// Folder.
    pub cwd: Option<String>,
    /// Host the shell reported.
    pub host: Option<String>,
    /// The account that owns the pane.
    pub user: Option<String>,
    /// Session name.
    pub session_name: Option<String>,
    /// Window title.
    pub window_title: Option<String>,
    /// Tab title.
    pub tab_title: Option<String>,
    /// `root`, `user:<name>`, `requested`, `root-shell`.
    pub elevated: Option<String>,
    /// The program seen elevating.
    pub elevated_by: Option<String>,
    /// Output, for a command.
    pub out: Option<OutSummary>,
    /// What a session or gap row says.
    pub text: Option<String>,
    /// The output line that matched a search.
    pub excerpt: Option<String>,
    /// The connection this terminal opened with ssh for the command, when
    /// it did (what this terminal knew; the other fields are what the host
    /// reported).
    pub via: Option<RowVia>,
    /// The command this one ran under, when it is an entry inside it.
    pub parent: Option<RowParent>,
}

fn opt(r: &Record, name: &str, max: usize) -> Option<String> {
    r.str(name).map(|s| record::clip(s, max))
}

impl Row {
    /// A row from its record. `running`: a `begin` whose command has not
    /// ended; a `begin` that is not running is a command whose end was
    /// lost.
    pub fn from_record(id: String, r: &Record, running: bool) -> Self {
        let k = match r.kind.as_str() {
            "begin" if running => RowKind::Running,
            "session" => RowKind::Session,
            "gap" => RowKind::Gap,
            _ => RowKind::Command,
        };
        let command_like = matches!(r.kind.as_str(), "command" | "begin");
        let text = match r.kind.as_str() {
            "session" | "gap" => {
                let t = crate::describe::describe(r, None).text;
                let words = match t.more {
                    Some(m) => format!("{}. {m}", t.title),
                    None => t.title,
                };
                Some(record::clip(&words, index::MAX_FIELD))
            }
            _ => None,
        };
        let out = (r.kind == "command" && r.v >= record::V2).then(|| OutSummary {
            state: r.str("out_state").unwrap_or("off").to_owned(),
            bytes: r.u64("out_bytes"),
            stored: r.u64("out_stored"),
            cut: r.u64("out_cut"),
            lost: r.u64("out_lost"),
        });
        Self {
            id,
            kind: k,
            at: if command_like {
                r.u64("started").filter(|&s| s > 0).unwrap_or(r.t)
            } else {
                r.t
            },
            ended: (r.kind == "command").then(|| r.u64("finished").unwrap_or(r.t)),
            exit: r
                .i64("exit")
                .map(|e| e.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
            run: r.str("run").unwrap_or("").to_owned(),
            pane: r.u64("pane").unwrap_or(0),
            cmd: r.u64("cmd").unwrap_or(0),
            state: match r.kind.as_str() {
                "command" => Some(r.str("state").unwrap_or("finished").to_owned()),
                "begin" if !running => Some("lost".to_owned()),
                _ => None,
            },
            command: opt(r, "command", index::MAX_COMMAND),
            cwd: opt(r, "cwd", index::MAX_FIELD),
            host: opt(r, "host", index::MAX_FIELD),
            user: opt(r, "user", index::MAX_FIELD),
            session_name: opt(r, "session_name", index::MAX_FIELD),
            window_title: opt(r, "window_title", index::MAX_FIELD),
            tab_title: opt(r, "tab_title", index::MAX_FIELD),
            elevated: opt(r, "elevated", index::MAX_FIELD),
            elevated_by: opt(r, "elevated_by", index::MAX_FIELD),
            out,
            text,
            excerpt: None,
            via: None,
            parent: None,
        }
    }

    /// Where it ran, in words: "session work · window main · tab build ·
    /// pane 3 · host prox1".
    pub fn place(&self) -> String {
        let mut p = Vec::new();
        if let Some(s) = &self.session_name {
            p.push(format!("session {s}"));
        }
        if let Some(s) = &self.window_title {
            p.push(format!("window {s}"));
        }
        if let Some(s) = &self.tab_title {
            p.push(format!("tab {s}"));
        }
        p.push(format!("pane {}", self.pane));
        if let Some(s) = &self.host {
            p.push(format!("host {s}"));
        }
        p.join(" · ")
    }
}

/// A page of search results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hits {
    /// Newest first.
    pub rows: Vec<Row>,
    /// Ask with this for the rest (`None`: there is no more).
    pub next: Option<String>,
    /// The search reached the start of the log.
    pub done: bool,
    /// A sentence about the page (removed entries).
    pub note: Option<String>,
}

/// Where a timeline page is anchored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum At {
    /// The newest row.
    Newest,
    /// This row (an id).
    Row(String),
    /// The newest row at or before this time (ms).
    Time(u64),
}

/// A page of one pane's timeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    /// Oldest first.
    pub rows: Vec<Row>,
    /// The row just before the page: ask at it with `after = 0` for the
    /// older page (`None`: the page starts the pane).
    pub prev: Option<String>,
    /// The row just after the page: ask at it with `before = 0` for the
    /// newer page.
    pub next: Option<String>,
}

/// How far a proof reaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProofState {
    /// Its last line is signed by this key (hex).
    Signed(String),
    /// The chain ends before a signed record.
    NotSignedYet,
    /// No signed record within the proof's bounds.
    TooLong,
}

/// The lines from a record to the next signed record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    /// The record's line first.
    pub lines: Vec<String>,
    /// How far they reach.
    pub state: ProofState,
}

/// One record with its proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Details {
    /// The row.
    pub row: Row,
    /// Its sequence number.
    pub seq: u64,
    /// The proof; its first line is the record.
    pub proof: Proof,
    /// The `remote` record beside the command or slice, when this terminal
    /// opened its connection with ssh.
    pub remote: Option<RemoteFact>,
}

/// One pane of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneSummary {
    /// Run.
    pub run: String,
    /// Pane.
    pub pane: u64,
    /// The newest command's session name.
    pub session_name: Option<String>,
    /// Its window title.
    pub window_title: Option<String>,
    /// Its tab title.
    pub tab_title: Option<String>,
    /// Its host.
    pub host: Option<String>,
    /// First and last command start (ms).
    pub first: u64,
    /// See `first`.
    pub last: u64,
    /// Commands.
    pub count: u64,
}

/// One chain's verification, in short.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChainVerify {
    /// Folder name.
    pub name: String,
    /// No break.
    pub ok: bool,
    /// Records checked.
    pub records: u64,
    /// Signed records.
    pub signed: u64,
    /// Records after the last signed one.
    pub unsigned_tail: u64,
    /// The first break in words.
    pub broken: Option<String>,
    /// Forks found.
    pub forks: u64,
    /// The signing key (hex).
    pub key: Option<String>,
}

/// What the verifier says about every chain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifySummary {
    /// Every chain and link verifies.
    pub ok: bool,
    /// Per chain.
    pub chains: Vec<ChainVerify>,
    /// The verifier's own text.
    pub text: String,
}

// ---------------------------------------------------------- stored output

/// What a `command` record says about its output (the seam to the store).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutLoc {
    /// The chain whose record it is.
    pub chain: String,
    /// `out_state`.
    pub state: String,
    /// `out_frame`.
    pub frame: Option<String>,
    /// `out_file`.
    pub file: Option<String>,
    /// `out_offset`.
    pub offset: Option<u64>,
    /// `out_stored`.
    pub stored: Option<u64>,
    /// `out_hash`.
    pub hash: Option<String>,
}

impl OutLoc {
    /// From a record's output fields.
    pub fn of(chain: &str, r: &Record) -> Self {
        Self {
            chain: chain.to_owned(),
            state: r.str("out_state").unwrap_or("off").to_owned(),
            frame: r.str("out_frame").map(str::to_owned),
            file: r.str("out_file").map(str::to_owned),
            offset: r.u64("out_offset"),
            stored: r.u64("out_stored"),
            hash: r.str("out_hash").map(str::to_owned),
        }
    }
}

/// One event of stored output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutEvent {
    /// Bytes the program wrote, at `ms` after the start.
    Data {
        /// Milliseconds after the start.
        ms: u32,
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// Bytes not kept; `sgr` is the colour state at the cut.
    Cut {
        /// Bytes not kept.
        skipped: u64,
        /// SGR state.
        sgr: Vec<u8>,
    },
    /// A full-screen program ran (its screen is not stored).
    Fullscreen {
        /// For how long.
        ms: u64,
        /// What it wrote.
        bytes: u64,
    },
    /// The pane's size changed.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Output lost.
    Lost {
        /// Bytes.
        bytes: u64,
    },
    /// The command ended.
    End {
        /// Exit status, when known.
        exit: Option<i32>,
    },
}

/// A page of stored output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutPage {
    /// Events in order.
    pub events: Vec<OutEvent>,
    /// Where the next page starts (`None`: the end).
    pub next: Option<u64>,
    /// The size of the whole stream, in the unit of `next`.
    pub total: u64,
}

/// Why output cannot be given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutErr {
    /// None was stored; the record's `out_state`.
    NoneStored(String),
    /// Stored, but its key is not in the keyring.
    KeyMissing,
    /// Damaged (hash, decompression, bounds).
    Damaged(String),
    /// Its file was removed (on this day, ms, when known).
    Removed(Option<u64>),
}

impl OutErr {
    /// One sentence for a person.
    pub fn sentence(&self) -> String {
        match self {
            Self::NoneStored(s) => match s.as_str() {
                "none" => "The command wrote nothing.".into(),
                "not-matched" => "Not stored: the audit log started while the command ran.".into(),
                "lost" => "Not stored: the output could not be kept or saved.".into(),
                "removed" => "The output was removed after the time set for keeping it.".into(),
                _ => {
                    "Not stored: storing output was off, or this terminal cannot pass it on.".into()
                }
            },
            Self::KeyMissing => {
                "Stored, but it cannot be read: its key is not in the keyring.".into()
            }
            Self::Damaged(_) => "The stored output is damaged.".into(),
            Self::Removed(Some(at)) => format!(
                "The output was removed on {} after the time set for keeping it.",
                crate::clock::LocalTime::system().date(*at)
            ),
            Self::Removed(None) => {
                "The output was removed after the time set for keeping it.".into()
            }
        }
    }
}

/// The stored-output reader, behind one seam: [`events`](Self::events)
/// gives a page of a command's output events from `from` (as the previous
/// page's `next` said; 0 at the start) with at most `budget` bytes of data,
/// so a reader that streams a frame fits behind it without holding a
/// whole frame.
pub trait OutputSource: Send + Sync {
    /// A page of `out`'s events.
    fn events(&self, out: &OutLoc, from: u64, budget: usize) -> Result<OutPage, OutErr>;
}

/// What the plugin answers until the store's reader is bound: "none
/// stored", with the record's own state.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoOutput;

impl OutputSource for NoOutput {
    fn events(&self, out: &OutLoc, _: u64, _: usize) -> Result<OutPage, OutErr> {
        Err(OutErr::NoneStored(if out.state == "stored" {
            "off".to_owned()
        } else {
            out.state.clone()
        }))
    }
}

/// Text of output bytes with escape sequences and control characters
/// (but line feeds and tabs) taken out; a carriage return ends a line.
pub fn strip_escapes(bytes: &[u8], out: &mut Vec<u8>) {
    #[derive(PartialEq)]
    enum S {
        Ground,
        Esc,
        Csi,
        Str,
        StrEsc,
    }
    let mut s = S::Ground;
    for &b in bytes {
        s = match s {
            S::Ground => match b {
                0x1b => S::Esc,
                b'\r' | b'\n' => {
                    out.push(b'\n');
                    S::Ground
                }
                b'\t' => {
                    out.push(b' ');
                    S::Ground
                }
                0..=0x1f | 0x7f => S::Ground,
                _ => {
                    out.push(b);
                    S::Ground
                }
            },
            S::Esc => match b {
                b'[' => S::Csi,
                b']' | b'P' | b'X' | b'^' | b'_' => S::Str,
                0x20..=0x2f => S::Esc,
                _ => S::Ground,
            },
            S::Csi => match b {
                0x40..=0x7e => S::Ground,
                0x18 | 0x1a => S::Ground,
                _ => S::Csi,
            },
            S::Str => match b {
                0x07 | 0x18 | 0x1a => S::Ground,
                0x1b => S::StrEsc,
                _ => S::Str,
            },
            S::StrEsc => {
                if b == b'\\' {
                    S::Ground
                } else {
                    S::Str
                }
            }
        };
    }
}

// ----------------------------------------------------------------- cursor

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Cursor {
    /// The time of the last row given (for chains the cursor does not name).
    t: Option<u64>,
    /// Per chain: continue below this position (`None`: nothing is left).
    chains: BTreeMap<String, Option<(u64, u64)>>,
    /// An output search paused inside a row: its chain, position and the
    /// output offset.
    out: Option<(String, (u64, u64), u64)>,
}

fn num(s: &str) -> Option<u64> {
    (!s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn pos_of(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.split_once('.')?;
    Some((num(a)?, num(b)?))
}

impl Cursor {
    fn encode(&self) -> String {
        let mut s = String::from("c1");
        if let Some(t) = self.t {
            s.push_str(&format!(";t{t}"));
        }
        for (name, p) in &self.chains {
            match p {
                Some((a, b)) => s.push_str(&format!(";{name}={a}.{b}")),
                None => s.push_str(&format!(";{name}=-")),
            }
        }
        if let Some((name, (a, b), off)) = &self.out {
            s.push_str(&format!(";o{name}={a}.{b}.{off}"));
        }
        s
    }

    fn decode(s: &str) -> Option<Self> {
        if s.len() > MAX_CURSOR {
            return None;
        }
        let mut it = s.split(';');
        if it.next()? != "c1" {
            return None;
        }
        let mut c = Self::default();
        for part in it {
            if let Some(t) = part.strip_prefix('t') {
                c.t = Some(num(t)?);
            } else if let Some(o) = part.strip_prefix('o') {
                let (name, rest) = o.split_once('=')?;
                let mut n = rest.split('.');
                let (a, b, off) = (num(n.next()?)?, num(n.next()?)?, num(n.next()?)?);
                if n.next().is_some() || !folder::is_chain_name(name) {
                    return None;
                }
                c.out = Some((name.to_owned(), (a, b), off));
            } else {
                let (name, p) = part.split_once('=')?;
                if !folder::is_chain_name(name) || c.chains.len() >= MAX_CHAINS {
                    return None;
                }
                let v = if p == "-" { None } else { Some(pos_of(p)?) };
                c.chains.insert(name.to_owned(), v);
            }
        }
        Some(c)
    }
}

// ----------------------------------------------------------------- engine

enum Fail {
    /// The index of this chain lied: build it again and ask again.
    Lied(String),
    Q(QueryError),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Self::Q(e.into())
    }
}

impl From<QueryError> for Fail {
    fn from(e: QueryError) -> Self {
        Self::Q(e)
    }
}

/// One chain read newest first, a block at a time.
struct Scan {
    name: String,
    /// Rows below this index are still to be read.
    next: u64,
    /// Read, not yet looked at; the newest last.
    buf: Vec<(u64, IRow, Option<Vec<u8>>)>,
    /// Some row of this chain was looked at during this ask.
    took: Option<(u64, u64)>,
    /// Skip rows newer than this (a chain the cursor did not name).
    newer_than: Option<u64>,
    /// Consecutive rows before the time range.
    below: u32,
}

/// Answers questions to one data folder.
pub struct Engine {
    data: PathBuf,
    chains: BTreeMap<String, ChainIndex>,
    out: Arc<dyn OutputSource>,
    /// Pages of the record list for readers over the channel.
    lister: crate::records::Lister,
    /// A reader that may not write ([`Engine::read_only`]).
    read_only: bool,
}

/// The note of a page that reached the start of what a reader that may
/// not write could index of a large log.
pub const NOTE_NOT_SEARCHED: &str =
    "Older entries were not searched: this log is too large to read here without its index.";

/// Lines read after a record for the `remote` record beside it.
pub const MAX_REMOTE_SCAN: usize = 64;
/// Rows read back from a command for its `begin`.
pub const MAX_BEGIN_SCAN: u64 = 1 << 16;

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("data", &self.data)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Over the data folder `data`, with stored output from `out`.
    pub fn new(data: impl Into<PathBuf>, out: Arc<dyn OutputSource>) -> Self {
        Self {
            data: data.into(),
            chains: BTreeMap::new(),
            out,
            lister: crate::records::Lister::default(),
            read_only: false,
        }
    }

    /// Over the data folder `data` for a reader in another process than
    /// the one that writes it: it never takes the data folder's lock,
    /// never creates `index/` and never writes an index file
    /// ([`ChainIndex::open_read_only`]); every other question only reads.
    /// Stored output comes from `out`, which is the caller's: give one that
    /// only reads (`crate::outread::OutReader` does).
    pub fn read_only(data: impl Into<PathBuf>, out: Arc<dyn OutputSource>) -> Self {
        Self {
            read_only: true,
            ..Self::new(data, out)
        }
    }

    /// Whether this engine is a reader that may not write.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Writes the record list's times in `local` (tests).
    pub fn with_local_time(mut self, local: crate::clock::LocalTime) -> Self {
        self.lister = crate::records::Lister::with_local_time(local);
        self
    }

    /// A page of the record list as this log's own list shows it
    /// ([`crate::records::Lister::page`]).
    pub fn records(
        &mut self,
        filter: &crate::service::Filter,
        cursor: Option<&str>,
        limit: usize,
        bytes: usize,
        ctx: &crate::records::ListCtx,
    ) -> Result<crate::records::RecordsPage, QueryError> {
        self.lister
            .page(&self.data, filter, cursor, limit, bytes, ctx)
    }

    /// A page of the bytes of this log's chain `chain` for an export
    /// ([`crate::export::page`]), the newest segments that fit the
    /// export's size.
    pub fn export(
        &mut self,
        chain: &str,
        cursor: Option<&str>,
        max: usize,
    ) -> Result<crate::export::ExportPart, QueryError> {
        crate::export::page(&self.data, chain, cursor, max, crate::service::MAX_EXPORT)
    }

    /// The data folder.
    pub fn data(&self) -> &Path {
        &self.data
    }

    /// The index of a chain (tests, diagnosis).
    pub fn index(&self, chain: &str) -> Option<&ChainIndex> {
        self.chains.get(chain)
    }

    /// Opens the index of every chain and reads what the chains gained.
    pub fn refresh(&mut self) -> io::Result<()> {
        let mut names = match folder::chains(&self.data) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        names.truncate(MAX_CHAINS);
        self.chains.retain(|n, _| names.contains(n));
        for n in names {
            match self.chains.get_mut(&n) {
                Some(ix) => ix.refresh()?,
                None => {
                    let mut ix = if self.read_only {
                        ChainIndex::open_read_only(&self.data, &n)?
                    } else {
                        ChainIndex::open(&self.data, &n)?
                    };
                    ix.refresh()?;
                    self.chains.insert(n, ix);
                }
            }
        }
        Ok(())
    }

    fn rebuild(&mut self, chain: &str) -> io::Result<()> {
        if let Some(ix) = self.chains.get_mut(chain) {
            ix.rebuild()?;
        }
        Ok(())
    }

    /// Runs `f`; when a chain's index lied, builds it again and runs `f`
    /// once more.
    fn retry<T>(
        &mut self,
        mut f: impl FnMut(&mut Self) -> Result<T, Fail>,
    ) -> Result<T, QueryError> {
        self.refresh()?;
        match f(self) {
            Ok(v) => Ok(v),
            Err(Fail::Q(e)) => Err(e),
            Err(Fail::Lied(c)) => {
                self.rebuild(&c)?;
                match f(self) {
                    Ok(v) => Ok(v),
                    Err(Fail::Q(e)) => Err(e),
                    Err(Fail::Lied(_)) => {
                        Err(QueryError::Io("the index does not match the log".into()))
                    }
                }
            }
        }
    }

    fn running(ix: &ChainIndex, r: &IRow) -> bool {
        r.kind() == kind::BEGIN
            && !r.has(flag::ENDED)
            && r.has(flag::RUN)
            && Some(r.run) == ix.current_run()
    }

    fn row_id(chain: &str, r: &IRow) -> String {
        RowId {
            chain: chain.to_owned(),
            seg: u64::from(r.seg),
            line: u64::from(r.line),
        }
        .to_id()
    }

    /// The record of a row, checked; `Ok(None)` when its segment is gone.
    fn record(&self, chain: &str, r: &IRow) -> Result<Option<(Record, Vec<u8>)>, Fail> {
        let ix = self
            .chains
            .get(chain)
            .ok_or(Fail::Q(QueryError::NoSuchRow))?;
        match ix.read_record(r) {
            Ok(x) => Ok(Some(x)),
            Err(ReadError::Removed) => Ok(None),
            Err(ReadError::Mismatch) => Err(Fail::Lied(chain.to_owned())),
            Err(ReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(ReadError::Io(e)) => Err(e.into()),
        }
    }

    fn fill(&self, s: &mut Scan, want_text: bool) -> io::Result<()> {
        if !s.buf.is_empty() || s.next == 0 {
            return Ok(());
        }
        let Some(ix) = self.chains.get(&s.name) else {
            s.next = 0;
            return Ok(());
        };
        let from = s.next.saturating_sub(index::BLOCK_ROWS as u64 / 4);
        let mut rows = Vec::new();
        ix.rows_range(from, s.next, &mut rows)?;
        let texts = if want_text {
            let keep: Vec<IRow> = rows.clone();
            ix.texts(&keep)?.into_iter().map(Some).collect()
        } else {
            vec![None; rows.len()]
        };
        s.buf = rows
            .into_iter()
            .zip(texts)
            .enumerate()
            .map(|(i, (r, t))| (from + i as u64, r, t))
            .collect();
        s.next = from;
        Ok(())
    }

    /// Search, newest first (spec 29.2): at most `limit` rows (≤ 500) and
    /// one [`SLICE`] of time.
    pub fn search(
        &mut self,
        f: &Filter,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Hits, QueryError> {
        self.search_for(f, cursor, limit, usize::MAX, SLICE)
    }

    /// [`Engine::search`] with a byte budget for the rows as the protocol
    /// encodes them (a page stops before the row that would pass it) and
    /// another time slice.
    pub fn search_for(
        &mut self,
        f: &Filter,
        cursor: Option<&str>,
        limit: usize,
        bytes: usize,
        slice: Duration,
    ) -> Result<Hits, QueryError> {
        let m = Matcher::new(f);
        let cur = match cursor {
            Some(c) => Cursor::decode(c).ok_or_else(|| QueryError::Invalid("bad cursor".into()))?,
            None => Cursor::default(),
        };
        let limit = limit.clamp(1, MAX_LIMIT);
        self.retry(|me| me.search_once(&m, &cur, limit, bytes, slice))
    }

    fn search_once(
        &self,
        m: &Matcher,
        cur: &Cursor,
        limit: usize,
        budget: usize,
        slice: Duration,
    ) -> Result<Hits, Fail> {
        let mut used = 0usize;
        let deadline = Instant::now() + slice;
        let fresh = cur.chains.is_empty() && cur.t.is_none();
        let mut note = None;
        let mut scans = Vec::new();
        for (name, ix) in &self.chains {
            let next = match cur.chains.get(name) {
                Some(None) => 0,
                Some(Some((seg, line))) => {
                    if ix.first_present().is_some_and(|f| *seg < f) {
                        note = Some(NOTE_REMOVED.to_owned());
                    }
                    ix.find_pos(*seg, *line)?
                }
                None => ix.rows(),
            };
            scans.push(Scan {
                name: name.clone(),
                next,
                buf: Vec::new(),
                took: None,
                newer_than: if fresh || cur.chains.contains_key(name) {
                    None
                } else {
                    cur.t
                },
                below: 0,
            });
        }
        let want_text = m.needs_text();
        let mut rows = Vec::new();
        let mut last_t = cur.t;
        let mut paused: Option<(String, (u64, u64), u64)> = None;
        let mut out_resume = cur.out.clone();
        let mut looked = 0u32;
        loop {
            if rows.len() >= limit {
                break;
            }
            looked += 1;
            if looked.is_multiple_of(64) && Instant::now() >= deadline {
                break;
            }
            // The chain whose next row is the newest.
            let mut best: Option<usize> = None;
            let mut best_t = 0;
            for (i, s) in scans.iter_mut().enumerate() {
                self.fill(s, want_text)?;
                if let Some((_, r, _)) = s.buf.last()
                    && (best.is_none() || r.time() > best_t)
                {
                    best = Some(i);
                    best_t = r.time();
                }
            }
            let Some(i) = best else {
                break;
            };
            let s = &mut scans[i];
            let Some((_, r, text)) = s.buf.last().cloned() else {
                break;
            };
            let ix = &self.chains[&s.name];
            let running = Self::running(ix, &r);
            let candidate = match r.kind() {
                kind::COMMAND => !r.has(flag::SLICE),
                kind::BEGIN => running || r.has(flag::LOST),
                _ => false,
            };
            let mut take = candidate
                && ix.present(&r)
                && s.newer_than.is_none_or(|t| r.time() <= t)
                && m.row_passes(&r, running);
            if m.f.from.is_some_and(|t| r.time() < t) {
                s.below += 1;
            } else {
                s.below = 0;
            }
            let mut excerpt = None;
            if take && want_text {
                let (found, fields_ok) = m.text_passes(text.as_deref().unwrap_or(&[]));
                take = fields_ok;
                if take && found != m.all() {
                    take = false;
                    if m.f.output && r.has(flag::OUTPUT) {
                        let from = match &out_resume {
                            Some((c, p, off)) if *c == s.name && *p == r.pos() => *off,
                            _ => 0,
                        };
                        out_resume = None;
                        let Some((rec, _)) = self.record(&s.name, &r)? else {
                            s.buf.pop();
                            continue;
                        };
                        let loc = OutLoc::of(&s.name, &rec);
                        match self.output_search(&loc, &m.words, found, from, deadline) {
                            OutScan::Found(e) => {
                                take = true;
                                excerpt = Some(e);
                            }
                            OutScan::No => {}
                            OutScan::Paused(off) => {
                                paused = Some((s.name.clone(), r.pos(), off));
                                break;
                            }
                        }
                    }
                }
            }
            if take && let Some((rec, _)) = self.record(&s.name, &r)? {
                let mut row = Row::from_record(Self::row_id(&s.name, &r), &rec, running);
                row.excerpt = excerpt;
                if r.has(flag::VIA) {
                    row.via = match &text {
                        Some(t) => RowVia::parse(index::text_field(t, index::VIA_FIELD)),
                        None => ix.via(&r)?.map(|(alias, target, group)| RowVia {
                            alias,
                            target,
                            group,
                        }),
                    };
                }
                if r.has(flag::NESTED) {
                    row.parent = match &text {
                        Some(t) => RowParent::parse(index::text_field(t, index::PARENT_FIELD)),
                        None => ix.parent(&r)?.map(|(cmd, command)| RowParent {
                            cmd,
                            command: command.map(|c| clean(&c, index::MAX_FIELD)),
                        }),
                    };
                }
                let cost = if budget == usize::MAX {
                    0
                } else {
                    crate::proto::row_size(&row)
                };
                if !rows.is_empty() && used.saturating_add(cost) > budget {
                    // The page is full; this row starts the next one.
                    break;
                }
                used += cost;
                rows.push(row);
            }
            s.buf.pop();
            s.took = Some(r.pos());
            last_t = Some(last_t.map_or(r.time(), |t| t.min(r.time())));
            // Far enough before the range in this chain: stop reading it.
            if s.below >= 256 {
                s.buf.clear();
                s.next = 0;
            }
        }
        let done = paused.is_none() && scans.iter().all(|s| s.buf.is_empty() && s.next == 0);
        if done && note.is_none() && self.chains.values().any(ChainIndex::cut) {
            note = Some(NOTE_NOT_SEARCHED.to_owned());
        }
        let next = (!done).then(|| {
            let mut c = Cursor {
                t: last_t,
                ..Cursor::default()
            };
            for s in &scans {
                let v = if s.buf.is_empty() && s.next == 0 {
                    None
                } else if let Some(p) = s.took {
                    Some(p)
                } else if let Some(Some(p)) = cur.chains.get(&s.name) {
                    Some(*p)
                } else {
                    // Nothing read from it yet: below its newest row + 1.
                    s.buf
                        .last()
                        .map(|(_, r, _)| (u64::from(r.seg), u64::from(r.line) + 1))
                        .or(Some((u64::MAX >> 1, 0)))
                };
                c.chains.insert(s.name.clone(), v);
            }
            c.out = paused.clone();
            c.encode()
        });
        Ok(Hits {
            rows,
            next,
            done,
            note,
        })
    }

    fn output_search(
        &self,
        loc: &OutLoc,
        words: &[Regex],
        found: u64,
        mut from: u64,
        deadline: Instant,
    ) -> OutScan {
        let all = if words.is_empty() {
            0
        } else {
            (1u64 << words.len()) - 1
        };
        let mut have = found;
        let mut excerpt: Option<String> = None;
        let mut carry: Vec<u8> = Vec::new();
        loop {
            let page = match self.out.events(loc, from, OUTPUT_PAGE) {
                Ok(p) => p,
                Err(_) => return OutScan::No,
            };
            let mut text = std::mem::take(&mut carry);
            for e in &page.events {
                if let OutEvent::Data { bytes, .. } = e {
                    strip_escapes(bytes, &mut text);
                }
            }
            let end = page.next.is_none();
            let cut = if end {
                text.len()
            } else {
                text.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
            };
            for line in text[..cut].split(|&b| b == b'\n') {
                for (i, re) in words.iter().enumerate() {
                    if have & (1 << i) == 0 && re.is_match(line) {
                        have |= 1 << i;
                        if excerpt.is_none() {
                            let l = String::from_utf8_lossy(line);
                            excerpt = Some(clean_chars(l.trim(), MAX_EXCERPT));
                        }
                    }
                }
                if have == all {
                    return OutScan::Found(excerpt.unwrap_or_default());
                }
            }
            carry = text[cut..].to_vec();
            if carry.len() > 4096 {
                carry.drain(..carry.len() - 4096);
            }
            match page.next {
                None => return OutScan::No,
                Some(n) if n <= from => return OutScan::No,
                Some(n) => from = n,
            }
            if Instant::now() >= deadline {
                // Words found so far are found again from this page on;
                // the excerpt comes from where the last word is found.
                return OutScan::Paused(from);
            }
        }
    }

    /// The record at a row id, its chain and its row (when indexed).
    fn locate(&self, id: &str) -> Result<(String, IRow), Fail> {
        let rid = RowId::parse(id).ok_or(Fail::Q(QueryError::NoSuchRow))?;
        let ix = self
            .chains
            .get(&rid.chain)
            .ok_or(Fail::Q(QueryError::NoSuchRow))?;
        if ix.first_present().is_none_or(|f| rid.seg < f) {
            return Err(Fail::Q(QueryError::Removed));
        }
        let i = ix.find_pos(rid.seg, rid.line)?;
        if i < ix.rows() {
            let r = ix.row(i)?;
            if r.pos() == (rid.seg, rid.line) {
                return Ok((rid.chain, r));
            }
        }
        // Not a row of the index (a checkpoint, a pane record): walk its
        // segment to the line.
        let Some(file) = ix.segment_file(rid.seg) else {
            return Err(Fail::Q(QueryError::Removed));
        };
        let path = self.data.join(&rid.chain).join(file);
        let mut found = None;
        let mut n = 0u64;
        let mut off = 0u64;
        let data = std::fs::read(&path)?;
        for l in data.split_inclusive(|&b| b == b'\n') {
            n += 1;
            if n == rid.line && l.ends_with(b"\n") {
                let line = &l[..l.len() - 1];
                let h = chain::hash(line);
                let mut r = IRow {
                    seg: u32::try_from(rid.seg).unwrap_or(u32::MAX),
                    line: u32::try_from(rid.line).unwrap_or(u32::MAX),
                    offset: off,
                    line_len: line.len() as u32,
                    ..IRow::default()
                };
                r.hash.copy_from_slice(&h[..16]);
                found = Some(r);
                break;
            }
            off += l.len() as u64;
        }
        found
            .map(|r| (rid.chain, r))
            .ok_or(Fail::Q(QueryError::NoSuchRow))
    }

    /// One record, its sequence number and its proof.
    pub fn details(&mut self, id: &str) -> Result<Details, QueryError> {
        if id.len() > MAX_ROW_ID {
            return Err(QueryError::NoSuchRow);
        }
        let id = id.to_owned();
        self.retry(|me| me.details_once(&id))
    }

    fn details_once(&self, id: &str) -> Result<Details, Fail> {
        let (chain, r) = self.locate(id)?;
        let Some((rec, line)) = self.record(&chain, &r)? else {
            return Err(Fail::Q(QueryError::Removed));
        };
        let ix = &self.chains[&chain];
        let running = Self::running(ix, &r);
        let mut lines = vec![String::from_utf8_lossy(&line).into_owned()];
        let mut bytes = line.len();
        let mut state = if rec.str("sig").is_some() {
            ProofState::Signed(rec.str("key").unwrap_or("").to_owned())
        } else {
            ProofState::NotSignedYet
        };
        if !matches!(state, ProofState::Signed(_)) {
            let mut done = false;
            ix.lines_after(&r, |l| {
                if lines.len() >= MAX_PROOF_LINES || bytes + l.len() + 1 > MAX_PROOF_BYTES {
                    state = ProofState::TooLong;
                    done = true;
                    return false;
                }
                bytes += l.len() + 1;
                lines.push(String::from_utf8_lossy(l).into_owned());
                if let Ok(p) = record::parse_line(l)
                    && record::is_signed(&p.kind)
                    && p.str("sig").is_some()
                {
                    state = ProofState::Signed(p.str("key").unwrap_or("").to_owned());
                    done = true;
                    return false;
                }
                true
            })?;
            if !done {
                state = ProofState::NotSignedYet;
            }
        }
        let remote = if r.has(flag::VIA) {
            self.remote_of(&chain, &r, &rec)?
        } else {
            None
        };
        let mut row = Row::from_record(id.to_owned(), &rec, running);
        row.via = remote.as_ref().map(|x| RowVia::of(&x.remote.via));
        row.parent = ix.parent(&r)?.map(|(cmd, command)| RowParent {
            cmd,
            command: command.map(|c| clean(&c, index::MAX_FIELD)),
        });
        Ok(Details {
            row,
            seq: rec.seq,
            proof: Proof { lines, state },
            remote,
        })
    }

    /// The `remote` record beside the record of row `r`: after its `begin`
    /// (a command: the `begin` row is found back in the index), or after
    /// the slice's `output` record; read at most [`MAX_REMOTE_SCAN`] lines
    /// on.
    fn remote_of(&self, chain: &str, r: &IRow, rec: &Record) -> Result<Option<RemoteFact>, Fail> {
        let ix = &self.chains[chain];
        let run = rec.str("run").unwrap_or("").to_owned();
        let pane = rec.u64("pane").unwrap_or(0);
        let (start, cmd, from) = match rec.kind.as_str() {
            "begin" => (*r, rec.u64("cmd").unwrap_or(0), None),
            "output" => (*r, 0, rec.u64("from")),
            "command" => {
                let cmd = rec.u64("cmd").unwrap_or(0);
                if cmd == 0 {
                    return Ok(None);
                }
                // Its `begin` row, back in the index.
                let at = ix.find_pos(u64::from(r.seg), u64::from(r.line))?;
                let lo = at.saturating_sub(MAX_BEGIN_SCAN);
                let mut found = None;
                let mut hi = at;
                let mut block = Vec::new();
                while hi > lo && found.is_none() {
                    let a = hi.saturating_sub(index::BLOCK_ROWS as u64 / 4).max(lo);
                    block.clear();
                    ix.rows_range(a, hi, &mut block)?;
                    found = block
                        .iter()
                        .rev()
                        .find(|b| {
                            b.kind() == kind::BEGIN
                                && b.has(flag::RUN)
                                && b.run == r.run
                                && b.pane == r.pane
                                && b.cmd == cmd
                        })
                        .copied();
                    hi = a;
                }
                let Some(b) = found else {
                    return Ok(None);
                };
                (b, cmd, None)
            }
            _ => return Ok(None),
        };
        let mut out = None;
        let mut seen = 0usize;
        ix.lines_after(&start, |l| {
            seen += 1;
            if let Ok(p) = record::parse_line(l)
                && p.kind == "remote"
                && let Ok(x) = record::body2::Remote::decode(&p)
                && x.run == run
                && x.pane == pane
                && x.cmd == cmd
                && x.from == from
            {
                out = Some(RemoteFact {
                    line: String::from_utf8_lossy(l).into_owned(),
                    remote: x,
                });
                return false;
            }
            seen < MAX_REMOTE_SCAN
        })?;
        Ok(out)
    }

    /// Stored output of a command, from `from` (0 at the start), at most
    /// `max` bytes of data.
    pub fn output(&mut self, id: &str, from: u64, max: usize) -> Result<OutPage, QueryError> {
        if id.len() > MAX_ROW_ID {
            return Err(QueryError::NoSuchRow);
        }
        let id = id.to_owned();
        let max = max.clamp(1, 1 << 20);
        self.retry(|me| {
            let (chain, r) = me.locate(&id)?;
            let Some((rec, _)) = me.record(&chain, &r)? else {
                return Err(Fail::Q(QueryError::Removed));
            };
            if rec.kind != "command" {
                return Err(Fail::Q(QueryError::Output(OutErr::NoneStored(
                    "none".into(),
                ))));
            }
            let loc = OutLoc::of(&chain, &rec);
            me.out
                .events(&loc, from, max)
                .map_err(|e| Fail::Q(QueryError::Output(e)))
        })
    }

    /// One pane's timeline (spec 29.2).
    pub fn timeline(
        &mut self,
        run: &str,
        pane: u64,
        at: &At,
        before: usize,
        after: usize,
    ) -> Result<Timeline, QueryError> {
        let before = before.min(MAX_AROUND);
        let after = after.min(MAX_AROUND);
        let run_n = if run.is_empty() {
            None
        } else {
            Some(index::run_number(run).ok_or(QueryError::NoSuchRow)?)
        };
        self.retry(|me| me.timeline_once(run_n, pane, at, before, after))
    }

    fn timeline_once(
        &self,
        run: Option<u64>,
        pane: u64,
        at: &At,
        before: usize,
        after: usize,
    ) -> Result<Timeline, Fail> {
        // The chain the run is in (a run writes one chain); a version 1
        // pane is in the sealed log.
        let mut found: Option<(&str, u64, u64)> = None;
        for (name, ix) in &self.chains {
            match run {
                Some(r) => {
                    if let Some((a, b)) = ix.run_rows(r) {
                        found = Some((name, a, b + 1));
                        break;
                    }
                }
                None if name == folder::V1_CHAIN => {
                    found = Some((name, 0, ix.rows()));
                    break;
                }
                None => {}
            }
        }
        let Some((chain, lo, hi)) = found else {
            // A run the table could not hold: the whole chains.
            return match run {
                Some(r) => self.timeline_scan(r, pane, at, before, after),
                None => Ok(Timeline::default()),
            };
        };
        self.timeline_in(chain, lo, hi, run, pane, at, before, after)
    }

    fn timeline_scan(
        &self,
        run: u64,
        pane: u64,
        at: &At,
        before: usize,
        after: usize,
    ) -> Result<Timeline, Fail> {
        for (name, ix) in &self.chains {
            let mut rows = Vec::new();
            ix.rows_range(0, ix.rows(), &mut rows)?;
            if rows.iter().any(|r| r.has(flag::RUN) && r.run == run) {
                return self.timeline_in(name, 0, ix.rows(), Some(run), pane, at, before, after);
            }
        }
        Ok(Timeline::default())
    }

    #[allow(clippy::too_many_arguments)]
    fn timeline_in(
        &self,
        chain: &str,
        lo: u64,
        hi: u64,
        run: Option<u64>,
        pane: u64,
        at: &At,
        before: usize,
        after: usize,
    ) -> Result<Timeline, Fail> {
        let ix = &self.chains[chain];
        let same_run = |r: &IRow| match run {
            Some(x) => r.has(flag::RUN) && r.run == x,
            None => !r.has(flag::RUN),
        };
        // (index, row) of the pane's commands, and of the run's session and
        // gap rows.
        let mut cmds: Vec<(u64, IRow)> = Vec::new();
        let mut others: Vec<(u64, IRow)> = Vec::new();
        // The row asked at, when it is the start of a command that has
        // ended since its id was handed out (a search hit of a running
        // command): the command's finished record stands for it.
        let asked = if let At::Row(id) = at {
            RowId::parse(id).map(|r| (r.seg, r.line))
        } else {
            None
        };
        let mut ended_since: Option<IRow> = None;
        let mut i = lo;
        let mut block = Vec::new();
        while i < hi {
            let end = (i + index::BLOCK_ROWS as u64).min(hi);
            block.clear();
            ix.rows_range(i, end, &mut block)?;
            for (k, r) in block.iter().enumerate() {
                if !ix.present(r) {
                    continue;
                }
                let idx = i + k as u64;
                match r.kind() {
                    kind::COMMAND if r.has(flag::SLICE) => {}
                    kind::COMMAND if same_run(r) && r.pane == pane => cmds.push((idx, *r)),
                    kind::BEGIN if same_run(r) && r.pane == pane => {
                        if Self::running(ix, r) || r.has(flag::LOST) {
                            cmds.push((idx, *r));
                        } else if asked == Some(r.pos()) {
                            ended_since = Some(*r);
                        }
                    }
                    kind::SESSION if same_run(r) => others.push((idx, *r)),
                    kind::GAP => others.push((idx, *r)),
                    _ => {}
                }
            }
            i = end;
        }
        let (Some(first), Some(last)) = (cmds.first().map(|x| x.0), cmds.last().map(|x| x.0))
        else {
            return Ok(Timeline::default());
        };
        // Sessions of the run, and gaps while the pane had commands.
        let mut all: Vec<(u64, IRow)> = cmds;
        all.extend(
            others
                .into_iter()
                .filter(|(idx, r)| r.kind() == kind::SESSION || (*idx > first && *idx < last)),
        );
        // An entry is listed right after the command it ran under (its own
        // record is written before that command's end): ordered by the
        // parent's place, then its own. The parent is the nearest row of
        // its count after the entry (its end), else before it (its start,
        // while it runs): counts start again after a live upgrade.
        let mut places: HashMap<u64, Vec<u64>> = HashMap::new();
        for (idx, r) in &all {
            if (r.kind() == kind::COMMAND || r.kind() == kind::BEGIN) && r.cmd > 0 {
                places.entry(r.cmd).or_default().push(*idx);
            }
        }
        let parent_place = |p: u64, idx: u64| -> Option<u64> {
            let v = places.get(&p)?;
            let i = v.partition_point(|x| *x <= idx);
            v.get(i).copied().or_else(|| i.checked_sub(1).map(|j| v[j]))
        };
        let mut keyed: Vec<((u64, u64), (u64, IRow))> = Vec::with_capacity(all.len());
        for (idx, r) in all {
            let under = if r.has(flag::NESTED) {
                ix.parent(&r)?
                    .and_then(|(p, _)| parent_place(p, idx))
                    .filter(|p| *p != idx)
            } else {
                None
            };
            let key = match under {
                Some(p) => (p, idx),
                None => (idx, 0),
            };
            keyed.push((key, (idx, r)));
        }
        keyed.sort_by_key(|x| x.0);
        let all: Vec<(u64, IRow)> = keyed.into_iter().map(|(_, x)| x).collect();
        let anchor = match at {
            At::Newest => all.len() - 1,
            At::Row(id) => {
                let rid = RowId::parse(id).ok_or(Fail::Q(QueryError::NoSuchRow))?;
                if rid.chain != chain {
                    return Err(Fail::Q(QueryError::NoSuchRow));
                }
                all.iter()
                    .position(|(_, r)| r.pos() == (rid.seg, rid.line))
                    .or_else(|| {
                        let b = ended_since.filter(|b| b.cmd > 0)?;
                        all.iter()
                            .position(|(_, r)| r.kind() == kind::COMMAND && r.cmd == b.cmd)
                    })
                    .ok_or(Fail::Q(QueryError::NoSuchRow))?
            }
            At::Time(t) => all.iter().rposition(|(_, r)| r.started <= *t).unwrap_or(0),
        };
        let start = anchor.saturating_sub(before);
        let end = (anchor + after + 1).min(all.len());
        let mut rows = Vec::new();
        for (_, r) in &all[start..end] {
            let Some((rec, _)) = self.record(chain, r)? else {
                continue;
            };
            let mut row = Row::from_record(Self::row_id(chain, r), &rec, Self::running(ix, r));
            row.via = ix.via(r)?.map(|(alias, target, group)| RowVia {
                alias,
                target,
                group,
            });
            row.parent = ix.parent(r)?.map(|(cmd, command)| RowParent {
                cmd,
                command: command.map(|c| clean(&c, index::MAX_FIELD)),
            });
            rows.push(row);
        }
        Ok(Timeline {
            rows,
            prev: (start > 0).then(|| Self::row_id(chain, &all[start - 1].1)),
            next: (end < all.len()).then(|| Self::row_id(chain, &all[end].1)),
        })
    }

    /// The panes with commands started in `[from, to)`, newest first.
    pub fn panes(
        &mut self,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<Vec<PaneSummary>, QueryError> {
        self.refresh()?;
        let mut out: HashMap<(u64, String, u64), PaneSummary> = HashMap::new();
        for (ci, ix) in self.chains.values().enumerate() {
            let mut i = ix.rows();
            let mut block = Vec::new();
            while i > 0 {
                let a = i.saturating_sub(index::BLOCK_ROWS as u64);
                block.clear();
                ix.rows_range(a, i, &mut block)?;
                for r in block.iter().rev() {
                    let cmd_like = (r.kind() == kind::COMMAND && !r.has(flag::SLICE))
                        || (r.kind() == kind::BEGIN && Self::running(ix, r));
                    if !cmd_like
                        || !ix.present(r)
                        || from.is_some_and(|t| r.started < t)
                        || to.is_some_and(|t| r.started >= t)
                    {
                        continue;
                    }
                    let key = (ci as u64, r.run_text(), r.pane);
                    if let Some(p) = out.get_mut(&key) {
                        p.count += 1;
                        p.first = p.first.min(r.started);
                        p.last = p.last.max(r.started);
                        continue;
                    }
                    if out.len() >= MAX_PANES {
                        continue;
                    }
                    let t = ix.texts(std::slice::from_ref(r))?.pop().unwrap_or_default();
                    let field = |k: usize| {
                        let f = index::text_field(&t, k);
                        (!f.is_empty()).then(|| String::from_utf8_lossy(f).into_owned())
                    };
                    out.insert(
                        key,
                        PaneSummary {
                            run: r.run_text(),
                            pane: r.pane,
                            session_name: field(4),
                            window_title: field(5),
                            tab_title: field(6),
                            host: field(2),
                            first: r.started,
                            last: r.started,
                            count: 1,
                        },
                    );
                }
                i = a;
            }
        }
        let mut v: Vec<PaneSummary> = out.into_values().collect();
        v.sort_by(|a, b| b.last.cmp(&a.last).then(a.pane.cmp(&b.pane)));
        Ok(v)
    }

    /// What the verifier says about every chain of the folder.
    pub fn verify(&mut self) -> Result<VerifySummary, QueryError> {
        let names = folder::chains(&self.data).unwrap_or_default();
        let mut too_big = Vec::new();
        for n in &names {
            let dir = self.data.join(n);
            let mut total = 0u64;
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    total = total.saturating_add(e.metadata().map_or(0, |m| m.len()));
                }
            }
            if total > MAX_VERIFY_BYTES {
                too_big.push(n.clone());
            }
        }
        if !too_big.is_empty() {
            return Ok(VerifySummary {
                ok: false,
                chains: too_big
                    .iter()
                    .map(|n| ChainVerify {
                        name: n.clone(),
                        broken: Some("too large to check here".into()),
                        ..ChainVerify::default()
                    })
                    .collect(),
                text: "A log is too large to check here; check it with the audit-log verify command on that machine.".into(),
            });
        }
        let report = match verify::verify_folder(&self.data, &|_| verify::Options::default()) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(VerifySummary {
                    ok: true,
                    chains: Vec::new(),
                    text: "The log is empty.".into(),
                });
            }
            Err(e) => return Err(e.into()),
        };
        Ok(VerifySummary {
            ok: report.ok(),
            chains: report
                .chains
                .iter()
                .map(|c| ChainVerify {
                    name: c.name.clone(),
                    ok: c.report.ok(),
                    records: c.report.records,
                    signed: c.report.signed,
                    unsigned_tail: c.report.unsigned_tail,
                    broken: c.report.broken.as_ref().map(|b| {
                        record::clip(
                            &format!("{} at {} line {}", b.kind.name(), b.segment, b.line),
                            index::MAX_FIELD,
                        )
                    }),
                    forks: c.report.forks.len() as u64,
                    key: c.report.key.clone(),
                })
                .collect(),
            text: record::clip(&crate::service::folder_summary(&report), 4096),
        })
    }
}

enum OutScan {
    Found(String),
    No,
    Paused(u64),
}

/// [`clean`] line by line: line feeds stay; at most `max` bytes.
pub fn clean_lines(s: &str, max: usize) -> String {
    let t: Vec<String> = s.split('\n').map(|l| clean(l, max)).collect();
    record::clip(&t.join("\n"), max)
}

/// [`clean`] by characters: at most `max` characters.
pub fn clean_chars(s: &str, max: usize) -> String {
    clean(s, usize::MAX).chars().take(max).collect()
}

// -------------------------------------------- what the history view needs

/// Views: a row as a search hit of `source` (one pane's history).
pub fn hit(source: &str, r: &Row) -> crabitty_plugin_rpc::views::Hit {
    use crabitty_plugin_rpc::views::Hit;
    Hit {
        source: source.to_owned(),
        block: Some(r.id.clone()),
        title: r
            .command
            .clone()
            .unwrap_or_else(|| "(command text not stored)".to_owned()),
        detail: Some(r.place()),
        excerpt: r.excerpt.clone(),
        badges: badges(r),
        tone: tone(r),
        at: Some(r.at),
    }
}

/// Views: a row as a timeline block with `body`.
pub fn block(r: &Row, body: crabitty_plugin_rpc::views::Body) -> crabitty_plugin_rpc::views::Block {
    use crabitty_plugin_rpc::views::Block;
    let command = match r.kind {
        RowKind::Session | RowKind::Gap => r.text.clone().unwrap_or_default(),
        _ => r
            .command
            .clone()
            .unwrap_or_else(|| "(command text not stored)".to_owned()),
    };
    let mut detail = Vec::new();
    if let Some(c) = &r.cwd {
        detail.push(crate::describe::folder(c).to_owned());
    }
    if let Some(h) = &r.host {
        detail.push(h.clone());
    }
    Block {
        id: r.id.clone(),
        command,
        detail: (!detail.is_empty()).then(|| detail.join(" · ")),
        badges: badges(r),
        tone: tone(r),
        started: Some(r.at),
        ended: r.ended,
        exit: r.exit,
        body,
    }
}

/// Badges of a row (at most 4, each at most 16 characters).
pub fn badges(r: &Row) -> Vec<String> {
    let mut b = Vec::new();
    if let Some(p) = &r.parent {
        b.push(parent_badge(p));
    }
    if r.kind == RowKind::Running {
        b.push("running".to_owned());
    }
    match r.elevated.as_deref() {
        Some("root") => b.push("root".to_owned()),
        Some("root-shell") => b.push("root shell".to_owned()),
        Some("requested") => b.push("asked for root".to_owned()),
        Some(u) if u.starts_with("user:") => b.push("other user".to_owned()),
        _ => {}
    }
    match r.state.as_deref() {
        Some("interrupted") => b.push("interrupted".to_owned()),
        Some("lost") => b.push("end not logged".to_owned()),
        _ => {}
    }
    if r.out.as_ref().is_some_and(|o| o.cut.is_some_and(|c| c > 0)) {
        b.push("output cut".to_owned());
    }
    b.truncate(4);
    b
}

/// Characters of the parent's command line in an entry's badge: what is
/// left of a badge's 16 characters (the views' bound) after "inside ".
pub const PARENT_BADGE_CHARS: usize = 9;

/// The badge of an entry under another command (a command on a host
/// reached with a typed `ssh`): "inside {command}", the parent's command
/// line shortened as the plugin shortens command lines ([`clean_chars`]).
pub fn parent_badge(p: &RowParent) -> String {
    match p
        .command
        .as_deref()
        .map(|c| clean_chars(c.trim(), PARENT_BADGE_CHARS))
        .filter(|c| !c.is_empty())
    {
        Some(c) => format!("inside {c}"),
        None => "inside a command".to_owned(),
    }
}

/// The tone of a row: failed commands are errors, elevated ones warnings,
/// running ones accented.
pub fn tone(r: &Row) -> crabitty_plugin_rpc::views::Tone {
    use crabitty_plugin_rpc::views::Tone;
    if r.exit.is_some_and(|e| e != 0) {
        Tone::Error
    } else if r.elevated.is_some() {
        Tone::Warning
    } else if r.kind == RowKind::Running {
        Tone::Accent
    } else {
        Tone::Normal
    }
}

/// Views: the body of a block from output events (head, a cut, tail);
/// `cols` from the first resize, else 0 (unknown).
pub fn body(events: &[OutEvent]) -> crabitty_plugin_rpc::views::Body {
    use crabitty_plugin_rpc::views::{Body, Output, OutputTail};
    let mut cols = 0u16;
    let mut head = Vec::new();
    let mut tail: Option<OutputTail> = None;
    for e in events {
        match e {
            OutEvent::Data { bytes, .. } => match &mut tail {
                Some(t) => t.bytes.extend_from_slice(bytes),
                None => head.extend_from_slice(bytes),
            },
            OutEvent::Cut { skipped, sgr } => match &mut tail {
                Some(t) => {
                    t.skipped += skipped;
                    t.bytes.extend_from_slice(sgr);
                }
                None => {
                    tail = Some(OutputTail {
                        skipped: *skipped,
                        bytes: sgr.clone(),
                    });
                }
            },
            OutEvent::Resize { cols: c, .. } if cols == 0 => cols = *c,
            _ => {}
        }
    }
    Body::Output(Output {
        bytes: head,
        cols,
        cut_before: 0,
        tail,
    })
}

/// Views: the labelled fields of a record (at most 32).
pub fn fields(r: &Record) -> Vec<(String, crabitty_plugin_rpc::views::FieldValue)> {
    fields_with(r, None)
}

/// [`fields`] of a command or slice with the `remote` record beside it:
/// after the command line, what this terminal knows about the connection
/// and what the host reported ([`crate::describe::remote_blocks`]).
pub fn fields_with(
    r: &Record,
    remote: Option<&record::body2::Remote>,
) -> Vec<(String, crabitty_plugin_rpc::views::FieldValue)> {
    use crabitty_plugin_rpc::views::FieldValue as F;
    let mut v: Vec<(String, F)> = Vec::new();
    let text = |s: &str| F::Text(clean_chars(s, 1024));
    if let Some(c) = r.str("command") {
        v.push(("Command".into(), text(c)));
    }
    if let Some(x) = remote {
        for (label, words) in crate::describe::remote_blocks(&x.via) {
            v.push((label, text(&words)));
        }
    }
    if let Some(t) = r.u64("started").filter(|&t| t > 0) {
        v.push(("Started".into(), F::Time(t)));
    }
    if r.kind == "command" {
        v.push(("Ended".into(), F::Time(r.u64("finished").unwrap_or(r.t))));
    }
    if let Some(d) = r.u64("duration_ms") {
        v.push(("Took".into(), F::DurationMs(d)));
    }
    if let Some(e) = r.i64("exit") {
        v.push((
            "Exit status".into(),
            F::Exit(e.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
        ));
    }
    if let Some(s) = crate::describe::end_state(r.str("state")) {
        v.push(("How it ended".into(), text(s)));
    }
    for (label, key) in [
        ("Folder", "cwd"),
        ("Host", "host"),
        ("Account", "user"),
        ("Session", "session_name"),
        ("Window", "window_title"),
        ("Tab", "tab_title"),
        ("Profile", "profile"),
    ] {
        if let Some(s) = r.str(key) {
            v.push((label.into(), text(s)));
        }
    }
    if let Some(e) = crate::describe::elevated(r.str("elevated"), r.str("elevated_by")) {
        v.push(("Elevated".into(), text(&e)));
    }
    if let Some(t) = crate::describe::typed_by(r.list("typed_by")) {
        v.push(("Typed by".into(), text(&t)));
    }
    if r.u64("pane").is_some() {
        v.push(("Pane".into(), text(&r.u64("pane").unwrap_or(0).to_string())));
    }
    if let Some(run) = r.str("run") {
        v.push(("Run".into(), text(run)));
    }
    let red = r.list("redacted");
    if !red.is_empty() {
        v.push(("Hidden by redaction".into(), text(&red.join(", "))));
    }
    if let Some(s) = r.str("out_state") {
        let words = match s {
            "stored" => crate::describe::output_line(r).unwrap_or_else(|| "Stored".to_owned()),
            other => OutErr::NoneStored(other.to_owned()).sentence(),
        };
        v.push(("Output".into(), text(&words)));
    }
    v.push((
        "Record".into(),
        text(&format!("number {} in its log", r.seq)),
    ));
    v.truncate(32);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_refuse_junk() {
        let mut c = Cursor {
            t: Some(5),
            ..Cursor::default()
        };
        c.chains.insert("log2".into(), Some((3, 9)));
        c.chains.insert("log".into(), None);
        c.out = Some(("log2".into(), (3, 8), 77));
        assert_eq!(Cursor::decode(&c.encode()), Some(c));
        for bad in [
            "",
            "c2",
            "c1;../x=1.2",
            "c1;log2=1",
            "c1;log2=a.b",
            "c1;tx",
            "c1;olog2=1.2",
        ] {
            assert_eq!(Cursor::decode(bad), None, "{bad}");
        }
        assert_eq!(Cursor::decode(&format!("c1;t{}", "9".repeat(600))), None);
    }

    #[test]
    fn escapes_are_stripped() {
        let mut out = Vec::new();
        strip_escapes(
            b"\x1b[31mred\x1b[0m\r\nnext\x1b]0;title\x07 line\x1bPq#\x1b\\\tend",
            &mut out,
        );
        assert_eq!(out, b"red\n\nnext line end");
    }

    #[test]
    fn clean_drops_controls_and_bidi() {
        assert_eq!(clean("a\x1b[31mb\u{202e}c\n", 64), "a[31mbc");
        assert_eq!(clean_chars("ééé", 2), "éé");
    }
}
