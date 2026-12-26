//! `agents runs | list`: the kept record of agent runs and the known
//! agents, from a command line (session-control spec).
//!
//! The agents plugin is the only reader and writer of its record: this
//! process opens the plugin's `runs` channel on a connection without an
//! attachment ([`runs_schema`]) and prints the answer. This computer's
//! daemon is never started for it.
//!
//! **Off is not failed.** When the configuration switches the plugin (or
//! plugins as a whole) off, the answer is the state `off`, and nothing is
//! contacted: the daemon's own refusal cannot tell off from failed.
//!
//! `--json`: one object a line (`agents-schema.json`), `"v":1` first: a
//! `status` line, the `run` or `agent` lines, an `end` line. Exit
//! statuses: 0 at least one, 1 none, 2 usage, 4 off or no daemon, 6 not
//! reachable, 7 refused. `--of` and `-D` are refused: shared accounts and
//! paired devices do not read the record.
//!
//! Everything read from the channel is untrusted: messages, counts and
//! lengths are bounded, an entry that is not valid is left out and
//! counted, and every string is cleaned before it is printed.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crabitty_core::launch::exit_code;
use crabitty_core::status_bar::cell_width;
use crabitty_core::views::replay::duration_text;
use crabitty_history::host::{self, Pipe};
use crabitty_history::print::{self, Obj};
use crabitty_plugin_audit_log::clock::LocalTime;
use crabitty_plugin_audit_log::history as words;
use crabitty_plugin_rpc::hosts::ReachKind;
use crabitty_session_client::{
    ClientError, Connection, NO_PLUGIN_WORDS, Timing, UnattachedChannel,
};
use crabitty_session_transport::{Autostart, Endpoint, SshTarget, Transport, TransportError};

/// The channel's messages: the agents plugin's own file.
#[allow(dead_code)]
#[path = "../../../../plugins/agents/src/runs_schema.rs"]
mod runs_schema;

use runs_schema::{AgentInfo, Run, RunState, RunsReply, RunsRequest, StartFrom};

/// The schema of the JSON lines.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SCHEMA: &str = include_str!("agents-schema.json");

/// The plugin that keeps the record.
const PLUGIN_ID: &str = "io.zerkersec.agents";
/// Runs when `--limit` is not given.
const DEFAULT_LIMIT: u16 = 200;
/// The most `--limit` takes (the channel's own bound).
const MAX_LIMIT: u16 = 5000;
/// Bytes of a folder at most, asked for or answered.
const MAX_FOLDER: usize = 4096;
/// Bytes of the word that continues an answer at most.
const MAX_NEXT: usize = 1024;
/// Agents in one answer at most.
const MAX_AGENTS: usize = 64;
/// Words of a command line of an answer at most, and bytes of each.
const MAX_WORDS: usize = 16;
const MAX_WORD: usize = 1024;
/// The latest time of an answer that is taken for one (the year 9999).
const MAX_TIME_MS: u64 = 253_402_300_799_999;
/// How long the whole question may take (the plugin may have to start).
const WAIT: Duration = Duration::from_secs(20);
/// How long a daemon that has just started may say it has no such plugin:
/// it publishes its plugins a moment after the first need of them.
const PUBLISH: Duration = Duration::from_secs(3);

const NO_ANSWER: &str = "The agents plugin did not answer in time.";
const ODD_ANSWER: &str = "The answer of the agents plugin could not be read.";
const NO_DAEMON: &str = "The session daemon is not running, so there is nobody to ask.";
const PLUGINS_OFF: &str = "Plugins are switched off, so agent runs are not recorded or shown.";
const PLUGIN_OFF: &str =
    "The agents plugin is switched off, so agent runs are not recorded or shown.";
const DAEMON_PLUGINS_OFF: &str = "Plugins are switched off for the session daemon, where the agents plugin runs, so agent runs are not recorded or shown.";
const MORE: &str = "More runs match: raise --limit or narrow the question.";

/// The usage and help.
pub(crate) fn usage() -> String {
    format!(
        "usage: {0} agents runs [--under DIR] [--since WHEN | --since-ms N]\n\
         \x20                     [--limit N] [-H HOST] [--json]\n\
         \x20      {0} agents list [--json]\n\
         \n\
         Asks the agents plugin which coding agents ran on this computer.\n\
         \n\
         \x20 runs  The runs the plugin has kept, the latest change first: the agent,\n\
         \x20       whether it still runs, when it started, for how long and in which\n\
         \x20       folder. A ~ before the start means the agent was first seen then and\n\
         \x20       may have started earlier. A + after the length means its end was not\n\
         \x20       seen: it ran at least that long.\n\
         \x20 list  The agents the plugin knows and the command that starts each.\n\
         \n\
         \x20 --under DIR   Only runs in DIR or a folder below it.\n\
         \x20 --since WHEN  Only runs that changed since then: 30m, 2h, 3d or a date\n\
         \x20               such as 2026-12-01.\n\
         \x20 --since-ms N  The same as an exact time, in milliseconds since 1970: a\n\
         \x20               program that asks again gives the as_of_ms of its last answer.\n\
         \x20 --limit N     Runs at most: {DEFAULT_LIMIT} unless given. {MAX_LIMIT} is the most the\n\
         \x20               plugin gives for one question; when it gives that many there may\n\
         \x20               be older ones, so narrow the question to see them.\n\
         \x20 -H HOST       Ask HOST over ssh, as if the command ran there. DIR is then a\n\
         \x20               whole path on HOST.\n\
         \x20 --json        One JSON object a line.\n\
         \n\
         The agents plugin has to be on and the session daemon running; this command\n\
         does not start the session daemon of this computer. How long runs are kept is\n\
         the plugin's setting keep_runs_days. Exit status: 0 at least one was found,\n\
         1 none, 2 usage, 4 the plugin is off or the session daemon is not running,\n\
         6 the plugin or HOST could not be reached, 7 refused.",
        crabitty_brand::BINARY_NAME
    )
}

/// What to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Sub {
    /// `runs`.
    #[default]
    Runs,
    /// `list`.
    List,
}

/// The words of an `agents` command, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Args {
    sub: Sub,
    /// `--under DIR`, as given.
    under: Option<String>,
    /// `--since WHEN`, as given.
    since: Option<String>,
    /// `--since-ms N`.
    since_ms: Option<u64>,
    limit: Option<u16>,
    /// `-H HOST`.
    host: Option<String>,
    json: bool,
}

/// Why a command line is not run.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Bad {
    /// A usage error (exit 2).
    Usage(String),
    /// Refused (exit 7).
    Refused(String),
}

fn usage_err(s: impl Into<String>) -> Bad {
    Bad::Usage(s.into())
}

/// Reads the words after `agents`.
fn parse(args: &[OsString]) -> Result<Args, Bad> {
    let mut it = args.iter().map(|a| {
        a.to_str()
            .ok_or_else(|| usage_err("A word of the command is not text."))
    });
    let sub = it.next().transpose()?.unwrap_or_default();
    let mut a = Args {
        sub: match sub {
            "runs" => Sub::Runs,
            "list" => Sub::List,
            _ => return Err(usage_err("Say what to do: runs or list.")),
        },
        ..Args::default()
    };
    while let Some(x) = it.next() {
        let x = x?;
        // Shared accounts and paired devices do not read the record:
        // refused before anything is contacted.
        if x == "--of" || x == "-D" {
            let who = match it.next() {
                Some(w) => print::clean(w?, 64),
                None => "that computer".to_owned(),
            };
            return Err(Bad::Refused(format!(
                "The agent runs of {who} cannot be read this way: only {who} itself and a connection over ssh (-H HOST) may ask for them."
            )));
        }
        let known = match x {
            "--json" => true,
            "--under" | "--since" | "--since-ms" | "--limit" | "-H" => a.sub == Sub::Runs,
            _ => false,
        };
        if !known {
            let what = if x.starts_with('-') {
                "is not an option of"
            } else {
                "is not a word of"
            };
            return Err(usage_err(format!(
                "{} {what} agents {sub}.",
                print::clean(x, 64)
            )));
        }
        if x == "--json" {
            a.json = true;
            continue;
        }
        let v = it
            .next()
            .transpose()?
            .filter(|v| !v.is_empty())
            .ok_or_else(|| usage_err(format!("{x} needs a value.")))?;
        match x {
            "--under" => a.under = Some(v.to_owned()),
            "--since" => a.since = Some(v.to_owned()),
            "--since-ms" => {
                let n = v.parse::<u64>().ok();
                a.since_ms = Some(n.filter(|n| *n <= MAX_TIME_MS).ok_or_else(|| {
                    usage_err("--since-ms takes a time in milliseconds since 1970.")
                })?);
            }
            "--limit" => {
                let n = v.parse::<u16>().ok();
                a.limit = Some(n.filter(|n| (1..=MAX_LIMIT).contains(n)).ok_or_else(|| {
                    usage_err(format!("--limit takes a number from 1 to {MAX_LIMIT}."))
                })?);
            }
            _ => {
                if crabitty_session_transport::validate_alias(v).is_err() {
                    return Err(usage_err(format!(
                        "{} is not an SSH alias.",
                        print::clean(v, 64)
                    )));
                }
                a.host = Some(v.to_owned());
            }
        }
    }
    if a.since.is_some() && a.since_ms.is_some() {
        return Err(usage_err("Give either --since or --since-ms, not both."));
    }
    Ok(a)
}

/// Whether a path of any system is a whole one.
fn whole_path(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/')
        || p.starts_with("\\\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}

/// `p` (absolute) without `.` and `..` and without a separator at its end,
/// by its text alone.
fn plain(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Windows: a path as the system resolved it (`\\?\C:\x`,
/// `\\?\UNC\server\x`) in the form programs report.
#[cfg(any(windows, test))]
fn without_verbatim(p: &str) -> String {
    match p.strip_prefix(r"\\?\") {
        Some(r) => match r.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => r.to_owned(),
        },
        None => p.to_owned(),
    }
}

/// The folder of `--under` as the plugin compares it: absolute, from the
/// caller's folder `cwd`; and, when a link leads there, the folder it leads
/// to as well (the system reports a program's real folder, a shell the one
/// the person went through). On another computer (`remote`) it is a whole
/// path there, passed on as it is.
fn folders(dir: &str, cwd: Option<&Path>, remote: bool) -> Result<Vec<String>, Bad> {
    let mut out = Vec::new();
    if remote {
        if !whole_path(dir) {
            return Err(usage_err(
                "With -H, --under takes a whole path on that computer, such as /srv/work.",
            ));
        }
        out.push(dir.to_owned());
    } else {
        let p = Path::new(dir);
        let joined = match cwd {
            _ if p.is_absolute() => p.to_path_buf(),
            Some(c) => c.join(p),
            None => {
                return Err(usage_err(
                    "The folder this command runs in cannot be read: give --under a whole path.",
                ));
            }
        };
        // A path of the current drive (`\work`, `D:x`) as the system reads
        // it.
        #[cfg(windows)]
        let joined = std::path::absolute(&joined).unwrap_or(joined);
        let real = std::fs::canonicalize(&joined).ok();
        #[cfg(windows)]
        let real = real.map(|r| match r.to_str() {
            Some(t) => PathBuf::from(without_verbatim(t)),
            None => r,
        });
        // `..` after a link is the parent of where the link leads, so such
        // a path is only the real one; a folder that is gone is read by its
        // text.
        let up = joined.components().any(|c| c == Component::ParentDir);
        let named = (!up || real.is_none()).then(|| plain(&joined));
        for f in named.into_iter().chain(real) {
            let f = f
                .into_os_string()
                .into_string()
                .map_err(|_| usage_err("The folder of --under is not text."))?;
            if !out.contains(&f) {
                out.push(f);
            }
        }
    }
    if out.iter().any(|f| f.len() > MAX_FOLDER) {
        return Err(usage_err("The folder of --under is too long."));
    }
    Ok(out)
}

/// A time of `--since`, read as `history search --since` reads it.
fn since_ms(v: &str, now_ms: u64, local: &LocalTime) -> Result<u64, Bad> {
    words::parse_query(&format!("since:{}", words::quoted(v)), now_ms, local)
        .filter
        .from
        .ok_or_else(|| usage_err("--since takes 30m, 2h, 3d or a date such as 2026-12-01."))
}

// ------------------------------------------------------------ asking

/// Why there is no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stop {
    /// Switched off in the configuration.
    Off(&'static str),
    /// This computer's session daemon does not run.
    NoDaemon,
    /// The daemon, the plugin or the host gave no usable answer.
    NotReachable(String),
    /// This connection may not ask.
    Refused(String),
}

/// What the plugin answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Got {
    keep_days: u32,
    as_of_ms: Option<u64>,
    runs: Vec<Run>,
    agents: Vec<AgentInfo>,
    /// More runs match than the limit let through.
    more: bool,
    /// Entries left out because they were not valid.
    left_out: usize,
}

/// A question, ready to send.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Question {
    Runs {
        /// The folders, asked for one after the other; none: every folder.
        under: Vec<String>,
        since_ms: Option<u64>,
        limit: u16,
    },
    Agents,
}

/// Whether the configuration switches the agents plugin off, and how.
fn switched_off(c: &crabitty_config::Config) -> Option<&'static str> {
    if !c.plugins.enabled {
        Some(PLUGINS_OFF)
    } else if c.plugins.disabled.iter().any(|d| d == PLUGIN_ID) {
        Some(PLUGIN_OFF)
    } else if !c.sessiond.plugins {
        Some(DAEMON_PLUGINS_OFF)
    } else {
        None
    }
}

fn odd() -> Stop {
    Stop::NotReachable(ODD_ANSWER.to_owned())
}

/// A failure of an open channel or a connection.
fn lost(e: &ClientError) -> Stop {
    match host::dial_kind(e) {
        ReachKind::Refused => Stop::Refused(e.to_string()),
        _ => Stop::NotReachable(e.to_string()),
    }
}

/// A refused open: the plugin is not there (`NO_PLUGIN_WORDS`; the
/// configuration says it is on), or this connection may not open it.
fn not_opened(e: &ClientError) -> Stop {
    let why = match e {
        ClientError::Daemon { message, .. } => message.trim().to_owned(),
        other => return lost(other),
    };
    if NO_PLUGIN_WORDS.contains(&why.as_str()) {
        return Stop::NotReachable(format!("The agents plugin could not be asked: {why}."));
    }
    let say = format!("The session daemon did not open the record of agent runs: {why}");
    if host::open_kind(e) == ReachKind::Refused {
        Stop::Refused(say)
    } else {
        Stop::NotReachable(say)
    }
}

/// The channel with the connection it is on (the channel first: it closes
/// before its connection).
struct Live {
    ch: UnattachedChannel,
    _conn: Connection,
}

impl Pipe for Live {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.ch.send(data)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, ClientError> {
        self.ch.recv(timeout)
    }
}

/// A connection's transport: this computer's daemon (never started), or a
/// host's over ssh that asks for nothing.
fn dial(
    host: Option<&str>,
    config: Option<&crabitty_config::Config>,
) -> Result<Box<dyn Transport>, TransportError> {
    match host {
        Some(alias) => crabitty_session_transport::connect_ssh(&SshTarget {
            alias: alias.to_owned(),
            remote_command: config
                .and_then(|c| c.session.host.get(alias))
                .and_then(|h| h.remote_command.clone()),
            askpass: None,
            tool: PathBuf::new(),
            extra: Vec::new(),
            connect_timeout: Some(host::CONNECT_TIMEOUT),
        }),
        None => {
            let dirs =
                crabitty_config::dirs::AppDirs::from_env().ok_or(TransportError::NotRunning)?;
            crabitty_session_transport::connect_local(
                &Endpoint::from_env_or(&dirs)?,
                Autostart::Never,
            )
        }
    }
}

/// Opens the channel, within `deadline`.
fn open(
    host: Option<&str>,
    config: Option<&crabitty_config::Config>,
    deadline: Instant,
) -> Result<Box<dyn Pipe>, Stop> {
    let transport = match dial(host, config) {
        Ok(t) => t,
        Err(TransportError::NotRunning) if host.is_none() => return Err(Stop::NoDaemon),
        Err(e) => return Err(lost(&ClientError::Transport(e))),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let timing = Timing {
        hello: left.min(Timing::default().hello),
        request: left,
        ..Timing::default()
    };
    let mut conn =
        Connection::open_with(transport, host::reader_hello(), timing).map_err(|e| lost(&e))?;
    let need = crabitty_session_proto::features::PLUGIN_CHANNELS
        | crabitty_session_proto::features::CHANNELS_UNATTACHED;
    if conn.server().features & need != need {
        return Err(Stop::NotReachable(
            "The session daemon is older than this command and cannot be asked for agent runs."
                .to_owned(),
        ));
    }
    let publish = Instant::now() + PUBLISH;
    loop {
        match conn.open_channel(PLUGIN_ID, runs_schema::CHANNEL) {
            Ok(ch) => return Ok(Box::new(Live { ch, _conn: conn })),
            Err(ClientError::Daemon { message, .. })
                if message.trim() == "no such plugin" && Instant::now() < publish =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(not_opened(&e)),
        }
    }
}

/// The next message, before `deadline`.
fn next(p: &mut dyn Pipe, deadline: Instant) -> Result<RunsReply, Stop> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Stop::NotReachable(NO_ANSWER.to_owned()));
    }
    match p.recv(left) {
        Ok(Some(b)) => match RunsReply::decode(&b) {
            Some(RunsReply::Result { message, .. }) => Err(Stop::NotReachable(format!(
                "The agents plugin did not answer: {}",
                print::clean(&message, 256)
            ))),
            Some(m) => Ok(m),
            None => Err(odd()),
        },
        Ok(None) => Err(Stop::NotReachable(NO_ANSWER.to_owned())),
        Err(e) => Err(Stop::NotReachable(e.to_string())),
    }
}

fn say(p: &mut dyn Pipe, m: &RunsRequest) -> Result<(), Stop> {
    p.send(&m.encode()).map_err(|e| lost(&e))
}

/// Text of an answer that may be used: not empty, bounded, and nothing a
/// person would not see in it.
fn sound_text(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.chars().all(print::shown)
}

/// A command line another program may run: a program's name (never a path
/// or an option), then its words.
fn sound_command(w: &[String]) -> bool {
    w.len() <= MAX_WORDS
        && w.iter().all(|x| sound_text(x, MAX_WORD))
        && w.first()
            .is_some_and(|p| !p.starts_with('-') && !p.contains(['/', '\\', ':']))
}

/// Whether a run of an answer is one: bounded, with a usable id and a whole
/// folder.
fn sound_run(r: &Run) -> bool {
    (1..=64).contains(&r.id.len())
        && r.id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && sound_text(&r.agent, 64)
        && sound_text(&r.title, 256)
        && r.cwd.len() <= MAX_FOLDER
        && whole_path(&r.cwd)
        && r.session_ids.len() <= runs_schema::MAX_SESSION_IDS
        && r.session_ids.iter().all(|s| sound_text(s, 256))
        && r.resume.as_deref().is_none_or(sound_command)
        && [Some(r.started_ms), r.ended_ms, Some(r.changed_ms)]
            .into_iter()
            .flatten()
            .all(|t| t <= MAX_TIME_MS)
}

fn sound_agent(a: &AgentInfo) -> bool {
    sound_text(&a.name, 64) && sound_text(&a.title, 256) && sound_command(&a.start)
}

/// Asks over an open channel: `hello`, then the question, following `next`
/// until the limit. Every page must bring a run not seen before, so the
/// exchange ends whatever the other side sends.
fn ask(p: &mut dyn Pipe, q: &Question, deadline: Instant) -> Result<Got, Stop> {
    say(
        p,
        &RunsRequest::Hello {
            schema: runs_schema::SCHEMA,
        },
    )?;
    let mut got = match next(p, deadline)? {
        RunsReply::Hello { schema, keep_days } if schema >= runs_schema::SCHEMA => Got {
            keep_days,
            ..Got::default()
        },
        _ => return Err(odd()),
    };
    let (under, since_ms, limit) = match q {
        Question::Agents => {
            say(p, &RunsRequest::Agents)?;
            let RunsReply::Agents { agents } = next(p, deadline)? else {
                return Err(odd());
            };
            if agents.len() > MAX_AGENTS {
                return Err(odd());
            }
            let all = agents.len();
            got.agents = agents.into_iter().filter(sound_agent).collect();
            got.left_out = all - got.agents.len();
            return Ok(got);
        }
        Question::Runs {
            under,
            since_ms,
            limit,
        } => (under, *since_ms, *limit),
    };
    if under.is_empty() {
        pages(p, None, since_ms, limit, deadline, &mut got)?;
    }
    for f in under {
        pages(p, Some(f), since_ms, limit, deadline, &mut got)?;
    }
    // Two folders' answers become one: each run once, the latest change
    // first (a stable order, so one answer stays as it came).
    if under.len() > 1 {
        let mut seen = BTreeSet::new();
        got.runs.retain(|r| seen.insert(r.id.clone()));
        got.runs.sort_by_key(|r| std::cmp::Reverse(r.changed_ms));
    }
    if got.runs.len() > usize::from(limit) {
        got.runs.truncate(usize::from(limit));
        got.more = true;
    }
    Ok(got)
}

/// Asks for the runs of one folder (or of all), page by page, and adds them
/// to `got`: at most one more than `wanted`, which says that there are more.
fn pages(
    p: &mut dyn Pipe,
    under: Option<&String>,
    since_ms: Option<u64>,
    wanted: u16,
    deadline: Instant,
    got: &mut Got,
) -> Result<(), Stop> {
    // The limit counts all answers together, so it stays the same.
    let limit = wanted.saturating_add(1).min(MAX_LIMIT);
    let mut seen = BTreeSet::new();
    let mut after = None;
    loop {
        say(
            p,
            &RunsRequest::Runs {
                under: under.cloned(),
                since_ms,
                after: after.take(),
                limit,
            },
        )?;
        let RunsReply::Runs {
            runs,
            next: go_on,
            as_of_ms,
        } = next(p, deadline)?
        else {
            return Err(odd());
        };
        if runs.len() > runs_schema::MAX_RUNS || go_on.as_ref().is_some_and(|n| n.len() > MAX_NEXT)
        {
            return Err(odd());
        }
        got.as_of_ms.get_or_insert(as_of_ms);
        let before = seen.len();
        for r in runs {
            if !sound_run(&r) {
                got.left_out += 1;
            } else if seen.len() < usize::from(limit) && seen.insert(r.id.clone()) {
                got.runs.push(r);
            }
        }
        // One more than wanted could not be asked for at the channel's own
        // bound, and the plugin ends its list there whether or not runs are
        // left: a full answer says that there may be more, so that nobody
        // takes it for everything.
        if seen.len() == usize::from(limit) {
            got.more |= limit == wanted;
            return Ok(());
        }
        if go_on.is_none() {
            return Ok(());
        }
        if seen.len() == before {
            return Err(odd());
        }
        after = go_on;
    }
}

// ----------------------------------------------------------- printing

fn state_word(s: RunState) -> &'static str {
    match s {
        RunState::Working => "working",
        RunState::Waiting => "waiting",
        RunState::Ended => "ended",
    }
}

fn from_word(s: StartFrom) -> &'static str {
    match s {
        StartFrom::Command => "command",
        StartFrom::Hook => "hook",
        StartFrom::File => "file",
        StartFrom::Seen => "seen",
    }
}

fn list_of(o: &mut Obj, k: &str, v: &[String]) {
    let v: Vec<&str> = v.iter().map(String::as_str).collect();
    o.list(k, &v);
}

/// `{"v":1,"type":"run",…}`: the fields of [`Run`] in their order.
fn json_run(r: &Run) -> String {
    let mut o = Obj::line("run");
    o.text("id", &r.id)
        .text("agent", &r.agent)
        .text("title", &r.title)
        .text("cwd", &r.cwd)
        .num("started_ms", Some(r.started_ms))
        .text("start_from", from_word(r.start_from))
        .num("ended_ms", r.ended_ms)
        .flag("end_known", r.end_known)
        .text("state", state_word(r.state));
    list_of(&mut o, "session_ids", &r.session_ids);
    match &r.resume {
        Some(w) => list_of(&mut o, "resume", w),
        None => {
            o.raw("resume", "null");
        }
    }
    o.flag("in_pane", r.in_pane)
        .num("changed_ms", Some(r.changed_ms))
        .list(
            "untrusted",
            &["agent", "title", "cwd", "session_ids", "resume"],
        )
        .done()
}

/// `{"v":1,"type":"agent",…}`: the fields of [`AgentInfo`].
fn json_agent(a: &AgentInfo) -> String {
    let mut o = Obj::line("agent");
    o.text("name", &a.name).text("title", &a.title);
    list_of(&mut o, "start", &a.start);
    o.done()
}

fn json_status(state: &str, message: Option<&str>, got: Option<&Got>) -> String {
    Obj::line("status")
        .text("state", state)
        .opt("message", message)
        .num("keep_days", got.map(|g| g.keep_days))
        .num("as_of_ms", got.and_then(|g| g.as_of_ms))
        .done()
}

fn json_end(count: usize, more: bool, left_out: usize) -> String {
    Obj::line("end")
        .num("count", Some(count))
        .flag("more", more)
        .num("left_out", Some(left_out))
        .done()
}

fn width_of(s: &str) -> usize {
    cell_width(s) as usize
}

/// `s` in exactly `w` cells: padded, or cut with `…` at its end.
fn fit(s: &str, w: usize) -> String {
    let mut out = s.to_owned();
    if width_of(s) > w {
        out.clear();
        let mut n = 0;
        for c in s.chars() {
            n += width_of(c.encode_utf8(&mut [0; 4]));
            if n + 1 > w {
                break;
            }
            out.push(c);
        }
        out.push('\u{2026}');
    }
    out.push_str(&" ".repeat(w.saturating_sub(width_of(&out))));
    out
}

/// A folder in at most `w` cells: cut at its start, because its end says
/// which one it is.
fn fit_folder(s: &str, w: usize) -> String {
    if width_of(s) <= w {
        return s.to_owned();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut n = 1;
    for c in s.chars().rev() {
        n += width_of(c.encode_utf8(&mut [0; 4]));
        if n > w {
            break;
        }
        tail.push(c);
    }
    std::iter::once('\u{2026}')
        .chain(tail.into_iter().rev())
        .collect()
}

/// Lines of cells under their titles, two spaces between columns; the last
/// column is as wide as its cell.
fn columns<const N: usize>(titles: [&str; N], rows: &[[String; N]]) -> String {
    let mut widths = titles.map(width_of);
    for r in rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(width_of(c));
        }
    }
    let mut out = String::new();
    for r in std::iter::once(titles.map(str::to_owned)).chain(rows.iter().cloned()) {
        let mut l = String::new();
        for (c, w) in r.iter().zip(widths) {
            l.push_str(&fit(c, w));
            l.push_str("  ");
        }
        out.push_str(l.trim_end());
        out.push('\n');
    }
    out
}

/// How long a run lasted, or has lasted; `+` when its end was not seen.
fn length(r: &Run, now_ms: u64) -> String {
    let known = r.state != RunState::Ended || (r.end_known && r.ended_ms.is_some());
    let end = match r.state {
        RunState::Ended => r.ended_ms.unwrap_or(r.changed_ms),
        _ => now_ms,
    };
    let t = duration_text(end.saturating_sub(r.started_ms));
    if known { t } else { format!("{t}+") }
}

/// The table for people, in `width` cells where the folders allow it.
fn table(runs: &[Run], local: &LocalTime, now_ms: u64, width: usize) -> String {
    let mut rows: Vec<[String; 5]> = runs
        .iter()
        .map(|r| {
            let about = if r.start_from == StartFrom::Seen {
                "~"
            } else {
                ""
            };
            [
                fit(&print::clean(&r.title, 256), 20).trim_end().to_owned(),
                state_word(r.state).to_owned(),
                format!("{about}{}", local.short(r.started_ms, now_ms)),
                length(r, now_ms),
                print::clean(&r.cwd, MAX_FOLDER),
            ]
        })
        .collect();
    let titles = ["AGENT", "STATE", "START", "LENGTH", "FOLDER"];
    let used: usize = (0..4)
        .map(|i| {
            let widest = rows.iter().map(|r| width_of(&r[i])).max().unwrap_or(0);
            widest.max(width_of(titles[i])) + 2
        })
        .sum();
    let left = width.max(print::MIN_WIDTH).saturating_sub(used).max(12);
    for r in &mut rows {
        r[4] = fit_folder(&r[4], left);
    }
    columns(titles, &rows)
}

/// What a command prints, and where.
struct Out<'a> {
    out: &'a mut dyn std::io::Write,
    err: &'a mut dyn std::io::Write,
    json: bool,
}

impl Out<'_> {
    fn line(&mut self, s: &str) {
        let _ = writeln!(self.out, "{s}");
    }
    /// A sentence for the person, on standard error.
    fn say(&mut self, s: &str) {
        let _ = writeln!(self.err, "{}", print::clean(s, 1024));
    }
    /// A sentence of a command that did not do what was asked.
    fn failed(&mut self, s: &str) {
        let s = print::clean(s, 1024);
        let _ = writeln!(self.err, "{} agents: {s}", crabitty_brand::BINARY_NAME);
    }
    /// A usage error or a refusal: the error object with `--json`.
    fn error(&mut self, name: &str, message: &str) {
        if self.json {
            let l = print::json_error(name, message);
            self.line(&l);
        } else {
            self.failed(message);
        }
    }
    fn bad(&mut self, b: &Bad) -> u8 {
        match b {
            Bad::Usage(m) => {
                self.error("usage", m);
                exit_code::USAGE
            }
            Bad::Refused(m) => {
                self.error("refused", m);
                exit_code::REFUSED
            }
        }
    }
    /// No answer: its state, and its exit status.
    fn stopped(&mut self, s: &Stop) -> u8 {
        let (state, message, code) = match s {
            Stop::Off(m) => ("off", *m, exit_code::NOT_RUNNING),
            Stop::NoDaemon => ("no-daemon", NO_DAEMON, exit_code::NOT_RUNNING),
            Stop::NotReachable(m) => ("not-reachable", m.as_str(), exit_code::TRANSPORT),
            Stop::Refused(m) => {
                self.error("refused", m);
                return exit_code::REFUSED;
            }
        };
        if self.json {
            self.line(&json_status(state, Some(message), None));
            self.line(&json_end(0, false, 0));
        } else {
            self.failed(message);
        }
        code
    }
    fn answered(&mut self, a: &Args, g: &Got, w: &World<'_>) -> u8 {
        let count = match a.sub {
            Sub::Runs => g.runs.len(),
            Sub::List => g.agents.len(),
        };
        if self.json {
            self.line(&json_status("on", None, Some(g)));
            for r in &g.runs {
                self.line(&json_run(r));
            }
            for x in &g.agents {
                self.line(&json_agent(x));
            }
            self.line(&json_end(count, g.more, g.left_out));
        } else {
            let text = match a.sub {
                _ if count == 0 => String::new(),
                Sub::Runs => table(&g.runs, &w.local, w.now_ms, w.width),
                Sub::List => columns(
                    ["AGENT", "NAME", "STARTED WITH"],
                    &g.agents
                        .iter()
                        .map(|x| [x.title.clone(), x.name.clone(), x.start.join(" ")])
                        .collect::<Vec<_>>(),
                ),
            };
            let _ = self.out.write_all(text.as_bytes());
            match (count, a.sub) {
                (0, Sub::List) => self.say("The agents plugin named no agent."),
                (0, Sub::Runs) if g.keep_days == 0 => self.say(
                    "No agent runs were found. The agents plugin keeps no record of ended runs (its setting keep_runs_days is 0).",
                ),
                (0, Sub::Runs) => self.say("No agent runs were found."),
                _ if g.more => self.say(MORE),
                _ => {}
            }
            if g.left_out > 0 {
                self.say(&format!(
                    "{} of the answer could not be read and left out.",
                    if g.left_out == 1 {
                        "1 entry".to_owned()
                    } else {
                        format!("{} entries", g.left_out)
                    }
                ));
            }
        }
        if count == 0 {
            exit_code::FAILURE
        } else {
            exit_code::SUCCESS
        }
    }
}

/// Opens the channel to this computer's daemon or a host's.
type Open<'a> = dyn FnMut(Option<&str>, Instant) -> Result<Box<dyn Pipe>, Stop> + 'a;

/// What a command knows of where it runs.
struct World<'a> {
    /// Why the configuration switches the plugin off here.
    off: Option<&'static str>,
    cwd: Option<PathBuf>,
    now_ms: u64,
    local: LocalTime,
    width: usize,
    open: &'a mut Open<'a>,
}

/// Runs a parsed command; its exit status.
fn run(a: &Args, w: &mut World<'_>, o: &mut Out<'_>) -> u8 {
    let q = match question(a, w) {
        Ok(q) => q,
        Err(b) => return o.bad(&b),
    };
    // This computer's configuration says nothing about a host's plugins.
    if let Some(why) = w.off.filter(|_| a.host.is_none()) {
        return o.stopped(&Stop::Off(why));
    }
    let deadline = Instant::now() + WAIT;
    let got = (w.open)(a.host.as_deref(), deadline).and_then(|mut p| ask(p.as_mut(), &q, deadline));
    match got {
        Ok(g) => o.answered(a, &g, w),
        Err(s) => o.stopped(&s),
    }
}

fn question(a: &Args, w: &World<'_>) -> Result<Question, Bad> {
    Ok(match a.sub {
        Sub::List => Question::Agents,
        Sub::Runs => Question::Runs {
            under: a
                .under
                .as_deref()
                .map(|d| folders(d, w.cwd.as_deref(), a.host.is_some()))
                .transpose()?
                .unwrap_or_default(),
            since_ms: match &a.since {
                Some(s) => Some(since_ms(s, w.now_ms, &w.local)?),
                None => a.since_ms,
            },
            limit: a.limit.unwrap_or(DEFAULT_LIMIT),
        },
    })
}

/// The terminal's width, or [`print::PIPE_WIDTH`] when standard output is
/// not one.
fn terminal_width() -> usize {
    if !std::io::stdout().is_terminal() {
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

/// `agents …` (the words after it).
pub(crate) fn main(args: &[OsString]) -> ExitCode {
    // Nothing asked: the whole help, on standard output, as a success
    // (`--help` and `-h` are answered before this).
    if args.is_empty() || args[0] == "help" {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr();
    let mut o = Out {
        out: &mut out,
        err: &mut err,
        json: args.iter().any(|a| a == "--json"),
    };
    let code = match parse(args) {
        Ok(a) => {
            // One that does not load is ignored, as by the other commands:
            // the daemon then answers for itself.
            let sources = crabitty_config::Sources::platform_default(None);
            let config = crabitty_config::load(&sources).ok().map(|l| l.config);
            let mut w = World {
                off: config.as_ref().and_then(switched_off),
                cwd: std::env::current_dir().ok(),
                now_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                local: LocalTime::system(),
                width: terminal_width(),
                open: &mut |host, deadline| open(host, config.as_ref(), deadline),
            };
            run(&a, &mut w, &mut o)
        }
        Err(b) => {
            let c = o.bad(&b);
            if matches!(b, Bad::Usage(_)) && !o.json {
                for l in usage().lines().take(3) {
                    let _ = writeln!(o.err, "{l}");
                }
            }
            c
        }
    };
    let _ = o.out.flush();
    ExitCode::from(code)
}

#[cfg(test)]
mod tests;
