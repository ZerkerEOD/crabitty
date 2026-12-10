//! The commands of the control API on the command line: `send`, `capture`,
//! `wait`, `run`, `watch`, `commands` and `token`. They type into a pane,
//! read it, wait for it, run a command line at its prompt and list its
//! commands, through a control attachment of the session executable's
//! `ctl`; `token` makes, lists and ends the tokens a program can open such
//! an attachment with.
//!
//! This module holds what the launcher and the session executable both
//! parse: the words of each command, pane targets, durations, hex text,
//! lists of rights and the text form of a read cursor. Everything here is
//! strict: a value that does not parse, or is over a limit, is a usage
//! error and is never cut.
//!
//! A token's value is never an argument: `--token-name NAME` names an entry
//! of the OS keychain and `--token-stdin` reads one line from standard
//! input. No flag takes the value itself.
//!
//! The commands of a pane reach this machine's own daemon, or with
//! `-H HOST` the owner's daemon on a host over SSH, with `--of ACCOUNT` the
//! sessions another account of this machine shares, or with `-D NAME` a
//! paired host ([`Reach`]); each is checked as `attach` checks it.

use std::fmt;

use crabitty_session_proto::control::{
    RUN_COMMAND_MAX, RUN_OUTPUT_MAX, ReadCursor, Rights, SEND_MAX, SILENCE_MS, WAIT_TEXT_MAX,
    token_name_ok,
};
use crabitty_session_proto::ids::Instance;
use crabitty_session_proto::text::is_session_name;

use super::{ArgsError, PairedVia, Words};

/// Most bytes standard input may give `send -`.
pub const SEND_STDIN_MAX: usize = 64 << 10;
/// Most rows `capture --tail` and `--rows` ask for (the daemon's cap of
/// one answer; more would be cut).
pub const CAPTURE_ROWS: u32 = 2000;
/// Most records `commands --max` asks for.
pub const COMMANDS_MAX: u16 = 128;
/// The longest `--timeout` of `wait` and `run`: 24 hours. Longer than the
/// daemon's 10 minutes, the call is repeated.
pub const TIMEOUT_MAX_MS: u64 = 24 * 60 * 60 * 1000;
/// The default `--timeout` of `wait` and `run`: 60 seconds.
pub const TIMEOUT_DEFAULT_MS: u64 = 60_000;
/// Longest text form of a target.
pub const TARGET_MAX: usize = 200;

// ---------------------------------------------------------------- targets

/// Which tab of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TabSel {
    /// Its position, from 1, in the order of the session's tabs.
    Position(u32),
    /// Its id (`@ID`).
    Id(u64),
}

/// Which pane of a tab, or of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaneSel {
    /// Its position, from 1, in the order a walk of the tab's split tree
    /// meets the panes, first child first.
    Position(u32),
    /// Its id (`%ID`).
    Id(u64),
}

/// A pane target: `SESSION[:TAB[.PANE]]`, `[SESSION:]%ID` or `@ID[.PANE]`.
/// `SESSION` is any of the three forms of [`super::SessionSel`] (`NAME`,
/// `=NAME`, `$ID`).
/// A missing session is the default one (the session of the pane this
/// runs in, else the most recently used); a missing tab is the session's
/// active tab; a missing pane is the tab's active pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Target {
    /// A session name or a unique prefix of one, `=NAME` or `$ID` (as
    /// written; [`super::SessionSel::parse`] reads it); `None`: the
    /// default.
    pub session: Option<String>,
    /// The tab.
    pub tab: Option<TabSel>,
    /// The pane.
    pub pane: Option<PaneSel>,
}

/// A decimal number: digits only, no sign, no leading zero, at most 20.
pub(super) fn decimal(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}

/// A position: a decimal from 1 that fits 32 bits.
fn position(s: &str) -> Option<u32> {
    decimal(s)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= 1)
}

fn tab_sel(s: &str) -> Option<TabSel> {
    match s.strip_prefix('@') {
        Some(id) => decimal(id).map(TabSel::Id),
        None => position(s).map(TabSel::Position),
    }
}

fn pane_sel(s: &str) -> Option<PaneSel> {
    match s.strip_prefix('%') {
        Some(id) => decimal(id).map(PaneSel::Id),
        None => position(s).map(PaneSel::Position),
    }
}

/// Parses `TAB[.PANE]`.
fn tab_pane(s: &str) -> Option<(TabSel, Option<PaneSel>)> {
    match s.split_once('.') {
        Some((t, p)) => Some((tab_sel(t)?, Some(pane_sel(p)?))),
        None => Some((tab_sel(s)?, None)),
    }
}

/// Why a target does not parse, for the usage error.
pub const TARGET_FORMS: &str = "a target is SESSION, SESSION:TAB, SESSION:TAB.PANE, SESSION:%ID, %ID or @ID; \
     SESSION is a name or the start of one, =NAME for that name only or $ID for its id; \
     TAB and PANE are positions from 1, @ID a tab id and %ID a pane id";

/// Parses a target (see [`Target`]).
pub fn parse_target(s: &str) -> Result<Target, String> {
    let bad = || format!("-t {s:?}: {TARGET_FORMS}");
    if s.is_empty() || s.len() > TARGET_MAX {
        return Err(bad());
    }
    if let Some(id) = s.strip_prefix('%') {
        let id = decimal(id).ok_or_else(bad)?;
        return Ok(Target {
            session: None,
            tab: None,
            pane: Some(PaneSel::Id(id)),
        });
    }
    if s.starts_with('@') {
        let (tab, pane) = tab_pane(s).ok_or_else(bad)?;
        return Ok(Target {
            session: None,
            tab: Some(tab),
            pane,
        });
    }
    // The session part ends at the first `:` (after the `tmux:` of an
    // adopted session's name, whose own colon is part of the name, also
    // behind the `=` of an exact name).
    let lead = usize::from(s.starts_with('='));
    let skip = if s[lead..].starts_with("tmux:") {
        lead + 5
    } else {
        0
    };
    let (session, rest) = match s[skip..].find(':') {
        Some(i) => (&s[..skip + i], Some(&s[skip + i + 1..])),
        None => (s, None),
    };
    let session = if session.is_empty() {
        None
    } else if super::SessionSel::parse(session).is_some() {
        Some(session.to_owned())
    } else {
        return Err(bad());
    };
    let Some(rest) = rest else {
        return Ok(Target {
            session,
            tab: None,
            pane: None,
        });
    };
    if let Some(id) = rest.strip_prefix('%') {
        let id = decimal(id).ok_or_else(bad)?;
        return Ok(Target {
            session,
            tab: None,
            pane: Some(PaneSel::Id(id)),
        });
    }
    let (tab, pane) = tab_pane(rest).ok_or_else(bad)?;
    Ok(Target {
        session,
        tab: Some(tab),
        pane,
    })
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pane = |f: &mut fmt::Formatter<'_>, p: PaneSel| match p {
            PaneSel::Position(n) => write!(f, "{n}"),
            PaneSel::Id(n) => write!(f, "%{n}"),
        };
        match (&self.session, self.tab, self.pane) {
            (None, None, Some(PaneSel::Id(id))) => return write!(f, "%{id}"),
            (None, Some(TabSel::Id(id)), p) => {
                write!(f, "@{id}")?;
                if let Some(p) = p {
                    f.write_str(".")?;
                    pane(f, p)?;
                }
                return Ok(());
            }
            _ => {}
        }
        if let Some(s) = &self.session {
            f.write_str(s)?;
        }
        match (self.tab, self.pane) {
            (None, None) => Ok(()),
            (None, Some(p)) => {
                f.write_str(":")?;
                pane(f, p)
            }
            (Some(t), p) => {
                f.write_str(":")?;
                match t {
                    TabSel::Position(n) => write!(f, "{n}")?,
                    TabSel::Id(n) => write!(f, "@{n}")?,
                }
                if let Some(p) = p {
                    f.write_str(".")?;
                    pane(f, p)?;
                }
                Ok(())
            }
        }
    }
}

// ------------------------------------------------------------ move sources

/// What a move takes, as `join`, `move-tab`, `move-pane`, `detach-pane`
/// and the terminal client's bring-here prompt name it: a whole session,
/// one tab or one pane. Written in the target grammar ([`parse_target`]);
/// what it names decides which it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MoveSource {
    /// `NAME`, `=NAME` or `$ID`: the session (as written).
    Session(String),
    /// `NAME:N`, `NAME:@ID`, `@ID` or `:N` (this command's own session):
    /// a tab. Its `pane` is `None` and its `tab` is set.
    Tab(Target),
    /// `%ID`, `NAME:%ID`, `NAME:N.P` or `@ID.P`: a pane. Its `pane` is
    /// set.
    Pane(Target),
}

/// What a move source may be, for a usage error.
pub const MOVE_FORMS: &str = "a session is NAME, =NAME or $ID; a tab is SESSION:N (its position \
     from 1), SESSION:@ID or @ID; a pane is %ID, SESSION:%ID or SESSION:TAB.PANE";

/// Parses a move source (see [`MoveSource`]); the error names `flag` (the
/// option or the placeholder the text was given for).
pub fn parse_move_source(flag: &str, s: &str) -> Result<MoveSource, String> {
    let bad = || format!("{flag} {s:?}: {MOVE_FORMS}");
    let t = parse_target(s).map_err(|_| bad())?;
    match (&t.session, t.tab, t.pane) {
        (_, _, Some(_)) => Ok(MoveSource::Pane(t)),
        (_, Some(_), None) => Ok(MoveSource::Tab(t)),
        (Some(session), None, None) => Ok(MoveSource::Session(session.clone())),
        (None, None, None) => Err(bad()),
    }
}

impl MoveSource {
    /// The source as a target: a session alone names its active tab (and
    /// that tab's focused pane), as every target does.
    #[must_use]
    pub fn target(&self) -> Target {
        match self {
            Self::Session(s) => Target {
                session: Some(s.clone()),
                tab: None,
                pane: None,
            },
            Self::Tab(t) | Self::Pane(t) => t.clone(),
        }
    }
}

/// Whether `t` leaves its session to the place a command runs in: no
/// session is written and it is not a tab or pane id alone (`@ID`,
/// `@ID.P`, `%ID`, which name their tab or pane in whichever session has
/// it). Such a target names nothing on another host.
#[must_use]
pub fn needs_own_session(t: &Target) -> bool {
    t.session.is_none()
        && !matches!(
            (t.tab, t.pane),
            (Some(TabSel::Id(_)), _) | (None, Some(PaneSel::Id(_)))
        )
}

// --------------------------------------------------------- read cursors

/// A read cursor as text: `INSTANCE.EPOCH.ROW`, three decimals.
#[must_use]
pub fn cursor_text(c: &ReadCursor) -> String {
    format!("{}.{}.{}", c.instance.0, c.epoch, c.row)
}

/// Parses [`cursor_text`]'s form; `None` for anything else.
#[must_use]
pub fn parse_cursor(s: &str) -> Option<ReadCursor> {
    if s.len() > 62 {
        return None;
    }
    let mut it = s.split('.');
    let instance = u32::try_from(decimal(it.next()?)?).ok()?;
    let epoch = decimal(it.next()?)?;
    let row = decimal(it.next()?)?;
    if it.next().is_some() {
        return None;
    }
    Some(ReadCursor {
        instance: Instance(instance),
        epoch,
        row,
    })
}

// ------------------------------------------------------------ durations

/// Parses a duration: a decimal number and a unit, `ms`, `s`, `m`, `h` or
/// `d` (`500ms`, `10s`, `2m`). Milliseconds; `None` for anything else or
/// for more than 90 days.
#[must_use]
pub fn parse_duration(s: &str) -> Option<u64> {
    const MAX: u64 = 90 * 24 * 60 * 60 * 1000;
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    let (num, unit) = s.split_at(split);
    let n = decimal(num)?;
    let scale: u64 = match unit {
        "ms" => 1,
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(scale).filter(|ms| *ms <= MAX)
}

// ------------------------------------------------------------------ hex

/// Decodes `--hex` text: pairs of hexadecimal digits (either case), with
/// single spaces allowed between whole bytes only. `None` for an odd
/// digit, any other character or no byte at all.
#[must_use]
pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(s.len() / 2);
    for group in s.split(' ') {
        let g = group.as_bytes();
        if g.is_empty() || g.len() % 2 != 0 {
            return None;
        }
        for pair in g.as_chunks::<2>().0 {
            out.push((nib(pair[0])? << 4) | nib(pair[1])?);
        }
    }
    (!out.is_empty()).then_some(out)
}

// --------------------------------------------------------------- rights

/// The words `--rights` takes, each with the bits it names. `read` is both
/// reading rights.
pub const RIGHT_WORDS: &[(&str, u8)] = &[
    ("read_screen", Rights::READ_SCREEN),
    ("read_history", Rights::READ_HISTORY),
    ("read", Rights::READS),
    ("write", Rights::WRITE),
];

/// Parses a `--rights` list: words of [`RIGHT_WORDS`] separated by commas
/// (a `-` may stand for the `_`). An empty list, an empty word or an
/// unknown word is `Err` with the message.
pub fn parse_rights(s: &str) -> Result<Rights, String> {
    let words: Vec<&str> = RIGHT_WORDS.iter().map(|(w, _)| *w).collect();
    let bad = |w: &str| {
        if w.replace('-', "_") == "write_ask" {
            return format!(
                "--rights: {w:?} is gone: programs type without asking now; use \"write\""
            );
        }
        format!(
            "--rights: {w:?} is not a right; the rights are {}",
            words.join(", ")
        )
    };
    if s.is_empty() || s.len() > 256 {
        return Err(bad(s));
    }
    let mut bits = 0u8;
    for w in s.split(',') {
        let norm = w.replace('-', "_");
        match RIGHT_WORDS.iter().find(|(name, _)| *name == norm) {
            Some((_, b)) => bits |= b,
            None => return Err(bad(w)),
        }
    }
    Ok(Rights(bits))
}

// ------------------------------------------------------------- commands

/// Which daemon a command of a pane reaches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// This machine's own daemon (the session variable and pane of this
    /// process name a pane there).
    #[default]
    Own,
    /// `-H HOST`: the owner's daemon on a host, over SSH.
    Host(String),
    /// `--of ACCOUNT`: the sessions another account of this machine shares
    /// with this one, through its shared socket.
    Of(String),
    /// `-D NAME [--via direct|hosted]`: a paired host, through this
    /// machine's daemon.
    Paired {
        /// The paired host's name.
        name: String,
        /// `--via`.
        via: Option<PairedVia>,
    },
}

impl Reach {
    /// This machine's own daemon.
    #[must_use]
    pub const fn is_own(&self) -> bool {
        matches!(self, Self::Own)
    }
}

/// Where a command reads its token from (never an argument, never the
/// environment).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenSource {
    /// `--token-name NAME`: the OS keychain's entry `NAME` of the control
    /// tokens' service.
    Keychain(String),
    /// `--token-stdin`: one line of standard input.
    Stdin,
}

/// What `send` types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendText {
    /// The words, joined with one space (decoded already with `--hex`).
    Bytes(Vec<u8>),
    /// `-`: standard input, at most [`SEND_STDIN_MAX`] bytes (1 MiB with
    /// `--paste`).
    Stdin,
    /// `--key NAME...`: named keys, in order ([`super::keys`]).
    Keys(Vec<crabitty_session_proto::automation::KeyPress>),
}

/// `send`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// `--paste`.
    pub paste: bool,
    /// `--hex`.
    pub hex: bool,
    /// `--enter`: one carriage return after the text.
    pub enter: bool,
    /// `--json`.
    pub json: bool,
    /// The token.
    pub token: Option<TokenSource>,
    /// The text.
    pub text: SendText,
}

/// Which rows `capture` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSel {
    /// `--screen` (the default).
    Screen,
    /// `--tail N`.
    Tail(u32),
    /// `--rows FIRST:COUNT`, of the pane's present geometry.
    Rows {
        /// The first row id.
        first: u64,
        /// How many rows.
        count: u32,
    },
    /// `--command ID`: the output of one command record.
    Command(u64),
}

/// `capture`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// Which rows.
    pub what: CaptureSel,
    /// `--join`: wrapped rows are printed as one line.
    pub join: bool,
    /// `--json`.
    pub json: bool,
    /// The token.
    pub token: Option<TokenSource>,
    /// `--styled` (with `--json`): each row also with its colours (`ansi`).
    pub styled: bool,
    /// `--history N` (with `--json` and the screen): up to N rows of the
    /// scrollback above the screen (`history`); 0: none.
    pub history: u32,
}

/// `wait`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// `--prompt`.
    pub prompt: bool,
    /// `--ended`: the next command that ends.
    pub ended: bool,
    /// `--text STR`: text that appears from now on.
    pub text: Option<String>,
    /// `--silence DUR`, milliseconds.
    pub silence_ms: Option<u32>,
    /// `--exit`.
    pub exit: bool,
    /// `--timeout DUR`, milliseconds.
    pub timeout_ms: u64,
    /// `--json`.
    pub json: bool,
    /// The token.
    pub token: Option<TokenSource>,
}

/// How much output `run` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutput {
    /// The daemon's default (64 KiB).
    Default,
    /// `--max-output BYTES`.
    Bytes(u32),
    /// `--no-output`.
    None,
}

/// `run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// `--timeout DUR`, milliseconds.
    pub timeout_ms: u64,
    /// The output asked for.
    pub output: RunOutput,
    /// `--no-pass`: exit 0 whenever the command ended.
    pub no_pass: bool,
    /// `--json`.
    pub json: bool,
    /// The token.
    pub token: Option<TokenSource>,
    /// The command line.
    pub command: String,
}

/// Where `watch --rows` starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchFrom {
    /// At the end.
    Now,
    /// At the top of the screen.
    Screen,
    /// At the oldest row kept.
    Oldest,
}

/// `watch` (`--json` only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// Follow the rows.
    pub rows: bool,
    /// Follow the events.
    pub events: bool,
    /// `--from`.
    pub from: WatchFrom,
    /// The token.
    pub token: Option<TokenSource>,
}

/// `commands`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandsArgs {
    /// `-t`.
    pub target: Option<Target>,
    /// `-H`, `--of` or `-D`.
    pub reach: Reach,
    /// `--after ID`.
    pub after: u64,
    /// `--max N`.
    pub max: u16,
    /// `--json`.
    pub json: bool,
    /// The token.
    pub token: Option<TokenSource>,
}

/// `token …`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenOp {
    /// `token mint NAME --rights LIST [--session NAME] [--life DUR] [--print]`.
    Mint {
        /// Its name.
        name: String,
        /// The rights it holds at most.
        rights: Rights,
        /// The one session it opens.
        session: Option<String>,
        /// Its life in seconds; 0 for the daemon's default (24 hours).
        life_s: u32,
        /// `--print`: print the value once instead of keeping it in the
        /// keychain.
        print: bool,
    },
    /// `token ls [--json]`.
    Ls {
        /// `--json`.
        json: bool,
    },
    /// `token revoke NAME`.
    Revoke {
        /// Its name.
        name: String,
    },
}

/// `mcp`: the MCP server on standard input and output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpArgs {
    /// `-t SESSION`: the session a target without a session names.
    pub session: Option<String>,
    /// `--rights LIST`: the rights the server asks for; none given means
    /// every right. The daemon grants no more than the owner's default or
    /// the token allows.
    pub rights: Rights,
    /// `--token-name NAME`: the OS keychain's entry of the token to open
    /// with.
    pub token: Option<String>,
    /// `-H`, `--of` or `-D`: every connection of the server goes this way.
    pub reach: Reach,
    /// `--history-output`: the history tools give stored output.
    pub history_output: bool,
    /// `--history-remote`: the history tools read marked computers.
    pub history_remote: bool,
}

/// A command of the control API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    /// `send`.
    Send(SendArgs),
    /// `capture`.
    Capture(CaptureArgs),
    /// `wait`.
    Wait(WaitArgs),
    /// `run`.
    Run(RunArgs),
    /// `watch`.
    Watch(WatchArgs),
    /// `commands`.
    Commands(CommandsArgs),
    /// `token`.
    Token(TokenOp),
    /// `mcp`.
    Mcp(McpArgs),
}

impl ControlCommand {
    /// The canonical command word.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Send(_) => "send",
            Self::Capture(_) => "capture",
            Self::Wait(_) => "wait",
            Self::Run(_) => "run",
            Self::Watch(_) => "watch",
            Self::Commands(_) => "commands",
            Self::Token(_) => "token",
            Self::Mcp(_) => "mcp",
        }
    }

    /// The daemon the command reaches (`token` always this machine's).
    #[must_use]
    pub fn reach(&self) -> &Reach {
        const OWN: &Reach = &Reach::Own;
        match self {
            Self::Send(a) => &a.reach,
            Self::Capture(a) => &a.reach,
            Self::Wait(a) => &a.reach,
            Self::Run(a) => &a.reach,
            Self::Watch(a) => &a.reach,
            Self::Commands(a) => &a.reach,
            Self::Mcp(a) => &a.reach,
            Self::Token(_) => OWN,
        }
    }
}

/// The words of the control API's commands.
pub const WORDS: &[&str] = &[
    "send", "capture", "wait", "run", "watch", "commands", "token", "mcp",
];

fn usage(m: impl Into<String>) -> ArgsError {
    ArgsError(m.into())
}

/// `-H`, `--of`, `-D` and `--via` as given, checked as `attach` checks
/// them; [`Ways::reach`] says which daemon they name.
#[derive(Default)]
struct Ways {
    host: Option<String>,
    of: Option<String>,
    paired: Option<String>,
    via: Option<PairedVia>,
}

impl Ways {
    /// Takes `a` when it is one of these options.
    fn take(&mut self, a: &str, w: &mut Words<'_>) -> Result<bool, ArgsError> {
        match a {
            "-H" => self.host = w.host()?,
            "--of" => self.of = Some(w.owner()?),
            "-D" => {
                let n = w.value("-D")?;
                super::check_paired(&n).map_err(|e| usage(format!("{}: {}", w.cmd, e.0)))?;
                self.paired = Some(n);
            }
            "--via" => {
                let v = w.value("--via")?;
                self.via =
                    Some(PairedVia::from_word(&v).ok_or_else(|| {
                        usage(format!("{}: --via {v:?}: direct or hosted", w.cmd))
                    })?);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The daemon named, after the same exclusions as `attach`'s.
    fn reach(self, cmd: &str) -> Result<Reach, ArgsError> {
        if self.of.is_some() {
            if self.host.is_some() {
                return Err(usage(format!("{cmd}: --of and -H exclude each other")));
            }
            if self.paired.is_some() || self.via.is_some() {
                return Err(usage(format!("{cmd}: --of and -D exclude each other")));
            }
        }
        if self.paired.is_some() && self.host.is_some() {
            return Err(usage(format!("{cmd}: -D and -H exclude each other")));
        }
        if self.via.is_some() && self.paired.is_none() {
            return Err(usage(format!("{cmd}: --via needs -D NAME")));
        }
        Ok(match (self.host, self.of, self.paired) {
            (Some(h), _, _) => Reach::Host(h),
            (_, Some(o), _) => Reach::Of(o),
            (_, _, Some(name)) => Reach::Paired {
                name,
                via: self.via,
            },
            _ => Reach::Own,
        })
    }
}

/// A token belongs to the daemon that minted it and is the owner's: with
/// `--of` none is used, and with `-H` or `-D` this machine's keychain names
/// none of the far daemon's.
fn token_for(cmd: &str, reach: &Reach, token: Option<&TokenSource>) -> Result<(), ArgsError> {
    match (reach, token) {
        (Reach::Of(_), Some(_)) => Err(usage(format!(
            "{cmd}: tokens are for your own sessions; another account's sessions take none"
        ))),
        // The MCP server has no `--token-stdin` (its standard input carries
        // the protocol), so its sentence must not send the person there.
        (Reach::Host(_) | Reach::Paired { .. }, Some(TokenSource::Keychain(_))) if cmd == "mcp" => {
            Err(usage(format!(
                "{cmd}: --token-name names a token of this computer's session daemon; \
                 with -H or -D the server opens without a token"
            )))
        }
        (Reach::Host(_) | Reach::Paired { .. }, Some(TokenSource::Keychain(_))) => {
            Err(usage(format!(
                "{cmd}: --token-name names a token of this computer's session daemon; \
                 a token of another host is given with --token-stdin"
            )))
        }
        _ => Ok(()),
    }
}

/// The options every command of a pane shares: `-t`, the token and the
/// way to the daemon.
#[derive(Default)]
struct Common {
    target: Option<Target>,
    token: Option<TokenSource>,
    json: bool,
    ways: Ways,
}

impl Common {
    /// The daemon the command reaches, with the token rules of [`token_for`].
    fn reach(&mut self, cmd: &str) -> Result<Reach, ArgsError> {
        let reach = std::mem::take(&mut self.ways).reach(cmd)?;
        token_for(cmd, &reach, self.token.as_ref())?;
        Ok(reach)
    }

    /// Takes `a` when it is one of the shared options.
    fn take(&mut self, a: &str, w: &mut Words<'_>) -> Result<bool, ArgsError> {
        if self.ways.take(a, w)? {
            return Ok(true);
        }
        match a {
            "-t" => {
                let t = w.value("-t")?;
                if self.target.is_some() {
                    return Err(usage(format!("{}: -t is given once", w.cmd)));
                }
                self.target = Some(parse_target(&t).map_err(usage)?);
            }
            "--token-name" => {
                let n = w.value("--token-name")?;
                if !token_name_ok(&n) {
                    return Err(usage(format!(
                        "--token-name {n:?}: a token name is 1 to 64 characters of letters, digits, `.`, `_` and `-`"
                    )));
                }
                self.set_token(TokenSource::Keychain(n), w)?;
            }
            "--token-stdin" => self.set_token(TokenSource::Stdin, w)?,
            "--json" => self.json = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_token(&mut self, t: TokenSource, w: &Words<'_>) -> Result<(), ArgsError> {
        if self.token.is_some() {
            return Err(usage(format!(
                "{}: give one of --token-name and --token-stdin, once",
                w.cmd
            )));
        }
        self.token = Some(t);
        Ok(())
    }
}

/// A duration flag's value in milliseconds, within `range`.
fn duration(
    w: &mut Words<'_>,
    flag: &str,
    range: std::ops::RangeInclusive<u64>,
) -> Result<u64, ArgsError> {
    let v = w.value(flag)?;
    let ms = parse_duration(&v).ok_or_else(|| {
        usage(format!(
            "{flag} {v:?}: a duration is a whole number and ms, s, m, h or d (10s, 500ms, 2m)"
        ))
    })?;
    if !range.contains(&ms) {
        return Err(usage(format!(
            "{flag} {v:?}: from {} ms to {} ms",
            range.start(),
            range.end()
        )));
    }
    Ok(ms)
}

/// A number flag's value within `range`.
fn number(
    w: &mut Words<'_>,
    flag: &str,
    range: std::ops::RangeInclusive<u64>,
) -> Result<u64, ArgsError> {
    let v = w.value(flag)?;
    match decimal(&v) {
        Some(n) if range.contains(&n) => Ok(n),
        _ => Err(usage(format!(
            "{flag} {v:?}: a whole number from {} to {}",
            range.start(),
            range.end()
        ))),
    }
}

/// Parses the words of a control command (after its first word).
pub(super) fn parse(cmd: &'static str, w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    match cmd {
        "send" => parse_send(w),
        "capture" => parse_capture(w),
        "wait" => parse_wait(w),
        "run" => parse_run(w),
        "watch" => parse_watch(w),
        "commands" => parse_commands(w),
        "token" => parse_token(w),
        "mcp" => parse_mcp(w),
        _ => Err(usage(format!("unknown session command {cmd:?}"))),
    }
}

fn parse_mcp(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut a = McpArgs::default();
    let mut rights = false;
    let mut ways = Ways::default();
    while let Some(word) = w.next() {
        let word = word?;
        if ways.take(&word, w)? {
            continue;
        }
        match word.as_str() {
            "-t" => {
                let s = w.value("-t")?;
                if super::SessionSel::parse(&s).is_none() {
                    return Err(usage(format!(
                        "mcp -t {s:?}: {}; the server's tools name panes in their own target",
                        super::SESSION_FORMS
                    )));
                }
                if a.session.replace(s).is_some() {
                    return Err(usage("mcp: -t is given once"));
                }
            }
            "--rights" => {
                let v = w.value("--rights")?;
                let r = parse_rights(&v).map_err(usage)?;
                if rights {
                    return Err(usage("mcp: --rights is given once"));
                }
                rights = true;
                a.rights = r;
            }
            "--token-name" => {
                let n = w.value("--token-name")?;
                if !token_name_ok(&n) {
                    return Err(usage(format!(
                        "--token-name {n:?}: a token name is 1 to 64 characters of letters, digits, `.`, `_` and `-`"
                    )));
                }
                if a.token.replace(n).is_some() {
                    return Err(usage("mcp: --token-name is given once"));
                }
            }
            "--token-stdin" => {
                return Err(usage(
                    "mcp: standard input carries the protocol; for this computer's sessions name the token with --token-name",
                ));
            }
            "--history-output" => {
                if a.history_output {
                    return Err(usage("mcp: --history-output is given once"));
                }
                a.history_output = true;
            }
            "--history-remote" => {
                if a.history_remote {
                    return Err(usage("mcp: --history-remote is given once"));
                }
                a.history_remote = true;
            }
            o => return Err(w.unknown(o)),
        }
    }
    a.reach = ways.reach(w.cmd)?;
    if (a.history_output || a.history_remote)
        && matches!(a.reach, Reach::Of(_) | Reach::Paired { .. })
    {
        return Err(usage(
            "mcp: --history-output and --history-remote are for your own sessions; with --of or -D the server has no history tools",
        ));
    }
    token_for(
        w.cmd,
        &a.reach,
        a.token.clone().map(TokenSource::Keychain).as_ref(),
    )?;
    Ok(ControlCommand::Mcp(a))
}

fn parse_send(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let (mut paste, mut hex, mut enter) = (false, false, false);
    let mut words: Vec<String> = Vec::new();
    let mut stdin = false;
    let mut rest = false;
    // `--key`: the words after it, up to the next option, are key names.
    let mut keys: Option<Vec<crabitty_session_proto::automation::KeyPress>> = None;
    let mut in_keys = false;
    while let Some(a) = w.next() {
        let a = a?;
        if in_keys && !(a.len() > 1 && a.starts_with('-')) {
            let k = super::keys::parse_key(&a).map_err(usage)?;
            let list = keys.get_or_insert_with(Vec::new);
            if list.len() == crabitty_session_proto::automation::INPUT_ITEMS_MAX {
                return Err(usage(format!(
                    "send: at most {} keys in one call",
                    crabitty_session_proto::automation::INPUT_ITEMS_MAX
                )));
            }
            list.push(k);
            continue;
        }
        in_keys = false;
        if !rest {
            if a == "--key" {
                if !words.is_empty() || stdin {
                    return Err(usage(KEYS_AND_TEXT));
                }
                keys.get_or_insert_with(Vec::new);
                in_keys = true;
                continue;
            }
            if c.take(&a, w)? {
                continue;
            }
            match a.as_str() {
                "--paste" => {
                    paste = true;
                    continue;
                }
                "--hex" => {
                    hex = true;
                    continue;
                }
                "--enter" => {
                    enter = true;
                    continue;
                }
                "--" => {
                    rest = true;
                    continue;
                }
                "-" if words.is_empty() && !stdin => {
                    stdin = true;
                    continue;
                }
                o if o.starts_with('-') && o != "-" => return Err(w.unknown(o)),
                // The text starts: the words after it are text too.
                _ => rest = true,
            }
        }
        if stdin {
            return Err(usage(
                "send: - reads standard input and takes no other text",
            ));
        }
        words.push(a);
    }
    if let Some(keys) = keys {
        if !words.is_empty() || stdin || paste || hex || enter {
            return Err(usage(KEYS_AND_TEXT));
        }
        if keys.is_empty() {
            return Err(usage("send --key needs at least one key name"));
        }
        let reach = c.reach(w.cmd)?;
        return Ok(ControlCommand::Send(SendArgs {
            target: c.target,
            reach,
            paste,
            hex,
            enter,
            json: c.json,
            token: c.token,
            text: SendText::Keys(keys),
        }));
    }
    if paste && hex {
        return Err(usage("send: --paste and --hex exclude each other"));
    }
    if stdin && c.token == Some(TokenSource::Stdin) {
        return Err(usage(
            "send: - and --token-stdin both need standard input; give the text as words, or for this computer's sessions name the token with --token-name",
        ));
    }
    let text = if stdin {
        SendText::Stdin
    } else {
        if words.is_empty() {
            return Err(usage(
                "send needs the text to type, or - for standard input",
            ));
        }
        let joined = words.join(" ");
        let bytes = if hex {
            decode_hex(&joined).ok_or_else(|| {
                usage("send --hex: the text is pairs of hexadecimal digits, bytes may be split by spaces")
            })?
        } else {
            joined.into_bytes()
        };
        // A paste may be one large paste (`send.paste_large`).
        let max = if paste {
            crabitty_session_proto::automation::PASTE_TEXT_MAX
        } else {
            SEND_MAX
        };
        if bytes.len() + usize::from(enter && !paste) > max {
            return Err(usage(format!("send: the text is over {max} bytes")));
        }
        if bytes.is_empty() && !enter {
            return Err(usage("send: the text is empty"));
        }
        SendText::Bytes(bytes)
    };
    let reach = c.reach(w.cmd)?;
    Ok(ControlCommand::Send(SendArgs {
        target: c.target,
        reach,
        paste,
        hex,
        enter,
        json: c.json,
        token: c.token,
        text,
    }))
}

/// The sentence for `send` with both keys and text.
const KEYS_AND_TEXT: &str = "send: --key types named keys and takes no text, -, --paste, --hex or \
     --enter; send the text in a call of its own";

fn parse_capture(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let mut what: Option<CaptureSel> = None;
    let mut join = false;
    let (mut styled, mut history) = (false, 0u32);
    while let Some(a) = w.next() {
        let a = a?;
        if c.take(&a, w)? {
            continue;
        }
        let next = match a.as_str() {
            "--join" => {
                join = true;
                continue;
            }
            "--styled" => {
                styled = true;
                continue;
            }
            "--history" => {
                history = u32::try_from(number(w, "--history", 1..=u64::from(CAPTURE_ROWS))?)
                    .unwrap_or(CAPTURE_ROWS);
                continue;
            }
            "--screen" => CaptureSel::Screen,
            "--tail" => CaptureSel::Tail(
                u32::try_from(number(w, "--tail", 1..=u64::from(CAPTURE_ROWS))?)
                    .unwrap_or(CAPTURE_ROWS),
            ),
            "--rows" => {
                let v = w.value("--rows")?;
                let parsed = v.split_once(':').and_then(|(f, n)| {
                    let first = decimal(f)?;
                    let count = u32::try_from(decimal(n)?).ok()?;
                    (1..=CAPTURE_ROWS)
                        .contains(&count)
                        .then_some((first, count))
                });
                let (first, count) = parsed.ok_or_else(|| {
                    usage(format!(
                        "--rows {v:?}: FIRST:COUNT, a row id and from 1 to {CAPTURE_ROWS} rows"
                    ))
                })?;
                CaptureSel::Rows { first, count }
            }
            "--command" => CaptureSel::Command(number(w, "--command", 0..=u64::MAX)?),
            o => return Err(w.unknown(o)),
        };
        if what.replace(next).is_some() {
            return Err(usage(
                "capture takes one of --screen, --tail, --rows and --command",
            ));
        }
    }
    if (styled || history > 0) && !c.json {
        return Err(usage("capture: --styled and --history go with --json"));
    }
    if history > 0 && !matches!(what, None | Some(CaptureSel::Screen)) {
        return Err(usage(
            "capture: --history adds the rows above the screen and goes with --screen",
        ));
    }
    let reach = c.reach(w.cmd)?;
    Ok(ControlCommand::Capture(CaptureArgs {
        target: c.target,
        reach,
        what: what.unwrap_or(CaptureSel::Screen),
        join,
        json: c.json,
        token: c.token,
        styled,
        history,
    }))
}

fn parse_wait(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let mut a_ = WaitArgs {
        target: None,
        reach: Reach::Own,
        prompt: false,
        ended: false,
        text: None,
        silence_ms: None,
        exit: false,
        timeout_ms: TIMEOUT_DEFAULT_MS,
        json: false,
        token: None,
    };
    let mut timeout = false;
    while let Some(a) = w.next() {
        let a = a?;
        if c.take(&a, w)? {
            continue;
        }
        match a.as_str() {
            "--prompt" => a_.prompt = true,
            "--ended" => a_.ended = true,
            "--exit" => a_.exit = true,
            "--text" => {
                let t = w.value("--text")?;
                if t.is_empty() || t.len() > WAIT_TEXT_MAX || t.chars().any(char::is_control) {
                    return Err(usage(format!(
                        "--text: 1 to {WAIT_TEXT_MAX} bytes without control characters"
                    )));
                }
                if a_.text.replace(t).is_some() {
                    return Err(usage("wait: --text is given once"));
                }
            }
            "--silence" => {
                let ms = duration(
                    w,
                    "--silence",
                    u64::from(*SILENCE_MS.start())..=u64::from(*SILENCE_MS.end()),
                )?;
                if a_
                    .silence_ms
                    .replace(u32::try_from(ms).unwrap_or(*SILENCE_MS.end()))
                    .is_some()
                {
                    return Err(usage("wait: --silence is given once"));
                }
            }
            "--timeout" => {
                if timeout {
                    return Err(usage("wait: --timeout is given once"));
                }
                timeout = true;
                a_.timeout_ms = duration(w, "--timeout", 0..=TIMEOUT_MAX_MS)?;
            }
            o => return Err(w.unknown(o)),
        }
    }
    if !(a_.prompt || a_.ended || a_.text.is_some() || a_.silence_ms.is_some() || a_.exit) {
        return Err(usage(
            "wait needs at least one of --prompt, --ended, --text, --silence and --exit",
        ));
    }
    a_.reach = c.reach(w.cmd)?;
    a_.target = c.target;
    a_.json = c.json;
    a_.token = c.token;
    Ok(ControlCommand::Wait(a_))
}

fn parse_run(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let mut timeout: Option<u64> = None;
    let mut output: Option<RunOutput> = None;
    let mut no_pass = false;
    let mut words: Vec<String> = Vec::new();
    let mut rest = false;
    while let Some(a) = w.next() {
        let a = a?;
        if !rest {
            if c.take(&a, w)? {
                continue;
            }
            let next = match a.as_str() {
                "--timeout" => {
                    if timeout.is_some() {
                        return Err(usage("run: --timeout is given once"));
                    }
                    timeout = Some(duration(w, "--timeout", 0..=TIMEOUT_MAX_MS)?);
                    continue;
                }
                "--no-pass" => {
                    no_pass = true;
                    continue;
                }
                "--max-output" => RunOutput::Bytes(
                    u32::try_from(number(w, "--max-output", 1..=RUN_OUTPUT_MAX as u64)?)
                        .unwrap_or(0),
                ),
                "--no-output" => RunOutput::None,
                "--" => {
                    rest = true;
                    continue;
                }
                o if o.starts_with('-') => return Err(w.unknown(o)),
                // The command line starts: the words after it are its own.
                _ => {
                    rest = true;
                    words.push(a);
                    continue;
                }
            };
            if output.replace(next).is_some() {
                return Err(usage("run takes one of --max-output and --no-output, once"));
            }
            continue;
        }
        words.push(a);
    }
    let command = words.join(" ");
    if command.trim().is_empty() {
        return Err(usage("run needs the command line to run"));
    }
    if command.len() > RUN_COMMAND_MAX {
        return Err(usage(format!(
            "run: the command line is over {RUN_COMMAND_MAX} bytes"
        )));
    }
    if command.chars().any(|ch| ch != '\t' && ch.is_control()) {
        return Err(usage(
            "run: the command line is one line, without control characters",
        ));
    }
    let reach = c.reach(w.cmd)?;
    Ok(ControlCommand::Run(RunArgs {
        target: c.target,
        reach,
        timeout_ms: timeout.unwrap_or(TIMEOUT_DEFAULT_MS),
        output: output.unwrap_or(RunOutput::Default),
        no_pass,
        json: c.json,
        token: c.token,
        command,
    }))
}

fn parse_watch(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let (mut rows, mut events) = (false, false);
    let mut from: Option<WatchFrom> = None;
    while let Some(a) = w.next() {
        let a = a?;
        if c.take(&a, w)? {
            continue;
        }
        match a.as_str() {
            "--rows" => rows = true,
            "--events" => events = true,
            "--from" => {
                let v = w.value("--from")?;
                let f = match v.as_str() {
                    "now" => WatchFrom::Now,
                    "screen" => WatchFrom::Screen,
                    "oldest" => WatchFrom::Oldest,
                    _ => {
                        return Err(usage(format!("--from {v:?}: now, screen or oldest")));
                    }
                };
                if from.replace(f).is_some() {
                    return Err(usage("watch: --from is given once"));
                }
            }
            o => return Err(w.unknown(o)),
        }
    }
    if !c.json {
        return Err(usage("watch prints JSON lines only: add --json"));
    }
    let reach = c.reach(w.cmd)?;
    // Another account is sent no events: its watch follows the rows.
    if matches!(reach, Reach::Of(_)) {
        if events {
            return Err(usage(
                "watch: --events is not available for another account's sessions; use --rows",
            ));
        }
        rows = true;
    }
    if !rows && !events {
        rows = true;
        events = true;
    }
    if from.is_some() && !rows {
        return Err(usage("watch: --from goes with --rows"));
    }
    Ok(ControlCommand::Watch(WatchArgs {
        target: c.target,
        reach,
        rows,
        events,
        from: from.unwrap_or(WatchFrom::Now),
        token: c.token,
    }))
}

fn parse_commands(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let mut c = Common::default();
    let (mut after, mut max) = (None, None);
    while let Some(a) = w.next() {
        let a = a?;
        if c.take(&a, w)? {
            continue;
        }
        match a.as_str() {
            "--after" => {
                if after.replace(number(w, "--after", 0..=u64::MAX)?).is_some() {
                    return Err(usage("commands: --after is given once"));
                }
            }
            "--max" => {
                let n = number(w, "--max", 1..=u64::from(COMMANDS_MAX))?;
                if max
                    .replace(u16::try_from(n).unwrap_or(COMMANDS_MAX))
                    .is_some()
                {
                    return Err(usage("commands: --max is given once"));
                }
            }
            o => return Err(w.unknown(o)),
        }
    }
    let reach = c.reach(w.cmd)?;
    Ok(ControlCommand::Commands(CommandsArgs {
        target: c.target,
        reach,
        after: after.unwrap_or(0),
        max: max.unwrap_or(COMMANDS_MAX),
        json: c.json,
        token: c.token,
    }))
}

fn token_name(v: String) -> Result<String, ArgsError> {
    if token_name_ok(&v) {
        Ok(v)
    } else {
        Err(usage(format!(
            "token: {v:?} is not a token name (1 to 64 characters of letters, digits, `.`, `_` and `-`)"
        )))
    }
}

fn parse_token(w: &mut Words<'_>) -> Result<ControlCommand, ArgsError> {
    let op = match w.next().transpose()?.as_deref() {
        Some("mint") => {
            let mut name = None;
            let (mut rights, mut session, mut life, mut print) = (None, None, None, false);
            while let Some(a) = w.next() {
                let a = a?;
                match a.as_str() {
                    "--rights" => {
                        let v = w.value("--rights")?;
                        if rights.replace(parse_rights(&v).map_err(usage)?).is_some() {
                            return Err(usage("token mint: --rights is given once"));
                        }
                    }
                    "--session" => {
                        let s = w.value("--session")?;
                        if !is_session_name(&s) {
                            return Err(usage(format!(
                                "--session {s:?}: a session name is 1 to 64 characters of letters, digits, `.`, `_` and `-`"
                            )));
                        }
                        if session.replace(s).is_some() {
                            return Err(usage("token mint: --session is given once"));
                        }
                    }
                    "--life" => {
                        let ms = duration(w, "--life", 1000..=90 * 86_400_000)?;
                        if ms % 1000 != 0 {
                            return Err(usage("--life: whole seconds"));
                        }
                        if life
                            .replace(u32::try_from(ms / 1000).unwrap_or(u32::MAX))
                            .is_some()
                        {
                            return Err(usage("token mint: --life is given once"));
                        }
                    }
                    "--print" => print = true,
                    o if !o.starts_with('-') && name.is_none() => name = Some(token_name(a)?),
                    o => return Err(w.unknown(o)),
                }
            }
            let name = name.ok_or_else(|| usage("token mint needs the token's NAME"))?;
            let rights = rights.ok_or_else(|| {
                usage("token mint needs --rights LIST (read_screen, read_history, read, write)")
            })?;
            TokenOp::Mint {
                name,
                rights,
                session,
                life_s: life.unwrap_or(0),
                print,
            }
        }
        Some("ls") => {
            let mut json = false;
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "--json" => json = true,
                    o => return Err(w.unknown(o)),
                }
            }
            TokenOp::Ls { json }
        }
        Some("revoke") => {
            let mut name = None;
            while let Some(a) = w.next() {
                let a = a?;
                match a.as_str() {
                    o if !o.starts_with('-') && name.is_none() => name = Some(token_name(a)?),
                    o => return Err(w.unknown(o)),
                }
            }
            TokenOp::Revoke {
                name: name.ok_or_else(|| usage("token revoke needs the token's NAME"))?,
            }
        }
        _ => return Err(usage("token: the subcommand is mint, ls or revoke")),
    };
    Ok(ControlCommand::Token(op))
}

/// Fuzz bodies (`fuzz/fuzz_targets/ctl_*.rs` and the stable replay test).
pub mod fuzz {
    /// The target parser: never panics, and what parses prints back to a
    /// text that parses to the same target.
    pub fn ctl_target(data: &[u8]) {
        let Ok(s) = std::str::from_utf8(data) else {
            return;
        };
        if let Ok(t) = super::parse_target(s) {
            let again = super::parse_target(&t.to_string());
            assert_eq!(again.as_ref(), Ok(&t), "{s:?} printed as {t}");
        }
    }

    /// The read cursor's text form: never panics, and what parses prints
    /// back to the same text.
    pub fn ctl_cursor(data: &[u8]) {
        let Ok(s) = std::str::from_utf8(data) else {
            return;
        };
        if let Some(c) = super::parse_cursor(s) {
            assert_eq!(super::cursor_text(&c), s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(session: Option<&str>, tab: Option<TabSel>, pane: Option<PaneSel>) -> Target {
        Target {
            session: session.map(str::to_owned),
            tab,
            pane,
        }
    }

    #[test]
    fn every_target_form_parses_and_prints_back() {
        use PaneSel as P;
        use TabSel as T;
        let table: &[(&str, Target)] = &[
            ("work", t(Some("work"), None, None)),
            ("work:2", t(Some("work"), Some(T::Position(2)), None)),
            (
                "work:2.3",
                t(Some("work"), Some(T::Position(2)), Some(P::Position(3))),
            ),
            ("work:@7", t(Some("work"), Some(T::Id(7)), None)),
            (
                "work:@7.%9",
                t(Some("work"), Some(T::Id(7)), Some(P::Id(9))),
            ),
            ("work:%12", t(Some("work"), None, Some(P::Id(12)))),
            ("%12", t(None, None, Some(P::Id(12)))),
            ("@4", t(None, Some(T::Id(4)), None)),
            ("@4.2", t(None, Some(T::Id(4)), Some(P::Position(2)))),
            (":1", t(None, Some(T::Position(1)), None)),
            (":1.2", t(None, Some(T::Position(1)), Some(P::Position(2)))),
            (":%3", t(None, None, Some(P::Id(3)))),
            ("tmux:dev", t(Some("tmux:dev"), None, None)),
            (
                "tmux:dev:1.1",
                t(Some("tmux:dev"), Some(T::Position(1)), Some(P::Position(1))),
            ),
            ("w", t(Some("w"), None, None)),
            ("a.b-c_d", t(Some("a.b-c_d"), None, None)),
            // An exact name and an id, alone and as the session part.
            ("=work", t(Some("=work"), None, None)),
            (
                "=work:2.1",
                t(Some("=work"), Some(T::Position(2)), Some(P::Position(1))),
            ),
            ("$7", t(Some("$7"), None, None)),
            ("$7:%12", t(Some("$7"), None, Some(P::Id(12)))),
            (
                "=tmux:dev:1.1",
                t(
                    Some("=tmux:dev"),
                    Some(T::Position(1)),
                    Some(P::Position(1)),
                ),
            ),
            ("%0", t(None, None, Some(P::Id(0)))),
        ];
        for (text, want) in table {
            let got = parse_target(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(&got, want, "{text}");
            assert_eq!(parse_target(&got.to_string()).as_ref(), Ok(want), "{text}");
        }
        // `:%3` prints as `%3`, the same target.
        assert_eq!(parse_target(":%3").unwrap().to_string(), "%3");
    }

    #[test]
    fn targets_that_do_not_parse() {
        for bad in [
            "",
            ":",
            "work:",
            "work:0",
            "work:1.0",
            "work:01",
            "work:1.",
            "work:.1",
            "work:1.2.3",
            "work:x",
            "work:@",
            "work:@x",
            "work:%",
            "work:%-1",
            "work:+1",
            "work:%1.2",
            "%",
            "%01",
            "%1x",
            "@",
            "@1.",
            "@1.0",
            "w o",
            "wörk",
            "a/b",
            "work::1",
            "tmux:",
            "tmux::1",
            "=",
            "=:1",
            "==work",
            "$",
            "$x",
            "$07",
            "$-1",
            "$1.5",
            "=$1",
            "$=w",
            "w=x",
            "work:99999999999",
            "%99999999999999999999",
            &"w".repeat(65),
            &format!("w:{}", "1".repeat(TARGET_MAX)),
        ] {
            assert!(parse_target(bad).is_err(), "{bad:?}");
        }
        // Largest values that fit.
        assert!(parse_target("w:4294967295").is_ok());
        assert!(parse_target("w:4294967296").is_err());
        assert!(parse_target("%18446744073709551615").is_ok());
        assert!(parse_target("%18446744073709551616").is_err());
    }

    #[test]
    fn durations_are_a_number_and_a_unit() {
        assert_eq!(parse_duration("0ms"), Some(0));
        assert_eq!(parse_duration("500ms"), Some(500));
        assert_eq!(parse_duration("10s"), Some(10_000));
        assert_eq!(parse_duration("2m"), Some(120_000));
        assert_eq!(parse_duration("3h"), Some(10_800_000));
        assert_eq!(parse_duration("90d"), Some(90 * 86_400_000));
        for bad in [
            "",
            "10",
            "s",
            "1.5s",
            "-1s",
            "+1s",
            " 1s",
            "1s ",
            "1 s",
            "01s",
            "1S",
            "1sec",
            "1ms5",
            "91d",
            "99999999999999999999ms",
            "1µs",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hex_is_pairs_of_digits() {
        assert_eq!(decode_hex("1b5b41"), Some(vec![0x1b, 0x5b, 0x41]));
        assert_eq!(decode_hex("1B 5b 41"), Some(vec![0x1b, 0x5b, 0x41]));
        assert_eq!(decode_hex("00ff"), Some(vec![0, 255]));
        for bad in [
            "", " ", "1", "1b5", "1b 5", "1b  5b", " 1b", "1b ", "zz", "0x1b", "1b\n", "1b,5b",
        ] {
            assert_eq!(decode_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn rights_lists() {
        assert_eq!(parse_rights("read_screen"), Ok(Rights(Rights::READ_SCREEN)));
        assert_eq!(parse_rights("read,write"), Ok(Rights::ALL));
        // The word of the right that asked a person names its successor.
        for gone in ["write_ask", "read,write-ask"] {
            let e = parse_rights(gone).unwrap_err();
            assert!(e.contains("use \"write\""), "{e}");
        }
        assert_eq!(
            parse_rights("read_history,write,read_screen"),
            Ok(Rights(
                Rights::READ_HISTORY | Rights::WRITE | Rights::READ_SCREEN
            ))
        );
        for bad in [
            "",
            ",",
            "read,",
            "admin",
            "Write",
            "read screen",
            "read_screen,,write",
        ] {
            assert!(parse_rights(bad).is_err(), "{bad:?}");
        }
        // Every word names one or more of the daemon's rights, and every
        // right has a word.
        let all = RIGHT_WORDS.iter().fold(0, |a, (_, b)| a | b);
        assert_eq!(all, Rights::KNOWN);
    }

    #[test]
    fn read_cursors_as_text() {
        let c = ReadCursor {
            instance: Instance(1),
            epoch: 3,
            row: 1224,
        };
        assert_eq!(cursor_text(&c), "1.3.1224");
        assert_eq!(parse_cursor("1.3.1224"), Some(c));
        assert_eq!(
            parse_cursor("4294967295.18446744073709551615.0"),
            Some(ReadCursor {
                instance: Instance(u32::MAX),
                epoch: u64::MAX,
                row: 0
            })
        );
        for bad in [
            "",
            "1.3",
            "1.3.4.5",
            "1..4",
            "a.b.c",
            "01.3.4",
            "4294967296.0.0",
            "1.3.4 ",
            "-1.3.4",
            "1.3.+4",
        ] {
            assert_eq!(parse_cursor(bad), None, "{bad:?}");
        }
    }

    fn cmd(words: &[&str]) -> Result<ControlCommand, String> {
        let args: Vec<std::ffi::OsString> = words.iter().map(Into::into).collect();
        match super::super::parse_session_command(&args) {
            Some(Ok(super::super::SessionCommand::Control(c))) => Ok(c),
            Some(Ok(other)) => panic!("{other:?}"),
            Some(Err(e)) => Err(e.0),
            None => panic!("not a session command: {words:?}"),
        }
    }

    #[test]
    fn send_key_takes_key_names_and_no_text() {
        use crabitty_session_proto::automation::{Key, KeyMods};
        let Ok(ControlCommand::Send(a)) = cmd(&[
            "send", "-t", "%3", "--key", "C-c", "Enter", "--json", "--key", "BTab",
        ]) else {
            panic!()
        };
        let SendText::Keys(keys) = &a.text else {
            panic!("{:?}", a.text)
        };
        assert_eq!(
            keys.iter().map(|k| (k.key, k.mods.0)).collect::<Vec<_>>(),
            [
                (Key::Char('c'), KeyMods::CTRL),
                (Key::Enter, 0),
                (Key::Tab, KeyMods::SHIFT),
            ]
        );
        assert!(a.json);
        assert_eq!(a.target, Some(parse_target("%3").unwrap()));
        // A lone `-` after --key is the key `-`.
        let Ok(ControlCommand::Send(a)) = cmd(&["send", "--key", "-"]) else {
            panic!()
        };
        assert!(matches!(&a.text, SendText::Keys(k) if k[0].key == Key::Char('-')));
        // An unknown name is named; keys and text do not mix.
        let e = cmd(&["send", "--key", "Enterr"]).unwrap_err();
        assert!(e.contains("\"Enterr\""), "{e}");
        for bad in [
            &["send", "--key"][..],
            &["send", "--key", "--json"],
            &["send", "--key", "Enter", "--enter"],
            &["send", "--paste", "--key", "Enter"],
            &["send", "--key", "Enter", "--hex"],
            &["send", "-", "--key", "Enter"],
            &["send", "--key", "Enter", "--", "text"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn capture_takes_styled_rows_and_history_with_json() {
        let Ok(ControlCommand::Capture(a)) = cmd(&[
            "capture",
            "--json",
            "--styled",
            "--screen",
            "--history",
            "50",
        ]) else {
            panic!()
        };
        assert!(a.styled && a.json);
        assert_eq!((a.what, a.history), (CaptureSel::Screen, 50));
        let Ok(ControlCommand::Capture(a)) = cmd(&["capture", "--json", "--history", "1"]) else {
            panic!()
        };
        assert_eq!(
            (a.what, a.history, a.styled),
            (CaptureSel::Screen, 1, false)
        );
        for bad in [
            &["capture", "--styled"][..],
            &["capture", "--history", "5"],
            &["capture", "--json", "--tail", "5", "--history", "5"],
            &["capture", "--json", "--history", "0"],
            &["capture", "--json", "--history", "2001"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_ways_to_a_daemon_are_checked_as_attach_checks_them() {
        let reach = |w: &[&str]| cmd(w).map(|c| c.reach().clone());
        for c in ["send", "run"] {
            assert_eq!(
                reach(&[c, "-H", "box", "-t", "work", "x"]),
                Ok(Reach::Host("box".into()))
            );
            assert_eq!(
                reach(&[c, "--of", "dana", "x"]),
                Ok(Reach::Of("dana".into()))
            );
            assert_eq!(
                reach(&[c, "-D", "build box", "--via", "hosted", "x"]),
                Ok(Reach::Paired {
                    name: "build box".into(),
                    via: Some(PairedVia::Hosted)
                })
            );
            assert_eq!(reach(&[c, "x"]), Ok(Reach::Own));
            // Once the text started, -H is text.
            let got = cmd(&[c, "x", "-H", "box"]).unwrap();
            assert_eq!(got.reach(), &Reach::Own);
        }
        // An account by number: `#1001`, on Windows (where `#N` is no
        // account) its security identifier.
        let by_number = if cfg!(windows) {
            "S-1-5-21-1-2-3-1001"
        } else {
            "#1001"
        };
        for c in ["capture", "commands"] {
            assert_eq!(
                reach(&[c, "--of", by_number]),
                Ok(Reach::Of(by_number.into()))
            );
        }
        assert_eq!(
            reach(&["wait", "-H", "box", "--prompt"]),
            Ok(Reach::Host("box".into()))
        );
        let Ok(ControlCommand::Mcp(m)) = cmd(&["mcp", "-H", "box", "-t", "work"]) else {
            panic!()
        };
        assert_eq!(m.reach, Reach::Host("box".into()));
        assert_eq!(m.session.as_deref(), Some("work"));
        // `token` is this machine's only.
        assert!(cmd(&["token", "ls", "-H", "box"]).is_err());
        for (words, want) in [
            // The alias and account checks of `attach`.
            (&["send", "-H", "-oProxyCommand=x", "y"][..], "-H"),
            (&["send", "-H", "a b", "y"], "-H"),
            (&["capture", "--of", "1001"], "--of"),
            (&["capture", "--of", "-x"], "--of"),
            (&["capture", "-D", ""], "-D"),
            (&["capture", "--via", "sideways"], "--via"),
            // Its exclusions, in its words.
            (
                &["send", "--of", "dana", "-H", "box", "x"],
                "--of and -H exclude each other",
            ),
            (
                &["capture", "-H", "box", "--of", "dana"],
                "--of and -H exclude each other",
            ),
            (
                &["capture", "--of", "dana", "-D", "p"],
                "--of and -D exclude each other",
            ),
            (
                &["capture", "-D", "p", "-H", "box"],
                "-D and -H exclude each other",
            ),
            (&["capture", "--via", "direct"], "--via needs -D NAME"),
            (
                &["mcp", "--of", "dana", "-H", "box"],
                "--of and -H exclude each other",
            ),
            // Tokens: none with --of; no keychain name with -H or -D.
            (
                &["capture", "--of", "dana", "--token-stdin"],
                "another account",
            ),
            (
                &["capture", "--of", "dana", "--token-name", "ci"],
                "another account",
            ),
            (
                &["capture", "-H", "box", "--token-name", "ci"],
                "--token-stdin",
            ),
            (
                &["capture", "-D", "p", "--token-name", "ci"],
                "--token-stdin",
            ),
            // The MCP server has no --token-stdin: its sentence names none.
            (
                &["mcp", "-H", "box", "--token-name", "ci"],
                "the server opens without a token",
            ),
            (
                &["mcp", "-D", "p", "--token-name", "ci"],
                "the server opens without a token",
            ),
            (
                &["mcp", "--of", "dana", "--token-name", "ci"],
                "another account",
            ),
            // Another account is sent no events.
            (
                &["watch", "--of", "dana", "--events", "--json"],
                "--events is not available",
            ),
        ] {
            let e = cmd(words).expect_err(&format!("{words:?}"));
            assert!(e.contains(want), "{words:?}: {e}");
        }
        // A far token on standard input is the person's own choice.
        let Ok(ControlCommand::Capture(c)) = cmd(&["capture", "-H", "box", "--token-stdin"]) else {
            panic!()
        };
        assert_eq!(c.token, Some(TokenSource::Stdin));
        // Another account's watch follows the rows.
        let Ok(ControlCommand::Watch(w)) = cmd(&["watch", "--of", "dana", "--json"]) else {
            panic!()
        };
        assert!(w.rows && !w.events);
    }

    #[test]
    fn send_words() {
        let ControlCommand::Send(s) = cmd(&["send", "-t", "w:1.2", "echo", "hi"]).unwrap() else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Bytes(b"echo hi".to_vec()));
        assert_eq!(s.target, Some(parse_target("w:1.2").unwrap()));
        assert!(!s.enter && !s.paste && !s.json && s.token.is_none());
        // After the first word of text, every word is text.
        let ControlCommand::Send(s) = cmd(&["send", "--enter", "ls", "-la", "--json"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Bytes(b"ls -la --json".to_vec()));
        assert!(s.enter && !s.json);
        let ControlCommand::Send(s) = cmd(&["send", "--", "--json"]).unwrap() else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Bytes(b"--json".to_vec()));
        let ControlCommand::Send(s) = cmd(&["send", "--hex", "1b", "5b41"]).unwrap() else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Bytes(vec![0x1b, 0x5b, 0x41]));
        let ControlCommand::Send(s) = cmd(&["send", "--token-name", "bot", "-"]).unwrap() else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Stdin);
        assert_eq!(s.token, Some(TokenSource::Keychain("bot".into())));
        let ControlCommand::Send(s) = cmd(&["send", "--enter", ""]).unwrap() else {
            unreachable!()
        };
        assert_eq!(s.text, SendText::Bytes(Vec::new()));
        let big = "x".repeat(SEND_MAX);
        assert!(cmd(&["send", &big]).is_ok());
        for bad in [
            &["send"][..],
            &["send", ""],
            &["send", "--hex", "1"],
            &["send", "--hex", "zz"],
            &["send", "--paste", "--hex", "41"],
            &["send", "-", "x"],
            &["send", "--token-stdin", "-"],
            &["send", "--token-stdin", "--token-name", "a", "x"],
            &["send", "--token-name", "a b", "x"],
            &["send", "--token", "ct1-00", "x"],
            &["send", "-t", "w:0", "x"],
            &["send", "-t", "a", "-t", "b", "x"],
            &["send", "--nope", "x"],
            &["send", &format!("{big}x")],
            &["send", "--enter", &big],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn capture_wait_run_watch_commands_words() {
        let ControlCommand::Capture(c) = cmd(&["capture"]).unwrap() else {
            unreachable!()
        };
        assert_eq!(c.what, CaptureSel::Screen);
        let ControlCommand::Capture(c) = cmd(&["capture", "--rows", "1200:24", "--join"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(
            c.what,
            CaptureSel::Rows {
                first: 1200,
                count: 24
            }
        );
        assert!(c.join);
        let ControlCommand::Capture(c) = cmd(&["capture", "--tail", "2000", "--json"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(c.what, CaptureSel::Tail(2000));
        for bad in [
            &["capture", "--tail", "0"][..],
            &["capture", "--tail", "2001"],
            &["capture", "--tail", "1", "--screen"],
            &["capture", "--rows", "1:0"],
            &["capture", "--rows", "1"],
            &["capture", "--rows", "1:2001"],
            &["capture", "--command", "x"],
            &["capture", "extra"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
        let ControlCommand::Wait(w) =
            cmd(&["wait", "--prompt", "--text", "done", "--timeout", "15m"]).unwrap()
        else {
            unreachable!()
        };
        assert!(w.prompt && !w.ended);
        assert_eq!(w.text.as_deref(), Some("done"));
        assert_eq!(w.timeout_ms, 900_000);
        let ControlCommand::Wait(w) = cmd(&["wait", "--silence", "250ms"]).unwrap() else {
            unreachable!()
        };
        assert_eq!((w.silence_ms, w.timeout_ms), (Some(250), 60_000));
        for bad in [
            &["wait"][..],
            &["wait", "--timeout", "1s"],
            &["wait", "--silence", "249ms"],
            &["wait", "--silence", "11m"],
            &["wait", "--exit", "--timeout", "25h"],
            &["wait", "--exit", "--timeout", "10"],
            &["wait", "--text", ""],
            &["wait", "--text", &"x".repeat(257)],
            &["wait", "--text", "a\nb"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
        // A backslash is text like any other.
        assert!(cmd(&["wait", "--text", "a\\nb"]).is_ok());
        assert!(cmd(&["wait", "--text", "a\u{1b}b"]).is_err());
        let ControlCommand::Run(r) =
            cmd(&["run", "-t", "s", "--no-pass", "ls", "-la", "--json"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(r.command, "ls -la --json");
        assert!(r.no_pass && !r.json);
        assert_eq!(r.output, RunOutput::Default);
        let ControlCommand::Run(r) =
            cmd(&["run", "--no-output", "--timeout", "0s", "--", "-x"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(
            (r.command.as_str(), r.output, r.timeout_ms),
            ("-x", RunOutput::None, 0)
        );
        for bad in [
            &["run"][..],
            &["run", " "],
            &["run", "--no-output", "--max-output", "5", "x"],
            &["run", "--max-output", "0", "x"],
            &["run", "--max-output", "983041", "x"],
            &["run", &"x".repeat(4097)],
            &["run", "a\rb"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
        assert!(cmd(&["run", "a\tb"]).is_ok());
        assert!(cmd(&["run", "a\u{1b}b"]).is_err());
        let ControlCommand::Watch(w) = cmd(&["watch", "--json"]).unwrap() else {
            unreachable!()
        };
        assert!(w.rows && w.events);
        assert_eq!(w.from, WatchFrom::Now);
        let ControlCommand::Watch(w) =
            cmd(&["watch", "--rows", "--from", "oldest", "--json"]).unwrap()
        else {
            unreachable!()
        };
        assert!(w.rows && !w.events);
        assert_eq!(w.from, WatchFrom::Oldest);
        for bad in [
            &["watch"][..],
            &["watch", "--rows"],
            &["watch", "--events", "--from", "now", "--json"],
            &["watch", "--from", "later", "--json"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
        let ControlCommand::Commands(c) =
            cmd(&["commands", "--after", "17", "--max", "5"]).unwrap()
        else {
            unreachable!()
        };
        assert_eq!((c.after, c.max), (17, 5));
        assert!(cmd(&["commands", "--max", "129"]).is_err());
        assert!(cmd(&["commands", "--max", "0"]).is_err());
    }

    #[test]
    fn token_words() {
        let ControlCommand::Token(TokenOp::Mint {
            name,
            rights,
            session,
            life_s,
            print,
        }) = cmd(&[
            "token",
            "mint",
            "ci",
            "--rights",
            "read,write",
            "--session",
            "work",
            "--life",
            "7d",
            "--print",
        ])
        .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(name, "ci");
        assert_eq!(rights, Rights(Rights::READS | Rights::WRITE));
        assert_eq!(session.as_deref(), Some("work"));
        assert_eq!(life_s, 7 * 86_400);
        assert!(print);
        assert_eq!(
            cmd(&["token", "ls", "--json"]).unwrap(),
            ControlCommand::Token(TokenOp::Ls { json: true })
        );
        assert_eq!(
            cmd(&["token", "revoke", "ci"]).unwrap(),
            ControlCommand::Token(TokenOp::Revoke { name: "ci".into() })
        );
        for bad in [
            &["token"][..],
            &["token", "mint", "ci"],
            &["token", "mint", "--rights", "read"],
            &["token", "mint", "a b", "--rights", "read"],
            &["token", "mint", "ci", "--rights", "root"],
            &["token", "mint", "ci", "--rights", "read", "--life", "500ms"],
            &[
                "token", "mint", "ci", "--rights", "read", "--life", "1500ms",
            ],
            &["token", "mint", "ci", "--rights", "read", "--life", "91d"],
            &[
                "token",
                "mint",
                "ci",
                "--rights",
                "read",
                "--session",
                "a:b",
            ],
            &["token", "mint", "ci", "--rights", "read", "ct1-00"],
            &["token", "ls", "x"],
            &["token", "revoke"],
            &["token", "revoke", "a", "b"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn mcp_flags() {
        assert_eq!(cmd(&["mcp"]), Ok(ControlCommand::Mcp(McpArgs::default())));
        assert_eq!(
            cmd(&[
                "mcp",
                "-t",
                "work",
                "--rights",
                "read_history",
                "--token-name",
                "agent",
            ]),
            Ok(ControlCommand::Mcp(McpArgs {
                session: Some("work".into()),
                rights: Rights(Rights::READ_HISTORY),
                token: Some("agent".into()),
                reach: Reach::Own,
                history_output: false,
                history_remote: false,
            }))
        );
        // The two history flags, alone, together and with -H; never with
        // --of or -D, never twice.
        assert_eq!(
            cmd(&["mcp", "--history-output"]),
            Ok(ControlCommand::Mcp(McpArgs {
                history_output: true,
                ..McpArgs::default()
            }))
        );
        assert_eq!(
            cmd(&["mcp", "--history-remote", "-H", "box", "--history-output"]),
            Ok(ControlCommand::Mcp(McpArgs {
                reach: Reach::Host("box".into()),
                history_output: true,
                history_remote: true,
                ..McpArgs::default()
            }))
        );
        for bad in [
            &["mcp", "--history-output", "--of", "dana"][..],
            &["mcp", "-D", "phone", "--history-remote"],
            &["mcp", "--history-output", "--history-output"],
            &["mcp", "--history-remote", "--history-remote"],
            &["mcp", "--history-output=yes"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            cmd(&["mcp", "--rights", "read,write"]),
            Ok(ControlCommand::Mcp(McpArgs {
                rights: Rights::ALL,
                ..McpArgs::default()
            }))
        );
        assert_eq!(
            cmd(&["mcp", "--rights", "read_screen"]),
            Ok(ControlCommand::Mcp(McpArgs {
                rights: Rights(Rights::READ_SCREEN),
                ..McpArgs::default()
            }))
        );
        for bad in [
            &["mcp", "--rights", "write_ask"][..],
            &["mcp", "--rights", "admin"],
            &["mcp", "-t", "work:1.2"],
            &["mcp", "-t", "%3"],
            &["mcp", "-t", "a", "-t", "b"],
            &["mcp", "--token-stdin"],
            &["mcp", "--token-name", "a b"],
            &["mcp", "--token-name", "a", "--token-name", "b"],
            &["mcp", "--json"],
            &["mcp", "extra"],
            &["mcp", "--rights", "read", "--rights", "read"],
        ] {
            assert!(cmd(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_fuzz_bodies_hold_on_the_table() {
        for s in ["work:2.3", "%1", "@2.%3", ":1", "tmux:a:1", "x"] {
            fuzz::ctl_target(s.as_bytes());
        }
        for s in ["1.2.3", "0.0.0", "bad"] {
            fuzz::ctl_cursor(s.as_bytes());
        }
    }

    // Broken, this would show a move naming the wrong thing: a session
    // read as a tab (a whole session moved when one tab was meant), a tab
    // read as a pane, or a form the terminal client's prompt offers
    // (NAME, NAME:N, @ID, %ID) refused.
    #[test]
    fn a_move_source_is_a_session_a_tab_or_a_pane() {
        use PaneSel as P;
        use TabSel as T;
        let src = |s: &str| parse_move_source("-s", s);
        assert_eq!(src("work"), Ok(MoveSource::Session("work".into())));
        assert_eq!(src("=work"), Ok(MoveSource::Session("=work".into())));
        assert_eq!(src("$7"), Ok(MoveSource::Session("$7".into())));
        assert_eq!(
            src("work:2"),
            Ok(MoveSource::Tab(t(Some("work"), Some(T::Position(2)), None)))
        );
        assert_eq!(
            src("work:@31"),
            Ok(MoveSource::Tab(t(Some("work"), Some(T::Id(31)), None)))
        );
        assert_eq!(
            src("@31"),
            Ok(MoveSource::Tab(t(None, Some(T::Id(31)), None)))
        );
        assert_eq!(
            src(":2"),
            Ok(MoveSource::Tab(t(None, Some(T::Position(2)), None)))
        );
        assert_eq!(
            src("%12"),
            Ok(MoveSource::Pane(t(None, None, Some(P::Id(12)))))
        );
        assert_eq!(
            src("work:%12"),
            Ok(MoveSource::Pane(t(Some("work"), None, Some(P::Id(12)))))
        );
        assert_eq!(
            src("work:2.1"),
            Ok(MoveSource::Pane(t(
                Some("work"),
                Some(T::Position(2)),
                Some(P::Position(1))
            )))
        );
        assert_eq!(
            src("@31.2"),
            Ok(MoveSource::Pane(t(
                None,
                Some(T::Id(31)),
                Some(P::Position(2))
            )))
        );
        // A session alone names its active tab as a target.
        assert_eq!(
            MoveSource::Session("work".into()).target(),
            t(Some("work"), None, None)
        );
        for bad in [
            "", "a b", "work:0", "%x", "@", "work:", ":", "$x", "work:1.0",
        ] {
            let e = src(bad).unwrap_err();
            assert!(e.starts_with(&format!("-s {bad:?}: ")), "{bad:?}: {e}");
            assert!(e.contains("a tab is SESSION:N"), "{e}");
        }
        // Only a position without a session leaves the session to the
        // place the command runs in; ids name theirs anywhere.
        let own = |s: &str| needs_own_session(&parse_target(s).unwrap());
        assert!(own(":2") && own(":1.2"));
        assert!(!own("%3") && !own(":%3") && !own("@4") && !own("@4.1") && !own("w:1"));
    }
}
