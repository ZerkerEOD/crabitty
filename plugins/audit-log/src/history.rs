//! The history tab (plugins spec 32): the view `history`'s questions
//! answered from [`QueryApi`], and the words of its query line.
//!
//! - Sources of the view are panes: `<source>|<run>|<pane>`, where
//!   `<source>` is a log ([`remote::LOCAL`], [`remote::SERVICE`] or
//!   `host:<alias>`); a block is a row id of that log. Two more sources are
//!   pages of their own: a host (`host:<alias>`) and [`ADD_HOST`].
//! - An empty query lists what a search will read, the panes with history,
//!   then the hosts, then
//!   "Read another computer's audit log…". Words search commands.
//! - A timeline is a pane's commands, oldest first, each with its stored
//!   output, fetched page by page and shown once read to its end.
//! - Every call returns at once: what is not there yet is `pending` (or a
//!   "Loading output…" body), and the service invalidates the view when
//!   answers arrive ([`History::continue_fetches`]).
//! - Which computers a search reads ([`crate::scope`]): the tab keeps two
//!   switches (their defaults from the settings), the chosen marked
//!   computers and the ones left out ([`Tab`]); the first hit of a search
//!   says what is searched, and Enter on it opens a page of its own
//!   ([`SCOPE`]) whose lines change it.
//!
//! Nothing here undoes redaction: command lines and output are shown as
//! stored; other logs' text was cleaned by [`QueryApi`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crabitty_plugin_rpc::hosts::ReachKind;
use crabitty_plugin_rpc::views::{
    Block, BlockDetails, Body, Direction, FieldValue, Hit, Hits, Output, OutputTail, Page, Tone,
    ViewStart,
};

use crate::clock::{self, LocalTime};
use crate::directory::{DirHost, Directory};
use crate::query::{self, ExitFilter, Filter, OutEvent, Row, RowKind};
use crate::remote::{self, Got, PartState, QueryApi, Reach, SourceInfo, SourceState};
use crate::scope::{self, Choice, LocalSource, Scope, Selector, SourceWord, Switches, Words};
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
pub const NOTE_EMPTY: &str = "Type to search. Narrow with host:, user:, exit:fail, elevated, running, out:text, since:2h, on:group:name, on:remote.";
/// The source of the first hit of a search and of the page it opens: what
/// is searched.
pub const SCOPE: &str = "scope";
/// The Details field of an entry under another command: that command's
/// line.
pub const RAN_INSIDE: &str = "Ran inside";
/// Its value when the line of that command was not kept.
pub const ANOTHER_COMMAND: &str = "A command whose line was not kept";
/// The title of the page [`SCOPE`] opens.
pub const SCOPE_PAGE_TITLE: &str = "What is searched";
/// The detail of the first hit of a search.
pub const SCOPE_DETAIL: &str = "Press Enter to change what is searched.";
/// What a page of lines says about them.
pub const PRESS_ENTER: &str = "Press Enter for what you can do.";
/// After "Searching this computer." when the remote switch waits for a
/// choice.
pub const NO_CHOICE_YET: &str = "Remote systems are on, but no computers are chosen yet.";
/// The first hit when nothing at all is read.
pub const NOTHING_SEARCHED: &str = "Nothing is searched.";
/// The first hit of the empty query when a search would read nothing.
pub const READS_NOTHING: &str = "A search reads nothing.";
/// The same while remote systems wait for a choice and this computer is
/// off.
pub const READS_NOTHING_NO_CHOICE: &str =
    "A search reads nothing: Search this computer is off and no marked computers are chosen yet.";
/// The first hit when this computer is off and remote systems wait for a
/// choice.
pub const NOTHING_NO_CHOICE: &str =
    "Nothing is searched: Search this computer is off and no marked computers are chosen yet.";
/// How a host is included for good (after a sentence about one search).
pub const NOTE_EVERY_TIME: &str =
    "To include it every time, open SSH: Manage hosts and switch on Include in history search.";
/// How the line of the choice of the page [`SCOPE`] is used.
pub const HOW_TO_CHOOSE: &str = "Press Enter on a group, a tag or a computer below to choose.";
/// Marked computers whose own lines the page [`SCOPE`] lists at most.
pub const MAX_LISTED_HOSTS: usize = 1024;
/// Folded hits remembered for their details at most.
pub const MAX_FOLDED: usize = 4096;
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
    /// A switch of the page [`super::SCOPE`]: turn on.
    pub const ON: &str = "on";
    /// A switch: turn off.
    pub const OFF: &str = "off";
    /// A group or a tag: search its marked computers.
    pub const SEARCH_THESE: &str = "search";
    /// A marked computer: include it in this search.
    pub const INCLUDE: &str = "include";
    /// A marked computer: leave it out of this search.
    pub const LEAVE: &str = "leave";
    /// A marked computer: search only it.
    pub const ONLY: &str = "only";
    /// A marked computer that could not be read: contact it again.
    pub const RETRY: &str = "retry";
    /// A marked computer that needs sign-in: the person's own sign-in.
    pub const SIGN_IN: &str = "signin";
}

/// Block ids of the page [`SCOPE`]; a group's is `g:<name>`, a tag's
/// `t:<tag>`, a computer's `h:<alias>`.
pub mod line {
    /// "Search this computer".
    pub const LOCAL: &str = "local";
    /// "Search remote systems".
    pub const REMOTE: &str = "remote";
    /// The choice of marked computers.
    pub const CHOICE: &str = "choice";
    /// A sentence about the host list.
    pub const NOTE: &str = "note";
    /// A group's prefix.
    pub const GROUP: &str = "g:";
    /// A tag's prefix.
    pub const TAG: &str = "t:";
    /// A computer's prefix.
    pub const HOST: &str = "h:";
}

/// "This reads {host} for this search. To include it every time, …": an
/// `on:<alias>` word that names a computer not marked in the SSH Manager.
pub fn note_one_search(host: &str) -> String {
    format!(
        "This reads {} for this search. {NOTE_EVERY_TIME}",
        query::clean(host, remote::MAX_ALIAS)
    )
}

// ------------------------------------------------------------ the words

/// A query line read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// What every log is asked.
    pub filter: Filter,
    /// Which computers it names (`on:`, `skip:`; [`scope::take_words`]).
    pub words: Words,
}

impl Query {
    /// Whether it asks for anything (an empty query lists panes).
    pub fn is_empty(&self) -> bool {
        self.filter == Filter::default() && self.words.is_empty()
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
    let (words, rest) = scope::take_words(parts(q));
    for (p, quote) in rest {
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
                    "via" => {
                        f.via = Some(v.to_owned());
                        true
                    }
                    "group" => {
                        f.group = Some(v.to_owned());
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
        words,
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
    /// What is searched ([`SCOPE`]).
    Scope,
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
        if id == SCOPE {
            return Some(Self::Scope);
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
            Self::Scope => SCOPE.to_owned(),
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
        remote::SERVICE => "session daemon".to_owned(),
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

/// A command found in `log` as a hit: where it came from first ("{alias}"
/// for a host's own log, "{alias} via ssh" for a row this terminal
/// recorded over its ssh connection, both for a row of this computer
/// folded into the host's own), then the row's own badges, at most four.
pub fn row_hit(log: &str, r: &Row, folded: bool) -> Hit {
    let mut h = query::hit(&pane_id(log, &r.run, r.pane), r);
    h.detail = Some(where_of(r));
    h.excerpt = r.excerpt.clone().or_else(|| {
        r.cwd
            .as_deref()
            .map(|c| crate::describe::folder(c).to_owned())
    });
    let mut badges = Vec::new();
    match alias_of(log) {
        Some(a) => {
            if folded {
                badges.push(crate::pager::via_badge(a));
            }
            badges.push(log_badge(log));
        }
        None => {
            if log != remote::LOCAL {
                badges.push(log_badge(log));
            }
            if let Some(v) = &r.via {
                badges.push(crate::pager::via_badge(&v.alias));
            }
        }
    }
    badges.append(&mut h.badges);
    badges.truncate(4);
    h.badges = badges;
    h
}

// ------------------------------------------------- what is searched

/// What the tab keeps for its searches: the two switches, the chosen
/// marked computers, the ones left out. Made at the tab's first search
/// with the settings' defaults; lost when the tab closes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tab {
    /// "Search this computer" and "Search remote systems".
    pub switches: Switches,
    /// The marked computers chosen for the remote switch.
    pub choice: Choice,
    /// Marked computers left out of the searches (aliases).
    pub left_out: BTreeSet<String>,
}

/// The `settings.get-all` pairs (none when the host gives none).
fn setting_pairs<H: Host + ?Sized>(host: &mut H) -> Vec<(String, String)> {
    let Ok(b) = host.call("settings.get-all", &[]) else {
        return Vec::new();
    };
    let mut r = crabitty_plugin_rpc::value::Reader::new(&b);
    if !r.result_tag().unwrap_or(false) {
        return Vec::new();
    }
    crate::wit::decode_key_values(&mut r).unwrap_or_default()
}

fn shown(s: &str) -> String {
    query::clean(s, scope::MAX_VALUE)
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The remote switch is on and waits for a choice (no word chooses).
fn waits_for_choice(words: &Words, tab: &Tab) -> bool {
    words.sources.is_empty()
        && words.selectors.is_empty()
        && tab.switches.remote
        && tab.choice == Choice::Nothing
}

/// What the first hit of a search says is searched.
pub fn scope_title(words: &Words, tab: &Tab, scope: &Scope) -> String {
    title_of(words, tab, scope, false)
}

/// What the first hit of the empty query says a search will read.
pub fn scope_title_ahead(tab: &Tab, scope: &Scope) -> String {
    title_of(&Words::default(), tab, scope, true)
}

fn title_of(words: &Words, tab: &Tab, scope: &Scope, ahead: bool) -> String {
    let here = scope.local.contains(&LocalSource::Here);
    let service = scope.local.contains(&LocalSource::Service);
    let local = match (here, service) {
        (true, true) => Some("this computer".to_owned()),
        (true, false) => Some("this window's log".to_owned()),
        (false, true) => Some("the session daemon's log".to_owned()),
        (false, false) => None,
    };
    let place = if !words.sources.is_empty() {
        None
    } else if words.selectors.len() == 1 {
        Some(match &words.selectors[0] {
            Selector::Group(g) => format!("in {}", shown(g)),
            Selector::Tag(t) => format!("tagged {}", shown(t)),
            Selector::Env(e) => format!("in the environment {}", shown(e)),
        })
    } else if words.selectors.is_empty() {
        match &tab.choice {
            Choice::Group(g) => Some(format!("in {}", shown(g))),
            Choice::Tag(t) => Some(format!("tagged {}", shown(t))),
            Choice::Nothing | Choice::Hosts(_) => None,
        }
    } else {
        None
    };
    let noun = if words
        .sources
        .iter()
        .any(|s| matches!(s, SourceWord::Host(_)))
    {
        ("computer", "computers")
    } else {
        ("marked computer", "marked computers")
    };
    let n = scope.remote.len();
    let count = || plural(n as u64, noun.0, noun.1);
    let remote = match (n, place) {
        (0, _) => None,
        (_, Some(p)) => Some(format!("{} {p}", count())),
        (1, None) => Some(query::clean(&scope.remote[0], remote::MAX_ALIAS)),
        (_, None) => Some(count()),
    };
    let waiting = waits_for_choice(words, tab);
    let verb = if ahead { "A search reads" } else { "Searching" };
    match (local, remote) {
        (Some(l), Some(r)) => format!("{verb} {l} and {r}."),
        (Some(l), None) if waiting => format!("{verb} {l}. {NO_CHOICE_YET}"),
        (Some(l), None) => format!("{verb} {l}."),
        (None, Some(r)) => format!("{verb} {r} only."),
        (None, None) if waiting && ahead => READS_NOTHING_NO_CHOICE.to_owned(),
        (None, None) if waiting => NOTHING_NO_CHOICE.to_owned(),
        (None, None) if ahead => READS_NOTHING.to_owned(),
        (None, None) => NOTHING_SEARCHED.to_owned(),
    }
}

/// The first hit of a search: what is searched, "Press Enter to change
/// what is searched.", then the summary of the remote computers (when the
/// search reads some).
pub fn scope_hit(words: &Words, tab: &Tab, scope: &Scope, summary: Option<&str>) -> Hit {
    line_hit(scope_title(words, tab, scope), words, tab, summary)
}

/// The first hit of the empty query: what a search will read (nothing was
/// contacted, so no summary), "Press Enter to change what is searched."
pub fn scope_hit_ahead(tab: &Tab, scope: &Scope) -> Hit {
    line_hit(scope_title_ahead(tab, scope), &Words::default(), tab, None)
}

fn line_hit(title: String, words: &Words, tab: &Tab, summary: Option<&str>) -> Hit {
    Hit {
        source: SCOPE.to_owned(),
        // The page opens at its first line, with that line selected (a
        // page opened without a line shows its last one selected, which is
        // right for a pane's commands and wrong for a list of switches).
        block: Some(line::LOCAL.to_owned()),
        title,
        detail: Some(match summary {
            Some(s) => format!("{SCOPE_DETAIL} {s}"),
            None => SCOPE_DETAIL.to_owned(),
        }),
        excerpt: None,
        badges: Vec::new(),
        tone: if waits_for_choice(words, tab) {
            Tone::Warning
        } else {
            Tone::Normal
        },
        at: None,
    }
}

/// How a marked computer stands for the tab's search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostState {
    /// Read by the search, and how it stands.
    In(Reach),
    /// Left out (`skip:` or the tab).
    LeftOut,
    /// Marked, but not chosen for this search.
    NotChosen,
}

/// A computer's state in words (the part after the name of its line).
pub fn state_text(state: &HostState) -> String {
    match state {
        HostState::In(Reach::Ready(n)) => plural(*n as u64, "result", "results"),
        HostState::In(Reach::Waiting) => "not read yet".to_owned(),
        HostState::In(Reach::Connecting) => "Connecting\u{2026}".to_owned(),
        HostState::In(Reach::KeyChanged(n, s)) => {
            format!("{}. {s}", plural(*n as u64, "result", "results"))
        }
        HostState::In(Reach::Failed(_, s)) => s.clone(),
        HostState::LeftOut => "left out".to_owned(),
        HostState::NotChosen => "not in this search".to_owned(),
    }
}

/// A computer's line on the page [`SCOPE`]: `[x] web1 · acme · prod: 12
/// results`, `[ ] db1 · acme: left out`, `web3 · acme: Offline: …` (no box
/// when it could not be read).
pub fn host_line(alias: &str, group: Option<&str>, env: Option<&str>, state: &HostState) -> String {
    let mut name = vec![query::clean(alias, remote::MAX_ALIAS)];
    for x in [group, env].into_iter().flatten() {
        name.push(shown(x));
    }
    let name = name.join(" \u{b7} ");
    let what = state_text(state);
    match state {
        HostState::In(Reach::Failed(..)) => format!("{name}: {what}"),
        HostState::In(_) => format!("[x] {name}: {what}"),
        HostState::LeftOut | HostState::NotChosen => format!("[ ] {name}: {what}"),
    }
}

/// The details of a computer's line: its state and facts; "Leave out of
/// this search" or "Include in this search", "Search only this computer",
/// "Try again" when it could not be read, "Sign in to {host}…" when it
/// needs sign-in (on Windows, `windows`, the sentence that only a key
/// works there in its place), "Accept the new audit key" when its key
/// changed.
pub fn marked_details(
    alias: &str,
    host: Option<&DirHost>,
    state: &HostState,
    windows: bool,
) -> BlockDetails {
    let name = query::clean(alias, remote::MAX_ALIAS);
    let text = FieldValue::Text;
    let mut fields = vec![("State".to_owned(), text(state_text(state)))];
    if let Some(h) = host {
        if let Some(g) = &h.group {
            fields.push(("Group".to_owned(), text(shown(g))));
        }
        if let Some(e) = &h.env {
            fields.push(("Environment".to_owned(), text(shown(e))));
        }
        if !h.tags.is_empty() {
            let tags: Vec<String> = h.tags.iter().map(|t| shown(t)).collect();
            fields.push(("Tags".to_owned(), text(tags.join(", "))));
        }
    }
    let mut actions = Vec::new();
    match state {
        HostState::In(_) => actions.push((
            action::LEAVE.to_owned(),
            "Leave out of this search".to_owned(),
        )),
        HostState::LeftOut | HostState::NotChosen => actions.push((
            action::INCLUDE.to_owned(),
            "Include in this search".to_owned(),
        )),
    }
    actions.push((
        action::ONLY.to_owned(),
        "Search only this computer".to_owned(),
    ));
    if let HostState::In(Reach::Failed(kind, _)) = state {
        actions.push((action::RETRY.to_owned(), "Try again".to_owned()));
        if matches!(kind, ReachKind::NeedsSignIn | ReachKind::HostKeyUnknown) {
            if windows {
                fields.push((
                    "Sign in".to_owned(),
                    text(remote::WINDOWS_KEY_ONLY.to_owned()),
                ));
            } else {
                actions.push((
                    action::SIGN_IN.to_owned(),
                    format!("Sign in to {name}\u{2026}"),
                ));
            }
        }
    }
    if matches!(state, HostState::In(Reach::KeyChanged(..))) {
        actions.push((
            action::ACCEPT.to_owned(),
            "Accept the new audit key".to_owned(),
        ));
    }
    BlockDetails {
        title: name,
        fields,
        actions,
    }
}

/// What the page [`SCOPE`] shows: the words of the tab's last search, the
/// tab, the scope they resolve to, how each remote computer of it stands,
/// and the SSH Manager's host list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeView {
    /// The scope words of the last search.
    pub words: Words,
    /// The tab's state.
    pub tab: Tab,
    /// What the last search reads.
    pub scope: Scope,
    /// How each remote computer of it stands.
    pub reach: Vec<(String, Reach)>,
    /// The host list.
    pub dir: Directory,
}

fn on_off(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn line_block(id: String, command: String, badges: Vec<String>, tone: Tone) -> Block {
    Block {
        id,
        command,
        detail: None,
        badges,
        tone,
        started: None,
        ended: None,
        exit: None,
        body: Body::Lines(Vec::new()),
    }
}

impl ScopeView {
    /// The groups (then the tags) of marked computers, in the list's
    /// order, each with how many marked computers it has.
    fn counts(&self, tags: bool) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = Vec::new();
        for h in self.dir.marked() {
            let names: Vec<&String> = if tags {
                h.tags.iter().collect()
            } else {
                h.group.iter().collect()
            };
            for n in names {
                match out.iter_mut().find(|(x, _)| same(x, n)) {
                    Some((_, c)) => *c += 1,
                    None => out.push((n.clone(), 1)),
                }
            }
        }
        out
    }

    /// The computers listed: every marked one, then the others the search
    /// reads (named by `on:<alias>`).
    fn hosts(&self) -> Vec<(String, Option<&DirHost>)> {
        let mut v: Vec<(String, Option<&DirHost>)> = self
            .dir
            .marked()
            .take(MAX_LISTED_HOSTS)
            .map(|h| (h.alias.clone(), Some(h)))
            .collect();
        for a in &self.scope.remote {
            if v.len() < MAX_LISTED_HOSTS && !v.iter().any(|(x, _)| same(x, a)) {
                v.push((a.clone(), self.dir.get(a)));
            }
        }
        v
    }

    /// How computer `alias` stands for this search.
    pub fn state_of(&self, alias: &str) -> HostState {
        if self.scope.remote.iter().any(|a| same(a, alias)) {
            let r = self
                .reach
                .iter()
                .find(|(a, _)| same(a, alias))
                .map_or(Reach::Waiting, |(_, r)| r.clone());
            return HostState::In(r);
        }
        let out = self.scope.left_out.iter().any(|a| same(a, alias))
            || self.tab.left_out.iter().any(|a| same(a, alias))
            || self.words.skip.iter().any(|a| same(a, alias));
        if out {
            HostState::LeftOut
        } else {
            HostState::NotChosen
        }
    }

    /// "group acme", "tag x", "3 chosen", "none chosen".
    fn choice_words(&self) -> String {
        match &self.tab.choice {
            Choice::Nothing => "none chosen".to_owned(),
            Choice::Group(g) => format!("group {}", shown(g)),
            Choice::Tag(t) => format!("tag {}", shown(t)),
            Choice::Hosts(s) => format!("{} chosen", s.len()),
        }
    }

    /// The page's lines, in order: the two switches, the choice, a
    /// sentence about the host list when it needs one, one line per group
    /// and per tag with marked computers, one per computer.
    pub fn blocks(&self) -> Vec<Block> {
        let accent = |on: bool| if on { Tone::Accent } else { Tone::Normal };
        let sw = self.tab.switches;
        let mut v = vec![
            line_block(
                line::LOCAL.to_owned(),
                format!("Search this computer: {}", on_off(sw.local)),
                Vec::new(),
                accent(sw.local),
            ),
            line_block(
                line::REMOTE.to_owned(),
                format!("Search remote systems: {}", on_off(sw.remote)),
                Vec::new(),
                accent(sw.remote),
            ),
            line_block(
                line::CHOICE.to_owned(),
                format!("Marked computers to search: {}", self.choice_words()),
                Vec::new(),
                Tone::Normal,
            ),
        ];
        if let Some(n) = &self.dir.note {
            v.push(line_block(
                line::NOTE.to_owned(),
                n.clone(),
                Vec::new(),
                Tone::Warning,
            ));
        } else if self.dir.marked().next().is_none() {
            v.push(line_block(
                line::NOTE.to_owned(),
                scope::NOTE_NO_MARKED.to_owned(),
                Vec::new(),
                Tone::Normal,
            ));
        }
        for (tags, prefix, badge) in [(false, line::GROUP, "group"), (true, line::TAG, "tag")] {
            for (name, n) in self.counts(tags) {
                let chosen = match &self.tab.choice {
                    Choice::Group(g) => !tags && same(g, &name),
                    Choice::Tag(t) => tags && same(t, &name),
                    _ => false,
                };
                v.push(line_block(
                    format!("{prefix}{name}"),
                    format!(
                        "{}: {}",
                        shown(&name),
                        plural(n as u64, "marked computer", "marked computers")
                    ),
                    vec![badge.to_owned()],
                    accent(chosen),
                ));
            }
        }
        for (alias, h) in self.hosts() {
            let id = format!("{}{alias}", line::HOST);
            if id.len() > MAX_ID {
                continue;
            }
            let state = self.state_of(&alias);
            let tone = match &state {
                HostState::In(Reach::Failed(
                    ReachKind::NeedsSignIn | ReachKind::HostKeyUnknown,
                    _,
                ))
                | HostState::In(Reach::KeyChanged(..)) => Tone::Warning,
                HostState::In(Reach::Failed(..)) => Tone::Error,
                _ => Tone::Normal,
            };
            v.push(line_block(
                id,
                host_line(
                    &alias,
                    h.and_then(|h| h.group.as_deref()),
                    h.and_then(|h| h.env.as_deref()),
                    &state,
                ),
                Vec::new(),
                tone,
            ));
        }
        v
    }

    /// The page: a part of [`ScopeView::blocks`] by `anchor` and
    /// `direction` (with no anchor, from the first line).
    pub fn page(&self, anchor: Option<&str>, direction: Direction, max: usize) -> Page {
        let all = self.blocks();
        let n = all.len();
        let max = max.max(1);
        let at = anchor.and_then(|a| all.iter().position(|b| b.id == a));
        let (start, end) = match (at, direction) {
            (None, _) => (0, n.min(max)),
            (Some(i), Direction::Older) => (i.saturating_sub(max), i),
            (Some(i), Direction::Newer) => ((i + 1).min(n), (i + 1 + max).min(n)),
            (Some(i), Direction::Around) => {
                let s = i.saturating_sub(max / 2);
                (s, (s + max).min(n))
            }
        };
        Page {
            title: SCOPE_PAGE_TITLE.to_owned(),
            blocks: all[start..end].to_vec(),
            older: start > 0,
            newer: end < n,
            note: Some(PRESS_ENTER.to_owned()),
            pending: false,
        }
    }

    /// The details of a line (`windows`: the system only lets a key sign
    /// in).
    pub fn details(&self, block: &str, windows: bool) -> Result<BlockDetails, String> {
        let text = |s: &str| FieldValue::Text(s.to_owned());
        let switch = |title: &str, on: bool| BlockDetails {
            title: title.to_owned(),
            fields: vec![("Now".to_owned(), text(on_off(on)))],
            actions: vec![if on {
                (action::OFF.to_owned(), "Turn off".to_owned())
            } else {
                (action::ON.to_owned(), "Turn on".to_owned())
            }],
        };
        match block {
            line::LOCAL => return Ok(switch("Search this computer", self.tab.switches.local)),
            line::REMOTE => return Ok(switch("Search remote systems", self.tab.switches.remote)),
            line::CHOICE => {
                return Ok(BlockDetails {
                    title: "Marked computers to search".to_owned(),
                    fields: vec![
                        ("Now".to_owned(), FieldValue::Text(self.choice_words())),
                        ("How to choose".to_owned(), text(HOW_TO_CHOOSE)),
                    ],
                    actions: Vec::new(),
                });
            }
            line::NOTE => {
                let n = self
                    .dir
                    .note
                    .clone()
                    .unwrap_or_else(|| scope::NOTE_NO_MARKED.to_owned());
                return Ok(BlockDetails {
                    title: "Marked computers".to_owned(),
                    fields: vec![("Note".to_owned(), FieldValue::Text(n))],
                    actions: Vec::new(),
                });
            }
            _ => {}
        }
        for (prefix, tags) in [(line::GROUP, false), (line::TAG, true)] {
            let Some(name) = block.strip_prefix(prefix) else {
                continue;
            };
            let members: Vec<String> = self
                .dir
                .marked()
                .filter(|h| {
                    if tags {
                        h.tags.iter().any(|t| same(t, name))
                    } else {
                        h.group.as_deref().is_some_and(|g| same(g, name))
                    }
                })
                .map(|h| query::clean(&h.alias, remote::MAX_ALIAS))
                .collect();
            if members.is_empty() {
                return Err(if tags {
                    scope::note_no_tag(name)
                } else {
                    scope::note_no_group(name)
                });
            }
            return Ok(BlockDetails {
                title: shown(name),
                fields: vec![(
                    "Marked computers".to_owned(),
                    FieldValue::Text(members.join(", ")),
                )],
                actions: vec![(
                    action::SEARCH_THESE.to_owned(),
                    "Search these computers".to_owned(),
                )],
            });
        }
        if let Some(alias) = block.strip_prefix(line::HOST)
            && remote::alias_ok(alias)
        {
            return Ok(marked_details(
                alias,
                self.dir.get(alias),
                &self.state_of(alias),
                windows,
            ));
        }
        Err(BAD_SOURCE.to_owned())
    }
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
    /// What the tab keeps for its searches (made at its first search).
    tab: Option<Tab>,
    /// The tab's last search with words: its line, as read, and its page
    /// size (the page [`SCOPE`] asks the same again).
    last_line: String,
    last: Query,
    last_max: usize,
    /// Hits of a host's own row with a row of this computer folded in:
    /// (source, block).
    folded: BTreeSet<(String, String)>,
    /// The last first page's query and the hit it selects first
    /// ([`History::selected_at_first`]).
    first_selected: Option<(String, Option<u32>)>,
}

impl History {
    /// A question of the view came.
    pub fn asked(&mut self) {
        self.awaiting_first = false;
        self.open = true;
    }

    /// The view closed: what was fetched goes, and so does what the tab
    /// kept (its switches, its choice, the computers left out).
    pub fn closed(&mut self) {
        self.open = false;
        self.kept.clear();
        self.order.clear();
        self.wanted = Wanted::default();
        self.tab = None;
        self.last_line.clear();
        self.last = Query::default();
        self.last_max = 0;
        self.folded.clear();
        self.first_selected = None;
    }

    /// The hit to select when the first page [`History::search`] answered
    /// for `query` is shown (`views2-guest.selected-at-first`): the first
    /// result, below the line that says what is searched, named also
    /// while no result has come (the window selects the line until one
    /// does, and for good when none does); that line (`None`) on the
    /// empty query's page. `None` too for a query whose first page was not
    /// the last one answered.
    pub fn selected_at_first(&self, query: &str) -> Option<u32> {
        self.first_selected
            .as_ref()
            .filter(|(q, _)| q == query)
            .and_then(|(_, i)| *i)
    }

    /// What the tab keeps, when it made it already.
    pub fn tab(&self) -> Option<&Tab> {
        self.tab.as_ref()
    }

    /// What the tab keeps, made now with the settings' defaults when this
    /// is its first need (`settings.get-all`: `history_search_local`,
    /// `history_search_remote`).
    pub fn tab_mut<H: Host + ?Sized>(&mut self, host: &mut H) -> &mut Tab {
        if self.tab.is_none() {
            let pairs = setting_pairs(host);
            self.tab = Some(Tab {
                switches: Switches::from_pairs(&pairs),
                ..Tab::default()
            });
        }
        self.tab.get_or_insert_with(Tab::default)
    }

    /// The scope of `words` for the tab, with the host list read again when
    /// due.
    fn resolve<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        words: &Words,
    ) -> Scope {
        api.refresh_directory(host);
        let tab = self.tab_mut(host).clone();
        let learned = api.learned_names();
        scope::resolve(
            words,
            tab.switches,
            &tab.choice,
            api.directory(),
            &learned,
            &tab.left_out,
        )
    }

    /// What the page [`SCOPE`] shows, from the tab's last search (asked
    /// again: its answers are kept, so this reads how each computer stands
    /// now).
    pub fn scope_view<H: Host + ?Sized>(&mut self, api: &mut QueryApi, host: &mut H) -> ScopeView {
        let q = self.last.clone();
        let scope = self.resolve(api, host, &q.words);
        let reach = if q.is_empty() {
            Vec::new()
        } else {
            api.search_scope(host, &scope, &q.filter, None, self.last_max.max(1))
                .reach
        };
        ScopeView {
            words: q.words,
            tab: self.tab.clone().unwrap_or_default(),
            scope,
            reach,
            dir: api.directory().clone(),
        }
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
            if next.is_none() {
                // The page of what is searched comes back here.
                self.last_line.clear();
                self.last = Query::default();
                self.last_max = 0;
                // The line that says what a search reads is selected.
                self.first_selected = Some((query.to_owned(), None));
            }
            return self.panes(api, host, next, max);
        }
        // The first page starts with the line that says what is searched.
        let first = next.is_none();
        let rows_max = if first {
            max.saturating_sub(1).max(1)
        } else {
            max
        };
        if first {
            self.last_line = query.chars().take(MAX_QUERY).collect();
            self.last = q.clone();
            self.last_max = rows_max;
        }
        let scope = self.resolve(api, host, &q.words);
        let page = api.search_scope(host, &scope, &q.filter, next, rows_max);
        let listed = api.sources();
        let mut notes = scope.notes.clone();
        for w in &q.words.sources {
            if let SourceWord::Host(a) = w
                && remote::alias_ok(a)
                && !api
                    .directory()
                    .marked()
                    .any(|h| h.alias.eq_ignore_ascii_case(a))
            {
                notes.push(note_one_search(a));
            }
        }
        if let Some(n) = &page.note {
            notes.push(n.clone());
        }
        let mut waits = Waits::default();
        for (id, st) in &page.parts {
            // A remote computer's state is on the first line and its page.
            let of_this_computer = alias_of(id).is_none();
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
                    if of_this_computer {
                        notes.push(format!("{title}: still loading."));
                    }
                }
                PartState::Failed(s) if of_this_computer => notes.push(s.clone()),
                PartState::Failed(_) | PartState::Done => {}
            }
        }
        let mut hits = Vec::with_capacity(page.rows.len() + 1);
        if first {
            let tab = self.tab.clone().unwrap_or_default();
            hits.push(scope_hit(&q.words, &tab, &scope, page.summary.as_deref()));
        }
        for (i, (log, r)) in page.rows.iter().enumerate() {
            let folded = page.folded.iter().any(|f| f.row == i);
            let h = row_hit(log, r, folded);
            if folded {
                if self.folded.len() >= MAX_FOLDED {
                    self.folded.clear();
                }
                self.folded.insert((h.source.clone(), r.id.clone()));
            }
            hits.push(h);
        }
        if first {
            // Enter opens the first result; the line that says what is
            // searched is above it, one Up away. Named also while no
            // result has come (a log still loading, a computer still
            // answering): the window selects the line until one does, and
            // keeps it selected when none ever does.
            self.first_selected = Some((query.to_owned(), Some(1)));
        }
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

    /// The empty query: what a search will read, panes, hosts, the hit
    /// that adds one.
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
        // First, what a search will read: resolved only, no computer is
        // contacted.
        let scope = self.resolve(api, host, &Words::default());
        let tab = self.tab.clone().unwrap_or_default();
        all.insert(0, scope_hit_ahead(&tab, &scope));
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
            Source::Scope => {
                let view = self.scope_view(api, host);
                let max = (max as usize).clamp(1, query::MAX_AROUND);
                return (Ok(view.page(anchor, direction, max)), Waits::default());
            }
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
            Source::Scope => {
                let view = self.scope_view(api, host);
                return (view.details(block, cfg!(windows)), Waits::default());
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
        if self.folded.contains(&(source.to_owned(), block.to_owned())) {
            fields.push((
                "Note".to_owned(),
                FieldValue::Text(remote::NOTE_ALSO_HERE.to_owned()),
            ));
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
            Source::Scope => self.scope_action(api, host, block, act),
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

    /// An action of a line of the page [`SCOPE`]: the tab changes (or a
    /// computer is contacted again, signed in to, its key accepted), then
    /// the tab's last search opens again.
    fn scope_action<H: Host + ?Sized>(
        &mut self,
        api: &mut QueryApi,
        host: &mut H,
        block: &str,
        act: &str,
    ) -> Result<Act, String> {
        let unknown = || "This action is not known.".to_owned();
        let again = Act::Open(ViewStart::Search(self.last_line.clone()));
        if block == line::LOCAL || block == line::REMOTE {
            let on = match act {
                action::ON => true,
                action::OFF => false,
                _ => return Err(unknown()),
            };
            let tab = self.tab_mut(host);
            if block == line::LOCAL {
                tab.switches.local = on;
                return Ok(again);
            }
            tab.switches.remote = on;
            // Turned on with nothing chosen: no computer is read until the
            // person says which, so the page opens again at the line of
            // the choice, with the groups, tags and computers below it.
            let asks = on && tab.choice == Choice::Nothing;
            if asks {
                api.refresh_directory(host);
                if api.directory().marked().next().is_some() {
                    return Ok(Act::Open(ViewStart::Timeline(
                        SCOPE.to_owned(),
                        Some(line::CHOICE.to_owned()),
                    )));
                }
            }
            return Ok(again);
        }
        for (prefix, tags) in [(line::GROUP, false), (line::TAG, true)] {
            let Some(name) = block.strip_prefix(prefix) else {
                continue;
            };
            if act != action::SEARCH_THESE {
                return Err(unknown());
            }
            api.refresh_directory(host);
            // The name as the list spells it, when a marked computer has it.
            let found = api.directory().marked().find_map(|h| {
                if tags {
                    h.tags.iter().find(|t| same(t, name)).cloned()
                } else {
                    h.group.clone().filter(|g| same(g, name))
                }
            });
            let Some(found) = found else {
                return Err(if tags {
                    scope::note_no_tag(name)
                } else {
                    scope::note_no_group(name)
                });
            };
            let tab = self.tab_mut(host);
            tab.choice = if tags {
                Choice::Tag(found)
            } else {
                Choice::Group(found)
            };
            tab.switches.remote = true;
            tab.left_out.clear();
            return Ok(again);
        }
        let Some(alias) = block
            .strip_prefix(line::HOST)
            .filter(|a| remote::alias_ok(a))
        else {
            return Err(BAD_SOURCE.to_owned());
        };
        match act {
            action::INCLUDE => {
                let tab = self.tab_mut(host);
                tab.left_out.retain(|a| !same(a, alias));
                tab.switches.remote = true;
                let words = self.last.words.clone();
                let now = self.resolve(api, host, &words);
                let marked = api
                    .directory()
                    .marked()
                    .find(|h| same(&h.alias, alias))
                    .map(|h| h.alias.clone());
                let tab = self.tab_mut(host);
                // A marked computer the choice does not hold: the choice
                // becomes the computers read now and this one.
                if let Some(m) = marked
                    && !now.remote.iter().any(|a| same(a, &m))
                {
                    let mut set: BTreeSet<String> = now
                        .remote
                        .iter()
                        .take(remote::MAX_SCOPE_HOSTS - 1)
                        .cloned()
                        .collect();
                    set.insert(m);
                    tab.choice = Choice::Hosts(set);
                }
            }
            action::LEAVE => {
                let tab = self.tab_mut(host);
                if tab.left_out.len() < remote::MAX_SCOPE_HOSTS {
                    tab.left_out.insert(alias.to_owned());
                }
            }
            action::ONLY => {
                let tab = self.tab_mut(host);
                tab.choice = Choice::Hosts(BTreeSet::from([alias.to_owned()]));
                tab.switches = Switches {
                    local: false,
                    remote: true,
                };
                tab.left_out.clear();
            }
            action::RETRY => api.try_again(alias),
            action::SIGN_IN => {
                if cfg!(windows) {
                    return Err(remote::WINDOWS_KEY_ONLY.to_owned());
                }
                api.sign_in(host, alias)?;
            }
            action::ACCEPT => api.accept_key(alias)?,
            _ => return Err(unknown()),
        }
        Ok(again)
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
                PRESS_ENTER.to_owned(),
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
            "scope",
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
