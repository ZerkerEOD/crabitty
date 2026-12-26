//! `history search | show | pane | panes | hosts`: the audit log's history
//! search from a command line (session-control spec "History").
//!
//! This process reads the logs itself (the history crate): the windows'
//! log of this computer from its folder, the session daemon's over its
//! `audit` channel (from its folder when the daemon does not run; the
//! daemon is never started for a search), and marked computers over ssh
//! that never asks for anything. Nothing here changes a log.
//!
//! `--json`: one object a line (`history-schema.json`), `"v":1` first.
//! Exit statuses: 0 rows found, 1 none, 2 usage, 4 nothing could be read,
//! 6 a computer could not be reached (what others gave is printed), 7
//! refused. `--of` and `-D` are refused: shared accounts and paired
//! devices do not read the audit log.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::launch::exit_code;
use crabitty_history::host;
use crabitty_history::print::{self, Console, Line};
use crabitty_history::sources::{self, Choose, Found, Reading, ReadingOptions, Remote, Service};
use crabitty_plugin_audit_log::clock::LocalTime;
use crabitty_plugin_audit_log::history as words;
use crabitty_plugin_audit_log::query::{Filter, Row, RowKind};
use crabitty_plugin_audit_log::remote::{self, Reach};
use crabitty_plugin_audit_log::scope::{self, Selector, SourceWord, Words};
use crabitty_plugin_rpc::hosts::ReachKind;

/// The schema of the JSON lines.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("history-schema.json");

/// Rows of a search when `--limit` is not given.
pub(crate) const DEFAULT_LIMIT: usize = sources::DEFAULT_ROWS;
/// The most `--limit` takes.
pub(crate) const MAX_LIMIT: usize = sources::MAX_ROWS;
/// Commands before and after the one named, for `pane`, by default.
pub(crate) const AROUND: usize = 10;
/// How long this computer's own logs may take at most.
const LOCAL_WAIT: Duration = Duration::from_secs(60);

/// When no marked computer was chosen for `--remote`.
pub(crate) const SAY_WHICH: &str = "Say which marked computers: --on group:NAME, --on tag:NAME or --on HOST. Use --on remote for every marked computer.";
/// More than one kind of choice of marked computers.
pub(crate) const ONE_AT_A_TIME: &str =
    "Choose one group, one tag or a list of computers at a time.";
/// `--no-local` with nothing else to read.
pub(crate) const NOTHING_LEFT: &str =
    "--no-local leaves nothing to read: choose marked computers with --on.";
/// `-H` with something that is not the host's sessions.
pub(crate) const ONLY_SESSIONS: &str = "With -H only the sessions of that computer are read.";
/// `--local-only` with computers to contact.
pub(crate) const LOCAL_ONLY_ALONE: &str =
    "--local-only reads this computer only: leave out --remote, --on remote and hosts.";
/// `--local-only` with `--no-local`.
pub(crate) const LOCAL_ONLY_NO_LOCAL: &str =
    "--local-only and --no-local together leave nothing to read.";
/// More rows than shown.
pub(crate) const MORE_ROWS: &str = "More commands match: raise --limit or narrow the search.";

/// The usage and help.
pub(crate) fn usage() -> String {
    format!(
        "usage: {0} history search [WORDS...] [--remote] [--no-local] [--on WHICH]...\n\
         \x20                     [--since WHEN] [--before WHEN] [--limit N] [--output-text]\n\
         \x20                     [--json] [-H HOST]\n\
         \x20      {0} history show ID [--output] [--json] [--raw-output] [-H HOST]\n\
         \x20      {0} history pane ID [--before N] [--after N] [--output] [--json] [-H HOST]\n\
         \x20      {0} history panes [--since WHEN] [--remote] [--no-local] [--on WHICH]... [--json] [-H HOST]\n\
         \x20      {0} history hosts [--check] [--json]\n\
         \n\
         Looks through the audit log: the commands of the terminal windows and\n\
         sessions of this computer and, when asked, of the computers marked for\n\
         the history search in the SSH Manager.\n\
         \n\
         \x20 search   Commands with every word in their line, folder, host, account or\n\
         \x20          titles. The History tab's words work as well: host:, user:,\n\
         \x20          session:, tab:, window:, exit:ok, exit:fail, exit:N, elevated,\n\
         \x20          running, out:TEXT, since:2h, before:DATE, via:ALIAS (run over\n\
         \x20          an ssh connection to ALIAS), group:NAME (over one to a host of\n\
         \x20          that group). on:WHICH and skip:HOST in the words act as --on\n\
         \x20          and as leaving HOST out.\n\
         \x20 show     One command: where and when it ran, who ran it and whether the\n\
         \x20          signed log vouches for it. --output adds what it printed, as text\n\
         \x20          (in colour only on a terminal).\n\
         \x20 pane     The commands of the pane that ran ID, in order, around ID.\n\
         \x20 panes    The panes with history, newest first.\n\
         \x20 hosts    The marked computers; --check asks each one.\n\
         \n\
         \x20 --remote       Read marked computers too; say which with --on.\n\
         \x20 --on WHICH     here (the windows), sessions, group:NAME, tag:NAME,\n\
         \x20                env:NAME, a host, or remote for every marked computer.\n\
         \x20                A group, tag or environment keeps only the commands this\n\
         \x20                computer ran on its hosts, and reads its marked computers.\n\
         \x20                One group, tag, environment or list of hosts at a time.\n\
         \x20 --local-only   Contact nobody: a group, tag or environment then only\n\
         \x20                narrows this computer's commands.\n\
         \x20 --no-local     Leave this computer out (with marked computers only).\n\
         \x20 --since WHEN   30m, 2h, 3d or a date such as 2026-12-01; --before alike.\n\
         \x20 --limit N      Rows at most: {DEFAULT_LIMIT} unless given, {MAX_LIMIT} at most.\n\
         \x20 --output-text  Look in stored output as well (slower).\n\
         \x20 --json         One JSON object a line.\n\
         \x20 --raw-output   With show --json --output: the stored bytes in base64 too.\n\
         \x20 -H HOST        Ask the sessions of HOST, as if the command ran there.\n\
         \n\
         Nothing here changes a log; reading another computer adds an access\n\
         entry to its log. A marked computer is never asked for a password: one\n\
         that would need one is reported and left out. Reading stored output may\n\
         ask to unlock your keyring. Exit status: 0 rows found, 1 none, 2 usage,\n\
         4 nothing could be read, 6 a computer could not be reached (the rest is\n\
         printed), 7 refused.",
        crabitty_brand::BINARY_NAME
    )
}

/// What to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sub {
    /// `search`.
    #[default]
    Search,
    /// `show ID`.
    Show,
    /// `pane ID`.
    Pane,
    /// `panes`.
    Panes,
    /// `hosts`.
    Hosts,
}

/// The words of a `history` command, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Args {
    pub sub: Sub,
    /// Query words (search).
    pub words: Vec<String>,
    /// The row (show, pane).
    pub id: Option<String>,
    pub remote: bool,
    pub no_local: bool,
    /// `--on` values.
    pub on: Vec<String>,
    /// `--local-only`.
    pub local_only: bool,
    pub since: Option<String>,
    /// `--before WHEN` (search, panes).
    pub before_when: Option<String>,
    pub limit: Option<usize>,
    /// `--before N` and `--after N` (pane).
    pub before_n: Option<usize>,
    pub after_n: Option<usize>,
    pub output_text: bool,
    pub output: bool,
    pub json: bool,
    pub raw_output: bool,
    pub check: bool,
    /// `-H HOST`.
    pub host: Option<String>,
}

/// Why a command line is not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Bad {
    /// A usage error (exit 2).
    Usage(String),
    /// Refused (exit 7).
    Refused(String),
}

impl Bad {
    fn code(&self) -> u8 {
        match self {
            Self::Usage(_) => exit_code::USAGE,
            Self::Refused(_) => exit_code::REFUSED,
        }
    }
    fn name(&self) -> &'static str {
        match self {
            Self::Usage(_) => "usage",
            Self::Refused(_) => "refused",
        }
    }
    fn message(&self) -> &str {
        match self {
            Self::Usage(m) | Self::Refused(m) => m,
        }
    }
}

fn usage_err(s: impl Into<String>) -> Bad {
    Bad::Usage(s.into())
}

/// Which options each command takes.
fn takes(sub: Sub, opt: &str) -> bool {
    use Sub::{Hosts, Pane, Panes, Search, Show};
    match opt {
        "--json" => true,
        "-H" => sub != Hosts,
        "--remote" | "--no-local" | "--local-only" | "--on" | "--since" => {
            matches!(sub, Search | Panes)
        }
        "--before" => matches!(sub, Search | Panes | Pane),
        "--limit" | "--output-text" => sub == Search,
        "--after" => sub == Pane,
        "--output" => matches!(sub, Show | Pane),
        "--raw-output" => sub == Show,
        "--check" => sub == Hosts,
        _ => false,
    }
}

fn number(opt: &str, v: &str, max: usize) -> Result<usize, Bad> {
    let min = usize::from(opt == "--limit");
    v.parse::<usize>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| usage_err(format!("{opt} takes a number from {min} to {max}.")))
}

/// Reads the words after `history`.
pub(crate) fn parse(args: &[OsString]) -> Result<Args, Bad> {
    let mut w: Vec<String> = Vec::with_capacity(args.len());
    for a in args {
        w.push(
            a.to_str()
                .ok_or_else(|| usage_err("A word of the command is not text."))?
                .to_owned(),
        );
    }
    let mut a = Args {
        sub: match w.first().map(String::as_str) {
            Some("search") => Sub::Search,
            Some("show") => Sub::Show,
            Some("pane") => Sub::Pane,
            Some("panes") => Sub::Panes,
            Some("hosts") => Sub::Hosts,
            _ => {
                return Err(usage_err(
                    "Say what to do: search, show, pane, panes or hosts.",
                ));
            }
        },
        ..Args::default()
    };
    let mut i = 1;
    let mut rest = false;
    while i < w.len() {
        let x = w[i].as_str();
        i += 1;
        let opt = !rest && x.starts_with('-') && x.len() > 1;
        if opt {
            if x == "--" {
                rest = true;
                continue;
            }
            // Shared accounts and paired devices do not read the audit
            // log: refused before anything is read.
            if x == "--of" || x == "-D" {
                let who = w.get(i).map_or("that computer", String::as_str);
                return Err(Bad::Refused(
                    crabitty_plugin_audit_log::proto::not_admin_sentence(&print::clean(who, 64)),
                ));
            }
            if !takes(a.sub, x) {
                return Err(usage_err(format!(
                    "{} is not an option of history {}.",
                    print::clean(x, 64),
                    w[0]
                )));
            }
            let needs_value = matches!(
                x,
                "--on" | "--since" | "--before" | "--limit" | "--after" | "-H"
            );
            let value = if needs_value {
                let v = w
                    .get(i)
                    .cloned()
                    .ok_or_else(|| usage_err(format!("{x} needs a value.")))?;
                i += 1;
                Some(v)
            } else {
                None
            };
            let v = value.unwrap_or_default();
            match x {
                "--json" => a.json = true,
                "--remote" => a.remote = true,
                "--no-local" => a.no_local = true,
                "--on" if v.trim().is_empty() => {
                    return Err(usage_err(format!("{x} needs a value.")));
                }
                "--on" => a.on.push(v),
                "--local-only" => a.local_only = true,
                "--since" => a.since = Some(v),
                "--before" if a.sub == Sub::Pane => a.before_n = Some(number(x, &v, 500)?),
                "--before" => a.before_when = Some(v),
                "--after" => a.after_n = Some(number(x, &v, 500)?),
                "--limit" => a.limit = Some(number(x, &v, MAX_LIMIT)?),
                "--output-text" => a.output_text = true,
                "--output" => a.output = true,
                "--raw-output" => a.raw_output = true,
                "--check" => a.check = true,
                "-H" => a.host = Some(v),
                _ => {}
            }
            continue;
        }
        match a.sub {
            Sub::Search => a.words.push(x.to_owned()),
            Sub::Show | Sub::Pane if a.id.is_none() => a.id = Some(x.to_owned()),
            _ => {
                return Err(usage_err(format!(
                    "history {} takes no word {}.",
                    w[0],
                    print::clean(x, 64)
                )));
            }
        }
    }
    if matches!(a.sub, Sub::Show | Sub::Pane) && a.id.is_none() {
        return Err(usage_err(format!(
            "history {} needs the ID of a command (the first column of search).",
            w[0]
        )));
    }
    if a.raw_output && !(a.json && a.output) {
        return Err(usage_err(
            "--raw-output goes with show --json --output only.",
        ));
    }
    if let Some(h) = &a.host {
        if crabitty_session_transport::validate_alias(h).is_err() {
            return Err(usage_err(format!(
                "{} is not an SSH alias.",
                print::clean(h, 64)
            )));
        }
        let (sw, _) = scope_words(&a);
        let only_sessions = sw.sources.iter().all(|s| *s == SourceWord::Service)
            && sw.selectors.is_empty()
            && sw.skip.is_empty();
        if a.remote || a.no_local || a.local_only || !only_sessions {
            return Err(usage_err(ONLY_SESSIONS));
        }
    }
    if matches!(a.sub, Sub::Search | Sub::Panes) {
        choose(&a)?;
    }
    Ok(a)
}

/// The scope words of the options and of the query (`on:` and `skip:`,
/// taken as the History tab takes them), and the query's other words.
pub(crate) fn scope_words(a: &Args) -> (Words, Vec<String>) {
    let parts =
        a.on.iter()
            .map(|o| (format!("on:{o}"), None))
            .chain(a.words.iter().map(|w| (w.clone(), None)));
    let (w, rest) = scope::take_words(parts);
    (w, rest.into_iter().map(|(p, _)| p).collect())
}

/// Which logs the words choose (the options and the query's scope words
/// together, one kind of choice at a time).
pub(crate) fn choose(a: &Args) -> Result<Choose, Bad> {
    let (w, _) = scope_words(a);
    let mut c = Choose {
        here: false,
        sessions: false,
        remote: Remote::No,
        selectors: Vec::new(),
        contact: !a.local_only,
        skip: w.skip.clone(),
    };
    let mut local = false;
    let (mut all, mut hosts) = (false, Vec::<String>::new());
    for s in &w.sources {
        match s {
            SourceWord::Here => {
                c.here = true;
                local = true;
            }
            SourceWord::Service => {
                c.sessions = true;
                local = true;
            }
            SourceWord::Local => {
                c.here = true;
                c.sessions = true;
                local = true;
            }
            SourceWord::Remote => all = true,
            SourceWord::Host(h) => {
                if !remote::alias_ok(h) {
                    return Err(usage_err(format!(
                        "{} is not an SSH alias.",
                        print::clean(h, 64)
                    )));
                }
                if !hosts.contains(h) {
                    hosts.push(h.clone());
                }
            }
        }
    }
    if !local {
        c.here = true;
        c.sessions = true;
    }
    if a.no_local {
        c.here = false;
        c.sessions = false;
    }
    let kinds = usize::from(all) + w.selectors.len() + usize::from(!hosts.is_empty());
    if kinds > 1 {
        return Err(usage_err(ONE_AT_A_TIME));
    }
    c.selectors.clone_from(&w.selectors);
    let named = all || !hosts.is_empty();
    c.remote = if all {
        Remote::All
    } else if !hosts.is_empty() {
        Remote::Hosts(hosts)
    } else {
        Remote::No
    };
    if a.local_only && (a.remote || named) {
        return Err(usage_err(LOCAL_ONLY_ALONE));
    }
    if a.local_only && a.no_local {
        return Err(usage_err(LOCAL_ONLY_NO_LOCAL));
    }
    if a.remote && !named && c.selectors.is_empty() {
        return Err(usage_err(SAY_WHICH));
    }
    if a.no_local && !named && c.selectors.is_empty() {
        return Err(usage_err(NOTHING_LEFT));
    }
    Ok(c)
}

/// The sentence of a selector of `c` that names nothing in the SSH
/// Manager's list, when the scope says so (the audit log's own notes).
pub(crate) fn names_nothing(c: &Choose, notes: &[String]) -> Option<String> {
    c.selectors
        .iter()
        .map(|s| match s {
            Selector::Group(g) => scope::note_no_group(g),
            Selector::Tag(t) => scope::note_no_tag(t),
            Selector::Env(e) => scope::note_no_env(e),
        })
        .find(|n| notes.contains(n))
}

/// A shell word as a word of the query line (quoted where it holds
/// spaces, so it stays one).
fn query_word(w: &str) -> String {
    if !w.chars().any(char::is_whitespace) {
        return w.to_owned();
    }
    match w.find(':') {
        Some(i) => format!("{}:{}", &w[..i], words::quoted(&w[i + 1..])),
        None => words::quoted(w),
    }
}

/// A time of `--since` or `--before`, read as the History tab reads it.
fn when(opt: &str, v: &str, now_ms: u64, local: &LocalTime) -> Result<u64, Bad> {
    words::parse_query(&format!("since:{}", words::quoted(v)), now_ms, local)
        .filter
        .from
        .ok_or_else(|| {
            usage_err(format!(
                "{opt} takes 30m, 2h, 3d or a date such as 2026-12-01."
            ))
        })
}

/// The filter of a search.
pub(crate) fn filter(a: &Args, now_ms: u64, local: &LocalTime) -> Result<Filter, Bad> {
    let (_, rest) = scope_words(a);
    let (mut via, mut group) = (None, None);
    let mut q = Vec::new();
    for w in &rest {
        let lower = w.to_ascii_lowercase();
        let value = |k: &str| {
            lower
                .starts_with(k)
                .then(|| w[k.len()..].trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if let Some(v) = value("via:") {
            via = Some(v);
        } else if let Some(v) = value("group:") {
            group = Some(v);
        } else {
            q.push(query_word(w));
        }
    }
    let mut f = words::parse_query(&q.join(" "), now_ms, local).filter;
    if via.is_some() {
        f.via = via;
    }
    if group.is_some() {
        f.group = group;
    }
    if let Some(s) = &a.since {
        f.from = Some(when("--since", s, now_ms, local)?);
    }
    if let Some(b) = &a.before_when {
        f.to = Some(when("--before", b, now_ms, local)?);
    }
    if a.output_text {
        f.output = true;
    }
    Ok(f.bounded())
}

/// How a question went, for its exit status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// Rows printed.
    pub rows: usize,
    /// Some source could be read.
    pub read_any: bool,
    /// A computer could not be reached or read.
    pub unreachable: bool,
    /// A source refused this connection.
    pub refused: bool,
}

/// The exit status: 7 refused (nothing read), 6 a computer could not be
/// reached, 4 nothing could be read, 0 rows, 1 none.
pub(crate) fn status(o: Outcome) -> u8 {
    if o.refused && !o.read_any {
        exit_code::REFUSED
    } else if o.unreachable {
        exit_code::TRANSPORT
    } else if !o.read_any {
        exit_code::NOT_RUNNING
    } else if o.rows > 0 {
        exit_code::SUCCESS
    } else {
        exit_code::FAILURE
    }
}

/// `[session.host."<alias>"] remote_command` of the person's
/// configuration (one that does not load is ignored), as the other
/// commands read it.
fn remote_command(alias: &str) -> Option<String> {
    let sources = crabitty_config::Sources::platform_default(None);
    let loaded = crabitty_config::load(&sources).ok()?;
    loaded
        .config
        .session
        .host
        .get(alias)?
        .remote_command
        .clone()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How long a question over `hosts` marked computers may take.
fn deadline_for(hosts: usize) -> Instant {
    let waves = u32::try_from(hosts.div_ceil(host::MAX_DIALS)).unwrap_or(u32::MAX);
    let remote = host::DEADLINE.saturating_mul(waves) + Duration::from_secs(2);
    Instant::now() + LOCAL_WAIT.max(remote)
}

/// The terminal's width, or [`print::PIPE_WIDTH`] when standard output is
/// not one.
fn width(is_terminal: bool) -> usize {
    if !is_terminal {
        return print::PIPE_WIDTH;
    }
    #[cfg(unix)]
    {
        if let Ok(ws) = rustix::termios::tcgetwinsize(std::io::stdout())
            && ws.ws_col > 0
        {
            return usize::from(ws.ws_col);
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .filter(|c| *c > 0)
        .unwrap_or(120)
}

/// Where a question reads.
fn options(a: &Args, output: bool, window: bool) -> ReadingOptions {
    let dirs = crabitty_config::dirs::AppDirs::from_env();
    ReadingOptions {
        data_root: dirs.as_ref().map(|d| d.data.clone()),
        state_dir: dirs.as_ref().map(|d| d.state.clone()),
        service: match &a.host {
            Some(h) => Service::Host(h.clone()),
            None => Service::Local { endpoint: None },
        },
        window_log: window && a.host.is_none(),
        output,
        remote_command: Arc::new(remote_command),
        ..ReadingOptions::default()
    }
}

/// What a command prints, and where.
struct Out<'a> {
    out: &'a mut dyn std::io::Write,
    err: &'a mut dyn std::io::Write,
    json: bool,
    nl: &'static str,
}

impl Out<'_> {
    fn line(&mut self, s: &str) {
        let _ = write!(self.out, "{s}{}", self.nl);
    }
    /// A sentence for the person: standard error (cleaned), or a `note`
    /// line with `--json`.
    fn say(&mut self, s: &str) {
        if self.json {
            let l = print::json_note(s);
            self.line(&l);
        } else {
            let _ = write!(self.err, "{}{}", print::clean(s, 1024), self.nl);
        }
    }
}

fn refusal(s: &str) -> bool {
    s.starts_with("Only an administrator connection") || s.starts_with("Only a connection")
}

/// The handle printed for a row.
fn handle(source: &str, r: &Row) -> String {
    print::handle_of(source, &r.id).unwrap_or_else(|| print::full_id(source, &r.id))
}

/// What a search found, printed; its outcome.
fn print_found(o: &mut Out<'_>, r: &Reading, f: &Found, width: usize, colours: bool) -> Outcome {
    let local = LocalTime::system();
    let now = now_ms();
    if o.json {
        for (s, row) in &f.rows {
            let l = print::json_row(s, &r.title(s), Some(&handle(s, row)), row);
            o.line(&l);
        }
    } else if !f.rows.is_empty() {
        let lines: Vec<Line<'_>> = f
            .rows
            .iter()
            .map(|(s, row)| Line {
                handle: handle(s, row),
                source: s,
                row,
            })
            .collect();
        let t = print::table(&lines, &local, now, width, colours, o.nl);
        let _ = o.out.write_all(t.as_bytes());
    }
    let mut out = Outcome {
        rows: f.rows.len(),
        read_any: f.read_any,
        ..Outcome::default()
    };
    for (id, state) in &f.local {
        let title = r.title(id);
        match state {
            None => {
                if o.json {
                    let l = print::json_source(id, &title, "done", None);
                    o.line(&l);
                }
            }
            Some(why) => {
                let not_running = why == host::NOT_RUNNING;
                out.refused |= refusal(why);
                if o.json {
                    let st = if not_running { "not-running" } else { "failed" };
                    let l = print::json_source(id, &title, st, Some(why));
                    o.line(&l);
                } else if !not_running || !f.read_any {
                    let s = format!("{title}: {why}");
                    o.say(&s);
                }
            }
        }
    }
    for (alias, reach) in &f.reach {
        let id = format!("host:{alias}");
        let (state, msg) = match reach {
            Reach::Ready(_) => ("done", None),
            Reach::KeyChanged(..) => ("key-changed", Some(Reading::key_changed(alias))),
            Reach::Failed(k, s) => {
                out.unreachable = true;
                out.refused |= *k == ReachKind::Refused;
                ("unreachable", Some(s.clone()))
            }
            Reach::Waiting | Reach::Connecting => {
                out.unreachable = true;
                ("unreachable", Some(sources::no_answer(alias)))
            }
        };
        if o.json {
            let l = print::json_source(&id, alias, state, msg.as_deref());
            o.line(&l);
        } else if let Some(m) = msg {
            o.say(&m);
        }
    }
    if let Some(s) = &f.summary {
        o.say(s);
    }
    for n in &f.notes {
        o.say(n);
    }
    if f.truncated && !o.json {
        o.say(MORE_ROWS);
    }
    if o.json {
        let l = print::json_end(f.rows.len(), f.truncated);
        o.line(&l);
    }
    out
}

fn run_search(a: &Args, o: &mut Out<'_>, width: usize, colours: bool) -> u8 {
    let local = LocalTime::system();
    let (filter, c) = match (filter(a, now_ms(), &local), choose(a)) {
        (Ok(f), Ok(c)) => (f, c),
        (Err(b), _) | (_, Err(b)) => return fail(o, &b),
    };
    let mut r = match Reading::open(options(a, a.output_text, true)) {
        Ok(r) => r,
        Err(e) => return failed(o, &format!("The history could not be read: {e}")),
    };
    let scope = r.scope(&c);
    // A group, tag or environment that names nothing reads nothing (never
    // every host).
    if let Some(n) = names_nothing(&c, &scope.notes) {
        o.say(&n);
        if o.json {
            let l = print::json_end(0, false);
            o.line(&l);
        }
        let _ = r.finish();
        return exit_code::FAILURE;
    }
    let deadline = deadline_for(scope.remote.len());
    let found = r.search(&scope, &filter, a.limit.unwrap_or(DEFAULT_LIMIT), deadline);
    let outcome = print_found(o, &r, &found, width, colours);
    let _ = r.finish();
    status(outcome)
}

fn fail(o: &mut Out<'_>, b: &Bad) -> u8 {
    if o.json {
        let l = print::json_error(b.name(), b.message());
        o.line(&l);
    } else {
        let _ = write!(
            o.err,
            "{} history: {}{}",
            crabitty_brand::BINARY_NAME,
            print::clean(b.message(), 1024),
            o.nl
        );
    }
    b.code()
}

fn failed(o: &mut Out<'_>, message: &str) -> u8 {
    if o.json {
        let l = print::json_error("failed", message);
        o.line(&l);
    } else {
        let _ = write!(
            o.err,
            "{} history: {}{}",
            crabitty_brand::BINARY_NAME,
            print::clean(message, 1024),
            o.nl
        );
    }
    exit_code::FAILURE
}

/// The status of a failed question about one row of `source`.
fn row_failure(source: &str, why: &str) -> u8 {
    if refusal(why) {
        exit_code::REFUSED
    } else if source.starts_with("host:") {
        exit_code::TRANSPORT
    } else {
        exit_code::FAILURE
    }
}

fn the_row(a: &Args, o: &mut Out<'_>) -> Result<(String, String), u8> {
    let id = a.id.as_deref().unwrap_or_default();
    print::parse_handle(id).ok_or_else(|| {
        fail(
            o,
            &usage_err(format!(
                "{} is not the ID of a command (the first column of search).",
                print::clean(id, 80)
            )),
        )
    })
}

fn run_show(a: &Args, o: &mut Out<'_>, colours: bool) -> u8 {
    let (source, row) = match the_row(a, o) {
        Ok(x) => x,
        Err(c) => return c,
    };
    let mut r = match Reading::open(options(a, a.output, source == remote::LOCAL)) {
        Ok(r) => r,
        Err(e) => return failed(o, &format!("The history could not be read: {e}")),
    };
    let deadline = deadline_for(usize::from(source.starts_with("host:")));
    let d = match r.details(&source, &row, deadline) {
        Ok(d) => d,
        Err(why) => {
            let code = row_failure(&source, &why);
            let _ = r.finish();
            return if o.json {
                let l = print::json_error("failed", &why);
                o.line(&l);
                code
            } else {
                o.say(&why);
                code
            };
        }
    };
    let read = a.output.then(|| r.output(&source, &row, deadline));
    let text = read
        .as_ref()
        .and_then(|x| x.output.as_ref())
        .map(|x| print::output_text(x, colours && !o.json));
    let note = read.as_ref().and_then(|x| x.note.clone());
    let local = LocalTime::system();
    let h = handle(&source, &d.row);
    if o.json {
        let l = print::json_row(&source, &r.title(&source), Some(&h), &d.row);
        o.line(&l);
        let shown = print::Shown {
            source: &source,
            details: &d,
            output_text: text.as_deref(),
            output_note: note.as_deref(),
            output_raw: if a.raw_output {
                read.as_ref().map(|x| x.raw.as_slice())
            } else {
                None
            },
        };
        let l = print::json_details(&shown, &local);
        o.line(&l);
    } else {
        o.line(&format!("ID: {}", print::clean(&h, 300)));
        o.line(&format!("Where: {}", print::where_of(&source, &d.row)));
        for (label, v) in &d.fields {
            o.line(&format!(
                "{}: {}",
                print::clean(label, 64),
                print::field_text(v, &local)
            ));
        }
        o.line(&print::clean(&d.verdict_text, 512));
        if let Some(t) = &text {
            o.line("");
            let mut t = t.clone();
            if o.nl != "\n" {
                t = t.replace('\n', o.nl);
            }
            let _ = o.out.write_all(t.as_bytes());
        }
        for n in r.notes() {
            o.say(n);
        }
        if let Some(n) = &note {
            o.say(n);
        }
    }
    let _ = r.finish();
    exit_code::SUCCESS
}

fn run_pane(a: &Args, o: &mut Out<'_>, width: usize, colours: bool) -> u8 {
    let (source, row) = match the_row(a, o) {
        Ok(x) => x,
        Err(c) => return c,
    };
    let mut r = match Reading::open(options(a, a.output, source == remote::LOCAL)) {
        Ok(r) => r,
        Err(e) => return failed(o, &format!("The history could not be read: {e}")),
    };
    let deadline = deadline_for(usize::from(source.starts_with("host:")));
    let t = match r.pane(
        &source,
        &row,
        a.before_n.unwrap_or(AROUND),
        a.after_n.unwrap_or(AROUND),
        deadline,
    ) {
        Ok(t) => t,
        Err(why) => {
            let code = row_failure(&source, &why);
            let _ = r.finish();
            if o.json {
                let l = print::json_error("failed", &why);
                o.line(&l);
            } else {
                o.say(&why);
            }
            return code;
        }
    };
    let rows: Vec<&Row> = t
        .rows
        .iter()
        .filter(|x| matches!(x.kind, RowKind::Command | RowKind::Running))
        .collect();
    let local = LocalTime::system();
    let title = r.title(&source);
    for (n, x) in rows.iter().enumerate() {
        let h = handle(&source, x);
        if o.json {
            let l = print::json_row(&source, &title, Some(&h), x);
            o.line(&l);
            if a.output {
                let read = r.output(&source, &x.id, deadline);
                let text = read.output.as_ref().map(|y| print::output_text(y, false));
                let d = print::Obj::line("output")
                    .text("id", &print::full_id(&source, &x.id))
                    .lines("output_text", text.as_deref())
                    .opt("output_note", read.note.as_deref())
                    .list("untrusted", &["output_text"])
                    .done();
                o.line(&d);
            }
        } else {
            let line = [Line {
                handle: h,
                source: &source,
                row: x,
            }];
            let tbl = print::table(&line, &local, now_ms(), width, colours, o.nl);
            // The header once, then each command (and its output).
            let body: Vec<&str> = tbl.split(o.nl).collect();
            if n == 0 {
                o.line(body.first().copied().unwrap_or_default());
            }
            o.line(body.get(1).copied().unwrap_or_default());
            if a.output {
                let read = r.output(&source, &x.id, deadline);
                if let Some(out) = &read.output {
                    let mut text = print::output_text(out, colours);
                    if o.nl != "\n" {
                        text = text.replace('\n', o.nl);
                    }
                    let _ = o.out.write_all(text.as_bytes());
                }
                if let Some(n) = &read.note {
                    o.say(n);
                }
            }
        }
    }
    if o.json {
        let l = print::json_end(rows.len(), false);
        o.line(&l);
    } else {
        for n in r.notes() {
            o.say(n);
        }
    }
    let _ = r.finish();
    if rows.is_empty() {
        exit_code::FAILURE
    } else {
        exit_code::SUCCESS
    }
}

fn run_panes(a: &Args, o: &mut Out<'_>) -> u8 {
    let local = LocalTime::system();
    let now = now_ms();
    let (filter, c) = match (filter(a, now, &local), choose(a)) {
        (Ok(f), Ok(c)) => (f, c),
        (Err(b), _) | (_, Err(b)) => return fail(o, &b),
    };
    let mut r = match Reading::open(options(a, false, true)) {
        Ok(r) => r,
        Err(e) => return failed(o, &format!("The history could not be read: {e}")),
    };
    let scope = r.scope(&c);
    // A group, tag or environment that names nothing reads nothing (never
    // every host).
    if let Some(n) = names_nothing(&c, &scope.notes) {
        o.say(&n);
        if o.json {
            let l = print::json_end(0, false);
            o.line(&l);
        }
        let _ = r.finish();
        return exit_code::FAILURE;
    }
    let mut ids: Vec<String> = scope.local.iter().map(|l| l.id().to_owned()).collect();
    ids.extend(scope.remote.iter().map(|h| format!("host:{h}")));
    let deadline = deadline_for(scope.remote.len());
    let got = r.panes(&ids, filter.from, filter.to, deadline);
    let mut out = Outcome::default();
    let mut all: Vec<(String, crabitty_plugin_audit_log::query::PaneSummary)> = Vec::new();
    for (s, res) in got {
        match res {
            Ok(p) => {
                out.read_any = true;
                all.extend(p.into_iter().map(|x| (s.clone(), x)));
            }
            // A daemon that does not run has nothing to list.
            Err(why) if why.is_empty() => {}
            Err(why) => {
                if s.starts_with("host:") {
                    out.unreachable = true;
                }
                out.refused |= refusal(&why);
                o.say(&format!("{}: {why}", r.title(&s)));
            }
        }
    }
    all.sort_by_key(|x| std::cmp::Reverse(x.1.last));
    out.rows = all.len();
    if o.json {
        for (s, p) in &all {
            let l = print::json_pane(s, p);
            o.line(&l);
        }
        let l = print::json_end(all.len(), false);
        o.line(&l);
    } else if !all.is_empty() {
        o.line("LAST  COMMANDS  WHERE");
        for (s, p) in &all {
            let mut place = vec![print::source_word(s)];
            for v in [&p.session_name, &p.tab_title, &p.host]
                .into_iter()
                .flatten()
            {
                place.push(print::clean(v, 32));
            }
            o.line(&format!(
                "{}  {}  {}",
                print::clean(&local.short(p.last, now), 32),
                p.count,
                place.join(" \u{203a} ")
            ));
        }
    }
    for n in &scope.notes {
        o.say(n);
    }
    let _ = r.finish();
    status(out)
}

/// The titles of the first three columns of `history hosts`.
const HOST_TITLES: [&str; 3] = ["COMPUTER", "GROUP", "TAGS"];

/// The width of each of those columns: its title's or its widest cell's.
fn host_widths(cells: &[[String; 3]]) -> [usize; 3] {
    let mut widths = HOST_TITLES.map(|t| t.chars().count());
    for c in cells {
        for (w, cell) in widths.iter_mut().zip(c) {
            *w = (*w).max(cell.chars().count());
        }
    }
    widths
}

/// One line of that table: each cell padded to its column, two spaces
/// between columns, then the last column as it is.
fn host_line(c: [&str; 3], widths: [usize; 3], last: &str) -> String {
    let mut l = String::new();
    for (cell, w) in c.iter().zip(widths) {
        l.push_str(cell);
        let pad = w.saturating_sub(cell.chars().count()) + 2;
        l.extend(std::iter::repeat_n(' ', pad));
    }
    l.push_str(last);
    l
}

fn run_hosts(a: &Args, o: &mut Out<'_>) -> u8 {
    let mut r = match Reading::open(options(a, false, false)) {
        Ok(r) => r,
        Err(e) => return failed(o, &format!("The history could not be read: {e}")),
    };
    let dir = r.directory().clone();
    let marked: Vec<_> = dir.marked().cloned().collect();
    let aliases: Vec<String> = marked.iter().map(|h| h.alias.clone()).collect();
    let checked: Vec<(String, Reach)> = if a.check && !aliases.is_empty() {
        r.check(&aliases, deadline_for(aliases.len()))
    } else {
        Vec::new()
    };
    let mut out = Outcome {
        rows: marked.len(),
        read_any: true,
        ..Outcome::default()
    };
    // The table's cells, so that its columns line up under their titles.
    let cells: Vec<[String; 3]> = marked
        .iter()
        .map(|h| {
            let tags: Vec<&str> = h.tags.iter().map(String::as_str).collect();
            let tags = if tags.is_empty() {
                "-".to_owned()
            } else {
                tags.join(",")
            };
            [
                print::clean(&h.alias, 255),
                print::clean(h.group.as_deref().unwrap_or("-"), 64),
                print::clean(&tags, 128),
            ]
        })
        .collect();
    let widths = host_widths(&cells);
    let table_line = |c: [&str; 3], last: &str| host_line(c, widths, last);
    if !o.json && !marked.is_empty() {
        o.line(&table_line(HOST_TITLES, "STATE"));
    }
    for (h, cell) in marked.iter().zip(&cells) {
        let reach = checked.iter().find(|(x, _)| *x == h.alias).map(|(_, r)| r);
        let (state, msg) = match reach {
            None => ("unchecked", None),
            Some(Reach::Ready(_)) => ("ready", None),
            Some(Reach::KeyChanged(..)) => ("key-changed", Some(Reading::key_changed(&h.alias))),
            Some(Reach::Failed(k, s)) => {
                out.unreachable = true;
                (k.as_str(), Some(s.clone()))
            }
            Some(_) => {
                out.unreachable = true;
                ("offline", Some(sources::no_answer(&h.alias)))
            }
        };
        let tags: Vec<&str> = h.tags.iter().map(String::as_str).collect();
        if o.json {
            let l = print::json_host(
                &h.alias,
                h.group.as_deref(),
                h.env.as_deref(),
                &tags,
                state,
                msg.as_deref(),
            );
            o.line(&l);
        } else {
            o.line(&table_line(
                [cell[0].as_str(), cell[1].as_str(), cell[2].as_str()],
                state,
            ));
            if let Some(m) = msg {
                o.say(&m);
            }
        }
    }
    if let Some(n) = &dir.note {
        o.say(n);
    }
    if marked.is_empty() && dir.note.is_none() {
        o.say(crabitty_plugin_audit_log::scope::NOTE_NO_MARKED);
    }
    if o.json {
        let l = print::json_end(marked.len(), false);
        o.line(&l);
    }
    let _ = r.finish();
    status(out)
}

/// Runs a parsed command, printing to `out` and `err`.
fn run(a: &Args, out: &mut dyn std::io::Write, err: &mut dyn std::io::Write, terminal: bool) -> u8 {
    let console = Console::prepare(!a.json && print::colours_from_env(terminal));
    let colours = console.colours();
    let mut o = Out {
        out,
        err,
        json: a.json,
        nl: if a.json { "\n" } else { console.line_end() },
    };
    let w = width(terminal);
    match a.sub {
        Sub::Search => run_search(a, &mut o, w, colours),
        Sub::Show => run_show(a, &mut o, colours),
        Sub::Pane => run_pane(a, &mut o, w, colours),
        Sub::Panes => run_panes(a, &mut o),
        Sub::Hosts => run_hosts(a, &mut o),
    }
}

/// Whether the words ask for the help: no word at all, a first word
/// `help`, or `--help` or `-h` before any `--` (after it the words are the
/// search's own).
pub(crate) fn asks_for_help(args: &[OsString]) -> bool {
    let mut words = args.iter().map(|a| a.to_str());
    match words.next() {
        None | Some(Some("help" | "--help" | "-h")) => true,
        Some(_) => words
            .take_while(|w| *w != Some("--"))
            .any(|w| matches!(w, Some("--help" | "-h"))),
    }
}

/// `history …` (the words after it).
pub(crate) fn main(args: &[OsString]) -> ExitCode {
    if asks_for_help(args) {
        // The whole help, on standard output, as a success: asked for.
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let json = args.iter().any(|a| a == "--json");
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr();
    let terminal = std::io::stdout().is_terminal();
    let code = match parse(args) {
        Ok(a) => run(&a, &mut out, &mut err, terminal),
        Err(b) => {
            let mut o = Out {
                out: &mut out,
                err: &mut err,
                json,
                nl: "\n",
            };
            let c = fail(&mut o, &b);
            if matches!(b, Bad::Usage(_)) && !json {
                let _ = writeln!(
                    err,
                    "{}",
                    usage().lines().take(7).collect::<Vec<_>>().join("\n")
                );
            }
            c
        }
    };
    let _ = out.flush();
    ExitCode::from(code)
}

#[cfg(test)]
mod tests;
