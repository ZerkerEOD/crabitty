//! The history tab (plugins spec 32): the view `history`'s questions
//! answered from [`QueryApi`], and the words of its query line.
//!
//! - Sources of the view are panes: `<source>|<run>|<pane>`, where
//!   `<source>` is a log ([`remote::LOCAL`], [`remote::SERVICE`] or
//!   `host:<alias>`); a block is a row id of that log. Two more sources are
//!   pages of their own: a host (`host:<alias>`) and [`ADD_HOST`].
//! - An empty query lists the panes with history, then the hosts, then
//!   "Read another computer's audit log…". Words search commands.
//! - A timeline is a pane's commands, oldest first, each with its stored
//!   output, fetched page by page and shown once read to its end.
//! - Every call returns at once: what is not there yet is `pending` (or a
//!   "Loading output…" body), and the service invalidates the view when
//!   answers arrive ([`History::continue_fetches`]).
//!
//! Nothing here undoes redaction: command lines and output are shown as
//! stored; other logs' text was cleaned by [`QueryApi`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crabitty_plugin_rpc::views::{
    BlockDetails, Body, Direction, FieldValue, Hit, Hits, Output, OutputTail, Page, Tone, ViewStart,
};

use crate::clock::{self, LocalTime};
use crate::query::{self, ExitFilter, Filter, OutEvent, Row, RowKind};
use crate::remote::{self, Got, PartState, QueryApi, SourceInfo, SourceState};
use crate::service::Host;

/// The view's id.
pub const VIEW: &str = "history";
/// The source of the page that adds a host.
pub const ADD_HOST: &str = "add-host";
/// The block of a host's page and of [`ADD_HOST`].
pub const PAGE_BLOCK: &str = "page";
/// Longest view source id.
pub const MAX_ID: usize = 256;
/// Characters of the query line read.
pub const MAX_QUERY: usize = 256;
/// Data fetched for one block of a timeline at most.
pub const FETCH_CAP: usize = 2 << 20;
/// Bodies of a timeline page together at most (the interface's 4 MiB,
/// less room for the rest of the page).
pub const PAGE_BODIES: usize = (4 << 20) - (64 << 10);
/// One body at most (the interface's limit; for the page's budget).
pub const BODY_MAX: usize = 1 << 20;
/// Output pages asked of one log at the same time at most.
pub const FETCHES_OUT: usize = 4;
/// Fetched bodies kept, and their data at most.
pub const KEPT_BODIES: usize = 256;
/// See [`KEPT_BODIES`].
pub const KEPT_BYTES: usize = 16 << 20;

/// The note of an empty query.
pub const NOTE_EMPTY: &str =
    "Type to search. Narrow with host:, user:, exit:fail, elevated, running, out:text, since:2h.";
/// A source id that names nothing this view shows.
pub const BAD_SOURCE: &str = "This history entry cannot be opened.";
/// A body whose output is being fetched.
pub const LOADING_OUTPUT: &str = "Loading output\u{2026}";
/// A body past the page's budget.
pub const NOT_SHOWN: &str = "Output not shown here: open the command's details.";
/// A body too long to fetch for the timeline.
pub const TOO_LONG: &str = "This output is too long to show here.";
/// A command still running in another log.
pub const STILL_RUNNING: &str = "Still running: its output is shown when it ends.";
/// A command whose end the log lost.
pub const END_LOST: &str = "Its end was not logged, so no output was kept with it.";
/// Details asked before the answer is there.
pub const DETAILS_LOADING: &str = "Still loading. This fills in when the answer arrives.";
/// The last hit of an empty query.
pub const ADD_HOST_TITLE: &str = "Read another computer's audit log\u{2026}";

/// Action ids of details.
pub mod action {
    /// Show this pane's history.
    pub const PANE: &str = "pane";
    /// Search this folder.
    pub const FOLDER: &str = "folder";
    /// Search this host.
    pub const HOST: &str = "host";
    /// Search this session.
    pub const SESSION: &str = "session";
    /// Search this account.
    pub const USER: &str = "user";
    /// Accept the new audit key.
    pub const ACCEPT: &str = "accept";
    /// Stop reading this computer.
    pub const REMOVE: &str = "remove";
    /// Add a host.
    pub const ADD: &str = "add";
}

// ------------------------------------------------------------ the words

/// Which log a query names with `on:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum On {
    /// This window's own log (`here`).
    Here,
    /// The background session service (`service`).
    Service,
    /// A host by its alias.
    Host(String),
}

/// A query line read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// What every log is asked.
    pub filter: Filter,
    /// The logs asked (none: every log listed).
    pub on: Vec<On>,
}

impl Query {
    /// Whether it asks for anything (an empty query lists panes).
    pub fn is_empty(&self) -> bool {
        self.filter == Filter::default() && self.on.is_empty()
    }
}

/// The parts of a query line: white space splits, a double quote keeps
/// spaces until the next one. With each part, where its first quote was.
fn parts(q: &str) -> Vec<(String, Option<usize>)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote_at: Option<usize> = None;
    let mut started = false;
    let mut in_quote = false;
    for c in q.chars().take(MAX_QUERY) {
        if c == '"' {
            in_quote = !in_quote;
            started = true;
            quote_at.get_or_insert(cur.len());
        } else if c.is_whitespace() && !in_quote {
            if started && !cur.is_empty() {
                out.push((std::mem::take(&mut cur), quote_at));
            }
            cur.clear();
            started = false;
            quote_at = None;
        } else {
            cur.push(c);
            started = true;
        }
    }
    if started && !cur.is_empty() {
        out.push((cur, quote_at));
    }
    out
}

/// `30m`, `2h`, `3d` back from `now`, or `2026-11-28` (local midnight).
fn when(v: &str, now_ms: u64, local: &LocalTime) -> Option<u64> {
    let v = v.trim();
    if let Some(day) = (v.len() == 10 && v.as_bytes()[4] == b'-')
        .then(|| crate::service::parse_time(v, false))
        .flatten()
    {
        return Some(local.to_utc(day));
    }
    let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit())?);
    if n.is_empty() || n.len() > 9 {
        return None;
    }
    let n: u64 = n.parse().ok()?;
    let ms = match unit.to_ascii_lowercase().as_str() {
        "m" | "min" => 60_000,
        "h" => 3_600_000,
        "d" => clock::DAY_MS,
        _ => return None,
    };
    Some(now_ms.saturating_sub(n.saturating_mul(ms)))
}

/// Reads a query line (plugins spec 32.4). `now_ms` and `local` read
/// `since:` and `before:`.
pub fn parse_query(q: &str, now_ms: u64, local: &LocalTime) -> Query {
    let mut f = Filter::default();
    let mut on = Vec::new();
    for (p, quote) in parts(q) {
        let colon = p.find(':').filter(|&i| quote.is_none_or(|qa| i < qa));
        let known = if let Some(i) = colon {
            let (k, v) = (p[..i].to_ascii_lowercase(), p[i + 1..].trim());
            !v.is_empty()
                && match k.as_str() {
                    "exit" => match v.to_ascii_lowercase().as_str() {
                        "ok" => {
                            f.exit = ExitFilter::Ok;
                            true
                        }
                        "fail" | "failed" => {
                            f.exit = ExitFilter::Failed;
                            true
                        }
                        n => match n.parse::<i32>() {
                            Ok(c) => {
                                f.exit = ExitFilter::Code(c);
                                true
                            }
                            Err(_) => false,
                        },
                    },
                    "host" => {
                        f.host = Some(v.to_owned());
                        true
                    }
                    "user" => {
                        f.user = Some(v.to_owned());
                        true
                    }
                    "session" => {
                        f.session = Some(v.to_owned());
                        true
                    }
                    "tab" => {
                        f.tab = Some(v.to_owned());
                        true
                    }
                    "window" => {
                        f.window = Some(v.to_owned());
                        true
                    }
                    "out" => {
                        f.words.push(v.to_owned());
                        f.output = true;
                        true
                    }
                    "on" => {
                        on.push(match v.to_ascii_lowercase().as_str() {
                            "here" => On::Here,
                            "service" => On::Service,
                            _ => On::Host(v.to_owned()),
                        });
                        true
                    }
                    "since" => match when(v, now_ms, local) {
                        Some(t) => {
                            f.from = Some(t);
                            true
                        }
                        None => false,
                    },
                    "before" => match when(v, now_ms, local) {
                        Some(t) => {
                            f.to = Some(t);
                            true
                        }
                        None => false,
                    },
                    _ => false,
                }
        } else if quote.is_none() {
            match p.to_ascii_lowercase().as_str() {
                "elevated" => {
                    f.elevated = true;
                    true
                }
                "running" => {
                    f.running = true;
                    true
                }
                _ => false,
            }
        } else {
            false
        };
        if !known {
            f.words.push(p);
        }
    }
    Query {
        filter: f.bounded(),
        on,
    }
}

/// A value as a query word: quoted when it holds white space (a double
/// quote in it cannot be written, so it is left out).
pub fn quoted(v: &str) -> String {
    let v: String = v
        .chars()
        .filter(|c| *c != '"')
        .take(MAX_QUERY / 2)
        .collect();
    if v.chars().any(char::is_whitespace) || v.is_empty() {
        format!("\"{v}\"")
    } else {
        v
    }
}

// ----------------------------------------------------------- source ids

/// What a view source id names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// One pane of one run in a log.
    Pane {
        /// The log: `local`, `service` or `host:<alias>`.
        log: String,
        /// The run (16 hex digits, empty for version 1 records).
        run: String,
        /// The pane.
        pane: u64,
    },
    /// A host's own page.
    Host(String),
    /// The page that adds a host.
    AddHost,
}

fn log_ok(log: &str) -> bool {
    log == remote::LOCAL
        || log == remote::SERVICE
        || log.strip_prefix("host:").is_some_and(remote::alias_ok)
}

fn run_ok(run: &str) -> bool {
    run.is_empty()
        || (run.len() == 16
            && run
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

impl Source {
    /// Reads a view source id; anything else is `None`.
    pub fn parse(id: &str) -> Option<Self> {
        if id.is_empty() || id.len() > MAX_ID {
            return None;
        }
        if id == ADD_HOST {
            return Some(Self::AddHost);
        }
        let mut it = id.split('|');
        let log = it.next()?;
        match (it.next(), it.next(), it.next()) {
            (None, _, _) => {
                let alias = log.strip_prefix("host:")?;
                remote::alias_ok(alias).then(|| Self::Host(alias.to_owned()))
            }
            (Some(run), Some(pane), None) => {
                let pane_ok = !pane.is_empty()
                    && pane.len() <= 20
                    && pane.bytes().all(|b| b.is_ascii_digit());
                if !log_ok(log) || !run_ok(run) || !pane_ok {
                    return None;
                }
                Some(Self::Pane {
                    log: log.to_owned(),
                    run: run.to_owned(),
                    pane: pane.parse().ok()?,
                })
            }
            _ => None,
        }
    }

    /// Its id.
    pub fn id(&self) -> String {
        match self {
            Self::Pane { log, run, pane } => format!("{log}|{run}|{pane}"),
            Self::Host(a) => format!("host:{a}"),
            Self::AddHost => ADD_HOST.to_owned(),
        }
    }
}

/// The id of a pane's history.
pub fn pane_id(log: &str, run: &str, pane: u64) -> String {
    format!("{log}|{run}|{pane}")
}

// ---------------------------------------------------------------- words

fn alias_of(log: &str) -> Option<&str> {
    log.strip_prefix("host:")
}

/// The badge of a log.
pub(crate) fn log_badge(log: &str) -> String {
    match log {
        remote::LOCAL => "this computer".to_owned(),
        remote::SERVICE => "session service".to_owned(),
        other => alias_of(other).unwrap_or(other).chars().take(16).collect(),
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Where a pane is, as a title: the session, else the window and the tab,
/// then the pane; a host's alias after.
pub fn place_title(
    session: Option<&str>,
    window: Option<&str>,
    tab: Option<&str>,
    pane: u64,
    log: &str,
) -> String {
    let mut p: Vec<String> = Vec::new();
    match session.filter(|s| !s.is_empty()) {
        Some(s) => p.push(s.to_owned()),
        None => {
            for x in [window, tab].into_iter().flatten() {
                if !x.is_empty() {
                    p.push(x.to_owned());
                }
            }
        }
    }
    p.push(format!("pane {pane}"));
    if let Some(a) = alias_of(log) {
        p.push(a.to_owned());
    }
    p.join(" \u{b7} ")
}

/// Where a command ran, in words: session (or window and tab), pane,
/// host, account.
pub fn where_of(r: &Row) -> String {
    let mut p = Vec::new();
    match &r.session_name {
        Some(s) => p.push(format!("session {s}")),
        None => {
            if let Some(w) = &r.window_title {
                p.push(format!("window {w}"));
            }
            if let Some(t) = &r.tab_title {
                p.push(format!("tab {t}"));
            }
        }
    }
    p.push(format!("pane {}", r.pane));
    if let Some(h) = &r.host {
        p.push(format!("host {h}"));
    }
    if let Some(u) = &r.user {
        p.push(format!("account {u}"));
    }
    p.join(" \u{b7} ")
}

// ------------------------------------------------------------------ bodies

/// Stored events as a block's body (plugins spec 32.5): the width at the
/// start; a cut, lost bytes and a full-screen span followed by more output
/// become the tail's "not stored" mark; a full-screen span at the end ends
/// its part on the alternate screen, so the replay says so.
pub fn body_of(events: &[OutEvent]) -> Body {
    const RESET: &[u8] = b"\x1b[0m";
    let mut cols = 0u16;
    let mut seen_data = false;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: Option<OutputTail> = None;
    let last_data = events
        .iter()
        .rposition(|e| matches!(e, OutEvent::Data { bytes, .. } if !bytes.is_empty()));
    let cut = |tail: &mut Option<OutputTail>, skipped: u64, sgr: &[u8]| match tail {
        Some(t) => {
            t.skipped = t.skipped.saturating_add(skipped);
            t.bytes.extend_from_slice(sgr);
        }
        None => {
            *tail = Some(OutputTail {
                skipped,
                bytes: sgr.to_vec(),
            });
        }
    };
    for (i, e) in events.iter().enumerate() {
        match e {
            OutEvent::Resize { cols: c, .. } if !seen_data && cols == 0 => cols = *c,
            OutEvent::Data { bytes, .. } => {
                seen_data = true;
                match &mut tail {
                    Some(t) => t.bytes.extend_from_slice(bytes),
                    None => head.extend_from_slice(bytes),
                }
            }
            OutEvent::Cut { skipped, sgr } => cut(&mut tail, *skipped, sgr),
            OutEvent::Lost { bytes } if *bytes > 0 => cut(&mut tail, *bytes, RESET),
            OutEvent::Fullscreen { bytes, .. } => {
                if last_data.is_some_and(|l| l > i) {
                    cut(&mut tail, *bytes, RESET);
                } else {
                    let part = match &mut tail {
                        Some(t) => &mut t.bytes,
                        None => &mut head,
                    };
                    if !part.ends_with(b"\x1b[?1049h") {
                        part.extend_from_slice(b"\x1b[?1049h");
                    }
                }
            }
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

/// Bytes a body counts against a page's budget.
fn body_size(b: &Body) -> usize {
    match b {
        Body::Output(o) => {
            (o.bytes.len() + o.tail.as_ref().map_or(0, |t| t.bytes.len())).min(BODY_MAX)
        }
        Body::Lines(l) => l.iter().map(String::len).sum(),
        Body::Missing(m) => m.len(),
    }
}

// ----------------------------------------------------------- fetching

#[derive(Clone, Debug, PartialEq, Eq)]
enum Fetch {
    Going,
    Done,
    Failed(String),
    TooLong,
}

/// One command's output being fetched page by page.
#[derive(Clone, Debug)]
struct Gather {
    events: Vec<OutEvent>,
    data: usize,
    next: u64,
    /// The position whose page was asked for.
    asked: Option<u64>,
    state: Fetch,
}

impl Gather {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            data: 0,
            next: 0,
            asked: None,
            state: Fetch::Going,
        }
    }
}

/// How a fetch stands after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Read to its end, or failed.
    Settled,
    /// A page is asked and not answered.
    Out,
    /// The next page is not asked yet (too many are out).
    Held,
}

/// (log, row).
type Key = (String, String);

/// The page the timeline's last answer asked for, so fetching goes on
/// between questions.
#[derive(Clone, Debug, Default)]
struct Wanted {
    rows: Vec<Key>,
}

/// The output so far of a command still running in this window's own log
/// (`run`, `pane`, `cmd`).
pub type RunningOutput<'a> = &'a dyn Fn(&str, u64, u64) -> Option<Vec<OutEvent>>;

/// What the service passes to every answer.
pub struct Ctx<'a> {
    /// Now (ms).
    pub now_ms: u64,
    /// The person's zone.
    pub local: &'a LocalTime,
    /// A command still running in this window's own log: its output so far
    /// (`run`, `pane`, `cmd`).
    pub running: RunningOutput<'a>,
}

/// What an action asks the service to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Open the view at this start.
    Open(ViewStart),
    /// Accept a host's new key.
    Accept(String),
    /// Stop reading a host.
    Remove(String),
    /// Show the form that adds a host.
    AddForm,
}

/// What an answer is still waiting for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Waits {
    /// Something of this window's own log (the service may wait for it).
    pub local: bool,
    /// Something of another log.
    pub other: bool,
}

/// The view's state in the service.
#[derive(Debug, Default)]
pub struct History {
    /// The plugin opened the view and no question came yet.
    pub awaiting_first: bool,
    /// A view is (believed) open.
    pub open: bool,
    /// This shell shows no view tabs: the list panel is opened instead.
    pub no_tabs: bool,
    kept: BTreeMap<Key, Gather>,
    order: VecDeque<Key>,
    wanted: Wanted,
    last_forget: Option<std::time::Instant>,
}

impl History {
    /// A question of the view came.
    pub fn asked(&mut self) {
        self.awaiting_first = false;
        self.open = true;
    }

    /// The view closed: what was fetched goes.
    pub fn closed(&mut self) {
        self.open = false;
        self.kept.clear();
        self.order.clear();
        self.wanted = Wanted::default();
    }

    /// Answers of other logs are dropped at a new question when the last
    /// drop is older than 10 s (the view follows those logs when asked).
    pub fn refresh_others(&mut self, api: &mut QueryApi) {
        let stale = self
            .last_forget
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(10));
        if stale {
            for s in api.sources() {
                if s.id != remote::LOCAL {
                    api.forget(&s.id);
                }
            }
            self.last_forget = Some(std::time::Instant::now());
        }
    }

    fn keep(&mut self, k: Key, g: Gather) {
        self.order.retain(|x| *x != k);
        self.order.push_back(k.clone());
        self.kept.insert(k, g);
        loop {
            let bytes: usize = self.kept.values().map(|g| g.data).sum();
            if self.kept.len() <= KEPT_BODIES && bytes <= KEPT_BYTES {
                break;
            }
            let Some(o) = self.order.pop_front() else {
                break;
            };
            self.kept.remove(&o);
        }
    }

    /// Takes in the pages of a command's output that are there and asks
    /// for the next one (when `may_ask`).
    fn step<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        k: &Key,
        may_ask: bool,
    ) -> Step {
        let mut g = self.kept.remove(k).unwrap_or_else(Gather::new);
        let mut how = Step::Settled;
        while g.state == Fetch::Going {
            if g.asked != Some(g.next) {
                if !may_ask {
                    how = Step::Held;
                    break;
                }
                g.asked = Some(g.next);
            }
            match api.output(host, &k.0, &k.1, g.next, FETCH_CAP) {
                Got::Loading => {
                    how = Step::Out;
                    break;
                }
                Got::Ready(Err(s)) => g.state = Fetch::Failed(s),
                Got::Ready(Ok(p)) => {
                    for e in p.events {
                        if let OutEvent::Data { bytes, .. } = &e {
                            g.data += bytes.len();
                        }
                        g.events.push(e);
                    }
                    match p.next {
                        None => g.state = Fetch::Done,
                        Some(n) if n <= g.next => {
                            g.state =
                                Fetch::Failed(query::OutErr::Damaged(String::new()).sentence());
                        }
                        Some(n) => {
                            g.next = n;
                            if g.data > FETCH_CAP {
                                g.state = Fetch::TooLong;
                            }
                        }
                    }
                }
            }
        }
        self.keep(k.clone(), g);
        how
    }

    /// Goes on fetching what the last timeline wanted (after answers came
    /// in); whether any fetch is still out.
    pub fn continue_fetches<H: Host + ?Sized>(&mut self, api: &mut QueryApi, host: &mut H) -> bool {
        let rows = self.wanted.rows.clone();
        let mut out: BTreeMap<String, usize> = BTreeMap::new();
        let mut any = false;
        for k in rows {
            if self.kept.get(&k).is_some_and(|g| g.state != Fetch::Going) {
                continue;
            }
            let n = out.entry(k.0.clone()).or_default();
            let may = *n < FETCHES_OUT;
            match self.step(api, host, &k, may) {
                Step::Out => {
                    *n += 1;
                    any = true;
                }
                Step::Held => any = true,
                Step::Settled => {}
            }
        }
        any
    }

    // ------------------------------------------------------- search

    fn listed(api: &QueryApi) -> Vec<SourceInfo> {
        api.sources()
            .into_iter()
            .filter(|s| s.state != SourceState::NotRunning)
            .collect()
    }

    /// `search` of the view.
    #[allow(clippy::too_many_arguments)]
    pub fn search<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        query: &str,
        next: Option<&str>,
        max: u32,
        ctx: &Ctx<'_>,
    ) -> (Result<Hits, String>, Waits) {
        self.asked();
        self.wanted = Wanted::default();
        let max = (max as usize).clamp(1, query::MAX_LIMIT);
        let q = parse_query(query, ctx.now_ms, ctx.local);
        if next.is_none() {
            self.refresh_others(api);
        }
        if q.is_empty() {
            return self.panes(api, host, next, max);
        }
        let listed = Self::listed(api);
        let mut notes = Vec::new();
        let sources: Vec<String> = if q.on.is_empty() {
            listed.iter().map(|s| s.id.clone()).collect()
        } else {
            let mut v = Vec::new();
            for o in &q.on {
                let found = match o {
                    On::Here => Some(remote::LOCAL.to_owned()),
                    On::Service => listed
                        .iter()
                        .any(|s| s.id == remote::SERVICE)
                        .then(|| remote::SERVICE.to_owned()),
                    On::Host(a) => listed
                        .iter()
                        .find(|s| alias_of(&s.id).is_some_and(|x| x.eq_ignore_ascii_case(a)))
                        .map(|s| s.id.clone()),
                };
                match found {
                    Some(id) if !v.contains(&id) => v.push(id),
                    Some(_) => {}
                    None => notes.push(format!(
                        "No computer called {} is listed.",
                        query::clean_chars(
                            match o {
                                On::Host(a) => a,
                                On::Here => "here",
                                On::Service => "service",
                            },
                            64
                        )
                    )),
                }
            }
            v
        };
        if sources.is_empty() {
            return (
                Ok(Hits {
                    hits: Vec::new(),
                    next: None,
                    note: (!notes.is_empty()).then(|| notes.join(" ")),
                    pending: false,
                }),
                Waits::default(),
            );
        }
        let page = api.search(host, &sources, &q.filter, next, max);
        let mut waits = Waits::default();
        for (id, st) in &page.parts {
            let title = listed
                .iter()
                .find(|s| s.id == *id)
                .map_or_else(|| id.clone(), |s| s.title.clone());
            match st {
                PartState::Loading => {
                    if id == remote::LOCAL {
                        waits.local = true;
                    } else {
                        waits.other = true;
                    }
                    notes.push(format!("{title}: still loading."));
                }
                PartState::Failed(s) => notes.push(s.clone()),
                PartState::Done => {}
            }
        }
        if let Some(n) = &page.note {
            notes.push(n.clone());
        }
        let hits = page
            .rows
            .iter()
            .map(|(log, r)| {
                let mut h = query::hit(&pane_id(log, &r.run, r.pane), r);
                h.detail = Some(where_of(r));
                h.excerpt = r.excerpt.clone().or_else(|| {
                    r.cwd
                        .as_deref()
                        .map(|c| crate::describe::folder(c).to_owned())
                });
                if log != remote::LOCAL && h.badges.len() < 4 {
                    h.badges.push(log_badge(log));
                }
                h
            })
            .collect();
        (
            Ok(Hits {
                hits,
                next: page.next,
                note: (!notes.is_empty()).then(|| notes.join(" ")),
                pending: page.pending,
            }),
            waits,
        )
    }

    /// The empty query: panes, hosts, the hit that adds one.
    fn panes<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        next: Option<&str>,
        max: usize,
    ) -> (Result<Hits, String>, Waits) {
        let listed = Self::listed(api);
        let mut waits = Waits::default();
        let mut notes = vec![NOTE_EMPTY.to_owned()];
        let mut panes: Vec<(String, query::PaneSummary)> = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for s in &listed {
            if matches!(s.state, SourceState::Failed(_)) && alias_of(&s.id).is_some() {
                // Said in its own hit.
                continue;
            }
            match api.panes(host, &s.id, None, None) {
                Got::Loading => {
                    if s.id == remote::LOCAL {
                        waits.local = true;
                    } else {
                        waits.other = true;
                    }
                    if alias_of(&s.id).is_none() {
                        notes.push(format!("{}: still loading.", s.title));
                    }
                }
                Got::Ready(Ok(v)) => {
                    counts.insert(s.id.clone(), v.len());
                    panes.extend(v.into_iter().map(|p| (s.id.clone(), p)));
                }
                Got::Ready(Err(e)) => {
                    // A session service that is not running has nothing
                    // to read: no sentence (it is known only once asked).
                    let not_running = api
                        .sources()
                        .iter()
                        .any(|x| x.id == s.id && x.state == SourceState::NotRunning);
                    if alias_of(&s.id).is_none() && !not_running {
                        notes.push(e);
                    }
                }
            }
        }
        // Which panes run a command now.
        let ids: Vec<String> = listed.iter().map(|s| s.id.clone()).collect();
        let running_filter = Filter {
            running: true,
            ..Filter::default()
        };
        let running: BTreeSet<(String, String, u64)> = if ids.is_empty() {
            BTreeSet::new()
        } else {
            let p = api.search(host, &ids, &running_filter, None, query::MAX_LIMIT);
            p.rows
                .iter()
                .map(|(l, r)| (l.clone(), r.run.clone(), r.pane))
                .collect()
        };
        panes.sort_by(|a, b| b.1.last.cmp(&a.1.last).then(a.1.pane.cmp(&b.1.pane)));
        let mut all: Vec<Hit> = panes
            .iter()
            .map(|(log, p)| {
                let mut badges = Vec::new();
                if running.contains(&(log.clone(), p.run.clone(), p.pane)) {
                    badges.push("running".to_owned());
                }
                badges.push(log_badge(log));
                let mut detail = plural(p.count, "command", "commands");
                if p.session_name.is_some() {
                    for (label, v) in [("window", &p.window_title), ("tab", &p.tab_title)] {
                        if let Some(v) = v {
                            detail.push_str(&format!(" \u{b7} {label} {v}"));
                        }
                    }
                }
                if let Some(h) = &p.host {
                    detail.push_str(&format!(" \u{b7} host {h}"));
                }
                Hit {
                    source: pane_id(log, &p.run, p.pane),
                    block: None,
                    title: place_title(
                        p.session_name.as_deref(),
                        p.window_title.as_deref(),
                        p.tab_title.as_deref(),
                        p.pane,
                        log,
                    ),
                    detail: Some(detail),
                    excerpt: None,
                    badges,
                    tone: if running.contains(&(log.clone(), p.run.clone(), p.pane)) {
                        Tone::Accent
                    } else {
                        Tone::Normal
                    },
                    at: Some(p.last),
                }
            })
            .collect();
        for s in &listed {
            let Some(alias) = alias_of(&s.id) else {
                continue;
            };
            let (detail, tone) = match &s.state {
                SourceState::Connecting => ("Connecting\u{2026}".to_owned(), Tone::Normal),
                SourceState::Ready | SourceState::NotRunning => (
                    counts.get(&s.id).map_or_else(
                        || "Connecting\u{2026}".to_owned(),
                        |n| plural(*n as u64, "pane", "panes"),
                    ),
                    Tone::Normal,
                ),
                SourceState::KeyChanged(w) => (w.clone(), Tone::Warning),
                SourceState::Failed(w) => (w.clone(), Tone::Error),
            };
            all.push(Hit {
                source: Source::Host(alias.to_owned()).id(),
                block: None,
                title: s.title.clone(),
                detail: Some(detail),
                excerpt: s.machine.clone(),
                badges: vec!["computer".to_owned()],
                tone,
                at: None,
            });
        }
        all.push(Hit {
            source: ADD_HOST.to_owned(),
            block: None,
            title: ADD_HOST_TITLE.to_owned(),
            detail: Some(remote::HOST_NOTE.to_owned()),
            ..Hit::default()
        });
        let from = next
            .and_then(|n| n.strip_prefix('p'))
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0)
            .min(all.len());
        let end = (from + max).min(all.len());
        let hits = all[from..end].to_vec();
        (
            Ok(Hits {
                hits,
                next: (end < all.len()).then(|| format!("p{end}")),
                note: (from == 0).then(|| notes.join(" ")),
                pending: waits.local || waits.other,
            }),
            waits,
        )
    }

    // ----------------------------------------------------- timeline

    /// `timeline` of the view.
    #[allow(clippy::too_many_arguments)]
    pub fn timeline<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        source: &str,
        anchor: Option<&str>,
        direction: Direction,
        max: u32,
        ctx: &Ctx<'_>,
    ) -> (Result<Page, String>, Waits) {
        self.asked();
        let Some(src) = Source::parse(source) else {
            return (Err(BAD_SOURCE.to_owned()), Waits::default());
        };
        let (log, run, pane) = match src {
            Source::Pane { log, run, pane } => (log, run, pane),
            Source::Host(alias) => return (Ok(host_page(api, &alias)), Waits::default()),
            Source::AddHost => return (Ok(add_host_page()), Waits::default()),
        };
        if anchor.is_none() || direction == Direction::Around {
            self.refresh_others(api);
        }
        let max = (max as usize).clamp(1, query::MAX_AROUND);
        let (at, before, after) = match (anchor, direction) {
            (None, _) => (query::At::Newest, max - 1, 0),
            (Some(a), Direction::Around) => (query::At::Row(a.to_owned()), max / 2, max / 2),
            (Some(a), Direction::Older) => (query::At::Row(a.to_owned()), max, 0),
            (Some(a), Direction::Newer) => (query::At::Row(a.to_owned()), 0, max),
        };
        let mut waits = Waits::default();
        let local = log == remote::LOCAL;
        let tl = match api.timeline(host, &log, &run, pane, &at, before, after) {
            Got::Loading => {
                if local {
                    waits.local = true;
                } else {
                    waits.other = true;
                }
                return (
                    Ok(Page {
                        title: place_title(None, None, None, pane, &log),
                        blocks: Vec::new(),
                        older: false,
                        newer: false,
                        note: None,
                        pending: true,
                    }),
                    waits,
                );
            }
            Got::Ready(Err(e)) => return (Err(e), waits),
            Got::Ready(Ok(t)) => t,
        };
        let mut rows = tl.rows;
        let mut older = tl.prev.is_some();
        let mut newer = tl.next.is_some();
        if let Some(a) = anchor {
            match direction {
                Direction::Older => {
                    if rows.last().is_some_and(|r| r.id == a) {
                        rows.pop();
                    } else {
                        newer = true;
                    }
                }
                Direction::Newer => {
                    if rows.first().is_some_and(|r| r.id == a) {
                        rows.remove(0);
                    } else {
                        older = true;
                    }
                }
                Direction::Around => {}
            }
        }
        let title = rows
            .iter()
            .rev()
            .find(|r| matches!(r.kind, RowKind::Command | RowKind::Running))
            .map_or_else(
                || place_title(None, None, None, pane, &log),
                |r| {
                    place_title(
                        r.session_name.as_deref(),
                        r.window_title.as_deref(),
                        r.tab_title.as_deref(),
                        pane,
                        &log,
                    )
                },
            );
        // Bodies in the order the page's budget counts them.
        let n = rows.len();
        let order: Vec<usize> = match (anchor, direction) {
            (_, Direction::Older) | (None, _) => (0..n).rev().collect(),
            (_, Direction::Newer) => (0..n).collect(),
            (Some(a), Direction::Around) => {
                let at = rows.iter().position(|r| r.id == a).unwrap_or(0);
                let mut v = vec![at];
                for d in 1..n {
                    if at + d < n {
                        v.push(at + d);
                    }
                    if d <= at {
                        v.push(at - d);
                    }
                }
                v
            }
        };
        let mut bodies: Vec<Option<Body>> = vec![None; n];
        let mut used = 0usize;
        let mut out = 0usize;
        let mut wanted = Vec::new();
        let mut loading_output = false;
        for i in order {
            let r = &rows[i];
            let body = match r.kind {
                RowKind::Session | RowKind::Gap => Body::Lines(Vec::new()),
                RowKind::Running => {
                    if local {
                        match (ctx.running)(&run, pane, r.cmd) {
                            Some(ev) => body_of(&ev),
                            None => Body::Missing(STILL_RUNNING.to_owned()),
                        }
                    } else {
                        Body::Missing(STILL_RUNNING.to_owned())
                    }
                }
                RowKind::Command => match &r.out {
                    None if r.state.as_deref() == Some("lost") => {
                        Body::Missing(END_LOST.to_owned())
                    }
                    None => Body::Missing(query::OutErr::NoneStored("off".into()).sentence()),
                    Some(o) if o.state != "stored" => {
                        Body::Missing(query::OutErr::NoneStored(o.state.clone()).sentence())
                    }
                    Some(_) if used >= PAGE_BODIES => Body::Missing(NOT_SHOWN.to_owned()),
                    Some(_) => {
                        let k = (log.clone(), r.id.clone());
                        let going = self.kept.get(&k).is_none_or(|g| g.state == Fetch::Going);
                        if going && self.step(api, host, &k, out < FETCHES_OUT) == Step::Out {
                            out += 1;
                        }
                        match self.kept.get(&k).map(|g| (&g.state, g)) {
                            Some((Fetch::Done, g)) => body_of(&g.events),
                            Some((Fetch::Failed(s), _)) => Body::Missing(s.clone()),
                            Some((Fetch::TooLong, _)) => Body::Missing(TOO_LONG.to_owned()),
                            Some((Fetch::Going, _)) | None => {
                                wanted.push(k);
                                loading_output = true;
                                Body::Missing(LOADING_OUTPUT.to_owned())
                            }
                        }
                    }
                },
            };
            let size = body_size(&body);
            let body = if matches!(body, Body::Output(_)) && used + size > PAGE_BODIES {
                Body::Missing(NOT_SHOWN.to_owned())
            } else {
                used += size;
                body
            };
            bodies[i] = Some(body);
        }
        if loading_output {
            if local {
                waits.local = true;
            } else {
                waits.other = true;
            }
        }
        self.wanted = Wanted { rows: wanted };
        let blocks = rows
            .iter()
            .zip(bodies)
            .map(|(r, b)| query::block(r, b.unwrap_or(Body::Lines(Vec::new()))))
            .collect();
        (
            Ok(Page {
                title,
                blocks,
                older,
                newer,
                note: None,
                pending: loading_output,
            }),
            waits,
        )
    }

    // ------------------------------------------------------ details

    /// `details` of the view.
    pub fn details<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        source: &str,
        block: &str,
    ) -> (Result<BlockDetails, String>, Waits) {
        self.asked();
        let Some(src) = Source::parse(source) else {
            return (Err(BAD_SOURCE.to_owned()), Waits::default());
        };
        let log = match src {
            Source::Pane { log, .. } => log,
            Source::Host(alias) => return (host_details(api, &alias), Waits::default()),
            Source::AddHost => {
                return (
                    Ok(BlockDetails {
                        title: "Read another computer's audit log".to_owned(),
                        fields: vec![(
                            "What it reads".to_owned(),
                            FieldValue::Text(remote::HOST_NOTE.to_owned()),
                        )],
                        actions: vec![(action::ADD.to_owned(), "Add a host\u{2026}".to_owned())],
                    }),
                    Waits::default(),
                );
            }
        };
        let dv = match api.details(host, &log, block) {
            Got::Loading => {
                let waits = if log == remote::LOCAL {
                    Waits {
                        local: true,
                        other: false,
                    }
                } else {
                    Waits {
                        local: false,
                        other: true,
                    }
                };
                return (Err(DETAILS_LOADING.to_owned()), waits);
            }
            Got::Ready(Err(e)) => return (Err(e), Waits::default()),
            Got::Ready(Ok(d)) => d,
        };
        let mut fields = dv.fields.clone();
        for (label, v) in &mut fields {
            if label == "Record" {
                *v = FieldValue::Text(format!("number {} in its log. {}", dv.seq, dv.verdict_text));
            }
        }
        let r = &dv.row;
        let mut actions = vec![(
            action::PANE.to_owned(),
            "Show this pane's history".to_owned(),
        )];
        for (id, label, has) in [
            (action::FOLDER, "Search this folder", r.cwd.is_some()),
            (action::HOST, "Search this host", r.host.is_some()),
            (
                action::SESSION,
                "Search this session",
                r.session_name.is_some(),
            ),
            (action::USER, "Search this account", r.user.is_some()),
        ] {
            if has {
                actions.push((id.to_owned(), label.to_owned()));
            }
        }
        if key_changed(api, &log) {
            actions.push((
                action::ACCEPT.to_owned(),
                "Accept the new audit key".to_owned(),
            ));
        }
        let title = r
            .command
            .as_deref()
            .map_or_else(|| "A command".to_owned(), |c| query::clean_chars(c, 128));
        (
            Ok(BlockDetails {
                title,
                fields,
                actions,
            }),
            Waits::default(),
        )
    }

    /// `on-view-action` of the view: what the service does.
    pub fn action<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        source: &str,
        block: &str,
        act: &str,
    ) -> Result<Act, String> {
        self.asked();
        let src = Source::parse(source).ok_or_else(|| BAD_SOURCE.to_owned())?;
        let unknown = || "This action is not known.".to_owned();
        match src {
            Source::AddHost if act == action::ADD => Ok(Act::AddForm),
            Source::Host(a) if act == action::REMOVE => Ok(Act::Remove(a)),
            Source::Host(a) if act == action::ACCEPT => Ok(Act::Accept(a)),
            Source::AddHost | Source::Host(_) => Err(unknown()),
            Source::Pane { log, .. } => {
                if act == action::PANE {
                    return Ok(Act::Open(ViewStart::Timeline(
                        source.to_owned(),
                        Some(block.to_owned()),
                    )));
                }
                if act == action::ACCEPT {
                    return alias_of(&log)
                        .map(|a| Act::Accept(a.to_owned()))
                        .ok_or_else(unknown);
                }
                let dv = match api.details(host, &log, block) {
                    Got::Loading => return Err(DETAILS_LOADING.to_owned()),
                    Got::Ready(r) => r?,
                };
                let r = &dv.row;
                let word = match act {
                    action::FOLDER => r.cwd.as_deref().map(quoted),
                    action::HOST => r.host.as_deref().map(|h| format!("host:{}", quoted(h))),
                    action::SESSION => r
                        .session_name
                        .as_deref()
                        .map(|s| format!("session:{}", quoted(s))),
                    action::USER => r.user.as_deref().map(|u| format!("user:{}", quoted(u))),
                    _ => return Err(unknown()),
                };
                word.map(|w| Act::Open(ViewStart::Search(w)))
                    .ok_or_else(|| "This command has no such fact.".to_owned())
            }
        }
    }
}

fn key_changed(api: &QueryApi, log: &str) -> bool {
    api.sources()
        .iter()
        .any(|s| s.id == log && matches!(s.state, SourceState::KeyChanged(_)))
}

fn state_words(s: &SourceInfo) -> String {
    match &s.state {
        SourceState::Connecting => "Connecting\u{2026}".to_owned(),
        SourceState::Ready => "Its log can be read.".to_owned(),
        SourceState::NotRunning => "It is not running.".to_owned(),
        SourceState::KeyChanged(w) | SourceState::Failed(w) => w.clone(),
    }
}

/// A host's own page: one block with its state.
fn host_page(api: &QueryApi, alias: &str) -> Page {
    let id = Source::Host(alias.to_owned()).id();
    let info = api.sources().into_iter().find(|s| s.id == id);
    let (title, lines, tone) = match &info {
        Some(s) => (
            s.title.clone(),
            vec![
                state_words(s),
                remote::HOST_NOTE.to_owned(),
                "Press Enter for what you can do.".to_owned(),
            ],
            match s.state {
                SourceState::Failed(_) => Tone::Error,
                SourceState::KeyChanged(_) => Tone::Warning,
                _ => Tone::Normal,
            },
        ),
        None => (
            query::clean_chars(alias, 64),
            vec!["This computer is not listed any more.".to_owned()],
            Tone::Normal,
        ),
    };
    Page {
        title: title.clone(),
        blocks: vec![crabitty_plugin_rpc::views::Block {
            id: PAGE_BLOCK.to_owned(),
            command: title,
            detail: info.as_ref().and_then(|s| s.machine.clone()),
            badges: vec!["computer".to_owned()],
            tone,
            started: None,
            ended: None,
            exit: None,
            body: Body::Lines(lines),
        }],
        older: false,
        newer: false,
        note: None,
        pending: false,
    }
}

fn add_host_page() -> Page {
    let title = "Read another computer's audit log".to_owned();
    Page {
        title: title.clone(),
        blocks: vec![crabitty_plugin_rpc::views::Block {
            id: PAGE_BLOCK.to_owned(),
            command: title,
            detail: None,
            badges: Vec::new(),
            tone: Tone::Normal,
            started: None,
            ended: None,
            exit: None,
            body: Body::Lines(vec![
                "Press Enter, then 1, and type the computer's SSH alias.".to_owned(),
                remote::HOST_NOTE.to_owned(),
            ]),
        }],
        older: false,
        newer: false,
        note: None,
        pending: false,
    }
}

fn host_details(api: &QueryApi, alias: &str) -> Result<BlockDetails, String> {
    let id = Source::Host(alias.to_owned()).id();
    let s = api
        .sources()
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "This computer is not listed any more.".to_owned())?;
    let mut fields = vec![("State".to_owned(), FieldValue::Text(state_words(&s)))];
    if let Some(m) = &s.machine {
        fields.push(("Machine".to_owned(), FieldValue::Text(m.clone())));
    }
    fields.push((
        "Note".to_owned(),
        FieldValue::Text(remote::HOST_NOTE.to_owned()),
    ));
    let mut actions = vec![(
        action::REMOVE.to_owned(),
        "Stop reading this computer".to_owned(),
    )];
    if matches!(s.state, SourceState::KeyChanged(_)) {
        actions.push((
            action::ACCEPT.to_owned(),
            "Accept the new audit key".to_owned(),
        ));
    }
    Ok(BlockDetails {
        title: s.title,
        fields,
        actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_keep_quoted_spaces() {
        let p: Vec<String> = parts("a \"b c\" host:\"my box\"  \"\" d\"")
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(p, ["a", "b c", "host:my box", "d"]);
    }

    #[test]
    fn source_ids_round_trip_and_refuse() {
        for id in [
            "local|00000000000000aa|3",
            "service||12",
            "host:prox-1|00000000000000aa|0",
            "host:prox",
            "add-host",
        ] {
            assert_eq!(
                Source::parse(id).map(|s| s.id()).as_deref(),
                Some(id),
                "{id}"
            );
        }
        for bad in [
            "",
            "local|00000000000000AA|3",
            "local|aa|3",
            "local|00000000000000aa|",
            "local|00000000000000aa|3|4",
            "other|00000000000000aa|3",
            "host:-x|00000000000000aa|3",
            "host:a b",
            "local",
            "local|00000000000000aa|-3",
        ] {
            assert_eq!(Source::parse(bad), None, "{bad}");
        }
        assert_eq!(Source::parse(&"x".repeat(300)), None);
    }

    #[test]
    fn a_body_takes_the_width_at_the_start() {
        let b = body_of(&[
            OutEvent::Resize {
                cols: 120,
                rows: 30,
            },
            OutEvent::Data {
                ms: 0,
                bytes: b"a".to_vec(),
            },
            OutEvent::Resize { cols: 40, rows: 30 },
        ]);
        let Body::Output(o) = b else { panic!() };
        assert_eq!((o.cols, o.bytes.as_slice()), (120, &b"a"[..]));
    }
}
