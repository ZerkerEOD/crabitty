//! Command-line options shared by both shells.
//!
//! ```text
//! <binary> [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]
//!          [--profile NAME] [--tab] [--new-instance]
//!          [--restore | --no-restore]
//!          [--startup-trace[=PATH]] [--exit-after first-frame|first-content]
//!          [-e PROGRAM [ARGS...]]
//! <binary> +import-theme FILE [--name NAME] [--force]
//! <binary> +terminfo
//! <binary> --version | --help
//! ```
//!
//! `--exit-after` exists for the startup harness and the window smoke tests
//! (renderer spec section 13.5); it is documented, not hidden.
//!
//! Single-instance mode (daily-driver spec section 10): `--profile` and
//! `--tab` travel to the running instance; `--new-instance`, `--config`,
//! `-o`, `--startup-trace` and `--exit-after` bypass it
//! ([`LaunchOptions::bypasses_instance`]). `+` subcommands (spec 9.4,
//! 14.1) run in the launching process and never reach an instance.
//!
//! **Session commands** (remote-sessions spec 8): a first argument that is
//! one of the bare words of spec 8.1 (`new`, `attach`, `ls`, … and their
//! aliases) is a [`SessionCommand`], parsed by [`parse_session_command`]
//! before [`parse_args`]. The launcher links no session code: it checks the
//! command line, then `exec`s the session executable with
//! [`session_argv`] (`--window` commands instead go to the GUI as a
//! [`SessionWindow`]). The session executable parses the same words again
//! with the same function, so both sides agree on the grammar.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use crabitty_session_proto::ids::SessionId;
use crabitty_session_proto::intent::SizePolicy;
use crabitty_session_proto::msg::SessionInfo;
use crabitty_session_proto::text::is_session_name;

use crate::trace::TraceSink;

pub mod control;
pub mod keys;

/// When to exit on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExitAfter {
    /// After the first frame is presented.
    FirstFrame,
    /// After the first frame containing program output is presented.
    FirstContent,
}

/// What the user asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    /// `--config PATH`: replaces the user config file.
    pub config: Option<PathBuf>,
    /// `-o KEY=VALUE`: command-line config layer.
    pub overrides: Vec<String>,
    /// `--working-directory DIR`.
    pub working_directory: Option<PathBuf>,
    /// `--startup-trace[=PATH]`.
    pub startup_trace: Option<TraceSink>,
    /// `--exit-after`.
    pub exit_after: Option<ExitAfter>,
    /// `-e PROGRAM ARGS...`: everything after `-e`.
    pub command: Vec<OsString>,
    /// `--profile NAME` (spec 8.4): user or `auto:` profile id.
    pub profile: Option<String>,
    /// `--tab`: open as a tab of the running instance's most recently
    /// focused window (a launch that starts its own process opens a
    /// window).
    pub tab: bool,
    /// `--new-instance`: never join or become the single instance.
    pub new_instance: bool,
    /// `--session` and its `--session-*` modifiers: open a session window
    /// instead of a local one (remote-sessions spec 8.3, `attach --window`
    /// and `new --window`). For a new session, `profile`,
    /// `working_directory` and `command` describe its first pane.
    pub session: Option<SessionWindow>,
    /// `--restore` (`Some(true)`): bring back the windows of the last run
    /// whatever the `restore` keys say. `--no-restore` (`Some(false)`):
    /// leave them alone at this start. The last one given counts. Only a
    /// process that shows its own first window looks at it.
    pub restore: Option<bool>,
    /// `--layout-file` and its `--layout-*` companions: the windows of a
    /// layout file instead of a first window. Written by `layout apply`
    /// when no instance runs; not for a person to type. (Boxed: few starts
    /// have one.)
    pub layout: Option<Box<LayoutStart>>,
    /// A connection a plugin asked for (plugin API 1.6, `terminal3.open-ssh`
    /// and contributed profiles with ssh facts): the pane's program is ssh,
    /// built by [`crate::env::pane_command_with`] from these checked facts
    /// (never from `command`, which is then not used), and the pane keeps
    /// them as its fact ([`crate::PaneLaunch::remote`]). Not a command-line
    /// option: set by the window, never parsed. (Boxed: few starts have
    /// one.)
    pub remote: Option<Box<crate::remote_launch::RemoteLaunch>>,
}

/// A layout file to open at the start (window-restore spec 7.3): what
/// `layout apply` asked for when no instance was running to ask. It says
/// which file and which bytes were meant, nothing more: the process that
/// gets it reads the file itself, compares the hash and decides about
/// trust, as it does for a request from another process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutStart {
    /// `--layout-file PATH`: an absolute path of at most
    /// [`MAX_LAYOUT_START_PATH_BYTES`].
    pub path: PathBuf,
    /// `--layout-hash HEX`: the SHA-256 of the bytes that were read.
    pub file_hash: [u8; 32],
    /// `--layout-own`: the file was found to be one of the user's own
    /// layouts. Only a claim.
    pub user: bool,
    /// `--layout-json`: what was opened is printed as one JSON object.
    pub json: bool,
}

/// Longest `--layout-file` value, in bytes (the IPC cap).
pub const MAX_LAYOUT_START_PATH_BYTES: usize = 4096;

impl LayoutStart {
    /// The GUI command-line options carrying this start (the inverse of
    /// [`parse_args`]'s `--layout-*` options).
    #[must_use]
    pub fn gui_args(&self) -> Vec<OsString> {
        let mut hex = String::with_capacity(64);
        for byte in self.file_hash {
            hex.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
            hex.push(char::from_digit(u32::from(byte & 15), 16).unwrap_or('0'));
        }
        let mut a: Vec<OsString> = vec![
            "--layout-file".into(),
            self.path.clone().into(),
            "--layout-hash".into(),
            hex.into(),
        ];
        for (on, flag) in [(self.user, "--layout-own"), (self.json, "--layout-json")] {
            if on {
                a.push(flag.into());
            }
        }
        a
    }
}

/// 64 hexadecimal digits as the 32 bytes they spell.
fn hash_from_hex(digits: &str) -> Option<[u8; 32]> {
    let digits = digits.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let mut hash = [0u8; 32];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in hash.iter_mut().zip(pairs) {
        let high = char::from(*high).to_digit(16)?;
        let low = char::from(*low).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(hash)
}

/// Which pane a new session window focuses once its first layout arrives
/// (the overview's Enter on a session that is not open here): the daemon's
/// ids. In-process only: never on a command line, the wire or the IPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusHint {
    /// A pane of a tab: its tab is selected and the pane focused.
    Pane {
        /// The tab (the daemon's id).
        tab: crabitty_session_proto::ids::TabId,
        /// The pane (the daemon's id).
        pane: crabitty_session_proto::ids::PaneId,
    },
    /// A parked pane: restored beside the focused pane.
    Parked(crabitty_session_proto::ids::PaneId),
}

/// A session window to open (remote-sessions spec 8.3): what `--window`
/// asks the GUI for, through the instance (`OpenSession`, IPC version 2)
/// or on the GUI's command line ([`SessionWindow::gui_args`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionWindow {
    /// `-H HOST`: an SSH alias (spec 7.2's rule); `None`: the local daemon.
    pub host: Option<String>,
    /// `-t NAME` / `-s NAME`: the session (exact name or unique prefix);
    /// `None`: the most recent one, or a name the daemon picks for a new
    /// session.
    pub session: Option<String>,
    /// Create the session (`new --window`).
    pub new: bool,
    /// A tmux server through control mode (`tmux attach --window`, spec
    /// 11.1); `session` is then a tmux session name.
    pub tmux: bool,
    /// `-r`: attach read-only.
    pub read_only: bool,
    /// `--independent`: the window keeps its own focus and active tab.
    pub independent: bool,
    /// `-D NAME` (`attach -D NAME --window`, or the session picker): a
    /// paired daemon reached through the local daemon's `Dial`
    /// (supporter-services 6.5, 15), by its name or its key id (32 hex
    /// digits) in the known-daemons file. Excludes `host` and `tmux`.
    pub paired: Option<String>,
    /// `--via`: how the paired daemon is reached (`None`: direct when it
    /// has an endpoint, else hosted).
    pub via: Option<PairedVia>,
    /// `--of OWNER` (`attach --of OWNER --window`, or the session picker's
    /// "Sessions of another account…"): a session another account of this
    /// machine shares with this one, reached through that account's shared
    /// socket (an account name, or `#` and a uid). Excludes `host`,
    /// `paired`, `tmux` and `new`.
    pub of: Option<String>,
    /// The pane to focus once the session's first layout arrives (the
    /// overview). In-process only: [`gui_args`](Self::gui_args) and the
    /// IPC leave it out. Boxed: it is rare, and a window request stays
    /// small.
    pub focus: Option<Box<FocusHint>>,
    /// The window is a session only because new windows are kept running
    /// (`[sessiond] default_persistent`): the person did not ask for a
    /// session. Set only by [`crate::instance::window_birth`]. Such a
    /// window falls back to an ordinary one when the session cannot be
    /// made, follows `shell.on_exit` when its last shell exits, and may
    /// end its session when it closes while nothing runs
    /// (`sessions.on_idle_close`). In-process only, like `focus`.
    pub auto: bool,
    /// A sentence the new window shows once, as a toast, when it opens
    /// (the overview says where else the session is open, when no other
    /// window could be brought forward). Carried on the GUI's command line
    /// as `--session-note`; [`clean_note`] is applied on both sides, so it
    /// is at most [`NOTE_MAX`] bytes without control characters.
    pub note: Option<String>,
}

/// The longest [`SessionWindow::note`], in bytes.
pub const NOTE_MAX: usize = 512;

/// A note as a window may show it: line breaks and tabs become spaces;
/// every other control character, escape and direction-changing character
/// is removed; spaces at both ends are trimmed; the text is cut to at most
/// [`NOTE_MAX`] bytes at a character boundary. `None` when nothing is
/// left.
#[must_use]
pub fn clean_note(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len().min(NOTE_MAX));
    for c in s.trim().chars() {
        let c = match c {
            '\n' | '\r' | '\t' => ' ',
            c if crabitty_session_proto::text::is_forbidden(c) => continue,
            c => c,
        };
        if out.len() + c.len_utf8() > NOTE_MAX {
            break;
        }
        out.push(c);
    }
    let kept = out.trim();
    (!kept.is_empty()).then(|| kept.to_owned())
}

impl SessionWindow {
    /// The GUI command-line options carrying this request (the inverse of
    /// [`parse_args`]'s `--session*` options).
    #[must_use]
    pub fn gui_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec!["--session".into()];
        if let Some(h) = &self.host {
            a.extend(["--session-host".into(), h.into()]);
        }
        if let Some(s) = &self.session {
            a.extend(["--session-name".into(), s.into()]);
        }
        if let Some(d) = &self.paired {
            a.extend(["--session-paired".into(), d.into()]);
        }
        if let Some(v) = self.via {
            a.extend(["--session-via".into(), v.word().into()]);
        }
        if let Some(o) = &self.of {
            a.extend(["--session-of".into(), o.into()]);
        }
        if let Some(n) = self.note.as_deref().and_then(clean_note) {
            a.extend(["--session-note".into(), n.into()]);
        }
        for (on, flag) in [
            (self.new, "--session-new"),
            (self.tmux, "--session-tmux"),
            (self.read_only, "--session-read-only"),
            (self.independent, "--session-independent"),
        ] {
            if on {
                a.push(flag.into());
            }
        }
        a
    }
}

impl LaunchOptions {
    /// This launch neither joins a running instance nor becomes one
    /// (spec 10.1): `--new-instance`, `--config`, `-o`, `--startup-trace`,
    /// `--exit-after`. `instance.mode = "multiple"` is checked by the
    /// caller from the configuration.
    pub fn bypasses_instance(&self) -> bool {
        self.new_instance
            // A paired daemon's session window: the instance protocol's
            // `OpenSession` (version 2) has no field for it, so it opens
            // in a process of its own.
            || self.session.as_ref().is_some_and(|w| w.paired.is_some())
            // Another account's session window: neither has a field for
            // the account, so it opens in a process of its own too.
            || self.session.as_ref().is_some_and(|w| w.of.is_some())
            || self.config.is_some()
            || !self.overrides.is_empty()
            || self.startup_trace.is_some()
            || self.exit_after.is_some()
    }
}

/// A connection's facts as a window tells its own session daemon
/// (`IntentSsh`, feature `REMOTE_MARKS`). Only facts: the daemon builds the
/// program itself.
#[must_use]
pub fn remote_to_wire(
    r: &crate::remote_launch::RemoteLaunch,
) -> crabitty_session_proto::remote::RemoteSpawn {
    use crate::remote_launch::{RemoteEnv, RemoteMarks};
    use crabitty_session_proto::remote::{RemoteSpawn, SshMarks};
    RemoteSpawn {
        alias: r.alias.clone(),
        wsl_distro: match &r.env {
            RemoteEnv::Native => None,
            RemoteEnv::Wsl { distro } => Some(distro.clone()),
        },
        marks: match r.marks {
            RemoteMarks::Plain => SshMarks::Plain,
            RemoteMarks::Posix => SshMarks::Posix,
            RemoteMarks::PowerShell => SshMarks::PowerShell,
        },
        target: r.target.clone(),
        jump: r.jump.clone(),
        group: r.group.clone(),
        source: r.source.clone(),
    }
}

/// A connection's facts as the session daemon receives them, checked again
/// as a plugin's are ([`RemoteLaunch::new`](crate::remote_launch::RemoteLaunch::new)):
/// the alias and the distribution by their rules, the three texts cleaned
/// and bounded. `Err` is one sentence.
pub fn remote_from_wire(
    w: &crabitty_session_proto::remote::RemoteSpawn,
) -> Result<crate::remote_launch::RemoteLaunch, String> {
    use crate::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks};
    use crabitty_session_proto::remote::SshMarks;
    let env = match &w.wsl_distro {
        None => RemoteEnv::Native,
        Some(d) => RemoteEnv::Wsl { distro: d.clone() },
    };
    let marks = match w.marks {
        SshMarks::Plain => RemoteMarks::Plain,
        SshMarks::Posix => RemoteMarks::Posix,
        SshMarks::PowerShell => RemoteMarks::PowerShell,
    };
    RemoteLaunch::new(
        &w.alias,
        env,
        marks,
        w.target.as_deref(),
        w.jump.as_deref(),
        w.group.as_deref(),
        &w.source,
    )
}

/// Longest `--profile` value, in bytes (the IPC cap).
pub const MAX_PROFILE_BYTES: usize = 256;

/// `+import-theme FILE [--name NAME] [--force]` (spec 9.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportTheme {
    /// The scheme file to import.
    pub file: PathBuf,
    /// Name for the theme file (default: from the scheme or file name).
    pub name: Option<String>,
    /// Overwrite an existing theme of that name.
    pub force: bool,
}

/// What `main` should do.
// Made once per process and matched at once: boxing the options would
// only move them.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Open a window.
    Run(LaunchOptions),
    /// Print the version and exit.
    Version,
    /// Print usage and exit.
    Help,
    /// `+import-theme`: convert a scheme file into a theme file, then exit.
    ImportTheme(ImportTheme),
    /// `+terminfo`: print the terminfo source, then exit.
    Terminfo,
    /// `+plugin ARGS...`: hand the arguments to the plugin helper
    /// executable (`docs/specs/plugins.md` 9.6), which the launcher never
    /// links.
    Plugin(Vec<OsString>),
}

/// A command line that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgsError(pub String);

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ArgsError {}

/// Usage text.
pub fn usage() -> String {
    format!(
        "usage: {0} [--config PATH] [-o KEY=VALUE]... [--working-directory DIR]\n\
         \x20      [--profile NAME] [--tab] [--new-instance]\n\
         \x20      [--restore | --no-restore]\n\
         \x20      [--startup-trace[=PATH]] [--exit-after first-frame|first-content]\n\
         \x20      [--session [--session-host HOST] [--session-name NAME] [--session-new]\n\
         \x20       [--session-paired NAME [--session-via direct|hosted]] [--session-of ACCOUNT]\n\
         \x20       [--session-tmux] [--session-read-only] [--session-independent]]\n\
         \x20      [-e PROGRAM [ARGS...]]\n\
         \x20      {0} +import-theme FILE [--name NAME] [--force]\n\
         \x20      {0} +terminfo\n\
         \x20      {0} +plugin COMMAND [ARGS...]  ({0} +plugin help)\n\
         \x20      {0} --version | --help\n\
         \x20      ({3} --help lists the helper commands: plugins, audit log checks, themes, terminfo)\n\
         {1}{2}",
        crabitty_brand::BINARY_NAME,
        session_usage(),
        tmux_table(),
        crabitty_brand::HELPER_BINARY_NAME
    )
}

/// The session commands for someone who knows tmux, at the end of the
/// usage text (not part of [`session_usage`], whose lines are each one
/// command's usage).
fn tmux_table() -> String {
    let detach = crate::keybind::Chord::parse(crate::action::SESSION_DETACH_CHORD)
        .map(|c| c.to_string())
        .unwrap_or_default();
    format!(
        "sessions for tmux users:\n\
         \x20      start a session in this terminal   {0} new -s NAME\n\
         \x20      detach                             Ctrl+B, then d ({1} in a session window)\n\
         \x20      list sessions                      {0} ls\n\
         \x20      attach in any terminal             {0} attach -t NAME\n\
         \x20      attach as a window                 {0} attach -t NAME --window\n\
         \x20      attach to a session on a host      {0} attach -H HOST -t NAME\n",
        crabitty_brand::BINARY_NAME,
        detach
    )
}

/// Usage text of the session commands (remote-sessions spec 8.1).
pub fn session_usage() -> String {
    format!(
        "session commands (aliases in brackets):\n\
         \x20      {0} new [-s NAME] [-d [--json]] [-c DIR] [--profile P] [-H HOST] [--window] [-r] [--nested] [--size COLSxROWS] [--on-exit hold|close|hold-on-error] [-- ARGV...]  [new-session]\n\
         \x20      {0} attach [-t NAME] [-H HOST | -D NAME [--via direct|hosted] | --of ACCOUNT] [-r] [-d] [--independent] [--window] [--nested]  [a, at, attach-session]\n\
         \x20      {0} ls [-H HOST | --of ACCOUNT | --users] [--json [--panes]] [-a | --all]  [list-sessions]\n\
         \x20      {0} kill -t TARGET [-H HOST] [-y] [--json] [--grace DUR]  [kill-session]\n\
         \x20      {0} kill --idle [-H HOST] [-y]\n\
         \x20      {0} kill --dormant -t NAME [-y] [--json]\n\
         \x20      {0} kill --all [-H HOST] [-y] [--json]\n\
         \x20      {0} forget -t NAME [-y] [--json]\n\
         \x20      {0} new-tab [-t SESSION] [-c DIR] [--title T] [-d] [--json] [-- ARGV...]  [new-window]\n\
         \x20      {0} split [-t TARGET] [-h | -v] [-c DIR] [-d] [--json] [-- ARGV...]  [split-window]\n\
         \x20      {0} join SRC [-t DST] [-H HOST] [-y] [--json]\n\
         \x20      {0} move-tab -s SRC[:TAB] -t DST [-H HOST] [-y] [--json]\n\
         \x20      {0} move-pane -s PANE -t DST[:PANE] [-h | -v] [-H HOST] [-y] [--json]  [join-pane]\n\
         \x20      {0} move-pane -s PANE --new-tab [-t SESSION] [-H HOST] [-y] [--json]  [break-pane]\n\
         \x20      {0} swap-pane [-s PANE] --left|--right|--up|--down [-H HOST] [--json]\n\
         \x20      {0} detach-pane [-t PANE] [-n NAME] [-H HOST] [--json]\n\
         \x20      {0} kill-server [-H HOST] [-y]\n\
         \x20      {0} rename -t NAME NEW  [rename-session]\n\
         \x20      {0} promote [-t WINDOW] [--name NEW] [--close] | promote --all [--close]\n\
         \x20      {0} detach [-s NAME]  [detach-client]\n\
         \x20      {0} resurrect -t NAME\n\
         \x20      {0} resize-policy -t NAME smallest|active|largest|fixed:COLSxROWS [-H HOST]\n\
         \x20      {0} sessiond --stdio | --status | --start [--json] | --stop [-y] | --upgrade | --verify-log | --at-login on|off|status\n\
         \x20      {0} tmux attach [-H HOST] [-t SESSION] [--window] | tmux adopt -t SESSION\n\
         \x20      {0} events tail [--json] [-H HOST] [--type PATTERN]...\n\
         \x20      {0} notify test CHANNEL [-H HOST] | notify secret set|delete NAME [-H HOST]\n\
         \x20      {0} relay enroll URL | status | watch -H HOST | unwatch -H HOST\n\
         \x20      {0} hook PLUGIN-ID [ARGS...] | hook-env\n\
         \x20      {0} layout list [--json] | layout apply NAME|PATH [--check] [--json]\n\
         \x20      {0} layout save NAME [--force] [--with-commands] [--window NAME] [--stdout]\n\
         \x20      {0} layout trust PATH [--hash HEX] | layout trust --list [--json] | layout forget PATH | layout forget --all\n\
         \x20      {0} pair [-H HOST] [--role ro|rw|admin] [--broker] [--join] [--ttl S] [--no-wait] | pair accept\n\
         \x20      {0} remote add ALIAS\n\
         \x20      {0} devices [ls|rename|role|revoke|rotate-key|rotate-daemon-key|rotate-route] [-H HOST]\n\
         \x20      {0} service set|show|clear|deposit|needs relay|sync|tunnel [-H HOST]\n\
         \x20      {0} sync status|now|enable|invite|join|rotate|recovery\n\
         \x20      {0} notify push -H HOST [--remove]\n\
         \x20      {0} access allow USER [--rw | --ro] [-t SESSION]... [--yes] [--json] | access deny USER [-t SESSION]... [--json] | access ls [--json]\n\
         \x20      {0} send [-t TARGET] [WHERE] [--paste | --hex] [--enter] [--json] [TOKEN] [--] TEXT... | - | --key KEY...\n\
         \x20      {0} capture [-t TARGET] [WHERE] [--screen [--history N] | --tail N | --rows FIRST:COUNT | --command ID] [--join] [--json [--styled]] [TOKEN]\n\
         \x20      {0} wait [-t TARGET] [WHERE] [--prompt] [--ended] [--text STR] [--silence DUR] [--exit] [--timeout DUR] [--json] [TOKEN]\n\
         \x20      {0} run [-t TARGET] [WHERE] [--timeout DUR] [--max-output BYTES | --no-output] [--no-pass] [--json] [TOKEN] [--] COMMAND\n\
         \x20      {0} watch [-t TARGET] [WHERE] [--rows] [--events] [--from now|screen|oldest] --json [TOKEN]\n\
         \x20      {0} commands [-t TARGET] [WHERE] [--after ID] [--max N] [--json] [TOKEN]\n\
         \x20      {0} token mint NAME --rights LIST [--session NAME] [--life DUR] [--print] | token ls [--json] | token revoke NAME\n\
         \x20      {0} mcp [-t SESSION] [WHERE] [--rights LIST] [--token-name NAME] [--history-output] [--history-remote]  (an MCP server on standard input and output, started by an MCP host)\n\
         \x20      {0} stream --json -t TARGET [-t TARGET...] [--styled] [--history N] [--interval MS]\n\
         \x20      {0} features [--json]\n\
         \x20      {0} history search|show|pane|panes|hosts [OPTIONS]  ({0} history --help lists them)\n\
         \x20      {0} agents runs [--under DIR] [--since WHEN | --since-ms N] [--limit N] [-H HOST] [--json] | agents list [--json]\n\
         \x20      {0} repos [FOLDER] [--page activity]  (your repositories, on a screen in this terminal)\n\
         \x20      TARGET: SESSION[:TAB[.PANE]] | [SESSION:]%PANE-ID | @TAB-ID[.PANE]; TOKEN: --token-name NAME | --token-stdin;\n\
         \x20      SESSION, NAME: a name or the start of one | =NAME (that name only) | $ID (its id);\n\
         \x20      SRC, DST: a SESSION; TAB: a position from 1 | @TAB-ID; PANE: %PANE-ID | SESSION:%PANE-ID | SESSION:TAB.PANE;\n\
         \x20      KEY: Enter, Escape, Tab, BTab, Space, BSpace, Up, Down, Left, Right, Home, End, PPage, NPage, IC, DC, F1 to F12\n\
         \x20      or one character, after C-, M- and S- in any order (C-c, S-Enter, C-M-x);\n\
         \x20      LIST: read_screen, read_history, read, write; DUR: a number and ms, s, m, h or d (--grace: at most 5m)\n\
         \x20      WHERE: -H HOST | --of ACCOUNT | -D NAME [--via direct|hosted] (default: this computer);\n\
         \x20      with --of no TOKEN, with -H or -D only --token-stdin\n\
         exit status: 0 success, 1 failure, 2 usage, 3 no such session, 4 session daemon not running,\n\
         5 version mismatch, 6 transport failure, 7 refused, 8 timed out (run: the command's own status)\n",
        crabitty_brand::BINARY_NAME
    )
}

/// Whether the words after a command ask for its usage: `--help` or `-h`
/// before any `--` (after it, the words are a program's).
#[must_use]
pub fn asks_for_help(words: &[OsString]) -> bool {
    words
        .iter()
        .map(|w| w.to_str())
        .take_while(|w| *w != Some("--"))
        .any(|w| matches!(w, Some("--help" | "-h")))
}

/// The usage of the session command `args` names (its first word, a
/// canonical word or an alias) when the words after it ask for it
/// ([`asks_for_help`]); `None` otherwise. `hook` passes its words to a
/// plugin and prints nothing of its own (spec 16.3), so only a lone
/// `hook --help` is a help request.
#[must_use]
pub fn session_command_help(args: &[OsString]) -> Option<String> {
    let cmd = session_command_word(args.first()?.to_str()?)?;
    let words = &args[1..];
    let asked = if cmd == "hook" {
        words.len() == 1 && asks_for_help(words)
    } else if cmd == "split" || cmd == "move-pane" {
        // `-h` puts the (new or moved) pane beside, as tmux's: only
        // `--help` asks.
        words
            .iter()
            .map(|w| w.to_str())
            .take_while(|w| *w != Some("--"))
            .any(|w| w == Some("--help"))
    } else {
        asks_for_help(words)
    };
    asked.then(|| command_usage(cmd))
}

/// The lines of [`session_usage`] for `cmd` (a canonical word), with its
/// aliases: those that start with it, or name it as an alternative
/// (`| hook-env`).
fn command_usage(cmd: &str) -> String {
    let lead = format!("{} {cmd}", crabitty_brand::BINARY_NAME);
    let alt = format!("| {cmd}");
    let ends_word = |rest: &str| rest.is_empty() || rest.starts_with(' ');
    let mut out = String::from("usage:");
    let mut first = true;
    for line in session_usage().lines() {
        let l = line.trim_start();
        let named = l.strip_prefix(&lead).is_some_and(ends_word)
            || l.match_indices(&alt)
                .any(|(i, _)| ends_word(&l[i + alt.len()..]));
        if !named {
            continue;
        }
        if first {
            out.push(' ');
            first = false;
        } else {
            out.push_str("\n       ");
        }
        out.push_str(l);
    }
    // The commands of a pane: what their placeholders mean.
    if (control::WORDS.contains(&cmd) && cmd != "token")
        || ["kill", "forget", "new-tab", "split", "stream"].contains(&cmd)
    {
        for line in session_usage().lines() {
            let l = line.trim_start();
            if [
                "TARGET:",
                "SESSION, NAME:",
                "KEY:",
                "or one character",
                "LIST:",
                "WHERE:",
                "with --of",
            ]
            .iter()
            .any(|p| l.starts_with(p))
            {
                out.push_str("\n       ");
                out.push_str(l);
            }
        }
    }
    // The commands that move tabs and panes between sessions: what their
    // placeholders mean.
    if MOVE_WORDS.contains(&cmd) {
        for line in session_usage().lines() {
            let l = line.trim_start();
            if ["SESSION, NAME:", "SRC, DST:"]
                .iter()
                .any(|p| l.starts_with(p))
            {
                out.push_str("\n       ");
                out.push_str(l);
            }
        }
    }
    out.push('\n');
    if let Some(about) = command_about(cmd) {
        out.push('\n');
        out.push_str(&about);
    }
    out
}

/// The commands that move a session's tabs, one tab or one pane into
/// another session, or a pane out into a session of its own.
const MOVE_WORDS: &[&str] = &["join", "move-tab", "move-pane", "detach-pane", "swap-pane"];

/// What a command does, in plain words with one example, after its usage
/// lines (`<command> --help`); `None` for the commands whose usage says it
/// all.
fn command_about(cmd: &str) -> Option<String> {
    let text = match cmd {
        "join" => {
            "Every tab of session SRC becomes a tab of session DST, and SRC goes away once it is\n\
             empty. The programs keep running. Without -t, DST is the session this command runs\n\
             in. When the daemon asks for your word first (a whole session moves, or it is shown\n\
             elsewhere), the question comes on the terminal; -y answers yes.\n\
             example: {0} join build -t work\n"
        }
        "move-tab" => {
            "One tab of session SRC moves into session DST with all its panes; the programs keep\n\
             running. -s SRC alone moves the active tab of SRC, -s SRC:2 its second tab, and\n\
             -s @ID the tab with that id in whichever session has it. The last tab of a session\n\
             with parked panes moves the whole session.\n\
             example: {0} move-tab -s build:2 -t work\n"
        }
        "move-pane" => {
            "One pane, shown or parked, moves into session DST and is split beside the focused\n\
             pane there, or beside the pane -t names: -h side by side, -v one above the other,\n\
             neither along the longer side. The program keeps running. join-pane is the same\n\
             command under the name tmux users know.\n\
             When -t names a pane or a tab (@ID) of the pane's own session, the pane moves into\n\
             that tab beside it; a tab of its own session must be named, not the session alone.\n\
             --new-tab makes the pane a tab of its own where new tabs go: in its own session, or\n\
             in the session -t names. break-pane is move-pane --new-tab.\n\
             example: {0} move-pane -s %12 -t work\n\
             example: {0} move-pane -s %12 --new-tab\n"
        }
        "swap-pane" => {
            "The pane changes places with its neighbour on that side, in the same tab; both keep\n\
             their programs and the sizes of the places stay. Without -s, the pane this command\n\
             runs in.\n\
             example: {0} swap-pane -s %12 --left\n"
        }
        "detach-pane" => {
            "The pane leaves its session and becomes a session of its own, with one tab; the\n\
             program keeps running. Without -t, the pane this command runs in. -n names the new\n\
             session (without it the daemon picks a name). The new session's name is printed.\n\
             example: {0} detach-pane -t %12 -n logs\n"
        }
        "mcp" => {
            "The history tools (history_search, history_show, history_pane) read the audit log of\n\
             this computer, or with -H the sessions of that host; with --of or -D there are none.\n\
             --history-output  Lets the connected tool read the output that commands printed, as\n\
             \x20                 stored in the audit log.\n\
             --history-remote  Lets the connected tool search the marked computers; each search\n\
             \x20                 connects to them and leaves an access record there.\n"
        }
        "kill" => {
            "kill --all ends every session of the daemon and leaves the daemon running\n\
             (kill-server also stops the daemon). It lists what will end, with what runs in each\n\
             session and who is attached, and asks first; without a terminal it needs -y.\n\
             example: {0} kill --all\n"
        }
        _ => return None,
    };
    Some(text.replace("{0}", crabitty_brand::BINARY_NAME))
}

/// Parses arguments (without the program name).
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, ArgsError> {
    let mut opts = LaunchOptions::default();
    let mut args = args.into_iter().peekable();
    match args.peek().and_then(|a| a.to_str()) {
        Some("+import-theme") => {
            args.next();
            return parse_import_theme(args);
        }
        Some("+terminfo") => {
            args.next();
            if let Some(extra) = args.next() {
                if matches!(extra.to_str(), Some("--help" | "-h")) {
                    return Ok(Invocation::Help);
                }
                return Err(ArgsError(format!(
                    "+terminfo: unexpected argument {extra:?}"
                )));
            }
            return Ok(Invocation::Terminfo);
        }
        Some("+plugin") => {
            args.next();
            return Ok(Invocation::Plugin(args.collect()));
        }
        Some(s) if s.starts_with('+') => {
            return Err(ArgsError(format!("unknown subcommand {s:?}")));
        }
        _ => {}
    }
    // `--layout-file`, `--layout-hash`, `--layout-own`, `--layout-json`.
    let mut layout: (Option<PathBuf>, Option<[u8; 32]>, bool, bool) = (None, None, false, false);
    while let Some(arg) = args.next() {
        let Some(s) = arg.to_str() else {
            return Err(ArgsError(format!("unexpected argument {arg:?}")));
        };
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| ArgsError(format!("{name} needs a value")))
        };
        match s {
            "--version" | "-V" => return Ok(Invocation::Version),
            "--help" | "-h" => return Ok(Invocation::Help),
            "--config" => opts.config = Some(value("--config")?.into()),
            "-o" | "--option" => {
                let v = value(s)?;
                let v = v
                    .into_string()
                    .map_err(|v| ArgsError(format!("option is not UTF-8: {v:?}")))?;
                opts.overrides.push(v);
            }
            "--working-directory" => {
                opts.working_directory = Some(value("--working-directory")?.into());
            }
            "--profile" => {
                let v = value("--profile")?
                    .into_string()
                    .map_err(|v| ArgsError(format!("--profile is not UTF-8: {v:?}")))?;
                if v.is_empty() || v.len() > MAX_PROFILE_BYTES || v.chars().any(char::is_control) {
                    return Err(ArgsError(format!("--profile: invalid name {v:?}")));
                }
                opts.profile = Some(v);
            }
            "--tab" => opts.tab = true,
            "--new-instance" => opts.new_instance = true,
            "--restore" => opts.restore = Some(true),
            "--no-restore" => opts.restore = Some(false),
            "--session" => {
                opts.session.get_or_insert_default();
            }
            "--session-host" => {
                let v = utf8(value(s)?, s)?;
                check_host(&v)?;
                opts.session.get_or_insert_default().host = Some(v);
            }
            "--session-name" => {
                let v = utf8(value(s)?, s)?;
                check_target(s, &v)?;
                opts.session.get_or_insert_default().session = Some(v);
            }
            "--session-paired" => {
                let v = utf8(value(s)?, s)?;
                check_paired(&v)?;
                opts.session.get_or_insert_default().paired = Some(v);
            }
            "--session-via" => {
                let v = utf8(value(s)?, s)?;
                opts.session.get_or_insert_default().via = Some(
                    PairedVia::from_word(&v)
                        .ok_or_else(|| ArgsError(format!("{s} {v:?}: direct or hosted")))?,
                );
            }
            "--session-of" => {
                let v = utf8(value(s)?, s)?;
                if let Some(e) = crabitty_config::sharing::guest_account_error(&v) {
                    return Err(ArgsError(format!("{s} {v:?}: {e}")));
                }
                opts.session.get_or_insert_default().of = Some(v);
            }
            // A sentence for the new window: cleaned and cut, never
            // refused (it is text another process wrote, not an option a
            // person types).
            "--session-note" => {
                let v = utf8(value(s)?, s)?;
                opts.session.get_or_insert_default().note = clean_note(&v);
            }
            "--session-new" => opts.session.get_or_insert_default().new = true,
            "--session-tmux" => opts.session.get_or_insert_default().tmux = true,
            "--session-read-only" => opts.session.get_or_insert_default().read_only = true,
            "--session-independent" => opts.session.get_or_insert_default().independent = true,
            "--layout-file" => {
                let v = PathBuf::from(value(s)?);
                if !v.is_absolute()
                    || v.as_os_str().len() > MAX_LAYOUT_START_PATH_BYTES
                    || v.as_os_str().as_encoded_bytes().contains(&0)
                {
                    return Err(ArgsError(format!("{s}: not an absolute path")));
                }
                layout.0 = Some(v);
            }
            "--layout-hash" => {
                let v = utf8(value(s)?, s)?;
                layout.1 = Some(
                    hash_from_hex(&v)
                        .ok_or_else(|| ArgsError(format!("{s}: not 64 hexadecimal digits")))?,
                );
            }
            "--layout-own" => layout.2 = true,
            "--layout-json" => layout.3 = true,
            "--startup-trace" => opts.startup_trace = Some(TraceSink::Stderr),
            "--exit-after" => {
                let v = value("--exit-after")?;
                opts.exit_after = Some(match v.to_str() {
                    Some("first-frame") => ExitAfter::FirstFrame,
                    Some("first-content") => ExitAfter::FirstContent,
                    _ => return Err(ArgsError(format!("--exit-after: unknown value {v:?}"))),
                });
            }
            "-e" | "--command" => {
                opts.command = args.by_ref().collect();
                if opts.command.is_empty() {
                    return Err(ArgsError(format!("{s} needs a program")));
                }
            }
            _ => match s.strip_prefix("--startup-trace=") {
                Some(path) => opts.startup_trace = Some(TraceSink::File(path.into())),
                None => return Err(ArgsError(format!("unknown argument {s:?}"))),
            },
        }
    }
    match layout {
        (None, None, false, false) => {}
        (Some(path), Some(file_hash), user, json) => {
            // The file says what its windows start; nothing of a window
            // of the start's own goes with it.
            if !opts.command.is_empty()
                || opts.working_directory.is_some()
                || opts.profile.is_some()
                || opts.tab
                || opts.session.is_some()
            {
                return Err(ArgsError(
                    "--layout-file excludes the options that describe a window".into(),
                ));
            }
            opts.layout = Some(Box::new(LayoutStart {
                path,
                file_hash,
                user,
                json,
            }));
        }
        _ => {
            return Err(ArgsError(
                "--layout-file and --layout-hash go together".into(),
            ));
        }
    }
    if let Some(w) = &opts.session
        && w.tmux
        && w.new
    {
        return Err(ArgsError(
            "--session-tmux and --session-new exclude each other".into(),
        ));
    }
    if let Some(w) = &opts.session {
        if w.new && w.session.as_deref().is_some_and(|n| !is_session_name(n)) {
            return Err(ArgsError(
                "--session-new needs a plain name: =NAME and $ID name a session that exists".into(),
            ));
        }
        if w.paired.is_some() && (w.host.is_some() || w.tmux) {
            return Err(ArgsError(
                "--session-paired excludes --session-host and --session-tmux".into(),
            ));
        }
        if w.via.is_some() && w.paired.is_none() {
            return Err(ArgsError("--session-via needs --session-paired".into()));
        }
        if w.of.is_some() && (w.host.is_some() || w.paired.is_some() || w.tmux || w.new) {
            return Err(ArgsError(
                "--session-of excludes --session-host, --session-paired, --session-tmux and \
                 --session-new"
                    .into(),
            ));
        }
    }
    Ok(Invocation::Run(opts))
}

fn parse_import_theme(args: impl Iterator<Item = OsString>) -> Result<Invocation, ArgsError> {
    let mut file = None;
    let mut name = None;
    let mut force = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Invocation::Help),
            Some("--force") => force = true,
            Some("--name") => {
                let v = args
                    .next()
                    .ok_or_else(|| ArgsError("--name needs a value".into()))?
                    .into_string()
                    .map_err(|v| ArgsError(format!("--name is not UTF-8: {v:?}")))?;
                name = Some(v);
            }
            Some(s) if s.starts_with("--") => {
                return Err(ArgsError(format!("+import-theme: unknown option {s:?}")));
            }
            _ if file.is_none() => file = Some(PathBuf::from(arg)),
            _ => {
                return Err(ArgsError(format!(
                    "+import-theme: unexpected argument {arg:?}"
                )));
            }
        }
    }
    let file = file.ok_or_else(|| ArgsError("+import-theme needs a FILE".into()))?;
    Ok(Invocation::ImportTheme(ImportTheme { file, name, force }))
}

// ======================================================================
// Session commands (remote-sessions spec 8)
// ======================================================================

/// Exit statuses of the session commands (remote-sessions spec 8.4).
pub mod exit_code {
    /// Success (`attach`: detached).
    pub const SUCCESS: u8 = 0;
    /// Failure, with a message on standard error.
    pub const FAILURE: u8 = 1;
    /// Usage error.
    pub const USAGE: u8 = 2;
    /// No such session.
    pub const NO_SESSION: u8 = 3;
    /// The daemon is not running (`ls`, `kill`, which never start it).
    pub const NOT_RUNNING: u8 = 4;
    /// Version mismatch between client and daemon.
    pub const VERSION: u8 = 5;
    /// Transport failure (the SSH exit status is kept in the message).
    pub const TRANSPORT: u8 = 6;
    /// The control API: refused (rights, a person said no or was not
    /// there, a limit, a rate, or the pane cannot take the call now).
    pub const REFUSED: u8 = 7;
    /// The control API: timed out (`wait` met nothing in time, `run`'s
    /// command did not end in time and keeps running).
    pub const TIMED_OUT: u8 = 8;
}

/// `new` (spec 8.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewSession {
    /// `-s NAME` (spec 8.2's rule); `None`: the daemon picks a number.
    pub name: Option<String>,
    /// `-d`: create only, do not attach.
    pub detached: bool,
    /// `-c DIR`: the first pane's directory (sent as given; the daemon's
    /// host resolves it).
    pub cwd: Option<PathBuf>,
    /// `--profile P`.
    pub profile: Option<String>,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `--window`: open a GUI window instead of the in-terminal client.
    pub window: bool,
    /// `-r`: attach read-only.
    pub read_only: bool,
    /// `--nested`: no nesting check (spec 8.3).
    pub nested: bool,
    /// `-- ARGV...`: the first pane's program instead of the profile's.
    pub command: Vec<OsString>,
    /// `--json` (with `-d`): the new session, tab and pane as one JSON line.
    pub json: bool,
    /// `--size COLSxROWS`: the session's size, 1 to 4096 each.
    pub size: Option<(u16, u16)>,
    /// `--on-exit hold|close|hold-on-error`: what the session's panes do
    /// when their program ends; `None`: the service's own setting.
    pub on_exit: Option<crabitty_session_proto::automation::PaneOnExit>,
}

/// `new-tab -t SESSION [-c DIR] [--title T] [-d] [--json] [-- ARGV...]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewTabArgs {
    /// `-t SESSION` ([`SessionSel`] text); `None`: the session this pane
    /// belongs to, else the most recently used.
    pub target: Option<String>,
    /// `-c DIR`: the new pane's folder (sent as given).
    pub cwd: Option<PathBuf>,
    /// `--title T`: the tab's name.
    pub title: Option<String>,
    /// `-d`: the tab is added without being shown.
    pub detached: bool,
    /// `--json`.
    pub json: bool,
    /// `-- ARGV...`: the new pane's program instead of the profile's.
    pub command: Vec<OsString>,
}

/// `split -t PANE [-h | -v] [-c DIR] [-d] [--json] [-- ARGV...]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SplitArgs {
    /// `-t PANE` (`send`'s target grammar); `None`: the pane this runs in,
    /// else the active pane of the most recently used session.
    pub target: Option<control::Target>,
    /// `-h`: the new pane goes beside; without it (`-v`), below.
    pub beside: bool,
    /// `-c DIR`: the new pane's folder (sent as given).
    pub cwd: Option<PathBuf>,
    /// `-d`: the focus stays where it is.
    pub detached: bool,
    /// `--json`.
    pub json: bool,
    /// `-- ARGV...`: the new pane's program instead of the profile's.
    pub command: Vec<OsString>,
}

/// `stream --json -t TARGET [-t TARGET...] [--styled] [--history N]
/// [--interval MS]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamArgs {
    /// The panes, 1 to [`STREAM_TARGETS_MAX`] (`send`'s target grammar).
    pub targets: Vec<control::Target>,
    /// `--styled`: rows with their colours.
    pub styled: bool,
    /// `--history N`: rows of history in each pane's first frame (0: none).
    pub history: u16,
    /// `--interval MS`: the shortest time between two frames of a pane
    /// (`None`: the service's default).
    pub interval_ms: Option<u32>,
}

/// `join SRC [-t DST] [-H HOST] [-y] [--json]`: every tab of session SRC
/// becomes a tab of session DST; SRC goes away once it is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JoinArgs {
    /// SRC ([`SessionSel`] text).
    pub source: String,
    /// `-t DST` ([`SessionSel`] text); `None`: the session this command
    /// runs in (its session variable), which is then required.
    pub target: Option<String>,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `-y`: a move the daemon asks about goes ahead without a question.
    pub yes: bool,
    /// `--json`.
    pub json: bool,
}

/// `move-tab -s SRC[:TAB] -t DST [-H HOST] [-y] [--json]`: one tab moves
/// into another session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MoveTabArgs {
    /// `-s`: a session (its active tab), `SESSION:N`, `SESSION:@ID` or
    /// `@ID`; never a pane ([`control::MoveSource::Session`] or
    /// [`control::MoveSource::Tab`] as a target).
    pub source: control::Target,
    /// `-t DST` ([`SessionSel`] text).
    pub target: String,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `-y`.
    pub yes: bool,
    /// `--json`.
    pub json: bool,
}

/// `move-pane -s PANE -t DST[:PANE] [-h | -v] [-H HOST] [-y] [--json]`
/// (alias `join-pane`): one pane moves into another session, split beside
/// a pane there, or into another tab of its own session.
/// `move-pane -s PANE --new-tab [-t SESSION] …` (alias `break-pane`): the
/// pane becomes a tab of its own, in its session or in the one `-t` names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovePaneArgs {
    /// `-s`: the pane ([`control::MoveSource::Pane`]).
    pub source: control::Target,
    /// `-t`: the session, and the pane of it to split beside (a session
    /// alone: its focused pane; a tab: that tab's focused pane). With
    /// `--new-tab`, a session alone; `None` (only with `--new-tab`): the
    /// pane's own session.
    pub target: Option<control::Target>,
    /// `--new-tab` (and `break-pane`): the pane becomes a tab of its own.
    pub new_tab: bool,
    /// `-h` (side by side, [`Axis::Horizontal`]) or `-v` (one above the
    /// other, [`Axis::Vertical`]); `None`: along the longer side.
    ///
    /// [`Axis::Horizontal`]: crabitty_session_proto::intent::Axis::Horizontal
    /// [`Axis::Vertical`]: crabitty_session_proto::intent::Axis::Vertical
    pub axis: Option<crabitty_session_proto::intent::Axis>,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `-y`.
    pub yes: bool,
    /// `--json`.
    pub json: bool,
}

/// `swap-pane [-s PANE] --left|--right|--up|--down [-H HOST] [--json]`:
/// the pane changes places with its neighbour in that direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapPaneArgs {
    /// `-s`: the pane ([`control::MoveSource::Pane`]); `None`: the pane
    /// this command runs in.
    pub pane: Option<control::Target>,
    /// Where its neighbour is.
    pub dir: crabitty_session_proto::intent::Dir,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `--json`.
    pub json: bool,
}

/// `detach-pane [-t PANE] [-n NAME] [-H HOST] [--json]`: the pane leaves
/// its session and becomes a session of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetachPaneArgs {
    /// `-t`: the pane ([`control::MoveSource::Pane`]); `None`: the pane
    /// this command runs in.
    pub pane: Option<control::Target>,
    /// `-n NAME`: the new session's name (spec 8.2's rule); `None`: the
    /// daemon picks one.
    pub name: Option<String>,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `--json`.
    pub json: bool,
}

/// Most `-t` of one `stream` (the most panes one watch may name).
pub const STREAM_TARGETS_MAX: usize = crabitty_session_proto::automation::WATCH_PANES_MAX;
/// The longest `--grace` of `kill`: 5 minutes.
pub const GRACE_MAX_MS: u32 = crabitty_session_proto::automation::GRACE_MAX_MS;

/// `attach` (spec 8.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachSession {
    /// `-t NAME`; `None`: the most recently used session.
    pub target: Option<String>,
    /// `-H HOST`.
    pub host: Option<String>,
    /// `-r`.
    pub read_only: bool,
    /// `-d`: detach the session's other clients.
    pub detach_others: bool,
    /// `--independent`.
    pub independent: bool,
    /// `--window`.
    pub window: bool,
    /// `--nested`.
    pub nested: bool,
    /// `-D NAME`: a paired daemon by its name in the known-daemons file,
    /// through the local daemon's `Dial` (supporter-services 6.5, 16).
    pub paired: Option<String>,
    /// `--via direct|hosted` with `-D` (`None`: direct when the daemon
    /// has an endpoint, else hosted).
    pub via: Option<PairedVia>,
    /// `--of OWNER`: a session another account of this machine shares
    /// with this one (an account name, or `#` and a uid).
    pub of: Option<String>,
}

/// How `attach -D` reaches the paired daemon (supporter-services 16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PairedVia {
    /// Direct TLS to one of its endpoints.
    Direct,
    /// Through the hosted channel (the broker).
    Hosted,
}

impl PairedVia {
    /// The word of `--via`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Hosted => "hosted",
        }
    }

    /// Parses the word of `--via`.
    #[must_use]
    pub fn from_word(w: &str) -> Option<Self> {
        match w {
            "direct" => Some(Self::Direct),
            "hosted" => Some(Self::Hosted),
            _ => None,
        }
    }
}

/// A paired daemon's name or key id as `-D` takes it: 1 to 255 bytes, no
/// control characters.
fn check_paired(n: &str) -> Result<(), ArgsError> {
    if n.is_empty() || n.len() > 255 || n.chars().any(char::is_control) {
        return Err(ArgsError(format!("-D {n:?}: not a paired host name")));
    }
    Ok(())
}

/// `detach [-s NAME]` (`-a` is refused: not built).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetachScope {
    /// No option: the clients of the session this pane belongs to.
    Current,
    /// `-s NAME`: every client of that session.
    Session(String),
}

/// `sessiond …` (spec 4.2, 4.4, 16.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessiondOp {
    /// `--stdio`: the SSH bridge.
    Stdio,
    /// `--status`.
    Status,
    /// `--stop [-y]`: end every session and stop the daemon.
    Stop {
        /// `-y`: no confirmation.
        yes: bool,
    },
    /// `--upgrade` (Linux live upgrade, spec 4.4).
    Upgrade,
    /// `--verify-log`.
    VerifyLog,
    /// `--start [--json]`: start the daemon when it does not run, and say
    /// how.
    Start {
        /// `--json`: `{"v":1,"started":…}`.
        json: bool,
    },
    /// `--at-login on|off|status`: whether the system starts the daemon
    /// when the person logs in.
    AtLogin(AtLogin),
}

/// `sessiond --at-login …`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtLogin {
    /// `on`: start the daemon at login from now on.
    On,
    /// `off`: no longer start it at login.
    Off,
    /// `status`: say whether it is started at login.
    Status,
}

/// `relay …` (spec 15.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayOp {
    /// `relay enroll URL [--token-file FILE]` (without a file the token
    /// is read from standard input, not echoed on a terminal).
    Enroll {
        /// The relay's URL.
        url: String,
        /// `--token-file FILE`: the token is the file's first line that is
        /// not blank or a `#` comment.
        token_file: Option<String>,
    },
    /// `relay status`.
    Status,
    /// `relay watch -H HOST`.
    Watch {
        /// The watched host's SSH alias.
        host: String,
    },
    /// `relay unwatch -H HOST`.
    Unwatch {
        /// The host's SSH alias.
        host: String,
    },
}

/// One session command of spec 8.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionCommand {
    /// `new`.
    New(NewSession),
    /// `attach`.
    Attach(AttachSession),
    /// `ls [-H HOST | --of OWNER | --users] [--json] [--all]`.
    Ls {
        /// `-H HOST`.
        host: Option<String>,
        /// `--json` (`{"v":1,"sessions":[…]}`, spec 8.2).
        json: bool,
        /// `--all`: dormant sessions too.
        all: bool,
        /// `--of OWNER`: the sessions another account of this machine
        /// shares with this one (an account name, or `#` and a uid).
        of: Option<String>,
        /// `--panes` (with `--json`): each live session's panes with the
        /// positions a control target names them by.
        panes: bool,
        /// `--users` (root only): the sessions of every account of this
        /// machine whose service answers root.
        users: bool,
    },
    /// `kill -t TARGET [-H HOST] [-y] [--json] [--grace DUR]`: a session
    /// target closes the session, a tab target the tab, a pane target the
    /// pane.
    Kill {
        /// What to close (`send`'s target grammar).
        target: control::Target,
        /// `-H HOST`.
        host: Option<String>,
        /// `-y`: no confirmation.
        yes: bool,
        /// `--json`: what was closed, as one JSON line.
        json: bool,
        /// `--grace DUR`: after the hang-up, how long what is left in the
        /// panes has before it is ended (milliseconds, at most
        /// [`GRACE_MAX_MS`]).
        grace_ms: Option<u32>,
    },
    /// `forget -t NAME [-y] [--json]` (also `kill --dormant -t NAME`): a
    /// dormant session's saved state is removed for good.
    Forget {
        /// The dormant session ([`SessionSel`] text).
        target: String,
        /// `-y`: no confirmation.
        yes: bool,
        /// `--json`.
        json: bool,
    },
    /// `new-tab` (alias `new-window`).
    NewTab(NewTabArgs),
    /// `split` (alias `split-window`).
    Split(SplitArgs),
    /// `stream`: the screens of panes as they change, one JSON line each.
    Stream(StreamArgs),
    /// `features [--json]`: what this command line can do, without asking
    /// anything.
    Features {
        /// `--json`.
        json: bool,
    },
    /// `kill --idle [-H HOST] [-y]`: every session with no client and no
    /// running program, after one question.
    KillIdle {
        /// `-H HOST`.
        host: Option<String>,
        /// `-y`: no confirmation.
        yes: bool,
    },
    /// `kill --all [-H HOST] [-y] [--json]`: every live session of the
    /// daemon ends after one question; the daemon keeps running.
    KillAll {
        /// `-H HOST`.
        host: Option<String>,
        /// `-y`: no confirmation.
        yes: bool,
        /// `--json`: what ended, as one JSON line.
        json: bool,
    },
    /// `join`.
    Join(JoinArgs),
    /// `move-tab`.
    MoveTab(MoveTabArgs),
    /// `move-pane` (aliases `join-pane`, and `break-pane` for
    /// `move-pane --new-tab`).
    MovePane(MovePaneArgs),
    /// `swap-pane`.
    SwapPane(SwapPaneArgs),
    /// `detach-pane`.
    DetachPane(DetachPaneArgs),
    /// `kill-server [-H HOST] [-y]`.
    KillServer {
        /// `-H HOST`.
        host: Option<String>,
        /// `-y`.
        yes: bool,
    },
    /// `rename -t NAME NEW`.
    Rename {
        /// The session.
        target: String,
        /// Its new name (spec 8.2's rule).
        name: String,
    },
    /// `promote [-t WINDOW] [--name NEW] [--close]`: an open window that
    /// is not a session yet becomes one. `promote --all [--close]`: every
    /// such window of the running instance does, one after the other.
    Promote {
        /// `-t WINDOW`: the window's name or a prefix of it; `None`: the
        /// window this command runs in.
        target: Option<String>,
        /// `--name NEW`: another name for the window, and so for its
        /// session.
        name: Option<String>,
        /// `--close`: the window closes once the session has its
        /// programs; without it the window stays open and shows the
        /// session.
        close: bool,
        /// `--all`: every open window that is not a session yet (neither
        /// `-t` nor `--name` with it).
        all: bool,
    },
    /// `detach`.
    Detach(DetachScope),
    /// `resurrect -t NAME`.
    Resurrect {
        /// The dormant session.
        target: String,
    },
    /// `resize-policy -t NAME POLICY [-H HOST]`.
    ResizePolicy {
        /// The session.
        target: String,
        /// The policy.
        policy: SizePolicy,
        /// `-H HOST`.
        host: Option<String>,
    },
    /// `sessiond …`.
    Sessiond(SessiondOp),
    /// `tmux attach [-H HOST] [-t SESSION] [--window]`.
    TmuxAttach {
        /// `-H HOST`; `None`: the local tmux server.
        host: Option<String>,
        /// `-t SESSION` (a tmux session name).
        session: Option<String>,
        /// `--window`.
        window: bool,
    },
    /// `tmux adopt -t SESSION` (the parser refuses it without `-t`; `None` never comes from it).
    TmuxAdopt {
        /// `-t SESSION`; `None`: the most recent tmux session.
        session: Option<String>,
    },
    /// `events tail [--json] [-H HOST] [--type PATTERN]...`.
    EventsTail {
        /// `--json`: one 12.1 envelope per line.
        json: bool,
        /// `-H HOST`.
        host: Option<String>,
        /// `--type PATTERN` (repeatable; rule patterns of 13.1).
        types: Vec<String>,
    },
    /// `notify test CHANNEL [-H HOST]`.
    NotifyTest {
        /// The channel's name.
        channel: String,
        /// `-H HOST`.
        host: Option<String>,
    },
    /// `notify secret set|delete NAME [-H HOST]` (the value from standard
    /// input, never the command line).
    NotifySecret {
        /// `set` (else `delete`).
        set: bool,
        /// The secret's name.
        name: String,
        /// `-H HOST`.
        host: Option<String>,
    },
    /// `relay …`.
    Relay(RelayOp),
    /// `hook PLUGIN-ID [ARGS...]`: passed on unparsed (hooks fail open:
    /// whatever the words, the hook command prints nothing of its own).
    Hook(Vec<OsString>),
    /// `hook-env`.
    HookEnv,
    /// The control API: `send`, `capture`, `wait`, `run`, `watch`,
    /// `commands` and `token` (session-control commands, [`control`]).
    Control(control::ControlCommand),
}

/// Which subcommand of the session executable runs a [`SessionCommand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionExec {
    /// `client`: the in-terminal client (spec 9).
    Client,
    /// `ctl`: control commands.
    Ctl,
    /// `stdio`: the SSH bridge (spec 4.2 item 3).
    Stdio,
}

impl SessionExec {
    /// The subcommand word.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Ctl => "ctl",
            Self::Stdio => "stdio",
        }
    }
}

/// Canonical command words and their aliases (spec 8.1).
const COMMANDS: &[(&str, &[&str])] = &[
    ("new", &["new-session"]),
    ("attach", &["a", "at", "attach-session"]),
    ("ls", &["list-sessions"]),
    ("kill", &["kill-session"]),
    ("kill-server", &[]),
    ("rename", &["rename-session"]),
    ("promote", &[]),
    ("detach", &["detach-client"]),
    ("resurrect", &[]),
    ("resize-policy", &[]),
    ("sessiond", &[]),
    ("tmux", &[]),
    ("events", &[]),
    ("notify", &[]),
    ("relay", &[]),
    ("hook", &[]),
    ("hook-env", &[]),
    // Programs that drive sessions.
    ("forget", &[]),
    ("new-tab", &["new-window"]),
    ("split", &["split-window"]),
    ("stream", &[]),
    ("features", &[]),
    // Moving tabs and panes between sessions of one daemon.
    ("join", &[]),
    ("move-tab", &[]),
    ("move-pane", &["join-pane", "break-pane"]),
    ("detach-pane", &[]),
    // Moving panes inside one session.
    ("swap-pane", &[]),
    // Layout files (window-restore spec 7.1). The launcher runs this word
    // itself, before `parse_session_command` sees it.
    ("layout", &[]),
    // The control API ([`control`]).
    ("send", &[]),
    ("capture", &[]),
    ("wait", &[]),
    ("run", &[]),
    ("watch", &[]),
    ("commands", &[]),
    ("token", &[]),
    ("mcp", &[]),
];

/// The canonical command for a first word (a canonical word or an alias),
/// or `None` when `word` is not a session command.
#[must_use]
pub fn session_command_word(word: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(c, aliases)| *c == word || aliases.contains(&word))
        .map(|(c, _)| *c)
}

/// Every word [`parse_session_command`] recognises first: the canonical
/// commands and their aliases.
pub fn session_command_words() -> impl Iterator<Item = &'static str> {
    COMMANDS
        .iter()
        .flat_map(|(c, a)| std::iter::once(*c).chain(a.iter().copied()))
}

fn utf8(v: OsString, flag: &str) -> Result<String, ArgsError> {
    v.into_string()
        .map_err(|v| ArgsError(format!("{flag}: not UTF-8: {v:?}")))
}

fn check_host(h: &str) -> Result<(), ArgsError> {
    match crabitty_config::remote::ssh_alias_error(h) {
        Some(e) => Err(ArgsError(format!("-H {h:?}: {e}"))),
        None => Ok(()),
    }
}

/// A `-t` target or `-s` name: a session name or a prefix of one (spec
/// 8.2), so `[A-Za-z0-9._-]` and the `tmux:` form; `=NAME` for that name
/// only, or `$ID` for a session's id ([`SessionSel`]).
fn check_target(flag: &str, t: &str) -> Result<(), ArgsError> {
    if SessionSel::parse(t).is_some() {
        Ok(())
    } else {
        Err(ArgsError(format!("{flag} {t:?}: {SESSION_FORMS}")))
    }
}

/// What a session target may be, for a usage error.
pub const SESSION_FORMS: &str = "a session is a name or the start of one (1 to 64 characters of \
     letters, digits, `.`, `_` and `-`), =NAME for that name only, or $ID for its id";

/// A name a command sends as text (a channel or secret name): 1 to 64
/// bytes without control characters.
fn check_plain(what: &str, v: &str) -> Result<(), ArgsError> {
    if v.is_empty()
        || v.len() > crabitty_session_proto::text::NAME_MAX
        || v.chars().any(char::is_control)
    {
        Err(ArgsError(format!(
            "{what} {v:?}: 1 to 64 bytes without control characters"
        )))
    } else {
        Ok(())
    }
}

/// The words of one command after its first word.
struct Words<'a> {
    cmd: &'static str,
    it: std::slice::Iter<'a, OsString>,
}

impl Words<'_> {
    /// The next word as text (`None` at the end).
    fn next(&mut self) -> Option<Result<String, ArgsError>> {
        let w = self.it.next()?;
        Some(
            w.to_str()
                .map(str::to_owned)
                .ok_or_else(|| ArgsError(format!("{}: unexpected argument {w:?}", self.cmd))),
        )
    }

    /// The value of `flag`.
    fn value(&mut self, flag: &str) -> Result<String, ArgsError> {
        let w = self
            .it
            .next()
            .ok_or_else(|| ArgsError(format!("{} {flag} needs a value", self.cmd)))?;
        utf8(w.clone(), flag)
    }

    fn host(&mut self) -> Result<Option<String>, ArgsError> {
        let h = self.value("-H")?;
        check_host(&h)?;
        Ok(Some(h))
    }

    /// The value of `--of`: an account name or `#N` (never digits alone,
    /// never root).
    fn owner(&mut self) -> Result<String, ArgsError> {
        let o = self.value("--of")?;
        if let Some(e) = crabitty_config::sharing::guest_account_error(&o) {
            return Err(ArgsError(format!("{} --of {o:?}: {e}", self.cmd)));
        }
        Ok(o)
    }

    fn target(&mut self, flag: &str) -> Result<String, ArgsError> {
        let t = self.value(flag)?;
        check_target(flag, &t)?;
        Ok(t)
    }

    fn unknown(&self, w: &str) -> ArgsError {
        ArgsError(format!("{}: unknown argument {w:?}", self.cmd))
    }

    /// The remaining words, unparsed.
    fn rest(&mut self) -> Vec<OsString> {
        self.it.by_ref().cloned().collect()
    }
}

/// Parses a session command (spec 8.1) from the launcher's arguments
/// (without the program name). `None` when the first argument is not one
/// of the bare words of spec 8.1 (the arguments are then a window launch
/// for [`parse_args`]).
#[must_use]
pub fn parse_session_command(args: &[OsString]) -> Option<Result<SessionCommand, ArgsError>> {
    let first = args.first()?.to_str()?;
    let cmd = session_command_word(first)?;
    let mut w = Words {
        cmd,
        it: args[1..].iter(),
    };
    // `break-pane` is `move-pane --new-tab`.
    if first == BREAK_PANE {
        return Some(parse_move_pane(&mut w, true));
    }
    Some(parse_words(cmd, &mut w))
}

/// The alias that is `move-pane --new-tab`.
const BREAK_PANE: &str = "break-pane";

fn parse_words(cmd: &'static str, w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    match cmd {
        "new" => parse_new(w),
        "attach" => parse_attach(w),
        "ls" => {
            let (mut host, mut json, mut all, mut of) = (None, false, false, None);
            let (mut panes, mut users) = (false, false);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-H" => host = w.host()?,
                    "--json" => json = true,
                    "--all" | "-a" => all = true,
                    "--of" => of = Some(w.owner()?),
                    "--panes" => panes = true,
                    "--users" => users = true,
                    o => return Err(w.unknown(o)),
                }
            }
            if users && (host.is_some() || of.is_some() || all || panes) {
                return Err(ArgsError(
                    "ls: --users lists the live sessions of every account of this machine and \
                     takes no -H, --of, --all or --panes"
                        .into(),
                ));
            }
            if panes && (!json || host.is_some() || of.is_some()) {
                return Err(ArgsError(
                    "ls: --panes goes with --json, for this machine's own sessions".into(),
                ));
            }
            if of.is_some() && host.is_some() {
                return Err(ArgsError("ls: --of and -H exclude each other".into()));
            }
            if of.is_some() && all {
                return Err(ArgsError(
                    "ls: --all works only for your own sessions".into(),
                ));
            }
            Ok(SessionCommand::Ls {
                host,
                json,
                all,
                of,
                panes,
                users,
            })
        }
        "kill" => parse_kill(w),
        "forget" => parse_forget(w),
        "new-tab" => parse_new_tab(w),
        "split" => parse_split(w),
        "stream" => parse_stream(w),
        "join" => parse_join(w),
        "move-tab" => parse_move_tab(w),
        "move-pane" => parse_move_pane(w, false),
        "detach-pane" => parse_detach_pane(w),
        "swap-pane" => parse_swap_pane(w),
        "features" => {
            let mut json = false;
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "--json" => json = true,
                    o => return Err(w.unknown(o)),
                }
            }
            Ok(SessionCommand::Features { json })
        }
        "kill-server" => {
            let (mut host, mut yes) = (None, false);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-H" => host = w.host()?,
                    "-y" => yes = true,
                    o => return Err(w.unknown(o)),
                }
            }
            Ok(SessionCommand::KillServer { host, yes })
        }
        "rename" => {
            let (mut target, mut name) = (None, None);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-t" => target = Some(w.target("-t")?),
                    o if !o.starts_with('-') && name.is_none() => {
                        if !is_session_name(o) || o.starts_with("tmux:") {
                            return Err(ArgsError(format!(
                                "rename: {o:?} is not a session name (1 to 64 characters of letters, digits, `.`, `_` and `-`)"
                            )));
                        }
                        name = Some(o.to_owned());
                    }
                    o => return Err(w.unknown(o)),
                }
            }
            match (target, name) {
                (Some(target), Some(name)) => Ok(SessionCommand::Rename { target, name }),
                _ => Err(ArgsError("rename needs -t NAME and the new name".into())),
            }
        }
        "promote" => {
            // A window's name follows the session name rule without the
            // `tmux:` form.
            let plain = |flag: &str, v: String| {
                if is_session_name(&v) && !v.starts_with("tmux:") {
                    Ok(v)
                } else {
                    Err(ArgsError(format!(
                        "promote {flag} {v:?}: a name is 1 to 64 characters of letters, digits, `.`, `_` and `-`"
                    )))
                }
            };
            let (mut target, mut name, mut close, mut all) = (None, None, false, false);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-t" => target = Some(plain("-t", w.value("-t")?)?),
                    "--name" => name = Some(plain("--name", w.value("--name")?)?),
                    "--close" => close = true,
                    "--all" => all = true,
                    o => return Err(w.unknown(o)),
                }
            }
            if all && (target.is_some() || name.is_some()) {
                return Err(ArgsError(
                    "promote --all takes neither -t nor --name: each window keeps its own name"
                        .into(),
                ));
            }
            Ok(SessionCommand::Promote {
                target,
                name,
                close,
                all,
            })
        }
        "detach" => {
            let mut scope = DetachScope::Current;
            while let Some(a) = w.next() {
                let next = match a?.as_str() {
                    "-s" => DetachScope::Session(w.target("-s")?),
                    "-a" => {
                        return Err(ArgsError(
                            "detach -a is not built: a control command cannot name the \
                             client showing this pane; use the detach key in that client, \
                             or detach -s NAME"
                                .into(),
                        ));
                    }
                    o => return Err(w.unknown(o)),
                };
                if scope != DetachScope::Current {
                    return Err(ArgsError("detach: -s is given once".into()));
                }
                scope = next;
            }
            Ok(SessionCommand::Detach(scope))
        }
        "resurrect" => {
            let mut target = None;
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-t" => target = Some(w.target("-t")?),
                    o => return Err(w.unknown(o)),
                }
            }
            let target = target.ok_or_else(|| ArgsError("resurrect needs -t NAME".into()))?;
            Ok(SessionCommand::Resurrect { target })
        }
        "resize-policy" => {
            let (mut target, mut policy, mut host) = (None, None, None);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-t" => target = Some(w.target("-t")?),
                    "-H" => host = w.host()?,
                    o if !o.starts_with('-') && policy.is_none() => {
                        policy = Some(SizePolicy::parse(o).ok_or_else(|| {
                            ArgsError(format!(
                                "resize-policy: {o:?} is not smallest, active, largest or fixed:COLSxROWS"
                            ))
                        })?);
                    }
                    o => return Err(w.unknown(o)),
                }
            }
            match (target, policy) {
                (Some(target), Some(policy)) => Ok(SessionCommand::ResizePolicy {
                    target,
                    policy,
                    host,
                }),
                _ => Err(ArgsError("resize-policy needs -t NAME and a policy".into())),
            }
        }
        "sessiond" => {
            let (mut op, mut yes, mut json) = (None, false, false);
            while let Some(a) = w.next() {
                let next = match a?.as_str() {
                    "--stdio" => SessiondOp::Stdio,
                    "--status" => SessiondOp::Status,
                    "--start" => SessiondOp::Start { json: false },
                    "--stop" => SessiondOp::Stop { yes: false },
                    "--upgrade" => SessiondOp::Upgrade,
                    "--verify-log" => SessiondOp::VerifyLog,
                    "--at-login" => match w.value("--at-login")?.as_str() {
                        "on" => SessiondOp::AtLogin(AtLogin::On),
                        "off" => SessiondOp::AtLogin(AtLogin::Off),
                        "status" => SessiondOp::AtLogin(AtLogin::Status),
                        o => {
                            return Err(ArgsError(format!(
                                "sessiond --at-login takes on, off or status, not {o:?}"
                            )));
                        }
                    },
                    "-y" => {
                        yes = true;
                        continue;
                    }
                    "--json" => {
                        json = true;
                        continue;
                    }
                    o => return Err(w.unknown(o)),
                };
                if op.replace(next).is_some() {
                    return Err(ArgsError(
                        "sessiond takes one of --stdio, --status, --start, --stop, --upgrade, \
                         --verify-log, --at-login"
                            .into(),
                    ));
                }
            }
            match op {
                Some(_) if yes && json => Err(ArgsError(
                    "sessiond: -y goes with --stop only, --json with --start only".into(),
                )),
                Some(SessiondOp::Stop { .. }) if !json => {
                    Ok(SessionCommand::Sessiond(SessiondOp::Stop { yes }))
                }
                Some(SessiondOp::Start { .. }) if !yes => {
                    Ok(SessionCommand::Sessiond(SessiondOp::Start { json }))
                }
                Some(_) if yes => Err(ArgsError("sessiond: -y goes with --stop only".into())),
                Some(_) if json => Err(ArgsError("sessiond: --json goes with --start only".into())),
                Some(op) => Ok(SessionCommand::Sessiond(op)),
                None => Err(ArgsError(
                    "sessiond needs --stdio, --status, --start, --stop, --upgrade, --verify-log \
                     or --at-login"
                        .into(),
                )),
            }
        }
        "tmux" => parse_tmux(w),
        "events" => {
            match w.next().transpose()?.as_deref() {
                Some("tail") => {}
                _ => return Err(ArgsError("events: the subcommand is `tail`".into())),
            }
            let (mut json, mut host, mut types) = (false, None, Vec::new());
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "--json" => json = true,
                    "-H" => host = w.host()?,
                    "--type" => {
                        let t = w.value("--type")?;
                        if t.is_empty() || t.len() > 256 || t.chars().any(char::is_control) {
                            return Err(ArgsError(format!(
                                "--type {t:?}: 1 to 256 bytes without control characters"
                            )));
                        }
                        if types.len() == 64 {
                            return Err(ArgsError(
                                "events tail: at most 64 --type patterns".into(),
                            ));
                        }
                        types.push(t);
                    }
                    o => return Err(w.unknown(o)),
                }
            }
            Ok(SessionCommand::EventsTail { json, host, types })
        }
        "notify" => parse_notify(w),
        "relay" => parse_relay(w),
        "hook" => Ok(SessionCommand::Hook(w.rest())),
        "hook-env" => match w.next() {
            None => Ok(SessionCommand::HookEnv),
            Some(a) => Err(w.unknown(&a?)),
        },
        c if control::WORDS.contains(&c) => control::parse(c, w).map(SessionCommand::Control),
        _ => Err(ArgsError(format!("unknown session command {cmd:?}"))),
    }
}

/// `--grace DUR`: `500ms`, `5s`, `2m`, or a bare number of seconds; at
/// most [`GRACE_MAX_MS`].
pub fn parse_grace(v: &str) -> Option<u32> {
    let ms = match control::decimal(v) {
        Some(secs) => secs.checked_mul(1000)?,
        None => control::parse_duration(v)?,
    };
    u32::try_from(ms).ok().filter(|ms| *ms <= GRACE_MAX_MS)
}

/// `--size COLSxROWS`: each 1 to 4096.
pub fn parse_size(v: &str) -> Option<(u16, u16)> {
    let (c, r) = v.split_once('x')?;
    let n = |t: &str| {
        control::decimal(t)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| (1..=4096).contains(n))
    };
    Some((n(c)?, n(r)?))
}

/// The value of `-c DIR` (as `new` checks it).
fn folder(w: &mut Words<'_>) -> Result<PathBuf, ArgsError> {
    let d = w.value("-c")?;
    if d.is_empty() || d.len() > crabitty_session_proto::text::PATH_MAX || d.contains('\0') {
        return Err(ArgsError(format!("-c {d:?}: not a usable directory")));
    }
    Ok(d.into())
}

/// The words after `--`: a program and its arguments, each UTF-8 without
/// NUL and within the protocol's caps.
fn program(w: &mut Words<'_>) -> Result<Vec<OsString>, ArgsError> {
    let cmd = w.cmd;
    let command = w.rest();
    if command.is_empty() {
        return Err(ArgsError(format!("{cmd}: `--` needs a program")));
    }
    let max = crabitty_session_proto::text::ARGV_MAX;
    let arg_max = crabitty_session_proto::text::ARG_MAX;
    if command.len() > max {
        return Err(ArgsError(format!("{cmd}: at most {max} program arguments")));
    }
    for a in &command {
        let Some(s) = a.to_str() else {
            return Err(ArgsError(format!("{cmd}: argument {a:?} is not UTF-8")));
        };
        if s.len() > arg_max || s.contains('\0') {
            return Err(ArgsError(format!(
                "{cmd}: an argument is at most {arg_max} bytes, without NUL"
            )));
        }
    }
    Ok(command)
}

fn parse_kill(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let (mut target, mut host, mut yes, mut idle) = (None, None, false, false);
    let (mut json, mut grace, mut dormant, mut all) = (false, None, false, false);
    while let Some(a) = w.next() {
        match a?.as_str() {
            "-t" => {
                let t = w.value("-t")?;
                if target.replace(t).is_some() {
                    return Err(ArgsError("kill: -t is given once".into()));
                }
            }
            "-H" => host = w.host()?,
            "-y" => yes = true,
            "--idle" => idle = true,
            "--dormant" => dormant = true,
            "--all" => all = true,
            "--json" => json = true,
            "--grace" => {
                let v = w.value("--grace")?;
                grace = Some(parse_grace(&v).ok_or_else(|| {
                    ArgsError(format!(
                        "kill --grace {v:?}: a time of at most 5 minutes, such as 500ms, 5s or 2m \
                         (a bare number is seconds)"
                    ))
                })?);
            }
            o => return Err(w.unknown(o)),
        }
    }
    if idle && dormant {
        return Err(ArgsError(
            "kill: --idle ends live sessions and --dormant forgets one dormant session; \
             give one of them"
                .into(),
        ));
    }
    if all {
        if idle || dormant {
            return Err(ArgsError(
                "kill: --all ends every session; it goes with neither --idle nor --dormant".into(),
            ));
        }
        if target.is_some() {
            return Err(ArgsError(
                "kill: --all ends every session and takes no -t TARGET".into(),
            ));
        }
        if grace.is_some() {
            return Err(ArgsError("kill: --all takes no --grace".into()));
        }
        return Ok(SessionCommand::KillAll { host, yes, json });
    }
    if idle {
        if target.is_some() {
            return Err(ArgsError(
                "kill: --idle ends every idle session and takes no -t NAME".into(),
            ));
        }
        if json || grace.is_some() {
            return Err(ArgsError("kill: --idle takes no --json or --grace".into()));
        }
        return Ok(SessionCommand::KillIdle { host, yes });
    }
    if dormant {
        let target = target.ok_or_else(|| ArgsError("kill --dormant needs -t NAME".into()))?;
        check_target("-t", &target)?;
        if host.is_some() || grace.is_some() {
            return Err(ArgsError(
                "kill --dormant forgets a dormant session of this computer and takes no -H or \
                 --grace"
                    .into(),
            ));
        }
        return Ok(SessionCommand::Forget { target, yes, json });
    }
    let target = target.ok_or_else(|| ArgsError("kill needs -t TARGET".into()))?;
    let target = control::parse_target(&target).map_err(ArgsError)?;
    Ok(SessionCommand::Kill {
        target,
        host,
        yes,
        json,
        grace_ms: grace,
    })
}

fn parse_forget(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let (mut target, mut yes, mut json) = (None, false, false);
    while let Some(a) = w.next() {
        match a?.as_str() {
            "-t" => {
                let t = w.target("-t")?;
                if target.replace(t).is_some() {
                    return Err(ArgsError("forget: -t is given once".into()));
                }
            }
            "-y" => yes = true,
            "--json" => json = true,
            // `kill --dormant` runs as `forget` with the same words.
            "--dormant" => {}
            o => return Err(w.unknown(o)),
        }
    }
    let target = target.ok_or_else(|| ArgsError("forget needs -t NAME".into()))?;
    Ok(SessionCommand::Forget { target, yes, json })
}

fn parse_new_tab(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = NewTabArgs::default();
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => {
                let t = w.target("-t")?;
                if a.target.replace(t).is_some() {
                    return Err(ArgsError("new-tab: -t is given once".into()));
                }
            }
            "-c" => a.cwd = Some(folder(w)?),
            "--title" => {
                let t = w.value("--title")?;
                if t.is_empty()
                    || t.len() > crabitty_session_proto::text::TITLE_MAX
                    || t.chars().any(char::is_control)
                {
                    return Err(ArgsError(format!(
                        "new-tab --title {t:?}: 1 to 1024 bytes without control characters"
                    )));
                }
                a.title = Some(t);
            }
            "-d" => a.detached = true,
            "--json" => a.json = true,
            "--" => a.command = program(w)?,
            o => return Err(w.unknown(o)),
        }
    }
    Ok(SessionCommand::NewTab(a))
}

fn parse_split(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = SplitArgs::default();
    let mut axis: Option<bool> = None;
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => {
                let t = w.value("-t")?;
                if a.target.is_some() {
                    return Err(ArgsError("split: -t is given once".into()));
                }
                a.target = Some(control::parse_target(&t).map_err(ArgsError)?);
            }
            o @ ("-h" | "-v") => {
                let beside = o == "-h";
                if axis.replace(beside).is_some_and(|b| b != beside) {
                    return Err(ArgsError(
                        "split: -h puts the new pane beside and -v below; give one of them".into(),
                    ));
                }
            }
            "-c" => a.cwd = Some(folder(w)?),
            "-d" => a.detached = true,
            "--json" => a.json = true,
            "--" => a.command = program(w)?,
            o => return Err(w.unknown(o)),
        }
    }
    a.beside = axis.unwrap_or(false);
    Ok(SessionCommand::Split(a))
}

fn parse_stream(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = StreamArgs {
        targets: Vec::new(),
        styled: false,
        history: 0,
        interval_ms: None,
    };
    let mut json = false;
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => {
                let t = w.value("-t")?;
                if a.targets.len() == STREAM_TARGETS_MAX {
                    return Err(ArgsError(format!(
                        "stream: at most {STREAM_TARGETS_MAX} panes"
                    )));
                }
                a.targets
                    .push(control::parse_target(&t).map_err(ArgsError)?);
            }
            "--json" => json = true,
            "--styled" => a.styled = true,
            "--history" => {
                let v = w.value("--history")?;
                a.history = control::decimal(&v)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| (1..=2000).contains(n))
                    .ok_or_else(|| {
                        ArgsError(format!(
                            "stream --history {v:?}: a whole number of rows from 1 to 2000"
                        ))
                    })?;
            }
            "--interval" => {
                let v = w.value("--interval")?;
                let range = crabitty_session_proto::automation::WATCH_INTERVAL_MS;
                a.interval_ms = Some(
                    control::decimal(&v)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| range.contains(n))
                        .ok_or_else(|| {
                            ArgsError(format!(
                                "stream --interval {v:?}: a whole number of milliseconds from {} \
                                 to {}",
                                range.start(),
                                range.end()
                            ))
                        })?,
                );
            }
            o => return Err(w.unknown(o)),
        }
    }
    if !json {
        return Err(ArgsError(
            "stream prints JSON lines only: add --json".into(),
        ));
    }
    if a.targets.is_empty() {
        return Err(ArgsError("stream needs at least one -t TARGET".into()));
    }
    Ok(SessionCommand::Stream(a))
}

/// `--of` on a command that moves tabs or panes: another account's daemon
/// never moves anything for a guest.
fn moves_not_shared(cmd: &str) -> ArgsError {
    ArgsError(format!(
        "{cmd}: --of is not available: the sessions another account shares with you cannot be \
         moved from here"
    ))
}

/// `-H HOST` with a target that leaves its session to the pane this runs
/// in: that pane is on this computer, not on the host.
fn host_needs(cmd: &str, what: &str) -> ArgsError {
    ArgsError(format!(
        "{cmd} -H HOST needs {what}: this pane's session is on this computer, not on the host"
    ))
}

fn parse_join(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = JoinArgs::default();
    let mut source = None;
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => {
                let t = w.target("-t")?;
                if a.target.replace(t).is_some() {
                    return Err(ArgsError("join: -t is given once".into()));
                }
            }
            "-H" => a.host = w.host()?,
            "-y" => a.yes = true,
            "--json" => a.json = true,
            "--of" => return Err(moves_not_shared("join")),
            o if !o.starts_with('-') && source.is_none() => {
                check_target("join SRC", o)?;
                source = Some(o.to_owned());
            }
            o => return Err(w.unknown(o)),
        }
    }
    a.source = source.ok_or_else(|| {
        ArgsError("join needs SRC: the session whose tabs move (join SRC -t DST)".into())
    })?;
    if a.host.is_some() && a.target.is_none() {
        return Err(host_needs("join", "-t DST"));
    }
    Ok(SessionCommand::Join(a))
}

fn parse_move_tab(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let (mut source, mut target) = (None, None);
    let (mut host, mut yes, mut json) = (None, false, false);
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-s" => {
                let s = w.value("-s")?;
                let t = match control::parse_move_source("move-tab -s", &s).map_err(ArgsError)? {
                    m @ (control::MoveSource::Session(_) | control::MoveSource::Tab(_)) => {
                        m.target()
                    }
                    control::MoveSource::Pane(_) => {
                        return Err(ArgsError(format!(
                            "move-tab -s {s:?} names a pane: -s names a session (its active \
                             tab), SESSION:N, SESSION:@ID or @ID; move a pane with move-pane"
                        )));
                    }
                };
                if source.replace(t).is_some() {
                    return Err(ArgsError("move-tab: -s is given once".into()));
                }
            }
            "-t" => {
                let t = w.target("-t")?;
                if target.replace(t).is_some() {
                    return Err(ArgsError("move-tab: -t is given once".into()));
                }
            }
            "-H" => host = w.host()?,
            "-y" => yes = true,
            "--json" => json = true,
            "--of" => return Err(moves_not_shared("move-tab")),
            o => return Err(w.unknown(o)),
        }
    }
    let (Some(source), Some(target)) = (source, target) else {
        return Err(ArgsError(
            "move-tab needs -s SRC (the tab: SESSION:N, SESSION:@ID or @ID) and -t DST (the \
             session it goes to)"
                .into(),
        ));
    };
    if host.is_some() && control::needs_own_session(&source) {
        return Err(host_needs("move-tab", "-s SESSION:N"));
    }
    Ok(SessionCommand::MoveTab(MoveTabArgs {
        source,
        target,
        host,
        yes,
        json,
    }))
}

fn parse_move_pane(w: &mut Words<'_>, mut new_tab: bool) -> Result<SessionCommand, ArgsError> {
    use crabitty_session_proto::intent::Axis;
    let (mut source, mut target, mut axis) = (None, None, None);
    let (mut host, mut yes, mut json) = (None, false, false);
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-s" => {
                let s = w.value("-s")?;
                let control::MoveSource::Pane(t) =
                    control::parse_move_source("move-pane -s", &s).map_err(ArgsError)?
                else {
                    return Err(ArgsError(format!(
                        "move-pane -s {s:?} does not name a pane: -s names a pane as %ID, \
                         SESSION:%ID or SESSION:TAB.PANE"
                    )));
                };
                if source.replace(t).is_some() {
                    return Err(ArgsError("move-pane: -s is given once".into()));
                }
            }
            "-t" => {
                let v = w.value("-t")?;
                let t = control::parse_target(&v).map_err(ArgsError)?;
                if target.replace(t).is_some() {
                    return Err(ArgsError("move-pane: -t is given once".into()));
                }
            }
            o @ ("-h" | "-v") => {
                let a = if o == "-h" {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                if axis.replace(a).is_some_and(|b| b != a) {
                    return Err(ArgsError(
                        "move-pane: -h puts the pane beside and -v below; give one of them".into(),
                    ));
                }
            }
            "--new-tab" => new_tab = true,
            "-H" => host = w.host()?,
            "-y" => yes = true,
            "--json" => json = true,
            "--of" => return Err(moves_not_shared("move-pane")),
            o => return Err(w.unknown(o)),
        }
    }
    let Some(source) = source else {
        return Err(ArgsError(if new_tab {
            "move-pane --new-tab needs -s PANE (the pane that becomes a tab: %ID, SESSION:%ID or \
             SESSION:TAB.PANE)"
                .into()
        } else {
            "move-pane needs -s PANE (the pane that moves: %ID, SESSION:%ID or SESSION:TAB.PANE) \
             and -t DST (the session it goes to)"
                .into()
        }));
    };
    if new_tab {
        if axis.is_some() {
            return Err(ArgsError(
                "move-pane --new-tab takes no -h or -v: the pane fills a tab of its own".into(),
            ));
        }
        if target
            .as_ref()
            .is_some_and(|t| t.tab.is_some() || t.pane.is_some())
        {
            return Err(ArgsError(
                "move-pane --new-tab -t names a session (NAME, =NAME or $ID), where the new tab \
                 goes"
                    .into(),
            ));
        }
    } else if target.is_none() {
        return Err(ArgsError(
            "move-pane needs -s PANE (the pane that moves: %ID, SESSION:%ID or SESSION:TAB.PANE) \
             and -t DST (the session it goes to), or --new-tab"
                .into(),
        ));
    }
    if host.is_some()
        && (control::needs_own_session(&source)
            || target.as_ref().is_some_and(control::needs_own_session))
    {
        return Err(host_needs("move-pane", "a session or an id in -s and -t"));
    }
    Ok(SessionCommand::MovePane(MovePaneArgs {
        source,
        target,
        new_tab,
        axis,
        host,
        yes,
        json,
    }))
}

fn parse_swap_pane(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    use crabitty_session_proto::intent::Dir;
    let (mut pane, mut dir, mut host, mut json) = (None, None, None, false);
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-s" => {
                let s = w.value("-s")?;
                let control::MoveSource::Pane(t) =
                    control::parse_move_source("swap-pane -s", &s).map_err(ArgsError)?
                else {
                    return Err(ArgsError(format!(
                        "swap-pane -s {s:?} does not name a pane: -s names a pane as %ID, \
                         SESSION:%ID or SESSION:TAB.PANE"
                    )));
                };
                if pane.replace(t).is_some() {
                    return Err(ArgsError("swap-pane: -s is given once".into()));
                }
            }
            o @ ("--left" | "--right" | "--up" | "--down") => {
                let d = match o {
                    "--left" => Dir::Left,
                    "--right" => Dir::Right,
                    "--up" => Dir::Up,
                    _ => Dir::Down,
                };
                if dir.replace(d).is_some_and(|e| e != d) {
                    return Err(ArgsError(
                        "swap-pane: give one of --left, --right, --up and --down".into(),
                    ));
                }
            }
            "-H" => host = w.host()?,
            "--json" => json = true,
            "--of" => return Err(moves_not_shared("swap-pane")),
            o => return Err(w.unknown(o)),
        }
    }
    let Some(dir) = dir else {
        return Err(ArgsError(
            "swap-pane needs a side: --left, --right, --up or --down (where the pane it changes \
             places with is)"
                .into(),
        ));
    };
    if host.is_some() && pane.as_ref().is_none_or(control::needs_own_session) {
        return Err(host_needs("swap-pane", "-s %ID or -s SESSION:TAB.PANE"));
    }
    Ok(SessionCommand::SwapPane(SwapPaneArgs {
        pane,
        dir,
        host,
        json,
    }))
}

fn parse_detach_pane(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = DetachPaneArgs::default();
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => {
                let s = w.value("-t")?;
                let control::MoveSource::Pane(t) =
                    control::parse_move_source("detach-pane -t", &s).map_err(ArgsError)?
                else {
                    return Err(ArgsError(format!(
                        "detach-pane -t {s:?} does not name a pane: -t names a pane as %ID, \
                         SESSION:%ID or SESSION:TAB.PANE"
                    )));
                };
                if a.pane.replace(t).is_some() {
                    return Err(ArgsError("detach-pane: -t is given once".into()));
                }
            }
            "-n" => {
                let n = w.value("-n")?;
                if !is_session_name(&n) || n.starts_with("tmux:") {
                    return Err(ArgsError(format!(
                        "detach-pane -n {n:?}: a session name is 1 to 64 characters of letters, \
                         digits, `.`, `_` and `-`"
                    )));
                }
                if a.name.replace(n).is_some() {
                    return Err(ArgsError("detach-pane: -n is given once".into()));
                }
            }
            "-H" => a.host = w.host()?,
            "--json" => a.json = true,
            "--of" => return Err(moves_not_shared("detach-pane")),
            o => return Err(w.unknown(o)),
        }
    }
    if a.host.is_some() && a.pane.as_ref().is_none_or(control::needs_own_session) {
        return Err(host_needs("detach-pane", "-t %ID"));
    }
    Ok(SessionCommand::DetachPane(a))
}

fn parse_new(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut n = NewSession::default();
    while let Some(a) = w.next() {
        match a?.as_str() {
            "-s" => {
                let name = w.value("-s")?;
                if !is_session_name(&name) || name.starts_with("tmux:") {
                    return Err(ArgsError(format!(
                        "-s {name:?}: a session name is 1 to 64 characters of letters, digits, `.`, `_` and `-`"
                    )));
                }
                n.name = Some(name);
            }
            "-d" => n.detached = true,
            "-c" => {
                let d = w.value("-c")?;
                if d.is_empty()
                    || d.len() > crabitty_session_proto::text::PATH_MAX
                    || d.contains('\0')
                {
                    return Err(ArgsError(format!("-c {d:?}: not a usable directory")));
                }
                n.cwd = Some(d.into());
            }
            "--profile" => {
                let p = w.value("--profile")?;
                check_plain("--profile", &p)?;
                n.profile = Some(p);
            }
            "-H" => n.host = w.host()?,
            "--window" => n.window = true,
            "-r" => n.read_only = true,
            "--nested" => n.nested = true,
            "--json" => n.json = true,
            "--size" => {
                let v = w.value("--size")?;
                n.size = Some(parse_size(&v).ok_or_else(|| {
                    ArgsError(format!(
                        "new --size {v:?}: COLSxROWS, each a whole number from 1 to 4096"
                    ))
                })?);
            }
            "--on-exit" => {
                use crabitty_session_proto::automation::PaneOnExit;
                let v = w.value("--on-exit")?;
                n.on_exit = Some(match v.as_str() {
                    "hold" => PaneOnExit::Hold,
                    "close" => PaneOnExit::Close,
                    "hold-on-error" => PaneOnExit::HoldOnError,
                    _ => {
                        return Err(ArgsError(format!(
                            "new --on-exit {v:?}: hold, close or hold-on-error"
                        )));
                    }
                });
            }
            "--" => n.command = program(w)?,
            o => return Err(w.unknown(o)),
        }
    }
    if n.detached && n.window {
        return Err(ArgsError("new: -d and --window exclude each other".into()));
    }
    if n.json && !n.detached {
        return Err(ArgsError(
            "new: --json goes with -d (a session started without attaching)".into(),
        ));
    }
    if n.window && (n.size.is_some() || n.on_exit.is_some()) {
        return Err(ArgsError(
            "new: --size and --on-exit are not available with --window".into(),
        ));
    }
    if n.detached && n.read_only {
        return Err(ArgsError("new: -r needs an attach (not -d)".into()));
    }
    Ok(SessionCommand::New(n))
}

fn parse_attach(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let mut a = AttachSession::default();
    while let Some(word) = w.next() {
        match word?.as_str() {
            "-t" => a.target = Some(w.target("-t")?),
            "-H" => a.host = w.host()?,
            "-r" => a.read_only = true,
            "-d" => a.detach_others = true,
            "--independent" => a.independent = true,
            "--window" => a.window = true,
            "--nested" => a.nested = true,
            "-D" => {
                let n = w.value("-D")?;
                check_paired(&n).map_err(|e| ArgsError(format!("attach: {}", e.0)))?;
                a.paired = Some(n);
            }
            "--via" => {
                let v = w.value("--via")?;
                a.via =
                    Some(PairedVia::from_word(&v).ok_or_else(|| {
                        ArgsError(format!("attach: --via {v:?}: direct or hosted"))
                    })?);
            }
            "--of" => a.of = Some(w.owner()?),
            o => return Err(w.unknown(o)),
        }
    }
    if a.of.is_some() {
        if a.host.is_some() {
            return Err(ArgsError("attach: --of and -H exclude each other".into()));
        }
        if a.paired.is_some() || a.via.is_some() {
            return Err(ArgsError("attach: --of and -D exclude each other".into()));
        }
        if a.detach_others {
            return Err(ArgsError(
                "attach: -d works only on your own sessions".into(),
            ));
        }
    }
    if a.paired.is_some() && a.host.is_some() {
        return Err(ArgsError("attach: -D and -H exclude each other".into()));
    }
    if a.via.is_some() && a.paired.is_none() {
        return Err(ArgsError("attach: --via needs -D NAME".into()));
    }
    Ok(SessionCommand::Attach(a))
}

fn parse_tmux(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let sub = w.next().transpose()?;
    let tmux_name = |w: &mut Words<'_>| -> Result<String, ArgsError> {
        let s = w.value("-t")?;
        match crabitty_config::remote::tmux_name_error(&s) {
            Some(e) if s != "*" => Err(ArgsError(format!("-t {s:?}: {e}"))),
            _ if s == "*" => Err(ArgsError("-t: `*` is not a tmux session name".into())),
            _ => Ok(s),
        }
    };
    match sub.as_deref() {
        Some("attach" | "a" | "at" | "attach-session") => {
            let (mut host, mut session, mut window) = (None, None, false);
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-H" => host = w.host()?,
                    "-t" => session = Some(tmux_name(w)?),
                    "--window" => window = true,
                    o => return Err(w.unknown(o)),
                }
            }
            Ok(SessionCommand::TmuxAttach {
                host,
                session,
                window,
            })
        }
        Some("adopt") => {
            let mut session = None;
            while let Some(a) = w.next() {
                match a?.as_str() {
                    "-t" => session = Some(tmux_name(w)?),
                    o => return Err(w.unknown(o)),
                }
            }
            if session.is_none() {
                // The daemon refuses it the same way.
                return Err(ArgsError("name the tmux session to adopt (-t NAME)".into()));
            }
            Ok(SessionCommand::TmuxAdopt { session })
        }
        _ => Err(ArgsError(
            "tmux: the subcommand is `attach` or `adopt`".into(),
        )),
    }
}

fn parse_notify(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let sub = w.next().transpose()?;
    let set = match sub.as_deref() {
        Some("test") => None,
        Some("secret") => match w.next().transpose()?.as_deref() {
            Some("set") => Some(true),
            Some("delete") => Some(false),
            _ => return Err(ArgsError("notify secret: `set` or `delete`".into())),
        },
        _ => {
            return Err(ArgsError(
                "notify: the subcommand is `test` or `secret`".into(),
            ));
        }
    };
    let (mut name, mut host) = (None, None);
    while let Some(a) = w.next() {
        match a?.as_str() {
            "-H" => host = w.host()?,
            o if !o.starts_with('-') && name.is_none() => {
                check_plain(if set.is_some() { "secret" } else { "channel" }, o)?;
                name = Some(o.to_owned());
            }
            o => return Err(w.unknown(o)),
        }
    }
    match (set, name) {
        (None, Some(channel)) => Ok(SessionCommand::NotifyTest { channel, host }),
        (Some(set), Some(name)) => Ok(SessionCommand::NotifySecret { set, name, host }),
        (None, None) => Err(ArgsError("notify test needs a CHANNEL".into())),
        (Some(_), None) => Err(ArgsError("notify secret needs a NAME".into())),
    }
}

fn parse_relay(w: &mut Words<'_>) -> Result<SessionCommand, ArgsError> {
    let sub = w.next().transpose()?;
    let op =
        match sub.as_deref() {
            Some("enroll") => {
                let mut url = None;
                let mut token_file = None;
                while let Some(a) = w.next() {
                    let a = a?;
                    match a.as_str() {
                        "--token-file" => {
                            let f = w.next().transpose()?.filter(|f| !f.is_empty()).ok_or_else(
                                || ArgsError("relay enroll: --token-file needs a file".into()),
                            )?;
                            if token_file.replace(f).is_some() {
                                return Err(ArgsError(
                                    "relay enroll: --token-file given twice".into(),
                                ));
                            }
                        }
                        o if o.starts_with('-') => return Err(w.unknown(o)),
                        _ if url.is_some() => {
                            return Err(ArgsError("relay enroll takes one URL".into()));
                        }
                        _ => url = Some(a),
                    }
                }
                let url = url
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| ArgsError("relay enroll needs a URL".into()))?;
                if let Some(e) = crabitty_config::remote::relay_url_error(&url) {
                    return Err(ArgsError(format!("relay enroll: {e}")));
                }
                RelayOp::Enroll { url, token_file }
            }
            Some("status") => RelayOp::Status,
            Some(s @ ("watch" | "unwatch")) => {
                let watch = s == "watch";
                let mut host = None;
                while let Some(a) = w.next() {
                    match a?.as_str() {
                        "-H" => host = w.host()?,
                        o => return Err(w.unknown(o)),
                    }
                }
                let host = host.ok_or_else(|| ArgsError(format!("relay {s} needs -H HOST")))?;
                if watch {
                    RelayOp::Watch { host }
                } else {
                    RelayOp::Unwatch { host }
                }
            }
            _ => {
                return Err(ArgsError(
                    "relay: the subcommand is enroll, status, watch or unwatch".into(),
                ));
            }
        };
    if let Some(a) = w.next() {
        return Err(w.unknown(&a?));
    }
    Ok(SessionCommand::Relay(op))
}

impl SessionCommand {
    /// The canonical command word.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::New(_) => "new",
            Self::Attach(_) => "attach",
            Self::Ls { .. } => "ls",
            Self::Kill { .. } | Self::KillIdle { .. } | Self::KillAll { .. } => "kill",
            Self::Join(_) => "join",
            Self::MoveTab(_) => "move-tab",
            Self::MovePane(_) => "move-pane",
            Self::SwapPane(_) => "swap-pane",
            Self::DetachPane(_) => "detach-pane",
            Self::Forget { .. } => "forget",
            Self::NewTab(_) => "new-tab",
            Self::Split(_) => "split",
            Self::Stream(_) => "stream",
            Self::Features { .. } => "features",
            Self::KillServer { .. } => "kill-server",
            Self::Rename { .. } => "rename",
            Self::Promote { .. } => "promote",
            Self::Detach(_) => "detach",
            Self::Resurrect { .. } => "resurrect",
            Self::ResizePolicy { .. } => "resize-policy",
            Self::Sessiond(_) => "sessiond",
            Self::TmuxAttach { .. } | Self::TmuxAdopt { .. } => "tmux",
            Self::EventsTail { .. } => "events",
            Self::NotifyTest { .. } | Self::NotifySecret { .. } => "notify",
            Self::Relay(_) => "relay",
            Self::Hook(_) => "hook",
            Self::HookEnv => "hook-env",
            Self::Control(c) => c.name(),
        }
    }

    /// The SSH alias the command addresses, if any.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        match self {
            Self::New(n) => n.host.as_deref(),
            Self::Attach(a) => a.host.as_deref(),
            Self::Ls { host, .. }
            | Self::Kill { host, .. }
            | Self::KillIdle { host, .. }
            | Self::KillAll { host, .. }
            | Self::Join(JoinArgs { host, .. })
            | Self::MoveTab(MoveTabArgs { host, .. })
            | Self::MovePane(MovePaneArgs { host, .. })
            | Self::SwapPane(SwapPaneArgs { host, .. })
            | Self::DetachPane(DetachPaneArgs { host, .. })
            | Self::KillServer { host, .. }
            | Self::ResizePolicy { host, .. }
            | Self::TmuxAttach { host, .. }
            | Self::EventsTail { host, .. }
            | Self::NotifyTest { host, .. }
            | Self::NotifySecret { host, .. } => host.as_deref(),
            Self::Relay(RelayOp::Watch { host } | RelayOp::Unwatch { host }) => Some(host),
            _ => None,
        }
    }

    /// The GUI window this command asks for (`--window`), which the
    /// launcher hands to the GUI instead of running the session executable.
    #[must_use]
    pub fn window(&self) -> Option<SessionWindow> {
        match self {
            Self::New(n) if n.window => Some(SessionWindow {
                host: n.host.clone(),
                session: n.name.clone(),
                new: true,
                read_only: n.read_only,
                ..SessionWindow::default()
            }),
            Self::Attach(a) if a.window => Some(SessionWindow {
                host: a.host.clone(),
                session: a.target.clone(),
                read_only: a.read_only,
                independent: a.independent,
                paired: a.paired.clone(),
                via: a.via,
                of: a.of.clone(),
                ..SessionWindow::default()
            }),
            Self::TmuxAttach {
                host,
                session,
                window: true,
            } => Some(SessionWindow {
                host: host.clone(),
                session: session.clone(),
                tmux: true,
                ..SessionWindow::default()
            }),
            _ => None,
        }
    }

    /// The session executable's subcommand that runs this command; `None`
    /// for a `--window` command (the GUI runs it).
    #[must_use]
    pub fn exec(&self) -> Option<SessionExec> {
        if self.window().is_some() {
            return None;
        }
        Some(match self {
            Self::Attach(_) | Self::TmuxAttach { .. } => SessionExec::Client,
            Self::New(n) if !n.detached => SessionExec::Client,
            Self::Sessiond(SessiondOp::Stdio) => SessionExec::Stdio,
            _ => SessionExec::Ctl,
        })
    }

    /// Whether this command draws the in-terminal client, so needs a
    /// terminal on standard input and output (spec 8.3).
    #[must_use]
    pub fn needs_terminal(&self) -> bool {
        self.exec() == Some(SessionExec::Client)
    }

    /// The `--nested` flag of `new` and `attach`.
    #[must_use]
    pub fn nested_allowed(&self) -> bool {
        match self {
            Self::New(n) => n.nested,
            Self::Attach(a) => a.nested,
            _ => false,
        }
    }
}

/// The session executable's argument vector for a command line `args`
/// (the launcher's arguments, first word included) that parsed as `cmd`:
/// `<subcommand> <canonical command word> <the remaining words unchanged>`;
/// `stdio` takes no words. The session executable parses the words after
/// the subcommand again with [`parse_session_command`].
#[must_use]
pub fn session_argv(cmd: &SessionCommand, args: &[OsString]) -> Option<Vec<OsString>> {
    let exec = cmd.exec()?;
    let mut v: Vec<OsString> = vec![exec.word().into()];
    if exec != SessionExec::Stdio {
        v.push(cmd.name().into());
        // `break-pane` is `move-pane --new-tab`: the canonical word needs
        // the option the alias stood for.
        if args.first().and_then(|a| a.to_str()) == Some(BREAK_PANE) {
            v.push("--new-tab".into());
        }
        v.extend(args.iter().skip(1).cloned());
    }
    Some(v)
}

/// Spec 8.3: the in-terminal client needs a terminal on standard input
/// and output; without one, `attach` and `new` fail unless `-d` or
/// `--window`. `Err` carries the message.
pub fn terminal_check(
    cmd: &SessionCommand,
    stdin_tty: bool,
    stdout_tty: bool,
) -> Result<(), String> {
    if cmd.needs_terminal() && !(stdin_tty && stdout_tty) {
        let hint = match cmd {
            SessionCommand::New(_) => "use -d to create it detached, or --window",
            _ => "use --window to open it in a window",
        };
        return Err(format!(
            "{} needs a terminal on standard input and output; {hint}",
            cmd.name()
        ));
    }
    Ok(())
}

/// What the nesting check of spec 8.3 decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nesting {
    /// Not inside a session pane, `--nested`, or nothing to check.
    Ok,
    /// Inside a pane of another session: go ahead after this warning.
    Warn(String),
    /// Inside a pane of the very session being attached (recursion).
    Refuse(String),
}

/// The nesting check of spec 8.3 for an `attach` or `new` that attaches.
///
/// `inside` is this process's `<P>_SESSION` value (parsed with
/// [`crate::env::SessionEnv::parse`]; `None` outside a session pane or for
/// a value that does not parse). `daemon` is the endpoint path of the
/// daemon the command talks to (`None` for a remote host: a remote daemon
/// is never this pane's daemon); `target` is the session the command
/// resolved to (`None` for `new`).
#[must_use]
pub fn nesting_check(
    cmd: &SessionCommand,
    inside: Option<&crate::env::SessionEnv>,
    daemon: Option<&Path>,
    target: Option<SessionId>,
) -> Nesting {
    let attaches = match cmd {
        SessionCommand::Attach(a) => !a.window,
        SessionCommand::New(n) => !n.detached && !n.window,
        _ => false,
    };
    let Some(inside) = inside else {
        return Nesting::Ok;
    };
    if !attaches || cmd.nested_allowed() {
        return Nesting::Ok;
    }
    let same_daemon = daemon.is_some_and(|d| d == inside.socket);
    if same_daemon && target.is_some_and(|t| t.0 == inside.session) {
        return Nesting::Refuse(
            "refusing to attach a session from inside one of its own panes (recursion); \
             use --nested to do it anyway"
                .into(),
        );
    }
    Nesting::Warn(
        "attaching from inside a session pane: the session is shown nested in this one".into(),
    )
}

/// Why a `-t` target did not resolve (spec 8.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    /// No session has that name or a name with that prefix (or, without a
    /// target, there is no session).
    NotFound(String),
    /// Several sessions have that prefix: their names, sorted.
    Ambiguous(Vec<String>),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(t) if t.is_empty() => f.write_str("no sessions"),
            Self::NotFound(t) => match SessionSel::parse(t) {
                Some(SessionSel::Id(id)) => write!(f, "no session with id {id}"),
                Some(SessionSel::Exact(n)) => write!(f, "no session named {n:?}"),
                _ => write!(f, "no session named {t:?}"),
            },
            Self::Ambiguous(names) => {
                write!(
                    f,
                    "ambiguous session prefix; candidates: {}",
                    names.join(", ")
                )
            }
        }
    }
}

/// How a `-t` names a session: `NAME` (that name, else the one name that
/// starts with it), `=NAME` (that name only) or `$ID` (the session's
/// numeric id). Neither `=` nor `$` is allowed in a session name, so the
/// three forms never mean each other.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SessionSel {
    /// `NAME`: the exact name, else the unique name with that prefix.
    Prefix(String),
    /// `=NAME`: that name and no other.
    Exact(String),
    /// `$ID`: the session with that id.
    Id(u64),
}

impl SessionSel {
    /// Parses one of the three forms; `None` for anything else (a name
    /// that breaks the session name rule, `=` or `$` alone, an id that is
    /// not a plain decimal).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        if let Some(n) = s.strip_prefix('=') {
            return is_session_name(n).then(|| Self::Exact(n.to_owned()));
        }
        if let Some(d) = s.strip_prefix('$') {
            return control::decimal(d).map(Self::Id);
        }
        is_session_name(s).then(|| Self::Prefix(s.to_owned()))
    }
}

impl fmt::Display for SessionSel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prefix(n) => f.write_str(n),
            Self::Exact(n) => write!(f, "={n}"),
            Self::Id(id) => write!(f, "${id}"),
        }
    }
}

/// Resolves a session selector against a session list (spec 8.2). Without
/// one: the most recently used live session (the latest
/// `last_attached_ms`, else the latest created). `Prefix`: the exact name,
/// else the unique name with that prefix, else an error listing the
/// candidates. `Exact`: that name only. `Id`: that id. Dormant sessions
/// take part only when `dormant` is set (`resurrect`, `forget`).
pub fn resolve_session(
    sel: Option<&SessionSel>,
    sessions: &[SessionInfo],
    dormant: bool,
) -> Result<SessionId, TargetError> {
    let live = || sessions.iter().filter(|s| dormant || !s.dormant);
    let Some(sel) = sel else {
        return live()
            .filter(|s| !s.dormant)
            .max_by_key(|s| (s.last_attached_ms.unwrap_or(0), s.created_ms, s.id.0))
            .map(|s| s.id)
            .ok_or_else(|| TargetError::NotFound(String::new()));
    };
    let t = match sel {
        SessionSel::Id(id) => {
            return live()
                .find(|s| s.id.0 == *id)
                .map(|s| s.id)
                .ok_or_else(|| TargetError::NotFound(sel.to_string()));
        }
        SessionSel::Exact(n) => {
            return live()
                .find(|s| s.name == *n)
                .map(|s| s.id)
                .ok_or_else(|| TargetError::NotFound(sel.to_string()));
        }
        SessionSel::Prefix(t) => t.as_str(),
    };
    if let Some(s) = live().find(|s| s.name == t) {
        return Ok(s.id);
    }
    let mut matches: Vec<&SessionInfo> = live().filter(|s| s.name.starts_with(t)).collect();
    match matches.len() {
        0 => Err(TargetError::NotFound(t.to_owned())),
        1 => Ok(matches[0].id),
        _ => {
            matches.sort_by(|a, b| a.name.cmp(&b.name));
            Err(TargetError::Ambiguous(
                matches
                    .iter()
                    .map(|s| crabitty_session_proto::text::sanitize(&s.name, 64))
                    .collect(),
            ))
        }
    }
}

/// Resolves a `-t` target written as text against a session list (spec
/// 8.2): [`SessionSel::parse`], then [`resolve_session`]. Text that is none
/// of the three forms is matched as a name as it is, which no session has
/// unless the list is not a daemon's. Without a target: the most recently
/// used session.
pub fn resolve_target(
    target: Option<&str>,
    sessions: &[SessionInfo],
    dormant: bool,
) -> Result<SessionId, TargetError> {
    match target {
        None => resolve_session(None, sessions, dormant),
        Some(t) => {
            let sel = SessionSel::parse(t).unwrap_or_else(|| SessionSel::Prefix(t.to_owned()));
            resolve_session(Some(&sel), sessions, dormant)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, ArgsError> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn full_command_line() {
        let Ok(Invocation::Run(o)) = parse(&[
            "--config",
            "/c.toml",
            "-o",
            "font.size=12",
            "--startup-trace=/t.jsonl",
            "--exit-after",
            "first-content",
            "-e",
            "vim",
            "-u",
            "NONE",
        ]) else {
            panic!("did not parse");
        };
        assert_eq!(o.config, Some(PathBuf::from("/c.toml")));
        assert_eq!(o.overrides, ["font.size=12"]);
        assert_eq!(o.startup_trace, Some(TraceSink::File("/t.jsonl".into())));
        assert_eq!(o.exit_after, Some(ExitAfter::FirstContent));
        assert_eq!(o.command, ["vim", "-u", "NONE"]);
    }

    #[test]
    fn instance_options() {
        let Ok(Invocation::Run(o)) = parse(&["--profile", "fish", "--tab", "-e", "htop"]) else {
            panic!("did not parse");
        };
        assert_eq!(o.profile.as_deref(), Some("fish"));
        assert!(o.tab);
        assert!(!o.new_instance);
        assert!(!o.bypasses_instance());
        assert_eq!(o.command, ["htop"]);
        // `-e` takes the rest, flags included.
        let Ok(Invocation::Run(o)) = parse(&["-e", "sh", "--tab"]) else {
            panic!("did not parse");
        };
        assert!(!o.tab);
        assert_eq!(o.command, ["sh", "--tab"]);
        assert!(parse(&["--profile"]).is_err());
        assert!(parse(&["--profile", ""]).is_err());
        assert!(parse(&["--profile", "a\nb"]).is_err());
        assert!(parse(&["--profile", &"p".repeat(MAX_PROFILE_BYTES + 1)]).is_err());
    }

    #[test]
    fn restore_flags() {
        let run = |args: &[&str]| match parse(args) {
            Ok(Invocation::Run(o)) => o,
            other => panic!("{args:?}: {other:?}"),
        };
        assert_eq!(run(&[]).restore, None);
        assert_eq!(run(&["--restore"]).restore, Some(true));
        assert_eq!(run(&["--no-restore"]).restore, Some(false));
        // The last one given counts.
        assert_eq!(run(&["--restore", "--no-restore"]).restore, Some(false));
        assert_eq!(run(&["--no-restore", "--restore"]).restore, Some(true));
        // After `-e` the words belong to the program.
        let o = run(&["-e", "sh", "--restore"]);
        assert_eq!(o.restore, None);
        assert_eq!(o.command, ["sh", "--restore"]);
        // Neither flag starts a process of its own.
        assert!(!run(&["--restore"]).bypasses_instance());
        assert!(!run(&["--no-restore"]).bypasses_instance());
    }

    #[test]
    fn bypasses() {
        for args in [
            &["--new-instance"][..],
            &["--config", "/c.toml"],
            &["-o", "font.size=12"],
            &["--startup-trace"],
            &["--startup-trace=/t"],
            &["--exit-after", "first-frame"],
        ] {
            let Ok(Invocation::Run(o)) = parse(args) else {
                panic!("{args:?}");
            };
            assert!(o.bypasses_instance(), "{args:?}");
        }
        for args in [
            &[][..],
            &["--working-directory", "/tmp"],
            &["--tab"],
            &["--profile", "x"],
            &["-e", "true"],
        ] {
            let Ok(Invocation::Run(o)) = parse(args) else {
                panic!("{args:?}");
            };
            assert!(!o.bypasses_instance(), "{args:?}");
        }
    }

    #[test]
    fn plus_plugin_passes_everything_on() {
        assert_eq!(
            parse(&["+plugin", "install", "--key", "x", "-e"]),
            Ok(Invocation::Plugin(
                ["install", "--key", "x", "-e"].map(OsString::from).to_vec()
            ))
        );
        assert_eq!(parse(&["+plugin"]), Ok(Invocation::Plugin(Vec::new())));
    }

    #[test]
    fn plus_subcommands() {
        assert_eq!(
            parse(&[
                "+import-theme",
                "Dracula.itermcolors",
                "--name",
                "dracula",
                "--force"
            ]),
            Ok(Invocation::ImportTheme(ImportTheme {
                file: "Dracula.itermcolors".into(),
                name: Some("dracula".into()),
                force: true,
            }))
        );
        assert_eq!(
            parse(&["+import-theme", "a.conf"]),
            Ok(Invocation::ImportTheme(ImportTheme {
                file: "a.conf".into(),
                name: None,
                force: false,
            }))
        );
        assert!(parse(&["+import-theme"]).is_err());
        assert!(parse(&["+import-theme", "a", "b"]).is_err());
        assert!(parse(&["+import-theme", "a", "--bogus"]).is_err());
        assert!(parse(&["+import-theme", "a", "--name"]).is_err());
        assert_eq!(parse(&["+terminfo"]), Ok(Invocation::Terminfo));
        assert!(parse(&["+terminfo", "x"]).is_err());
        assert!(parse(&["+bogus"]).is_err());
        // Only as the first argument.
        assert!(parse(&["--tab", "+terminfo"]).is_err());
        let Ok(Invocation::Run(o)) = parse(&["-e", "+terminfo"]) else {
            panic!("-e +terminfo is a program name");
        };
        assert_eq!(o.command, ["+terminfo"]);
    }

    #[test]
    fn a_layout_start_takes_a_file_and_its_hash_and_nothing_of_a_window() {
        let hex = "0f".repeat(32);
        // An absolute path of the system the test runs on.
        let file = if cfg!(windows) {
            r"C:\w\dev layout.toml"
        } else {
            "/w/dev layout.toml"
        };
        let start = LayoutStart {
            path: PathBuf::from(file),
            file_hash: [0x0f; 32],
            user: true,
            json: false,
        };
        let args = start.gui_args();
        assert_eq!(
            args,
            ["--layout-file", file, "--layout-hash", &hex, "--layout-own"]
        );
        let Ok(Invocation::Run(o)) = parse_args(args) else {
            panic!("the options of a layout start parse");
        };
        assert_eq!(o.layout.as_deref(), Some(&start));
        assert!(!o.bypasses_instance());
        let json = LayoutStart {
            user: false,
            json: true,
            ..start
        };
        let Ok(Invocation::Run(o)) = parse_args(json.gui_args()) else {
            panic!("the options of a layout start parse");
        };
        assert_eq!(o.layout.as_deref(), Some(&json));
        let dev = if cfg!(windows) {
            r"C:\w\dev.toml"
        } else {
            "/w/dev.toml"
        };
        let long = format!(
            "{}{}",
            &file[..file.len() - "dev layout.toml".len()],
            "a".repeat(MAX_LAYOUT_START_PATH_BYTES)
        );
        for wrong in [
            &["--layout-file", dev][..],
            &["--layout-hash", &hex],
            &["--layout-own"],
            &["--layout-json"],
            &["--layout-file", "dev.toml", "--layout-hash", &hex],
            &["--layout-file", &long, "--layout-hash", &hex],
            &["--layout-file", dev, "--layout-hash", "0f"],
            &["--layout-file", dev, "--layout-hash", &"0g".repeat(32)],
            &["--layout-file", dev, "--layout-hash", &hex, "--tab"],
            &["--layout-file", dev, "--layout-hash", &hex, "--session"],
            &[
                "--layout-file",
                dev,
                "--layout-hash",
                &hex,
                "--profile",
                "p",
            ],
            &["--layout-file", dev, "--layout-hash", &hex, "-e", "sh"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
        // After `-e` the words are the program's.
        let Ok(Invocation::Run(o)) = parse(&["-e", "sh", "--layout-own"]) else {
            panic!("-e takes every word after it");
        };
        assert_eq!(o.layout, None);
    }

    #[test]
    fn usage_mentions_every_option() {
        let u = usage();
        for o in [
            "--profile",
            "--tab",
            "--new-instance",
            "--restore",
            "--no-restore",
            "+import-theme",
            "+terminfo",
            "--exit-after",
        ] {
            assert!(u.contains(o), "{o}");
        }
    }

    #[test]
    fn errors_and_flags() {
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["-e"]).is_err());
        assert!(parse(&["--exit-after", "never"]).is_err());
        assert!(parse(&["--config"]).is_err());
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parse(args: &[&str]) -> Result<SessionCommand, ArgsError> {
        parse_session_command(&words(args)).expect("a session command")
    }

    fn ok(args: &[&str]) -> SessionCommand {
        parse(args).unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    /// An account named by number: `#1001` on Linux and macOS; on Windows,
    /// where `#N` is no account, a security identifier.
    const BY_NUMBER: &str = if cfg!(windows) {
        "S-1-5-21-1-2-3-1001"
    } else {
        "#1001"
    };

    /// The names of the account whose sessions are never reached from
    /// another account, and the client's sentence for it: root on Linux
    /// and macOS, SYSTEM on Windows (where `root` is an ordinary name and
    /// `#0` no account at all).
    const TOPS: (&[&str], &str) = if cfg!(windows) {
        (
            &["SYSTEM", "NT AUTHORITY\\SYSTEM", "S-1-5-18"],
            crabitty_config::sharing::SYSTEM_GUEST_REFUSED,
        )
    } else {
        (
            &["root", "#0"],
            crabitty_config::sharing::ROOT_GUEST_REFUSED,
        )
    };

    #[test]
    fn every_alias_of_8_1_is_its_command() {
        let table: &[(&str, &[&str])] = &[
            ("new", &["new-session"]),
            ("attach", &["a", "at", "attach-session"]),
            ("ls", &["list-sessions"]),
            ("kill", &["kill-session"]),
            ("rename", &["rename-session"]),
            ("detach", &["detach-client"]),
        ];
        for (canonical, aliases) in table {
            assert_eq!(session_command_word(canonical), Some(*canonical));
            for a in *aliases {
                assert_eq!(session_command_word(a), Some(*canonical), "{a}");
            }
        }
        for c in [
            "kill-server",
            "promote",
            "resurrect",
            "resize-policy",
            "sessiond",
            "tmux",
            "events",
            "notify",
            "relay",
            "hook",
            "hook-env",
            "layout",
            "send",
            "capture",
            "wait",
            "run",
            "watch",
            "commands",
            "token",
            "mcp",
            "forget",
            "new-tab",
            "split",
            "stream",
            "features",
            "join",
            "move-tab",
            "move-pane",
            "detach-pane",
            "swap-pane",
        ] {
            assert_eq!(session_command_word(c), Some(c));
        }
        assert_eq!(session_command_word("new-window"), Some("new-tab"));
        assert_eq!(session_command_word("split-window"), Some("split"));
        assert_eq!(session_command_word("join-pane"), Some("move-pane"));
        assert_eq!(session_command_word("break-pane"), Some("move-pane"));
        // 36 commands and 12 aliases.
        assert_eq!(session_command_words().count(), 36 + 12);
        for a in ["a", "at", "attach-session", "attach"] {
            assert_eq!(ok(&[a, "-t", "w"]), ok(&["attach", "-t", "w"]));
        }
        assert_eq!(ok(&["new-session", "-d"]), ok(&["new", "-d"]));
        assert_eq!(ok(&["list-sessions", "--json"]), ok(&["ls", "--json"]));
        assert_eq!(ok(&["kill-session", "-t", "x"]), ok(&["kill", "-t", "x"]));
        assert_eq!(
            ok(&["rename-session", "-t", "x", "y"]),
            ok(&["rename", "-t", "x", "y"])
        );
        assert_eq!(
            ok(&["detach-client", "-s", "x"]),
            ok(&["detach", "-s", "x"])
        );
        assert_eq!(ok(&["ls", "-a"]), ok(&["ls", "--all"]));
    }

    #[test]
    fn promote_names_a_window_a_new_name_and_whether_it_closes() {
        assert_eq!(
            ok(&["promote"]),
            SessionCommand::Promote {
                target: None,
                name: None,
                close: false,
                all: false,
            }
        );
        assert_eq!(
            ok(&["promote", "--close", "-t", "work-1", "--name", "work"]),
            SessionCommand::Promote {
                target: Some("work-1".into()),
                name: Some("work".into()),
                close: true,
                all: false,
            }
        );
        assert_eq!(
            ok(&["promote", "--all"]),
            SessionCommand::Promote {
                target: None,
                name: None,
                close: false,
                all: true,
            }
        );
        assert_eq!(
            ok(&["promote", "--close", "--all"]),
            SessionCommand::Promote {
                target: None,
                name: None,
                close: true,
                all: true,
            }
        );
        let c = ok(&["promote", "-t", "w"]);
        assert_eq!(c.name(), "promote");
        assert_eq!(c.exec(), Some(SessionExec::Ctl));
        assert!(!c.needs_terminal() && c.host().is_none() && c.window().is_none());
        let u = session_command_help(&words(&["promote", "--help"])).unwrap();
        assert_eq!(u.lines().count(), 1, "{u}");
        assert!(u.contains("--name") && u.contains("--close"), "{u}");
        assert!(u.contains("--all"), "{u}");
    }

    #[test]
    fn window_launches_are_not_session_commands() {
        for args in [
            &[][..],
            &["--tab"],
            &["-e", "ls"],
            &["+terminfo"],
            &["--profile", "attach"],
            &["Attach"],
            &["lsx"],
        ] {
            assert!(parse_session_command(&words(args)).is_none(), "{args:?}");
        }
        // The window parser still refuses a bare word, so none was taken.
        assert!(parse_args(words(&["ls"])).is_err());
    }

    #[test]
    fn new_parses_every_option() {
        let SessionCommand::New(n) = ok(&[
            "new",
            "-s",
            "work",
            "-c",
            "/srv",
            "--profile",
            "fish",
            "-H",
            "prod1",
            "-r",
            "--nested",
            "--",
            "htop",
            "-d",
            "5",
        ]) else {
            panic!("new");
        };
        assert_eq!(n.name.as_deref(), Some("work"));
        assert_eq!(n.cwd, Some(PathBuf::from("/srv")));
        assert_eq!(n.profile.as_deref(), Some("fish"));
        assert_eq!(n.host.as_deref(), Some("prod1"));
        assert!(n.read_only && n.nested && !n.detached && !n.window);
        // Everything after `--` is the program, flags included.
        assert_eq!(n.command, words(&["htop", "-d", "5"]));
        assert_eq!(ok(&["new"]), SessionCommand::New(NewSession::default()));
        let SessionCommand::New(n) = ok(&["new", "-d", "-s", "a.b_c-1"]) else {
            panic!("new -d")
        };
        assert!(n.detached);
        let SessionCommand::New(n) = ok(&["new", "--window"]) else {
            panic!("new --window")
        };
        assert!(n.window);
        let long = "x".repeat(65);
        for bad in [
            &["new", "-s"][..],
            &["new", "-s", ""],
            &["new", "-s", "a b"],
            &["new", "-s", "tmux:x"],
            &["new", "-s", &long],
            &["new", "-H", "-oProxyCommand=x"],
            &["new", "-H", "a b"],
            &["new", "-d", "--window"],
            &["new", "-d", "-r"],
            &["new", "--"],
            &["new", "htop"],
            &["new", "--bogus"],
            &["new", "--profile", "a\nb"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn attach_parses_every_option() {
        let SessionCommand::Attach(a) = ok(&[
            "attach",
            "-t",
            "wo",
            "-H",
            "box",
            "-r",
            "-d",
            "--independent",
            "--window",
            "--nested",
        ]) else {
            panic!("attach");
        };
        assert_eq!(
            a,
            AttachSession {
                target: Some("wo".into()),
                host: Some("box".into()),
                read_only: true,
                detach_others: true,
                independent: true,
                window: true,
                nested: true,
                paired: None,
                via: None,
                of: None,
            }
        );
        assert_eq!(ok(&["a"]), SessionCommand::Attach(AttachSession::default()));
        // `-D NAME [--via]` (supporter-services 16; J3).
        let SessionCommand::Attach(a) = ok(&["attach", "-D", "build box", "--via", "hosted"])
        else {
            panic!("attach -D");
        };
        assert_eq!(
            (a.paired.as_deref(), a.via),
            (Some("build box"), Some(PairedVia::Hosted))
        );
        // `attach -D NAME --window`: a session window on the paired
        // daemon, whose options parse back to the same request.
        let w = ok(&["attach", "-D", "build box", "--via", "direct", "--window"])
            .window()
            .expect("a window");
        assert_eq!(
            (w.paired.as_deref(), w.via, w.host.as_deref()),
            (Some("build box"), Some(PairedVia::Direct), None)
        );
        let Ok(Invocation::Run(o)) = parse_args(w.gui_args()) else {
            panic!("gui args")
        };
        assert_eq!(o.session, Some(w));
        for bad in [
            &["attach", "-D", "x", "-H", "y"][..],
            &["attach", "--via", "direct"],
            &["attach", "-D", "x", "--via", "ssh"],
            &["attach", "-D", ""],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(matches!(
            ok(&["at", "-t", "tmux:main"]),
            SessionCommand::Attach(_)
        ));
        for bad in [
            &["attach", "-t"][..],
            &["attach", "-t", "x;y"],
            &["attach", "x"],
            &["attach", "-H"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn of_names_another_account_and_excludes_what_reaches_elsewhere() {
        assert_eq!(
            ok(&["ls", "--of", "dana", "--json"]),
            SessionCommand::Ls {
                host: None,
                json: true,
                all: false,
                of: Some("dana".into()),
                panes: false,
                users: false,
            }
        );
        let SessionCommand::Attach(a) = ok(&[
            "attach",
            "--of",
            BY_NUMBER,
            "-t",
            "build",
            "-r",
            "--independent",
            "--nested",
        ]) else {
            panic!("attach --of");
        };
        assert_eq!(
            (a.of.as_deref(), a.target.as_deref(), a.read_only),
            (Some(BY_NUMBER), Some("build"), true)
        );
        for (bad, says) in [
            (
                &["attach", "--of", "dana", "-H", "box"][..],
                "attach: --of and -H exclude each other",
            ),
            (
                &["attach", "-H", "box", "--of", "dana"],
                "attach: --of and -H exclude each other",
            ),
            (
                &["attach", "--of", "dana", "-D", "phone"],
                "attach: --of and -D exclude each other",
            ),
            (
                &["attach", "--of", "dana", "-D", "p", "--via", "direct"],
                "attach: --of and -D exclude each other",
            ),
            (
                &["attach", "--of", "dana", "-d"],
                "attach: -d works only on your own sessions",
            ),
            (
                &["ls", "--of", "dana", "-H", "box"],
                "ls: --of and -H exclude each other",
            ),
            (
                &["ls", "--of", "dana", "--all"],
                "ls: --all works only for your own sessions",
            ),
        ] {
            assert_eq!(parse(bad).unwrap_err().0, says, "{bad:?}");
        }
        // The account's form: never digits alone, never an option.
        for bad in [
            &["ls", "--of", "1001"][..],
            &["attach", "--of", "-x"],
            &["ls", "--of"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // `attach -d` keeps its meaning without `--of`.
        assert!(parse(&["attach", "-d"]).is_ok());
    }

    /// `attach --of OWNER --window`: a window of another account's
    /// session, whose options parse back to the same request and open in a
    /// process of their own; the exclusions hold with `--window` too.
    #[test]
    fn of_with_window_asks_the_gui_for_a_guest_window() {
        let cmd = ok(&[
            "attach",
            "--of",
            BY_NUMBER,
            "-t",
            "build",
            "-r",
            "--independent",
            "--window",
        ]);
        assert_eq!(cmd.exec(), None, "the GUI runs it");
        assert!(!cmd.needs_terminal());
        let w = cmd.window().expect("a window");
        assert_eq!(
            w,
            SessionWindow {
                session: Some("build".into()),
                read_only: true,
                independent: true,
                of: Some(BY_NUMBER.into()),
                ..SessionWindow::default()
            }
        );
        let Ok(Invocation::Run(o)) = parse_args(w.gui_args()) else {
            panic!("gui args")
        };
        assert_eq!(o.session.as_ref(), Some(&w));
        assert!(o.bypasses_instance(), "no instance field for the account");
        for (bad, says) in [
            (
                &["attach", "--of", "dana", "--window", "-H", "box"][..],
                "attach: --of and -H exclude each other",
            ),
            (
                &["attach", "--window", "--of", "dana", "-D", "phone"],
                "attach: --of and -D exclude each other",
            ),
            (
                &[
                    "attach", "--of", "dana", "--window", "-D", "p", "--via", "hosted",
                ],
                "attach: --of and -D exclude each other",
            ),
            (
                &["attach", "--of", "dana", "--window", "-d"],
                "attach: -d works only on your own sessions",
            ),
        ] {
            assert_eq!(parse(bad).unwrap_err().0, says, "{bad:?}");
        }
        // The GUI's own options: the account's form, and nothing that
        // reaches elsewhere or creates a session.
        let gui = |extra: &[&str]| {
            parse_args(
                ["--session", "--session-of", "dana"]
                    .iter()
                    .chain(extra)
                    .map(OsString::from),
            )
        };
        assert!(gui(&[]).is_ok());
        for extra in [
            &["--session-host", "box"][..],
            &["--session-paired", "phone"],
            &["--session-tmux"],
            &["--session-new"],
        ] {
            assert!(gui(extra).is_err(), "{extra:?}");
        }
        // Never an account's form on any system; `a b` on Linux and macOS
        // only (a Windows name may hold a space); and the names of root
        // (SYSTEM on Windows, where `root` is an ordinary name).
        let mut bad = vec!["1001", "-x", "#0", "a:b"];
        if !cfg!(windows) {
            bad.push("a b");
        }
        bad.extend(TOPS.0);
        for bad in bad {
            assert!(
                parse_args(["--session", "--session-of", bad].map(OsString::from)).is_err(),
                "{bad:?}"
            );
        }
        // Root (SYSTEM on Windows) is refused with the client's sentence,
        // not the list's.
        for &root in TOPS.0 {
            let e = parse_args(["--session", "--session-of", root].map(OsString::from))
                .unwrap_err()
                .0;
            assert!(e.ends_with(TOPS.1), "{e}");
        }
    }

    /// `ls --users` reads every account's sessions on this machine: it
    /// takes no host, no account, no `--all` and no `--panes`.
    #[test]
    fn users_lists_every_account_and_takes_nothing_that_points_elsewhere() {
        assert_eq!(
            ok(&["ls", "--users", "--json"]),
            SessionCommand::Ls {
                host: None,
                json: true,
                all: false,
                of: None,
                panes: false,
                users: true,
            }
        );
        for bad in [
            &["ls", "--users", "-H", "box"][..],
            &["ls", "--users", "--of", "dana"],
            &["ls", "--users", "--all"],
            &["ls", "--users", "--json", "--panes"],
        ] {
            assert!(
                parse(bad).unwrap_err().0.starts_with("ls: --users"),
                "{bad:?}"
            );
        }
    }

    /// `--of root` and `--of '#0'` (on Windows SYSTEM by its names):
    /// refused when the words are read, with the sentence for the side that
    /// asks.
    #[test]
    fn of_root_is_refused_with_the_clients_sentence() {
        for &root in TOPS.0 {
            for cmd in [
                &["ls", "--of", root][..],
                &["attach", "--of", root],
                &["capture", "--of", root],
            ] {
                let e = parse(cmd).unwrap_err().0;
                assert!(e.ends_with(TOPS.1), "{cmd:?}: {e}");
                assert!(!e.contains("cannot be listed"), "{cmd:?}: {e}");
            }
        }
        // On Windows `root` is an ordinary account name.
        if cfg!(windows) {
            assert!(parse(&["ls", "--of", "root"]).is_ok());
        }
    }

    #[test]
    fn the_other_commands_parse() {
        assert_eq!(
            ok(&["ls", "-H", "h", "--json", "--all"]),
            SessionCommand::Ls {
                host: Some("h".into()),
                json: true,
                all: true,
                of: None,
                panes: false,
                users: false,
            }
        );
        assert_eq!(
            ok(&["ls"]),
            SessionCommand::Ls {
                host: None,
                json: false,
                all: false,
                of: None,
                panes: false,
                users: false,
            }
        );
        assert_eq!(
            ok(&["kill", "-y", "-t", "w", "-H", "h"]),
            SessionCommand::Kill {
                target: control::parse_target("w").unwrap(),
                host: Some("h".into()),
                yes: true,
                json: false,
                grace_ms: None,
            }
        );
        assert_eq!(
            ok(&["kill", "--idle", "-H", "h"]),
            SessionCommand::KillIdle {
                host: Some("h".into()),
                yes: false
            }
        );
        assert_eq!(
            ok(&["kill-session", "-y", "--idle"]),
            SessionCommand::KillIdle {
                host: None,
                yes: true
            }
        );
        assert!(
            parse(&["kill", "--idle", "-t", "w"])
                .unwrap_err()
                .0
                .contains("takes no -t NAME")
        );
        assert_eq!(
            ok(&["kill-server", "-y"]),
            SessionCommand::KillServer {
                host: None,
                yes: true
            }
        );
        assert_eq!(
            ok(&["rename", "-t", "w", "work2"]),
            SessionCommand::Rename {
                target: "w".into(),
                name: "work2".into()
            }
        );
        assert_eq!(
            ok(&["rename", "work2", "-t", "w"]),
            ok(&["rename", "-t", "w", "work2"])
        );
        assert_eq!(
            ok(&["detach"]),
            SessionCommand::Detach(DetachScope::Current)
        );
        assert_eq!(
            ok(&["detach", "-s", "w"]),
            SessionCommand::Detach(DetachScope::Session("w".into()))
        );
        let e = parse(&["detach", "-a"]).unwrap_err();
        assert!(e.0.contains("not built"), "{e:?}");
        assert_eq!(
            ok(&["resurrect", "-t", "old"]),
            SessionCommand::Resurrect {
                target: "old".into()
            }
        );
        assert_eq!(
            ok(&["resize-policy", "-t", "w", "fixed:120x40", "-H", "h"]),
            SessionCommand::ResizePolicy {
                target: "w".into(),
                policy: SizePolicy::Fixed {
                    cols: 120,
                    rows: 40
                },
                host: Some("h".into())
            }
        );
        for (flag, op) in [
            ("--stdio", SessiondOp::Stdio),
            ("--status", SessiondOp::Status),
            ("--stop", SessiondOp::Stop { yes: false }),
            ("--upgrade", SessiondOp::Upgrade),
            ("--verify-log", SessiondOp::VerifyLog),
            ("--start", SessiondOp::Start { json: false }),
        ] {
            assert_eq!(ok(&["sessiond", flag]), SessionCommand::Sessiond(op));
        }
        assert_eq!(
            ok(&["sessiond", "--json", "--start"]),
            SessionCommand::Sessiond(SessiondOp::Start { json: true })
        );
        assert_eq!(
            ok(&["sessiond", "-y", "--stop"]),
            SessionCommand::Sessiond(SessiondOp::Stop { yes: true })
        );
        // Broken, these show a start-at-login word read as another, a
        // missing or unknown word accepted, or the option combined with
        // another operation or flag.
        for (word, op) in [
            ("on", AtLogin::On),
            ("off", AtLogin::Off),
            ("status", AtLogin::Status),
        ] {
            assert_eq!(
                ok(&["sessiond", "--at-login", word]),
                SessionCommand::Sessiond(SessiondOp::AtLogin(op))
            );
        }
        for bad in [
            &["sessiond", "--at-login"][..],
            &["sessiond", "--at-login", "yes"],
            &["sessiond", "--at-login", "on", "--status"],
            &["sessiond", "--at-login", "on", "-y"],
            &["sessiond", "--at-login", "status", "--json"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            ok(&["tmux", "attach", "-H", "h", "-t", "my session", "--window"]),
            SessionCommand::TmuxAttach {
                host: Some("h".into()),
                session: Some("my session".into()),
                window: true
            }
        );
        assert_eq!(
            ok(&["tmux", "adopt", "-t", "main"]),
            SessionCommand::TmuxAdopt {
                session: Some("main".into())
            }
        );
        let e = parse(&["tmux", "adopt"]).unwrap_err();
        assert!(e.0.contains("-t NAME"), "{e:?}");
        assert_eq!(
            ok(&[
                "events", "tail", "--json", "--type", "pane.*", "--type", "x", "-H", "h"
            ]),
            SessionCommand::EventsTail {
                json: true,
                host: Some("h".into()),
                types: vec!["pane.*".into(), "x".into()]
            }
        );
        assert_eq!(
            ok(&["notify", "test", "phone", "-H", "h"]),
            SessionCommand::NotifyTest {
                channel: "phone".into(),
                host: Some("h".into())
            }
        );
        assert_eq!(
            ok(&["notify", "secret", "set", "ntfy-token"]),
            SessionCommand::NotifySecret {
                set: true,
                name: "ntfy-token".into(),
                host: None
            }
        );
        assert_eq!(
            ok(&["notify", "secret", "delete", "t", "-H", "h"]),
            SessionCommand::NotifySecret {
                set: false,
                name: "t".into(),
                host: Some("h".into())
            }
        );
        assert_eq!(
            ok(&["relay", "enroll", "https://relay.example.org"]),
            SessionCommand::Relay(RelayOp::Enroll {
                url: "https://relay.example.org".into(),
                token_file: None,
            })
        );
        for words in [
            &[
                "relay",
                "enroll",
                "https://relay.example.org",
                "--token-file",
                "t.txt",
            ][..],
            &[
                "relay",
                "enroll",
                "--token-file",
                "t.txt",
                "https://relay.example.org",
            ][..],
        ] {
            assert_eq!(
                ok(words),
                SessionCommand::Relay(RelayOp::Enroll {
                    url: "https://relay.example.org".into(),
                    token_file: Some("t.txt".into()),
                })
            );
        }
        assert_eq!(
            ok(&["relay", "status"]),
            SessionCommand::Relay(RelayOp::Status)
        );
        assert_eq!(
            ok(&["relay", "watch", "-H", "h"]),
            SessionCommand::Relay(RelayOp::Watch { host: "h".into() })
        );
        assert_eq!(
            ok(&["relay", "unwatch", "-H", "h"]),
            SessionCommand::Relay(RelayOp::Unwatch { host: "h".into() })
        );
        // Hooks take anything, unparsed (they fail open).
        assert_eq!(
            ok(&["hook", "agents", "--weird", "-H"]),
            SessionCommand::Hook(words(&["agents", "--weird", "-H"]))
        );
        assert_eq!(ok(&["hook"]), SessionCommand::Hook(Vec::new()));
        assert_eq!(ok(&["hook-env"]), SessionCommand::HookEnv);
    }

    #[test]
    fn usage_errors() {
        for bad in [
            &["ls", "-x"][..],
            &["ls", "-H"],
            &["kill"],
            &["kill", "-t", "w", "extra"],
            &["kill-server", "now"],
            &["rename", "-t", "w"],
            &["rename", "-t", "w", "bad name"],
            &["rename", "-t", "w", "tmux:x"],
            &["rename", "-t", "w", "a", "b"],
            &["promote", "-t"],
            &["promote", "-t", "bad name"],
            &["promote", "-t", "tmux:x"],
            &["promote", "--name", "tmux:x"],
            &["promote", "--name", ""],
            &["promote", "extra"],
            &["promote", "-H", "box"],
            &["promote", "--all", "-t", "w"],
            &["promote", "--all", "--name", "w"],
            &["detach", "-s", "a", "-a"],
            &["detach", "-a"],
            &["detach", "-s", "a", "-s", "b"],
            &["tmux", "adopt"],
            &["resurrect"],
            &["resize-policy", "-t", "w"],
            &["resize-policy", "-t", "w", "huge"],
            &["resize-policy", "-t", "w", "fixed:0x10"],
            &["sessiond"],
            &["sessiond", "--status", "--stop"],
            &["sessiond", "--status", "-y"],
            &["sessiond", "--daemon"],
            &["sessiond", "--start", "--stop"],
            &["sessiond", "--start", "-y"],
            &["sessiond", "--status", "--json"],
            &["sessiond", "--stop", "--json"],
            &["sessiond", "--json"],
            &["tmux"],
            &["tmux", "kill"],
            &["tmux", "attach", "-t", "*"],
            &["tmux", "adopt", "-t", "a\u{7}"],
            &["events"],
            &["events", "head"],
            &["events", "tail", "--type", ""],
            &["notify"],
            &["notify", "test"],
            &["notify", "secret", "set"],
            &["notify", "secret", "show", "x"],
            &["notify", "test", "a", "b"],
            &["relay"],
            &["relay", "enroll"],
            &["relay", "enroll", "ftp://x"],
            &["relay", "enroll", "https://r.example", "--token-file"],
            &["relay", "enroll", "https://r.example", "--token-file", ""],
            &["relay", "enroll", "--token-file", "t"],
            &["relay", "enroll", "https://r.example", "https://s.example"],
            &[
                "relay",
                "enroll",
                "https://r.example",
                "--token-file",
                "a",
                "--token-file",
                "b",
            ],
            &["relay", "enroll", "https://r.example", "--token"],
            &["relay", "watch"],
            &["relay", "status", "now"],
            &["hook-env", "x"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let mut a = vec!["events".to_owned(), "tail".into()];
        for i in 0..65 {
            a.extend(["--type".into(), format!("t{i}")]);
        }
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        assert!(parse(&a).is_err(), "65 patterns");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_words_are_usage_errors() {
        use std::os::unix::ffi::OsStringExt as _;
        let bad = OsString::from_vec(b"w\xff".to_vec());
        let args = vec![OsString::from("attach"), "-t".into(), bad.clone()];
        assert!(parse_session_command(&args).unwrap().is_err());
        let args = vec![OsString::from("ls"), bad];
        assert!(parse_session_command(&args).unwrap().is_err());
    }

    #[test]
    fn argv_for_the_session_executable() {
        let argv = |a: &[&str]| {
            let w = words(a);
            session_argv(&parse_session_command(&w).unwrap().unwrap(), &w).map(|v| {
                v.into_iter()
                    .map(|s| s.into_string().unwrap())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            argv(&["at", "-t", "w"]).unwrap(),
            ["client", "attach", "-t", "w"]
        );
        assert_eq!(
            argv(&["new-session", "-s", "x", "--", "vim"]).unwrap(),
            ["client", "new", "-s", "x", "--", "vim"]
        );
        assert_eq!(argv(&["new", "-d"]).unwrap(), ["ctl", "new", "-d"]);
        assert_eq!(argv(&["list-sessions"]).unwrap(), ["ctl", "ls"]);
        assert_eq!(
            argv(&["promote", "-t", "w", "--close"]).unwrap(),
            ["ctl", "promote", "-t", "w", "--close"]
        );
        assert_eq!(argv(&["sessiond", "--stdio"]).unwrap(), ["stdio"]);
        assert_eq!(
            argv(&["sessiond", "--status"]).unwrap(),
            ["ctl", "sessiond", "--status"]
        );
        assert_eq!(
            argv(&["tmux", "attach", "-t", "s"]).unwrap(),
            ["client", "tmux", "attach", "-t", "s"]
        );
        assert_eq!(
            argv(&["tmux", "adopt", "-t", "m"]).unwrap(),
            ["ctl", "tmux", "adopt", "-t", "m"]
        );
        assert_eq!(
            argv(&["hook", "agents", "pre"]).unwrap(),
            ["ctl", "hook", "agents", "pre"]
        );
        // --window commands go to the GUI, not the session executable.
        assert_eq!(argv(&["attach", "--window"]), None);
        assert_eq!(argv(&["new", "--window"]), None);
        assert_eq!(argv(&["tmux", "attach", "--window"]), None);
        // The session executable re-parses its words to the same command.
        for a in [
            &["a", "-t", "w", "-r"][..],
            &["new", "-d", "-s", "x", "--", "sh", "-c", "true"],
            &["kill-session", "-t", "w", "-y"],
            &["kill", "--idle", "-y", "-H", "h"],
            &["sessiond", "--verify-log"],
        ] {
            let w = words(a);
            let cmd = parse_session_command(&w).unwrap().unwrap();
            let v = session_argv(&cmd, &w).unwrap();
            assert_eq!(
                parse_session_command(&v[1..]).unwrap().unwrap(),
                cmd,
                "{a:?}"
            );
        }
    }

    #[test]
    fn windows_and_gui_options_round_trip() {
        let w = ok(&[
            "attach",
            "-t",
            "w",
            "-H",
            "h",
            "-r",
            "--independent",
            "--window",
        ])
        .window()
        .unwrap();
        assert_eq!(
            w,
            SessionWindow {
                host: Some("h".into()),
                session: Some("w".into()),
                new: false,
                tmux: false,
                read_only: true,
                independent: true,
                paired: None,
                via: None,
                of: None,
                focus: None,
                auto: false,
                note: None,
            }
        );
        let n = ok(&["new", "-s", "x", "--window"]).window().unwrap();
        assert!(n.new && n.session.as_deref() == Some("x"));
        let t = ok(&["tmux", "attach", "-t", "s", "--window"])
            .window()
            .unwrap();
        assert!(t.tmux && !t.new);
        assert_eq!(ok(&["attach"]).window(), None);
        for win in [w, n, t, SessionWindow::default()] {
            let Ok(Invocation::Run(o)) = parse_args(win.gui_args()) else {
                panic!("{win:?}");
            };
            assert_eq!(o.session, Some(win.clone()));
            assert!(!o.bypasses_instance(), "a session window uses the instance");
        }
        // Modifiers imply --session; bad values are refused.
        let Ok(Invocation::Run(o)) = parse_args(words(&["--session-read-only"])) else {
            panic!("modifier");
        };
        assert!(o.session.unwrap().read_only);
        for bad in [
            &["--session-host", "-x"][..],
            &["--session-name", "a b"],
            &["--session-name"],
            &["--session", "--session-tmux", "--session-new"],
        ] {
            assert!(parse_args(words(bad)).is_err(), "{bad:?}");
        }
        let Ok(Invocation::Run(o)) = parse_args(Vec::<OsString>::new()) else {
            panic!("plain");
        };
        assert_eq!(o.session, None);
    }

    #[test]
    fn terminal_check_of_8_3() {
        let attach = ok(&["attach"]);
        assert!(terminal_check(&attach, true, true).is_ok());
        assert!(terminal_check(&attach, false, true).is_err());
        assert!(terminal_check(&attach, true, false).is_err());
        let new = ok(&["new"]);
        assert!(
            terminal_check(&new, false, false)
                .unwrap_err()
                .contains("-d")
        );
        // -d and --window need no terminal; neither do control commands.
        for a in [
            &["new", "-d"][..],
            &["new", "--window"],
            &["attach", "--window"],
            &["ls"],
            &["kill", "-t", "x"],
            &["sessiond", "--stdio"],
        ] {
            assert!(terminal_check(&ok(a), false, false).is_ok(), "{a:?}");
        }
        assert!(terminal_check(&ok(&["tmux", "attach"]), false, false).is_err());
    }

    #[test]
    fn nesting_check_of_8_3() {
        let env = crate::env::SessionEnv {
            socket: PathBuf::from("/run/user/1000/x/sessiond.sock"),
            session: 7,
            epoch: 99,
        };
        let here = Path::new("/run/user/1000/x/sessiond.sock");
        let other = Path::new("/run/user/1000/y/sessiond.sock");
        let attach = ok(&["attach", "-t", "w"]);
        // Outside a pane: nothing to say.
        assert_eq!(
            nesting_check(&attach, None, Some(here), Some(SessionId(7))),
            Nesting::Ok
        );
        // The same session of the same daemon: refused.
        assert!(matches!(
            nesting_check(&attach, Some(&env), Some(here), Some(SessionId(7))),
            Nesting::Refuse(_)
        ));
        // Another session, another daemon, or a remote host: a warning.
        for (d, t) in [
            (Some(here), Some(SessionId(8))),
            (Some(other), Some(SessionId(7))),
            (None, Some(SessionId(7))),
            (Some(here), None),
        ] {
            assert!(
                matches!(nesting_check(&attach, Some(&env), d, t), Nesting::Warn(_)),
                "{d:?} {t:?}"
            );
        }
        // --nested overrides; new warns; -d and --window never nest.
        let nested = ok(&["attach", "-t", "w", "--nested"]);
        assert_eq!(
            nesting_check(&nested, Some(&env), Some(here), Some(SessionId(7))),
            Nesting::Ok
        );
        assert!(matches!(
            nesting_check(&ok(&["new"]), Some(&env), Some(here), None),
            Nesting::Warn(_)
        ));
        for a in [&["new", "-d"][..], &["attach", "--window"], &["ls"]] {
            assert_eq!(
                nesting_check(&ok(a), Some(&env), Some(here), Some(SessionId(7))),
                Nesting::Ok,
                "{a:?}"
            );
        }
    }

    fn info(
        id: u64,
        name: &str,
        created: u64,
        attached: Option<u64>,
        dormant: bool,
    ) -> SessionInfo {
        SessionInfo {
            id: SessionId(id),
            name: name.into(),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            clients: 0,
            created_ms: created,
            last_attached_ms: attached,
            dormant,
            tmux: false,
            last_active_ms: None,
            running: false,
        }
    }

    #[test]
    fn targets_resolve_as_8_2_says() {
        let list = [
            info(1, "work", 10, Some(50), false),
            info(2, "web", 20, Some(40), false),
            info(3, "worker", 30, None, false),
            info(4, "old", 5, Some(99), true),
        ];
        // The exact name first, even when it is a prefix of another.
        assert_eq!(resolve_target(Some("work"), &list, false), Ok(SessionId(1)));
        assert_eq!(resolve_target(Some("we"), &list, false), Ok(SessionId(2)));
        assert_eq!(
            resolve_target(Some("wo"), &list, false),
            Err(TargetError::Ambiguous(vec!["work".into(), "worker".into()]))
        );
        assert_eq!(
            resolve_target(Some("nope"), &list, false),
            Err(TargetError::NotFound("nope".into()))
        );
        // Dormant sessions only for resurrect.
        assert!(resolve_target(Some("old"), &list, false).is_err());
        assert_eq!(resolve_target(Some("old"), &list, true), Ok(SessionId(4)));
        // Most recently used: the latest attach, never a dormant one.
        assert_eq!(resolve_target(None, &list, false), Ok(SessionId(1)));
        let fresh = [info(5, "a", 1, None, false), info(6, "b", 2, None, false)];
        assert_eq!(resolve_target(None, &fresh, false), Ok(SessionId(6)));
        assert_eq!(
            resolve_target(None, &[], false),
            Err(TargetError::NotFound(String::new()))
        );
        // A hostile name is sanitised in the candidates.
        let hostile = [
            info(1, "x\u{1b}[2J", 1, None, false),
            info(2, "x2", 1, None, false),
        ];
        let Err(TargetError::Ambiguous(c)) = resolve_target(Some("x"), &hostile, false) else {
            panic!("ambiguous");
        };
        assert!(c.iter().all(|n| !n.contains('\u{1b}')), "{c:?}");
    }

    #[test]
    fn usage_has_a_table_for_tmux_users() {
        let b = crabitty_brand::BINARY_NAME;
        let u = usage();
        for line in [
            format!("{b} new -s NAME"),
            "Ctrl+B, then d (Ctrl+Shift+X in a session window)".to_owned(),
            format!("{b} ls"),
            format!("{b} attach -t NAME --window"),
            format!("{b} attach -H HOST -t NAME"),
        ] {
            assert!(u.contains(&line), "{line}");
        }
        // The table is not a command's usage.
        let u = session_command_help(&words(&["attach", "--help"])).unwrap();
        assert!(!u.contains("tmux users"), "{u}");
    }

    #[test]
    fn usage_lists_every_session_command() {
        let u = usage();
        for w in session_command_words() {
            assert!(u.contains(w), "{w}");
        }
        for o in ["--nested", "--json", "--session-host", "--verify-log"] {
            assert!(u.contains(o), "{o}");
        }
    }

    #[test]
    fn every_session_command_answers_help_with_its_own_usage() {
        let b = crabitty_brand::BINARY_NAME;
        for w in session_command_words() {
            for h in ["--help", "-h"] {
                // `split -h` puts the new pane beside, as tmux's does, and
                // `move-pane -h` the moved one.
                if matches!(session_command_word(w), Some("split" | "move-pane")) && h == "-h" {
                    assert_eq!(session_command_help(&words(&[w, h])), None, "{w}");
                    continue;
                }
                let u = session_command_help(&words(&[w, h]))
                    .unwrap_or_else(|| panic!("{w} {h}: no usage"));
                let canon = session_command_word(w).unwrap();
                assert!(u.starts_with(&format!("usage: {b} ")), "{w}: {u}");
                assert!(u.contains(canon), "{w}: {u}");
                assert!(!u.contains("exit status"), "{w}: only its own lines: {u}");
            }
        }
        // Anywhere among the options, with the command's own lines only.
        let u = session_command_help(&words(&["ls", "-H", "box", "--help"])).unwrap();
        assert_eq!(u.lines().count(), 1, "{u}");
        assert!(u.contains("--json"));
        let u = session_command_help(&words(&["a", "-h"])).unwrap();
        assert!(u.contains("attach-session"), "{u}");
        let u = session_command_help(&words(&["notify", "--help"])).unwrap();
        assert!(
            u.contains("notify test") && u.contains("notify push"),
            "{u}"
        );
        assert!(!u.contains("hook-env"));
        let u = session_command_help(&words(&["hook-env", "--help"])).unwrap();
        assert!(u.contains("hook-env"), "{u}");
        // `layout` is in the table for its usage; the launcher runs it, and
        // this parser has no command for it.
        let u = session_command_help(&words(&["layout", "trust", "--help"])).unwrap();
        assert_eq!(u.lines().count(), 3, "{u}");
        assert!(u.contains("--check") && u.contains("forget --all"), "{u}");
        assert!(u.contains("layout save NAME [--force]"), "{u}");
        assert!(matches!(
            parse_session_command(&words(&["layout", "list"])),
            Some(Err(_))
        ));
        // Not a help request: no option, words after `--`, a hook's words,
        // not a session command.
        for not in [
            &["ls"][..],
            &["new", "--", "prog", "--help"],
            &["hook", "dev.example.p", "--help"],
            &["devices", "--help"],
            &["--help"],
        ] {
            assert_eq!(session_command_help(&words(not)), None, "{not:?}");
        }
    }

    #[test]
    fn session_selectors_parse_and_resolve() {
        use crabitty_session_proto::intent::SizePolicy;
        assert_eq!(
            SessionSel::parse("work"),
            Some(SessionSel::Prefix("work".into()))
        );
        assert_eq!(
            SessionSel::parse("=work"),
            Some(SessionSel::Exact("work".into()))
        );
        assert_eq!(SessionSel::parse("$12"), Some(SessionSel::Id(12)));
        assert_eq!(
            SessionSel::parse("tmux:dev"),
            Some(SessionSel::Prefix("tmux:dev".into()))
        );
        assert_eq!(
            SessionSel::parse("=tmux:dev"),
            Some(SessionSel::Exact("tmux:dev".into()))
        );
        for bad in [
            "", "=", "$", "$x", "$012", "$-1", "==w", "=$1", "a b", "w=x", "$1x",
        ] {
            assert_eq!(SessionSel::parse(bad), None, "{bad:?}");
        }
        for s in ["work", "=work", "$12"] {
            assert_eq!(SessionSel::parse(s).unwrap().to_string(), s);
        }
        let info = |id: u64, name: &str, dormant: bool| SessionInfo {
            id: SessionId(id),
            name: name.into(),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: SizePolicy::Smallest,
            clients: 0,
            created_ms: id,
            last_attached_ms: None,
            dormant,
            tmux: false,
            last_active_ms: None,
            running: false,
        };
        let list = [
            info(1, "work", false),
            info(2, "workshop", false),
            info(7, "old", true),
        ];
        let r = |t: &str, dormant| resolve_target(Some(t), &list, dormant);
        // A name is exact, else a unique prefix; `=` is exact only.
        assert_eq!(r("work", false), Ok(SessionId(1)));
        assert_eq!(r("works", false), Ok(SessionId(2)));
        assert_eq!(r("=work", false), Ok(SessionId(1)));
        assert_eq!(
            r("=works", false),
            Err(TargetError::NotFound("=works".into()))
        );
        assert!(matches!(r("wo", false), Err(TargetError::Ambiguous(_))));
        // `$ID` is the id, a dormant one only when asked.
        assert_eq!(r("$2", false), Ok(SessionId(2)));
        assert_eq!(r("$7", false), Err(TargetError::NotFound("$7".into())));
        assert_eq!(r("$7", true), Ok(SessionId(7)));
        assert_eq!(r("=old", true), Ok(SessionId(7)));
        // The sentences say what was asked.
        assert_eq!(
            TargetError::NotFound("$7".into()).to_string(),
            "no session with id 7"
        );
        assert_eq!(
            TargetError::NotFound("=works".into()).to_string(),
            "no session named \"works\""
        );
        assert_eq!(
            resolve_session(Some(&SessionSel::Id(1)), &list, false),
            Ok(SessionId(1))
        );
        // Every -t that names a session takes the three forms.
        for cmd in [
            &["attach", "-t"][..],
            &["rename", "-t"],
            &["resurrect", "-t"],
            &["detach", "-s"],
            &["forget", "-t"],
        ] {
            for t in ["=work", "$7", "wo"] {
                let mut a = cmd.to_vec();
                a.push(t);
                if a[0] == "rename" {
                    a.push("new");
                }
                assert!(parse(&a).is_ok(), "{a:?}");
            }
            let mut a = cmd.to_vec();
            a.push("$x");
            assert!(parse(&a).is_err(), "{a:?}");
        }
        let SessionCommand::ResizePolicy { target, .. } =
            ok(&["resize-policy", "-t", "$7", "largest"])
        else {
            panic!()
        };
        assert_eq!(target, "$7");
        // A new session needs a plain name.
        assert!(parse_args(["--session-new", "--session-name", "=w"].map(OsString::from)).is_err());
        assert!(parse_args(["--session-name", "=w"].map(OsString::from)).is_ok());
    }

    #[test]
    fn kill_takes_a_pane_or_tab_target_json_and_a_grace() {
        let SessionCommand::Kill {
            target,
            json,
            grace_ms,
            ..
        } = ok(&["kill", "-t", "work:2.1", "-y", "--json", "--grace", "5s"])
        else {
            panic!()
        };
        assert_eq!(target, control::parse_target("work:2.1").unwrap());
        assert!(json);
        assert_eq!(grace_ms, Some(5_000));
        for (g, ms) in [
            ("500ms", 500),
            ("5", 5_000),
            ("2m", 120_000),
            ("0", 0),
            ("5m", 300_000),
        ] {
            assert_eq!(parse_grace(g), Some(ms), "{g}");
        }
        for g in ["", "6m", "301", "-1", "1.5s", "5 s", "1h"] {
            assert_eq!(parse_grace(g), None, "{g:?}");
        }
        assert!(parse(&["kill", "-t", "%3", "--grace", "6m"]).is_err());
        assert!(matches!(
            ok(&["kill", "-t", "$7:%12"]),
            SessionCommand::Kill { .. }
        ));
        // `--dormant` is `forget`.
        assert_eq!(
            ok(&["kill", "--dormant", "-t", "old", "-y", "--json"]),
            SessionCommand::Forget {
                target: "old".into(),
                yes: true,
                json: true
            }
        );
        assert_eq!(
            ok(&["forget", "-t", "old", "--dormant"]),
            ok(&["forget", "-t", "old"])
        );
        for bad in [
            &["kill", "--dormant"][..],
            &["kill", "--dormant", "-t", "old", "--grace", "1s"],
            &["kill", "--dormant", "-t", "old", "-H", "h"],
            &["kill", "--dormant", "--idle"],
            &["kill", "--idle", "--json"],
            &["kill", "-t", "w", "-t", "x"],
            &["kill", "-t", "w:0"],
            &["forget"],
            &["forget", "-t", "a:1"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn new_tab_split_stream_and_features_parse() {
        assert_eq!(
            ok(&[
                "new-window",
                "-t",
                "=work",
                "-c",
                "/srv",
                "--title",
                "logs",
                "-d",
                "--json",
                "--",
                "tail",
                "-f",
                "x"
            ]),
            SessionCommand::NewTab(NewTabArgs {
                target: Some("=work".into()),
                cwd: Some("/srv".into()),
                title: Some("logs".into()),
                detached: true,
                json: true,
                command: vec!["tail".into(), "-f".into(), "x".into()],
            })
        );
        assert_eq!(
            ok(&["new-tab"]),
            SessionCommand::NewTab(NewTabArgs::default())
        );
        let SessionCommand::Split(a) = ok(&["split-window", "-t", "%4", "-h", "--json"]) else {
            panic!()
        };
        assert!(a.beside && a.json && !a.detached);
        assert_eq!(a.target, Some(control::parse_target("%4").unwrap()));
        let SessionCommand::Split(a) = ok(&["split", "-v", "-d"]) else {
            panic!()
        };
        assert!(!a.beside && a.detached && a.target.is_none());
        let SessionCommand::Stream(a) = ok(&[
            "stream",
            "--json",
            "-t",
            "w:1.1",
            "-t",
            "%9",
            "--styled",
            "--history",
            "100",
            "--interval",
            "250",
        ]) else {
            panic!()
        };
        assert_eq!(a.targets.len(), 2);
        assert!(a.styled);
        assert_eq!((a.history, a.interval_ms), (100, Some(250)));
        assert_eq!(ok(&["features"]), SessionCommand::Features { json: false });
        assert_eq!(
            ok(&["features", "--json"]),
            SessionCommand::Features { json: true }
        );
        for bad in [
            &["split", "-h", "-v"][..],
            &["split", "-t", "bad target"],
            &["new-tab", "--title", ""],
            &["new-tab", "-t", "a:1"],
            &["new-tab", "--"],
            &["stream", "-t", "w"],
            &["stream", "--json"],
            &["stream", "--json", "-t", "w", "--interval", "49"],
            &["stream", "--json", "-t", "w", "--interval", "60001"],
            &["stream", "--json", "-t", "w", "--history", "0"],
            &["stream", "--json", "-t", "w", "--history", "2001"],
            &["features", "--all"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let many: Vec<&str> = std::iter::once("stream")
            .chain(std::iter::once("--json"))
            .chain(std::iter::repeat_n(["-t", "%1"], STREAM_TARGETS_MAX + 1).flatten())
            .collect();
        assert!(parse(&many).unwrap_err().0.contains("at most 256 panes"));
    }

    #[test]
    fn new_takes_json_a_size_and_what_panes_do_at_their_end() {
        use crabitty_session_proto::automation::PaneOnExit;
        let SessionCommand::New(n) = ok(&[
            "new",
            "-d",
            "--json",
            "--size",
            "120x40",
            "--on-exit",
            "hold-on-error",
        ]) else {
            panic!()
        };
        assert!(n.json && n.detached);
        assert_eq!(n.size, Some((120, 40)));
        assert_eq!(n.on_exit, Some(PaneOnExit::HoldOnError));
        for (w, want) in [("hold", PaneOnExit::Hold), ("close", PaneOnExit::Close)] {
            let SessionCommand::New(n) = ok(&["new", "--on-exit", w]) else {
                panic!()
            };
            assert_eq!(n.on_exit, Some(want));
        }
        assert_eq!(parse_size("1x4096"), Some((1, 4096)));
        for bad in [
            "0x1", "1x0", "4097x1", "x", "80", "80x", "x24", "80X24", "80x24x1",
        ] {
            assert_eq!(parse_size(bad), None, "{bad}");
        }
        for bad in [
            &["new", "--json"][..],
            &["new", "--window", "--size", "80x24"],
            &["new", "--window", "--on-exit", "hold"],
            &["new", "--on-exit", "keep"],
            &["new", "--size", "80"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn plus_subcommands_answer_help() {
        for args in [
            &["+import-theme", "--help"][..],
            &["+import-theme", "x.conf", "-h"],
            &["+terminfo", "--help"],
            &["+terminfo", "-h"],
        ] {
            assert_eq!(
                parse_args(args.iter().map(OsString::from)),
                Ok(Invocation::Help),
                "{args:?}"
            );
        }
    }

    // Broken, this would show a move command reading its words wrong: a
    // tab moved where a session was named, a pane split the wrong way, a
    // flag of a sibling command taken, or a missing part accepted.
    #[test]
    fn the_move_commands_parse_every_form() {
        use crabitty_session_proto::intent::Axis;
        // join SRC [-t DST]
        assert_eq!(
            ok(&["join", "build", "-t", "=work", "-y", "--json"]),
            SessionCommand::Join(JoinArgs {
                source: "build".into(),
                target: Some("=work".into()),
                host: None,
                yes: true,
                json: true,
            })
        );
        assert_eq!(
            ok(&["join", "$7"]),
            SessionCommand::Join(JoinArgs {
                source: "$7".into(),
                ..JoinArgs::default()
            })
        );
        let SessionCommand::Join(a) = ok(&["join", "-H", "box", "build", "-t", "work"]) else {
            panic!()
        };
        assert_eq!(a.host.as_deref(), Some("box"));
        // move-tab: a session alone is its active tab, SESSION:N, @ID.
        for (s, want) in [
            ("build", "build"),
            ("build:2", "build:2"),
            ("build:@31", "build:@31"),
            ("@31", "@31"),
            (":2", ":2"),
        ] {
            let SessionCommand::MoveTab(a) = ok(&["move-tab", "-s", s, "-t", "work"]) else {
                panic!("{s}")
            };
            assert_eq!(a.source, control::parse_target(want).unwrap(), "{s}");
            assert_eq!(a.target, "work");
            assert!(!a.yes && !a.json && a.host.is_none());
        }
        // move-pane, and join-pane for tmux users: -h beside, -v below.
        let SessionCommand::MovePane(a) = ok(&[
            "join-pane",
            "-s",
            "%12",
            "-t",
            "work:%7",
            "-h",
            "-y",
            "--json",
        ]) else {
            panic!()
        };
        assert_eq!(a.source, control::parse_target("%12").unwrap());
        assert_eq!(a.target, Some(control::parse_target("work:%7").unwrap()));
        assert_eq!(a.axis, Some(Axis::Horizontal));
        assert!(a.yes && a.json && !a.new_tab);
        let SessionCommand::MovePane(a) = ok(&["move-pane", "-s", "build:1.2", "-t", "work", "-v"])
        else {
            panic!()
        };
        assert_eq!(a.axis, Some(Axis::Vertical));
        assert_eq!(a.source, control::parse_target("build:1.2").unwrap());
        let SessionCommand::MovePane(a) = ok(&["move-pane", "-s", "%1", "-t", "w"]) else {
            panic!()
        };
        assert_eq!(a.axis, None);
        // A tab of the pane's own session as the target (`@ID`).
        let SessionCommand::MovePane(a) = ok(&["move-pane", "-s", "%1", "-t", "@4"]) else {
            panic!()
        };
        assert_eq!(a.target, Some(control::parse_target("@4").unwrap()));
        // --new-tab, and break-pane for tmux users: a tab of its own, in its
        // session or in the session -t names.
        for args in [
            &["move-pane", "-s", "%3", "--new-tab"][..],
            &["break-pane", "-s", "%3"],
            &["break-pane", "-s", "%3", "--new-tab"],
        ] {
            assert_eq!(
                ok(args),
                SessionCommand::MovePane(MovePaneArgs {
                    source: control::parse_target("%3").unwrap(),
                    new_tab: true,
                    ..MovePaneArgs::default()
                }),
                "{args:?}"
            );
        }
        let SessionCommand::MovePane(a) = ok(&[
            "break-pane",
            "-s",
            "build:1.2",
            "-t",
            "work",
            "-y",
            "--json",
        ]) else {
            panic!()
        };
        assert!(a.new_tab && a.yes && a.json);
        assert_eq!(a.target, Some(control::parse_target("work").unwrap()));
        // swap-pane: the pane this runs in, or -s; one side.
        use crabitty_session_proto::intent::Dir;
        for (side, dir) in [
            ("--left", Dir::Left),
            ("--right", Dir::Right),
            ("--up", Dir::Up),
            ("--down", Dir::Down),
        ] {
            assert_eq!(
                ok(&["swap-pane", side]),
                SessionCommand::SwapPane(SwapPaneArgs {
                    pane: None,
                    dir,
                    host: None,
                    json: false,
                })
            );
        }
        assert_eq!(
            ok(&[
                "swap-pane",
                "-s",
                "%7",
                "--up",
                "--up",
                "--json",
                "-H",
                "box"
            ]),
            SessionCommand::SwapPane(SwapPaneArgs {
                pane: Some(control::parse_target("%7").unwrap()),
                dir: Dir::Up,
                host: Some("box".into()),
                json: true,
            })
        );
        // detach-pane: the pane this runs in, or -t; -n names the session.
        assert_eq!(
            ok(&["detach-pane"]),
            SessionCommand::DetachPane(DetachPaneArgs::default())
        );
        assert_eq!(
            ok(&[
                "detach-pane",
                "-t",
                "%12",
                "-n",
                "logs",
                "--json",
                "-H",
                "box"
            ]),
            SessionCommand::DetachPane(DetachPaneArgs {
                pane: Some(control::parse_target("%12").unwrap()),
                name: Some("logs".into()),
                host: Some("box".into()),
                json: true,
            })
        );
        // kill --all.
        assert_eq!(
            ok(&["kill", "--all"]),
            SessionCommand::KillAll {
                host: None,
                yes: false,
                json: false
            }
        );
        assert_eq!(
            ok(&["kill-session", "--all", "-y", "--json", "-H", "box"]),
            SessionCommand::KillAll {
                host: Some("box".into()),
                yes: true,
                json: true
            }
        );
        for (cmd, name) in [
            (ok(&["join", "a"]), "join"),
            (ok(&["move-tab", "-s", "a", "-t", "b"]), "move-tab"),
            (ok(&["join-pane", "-s", "%1", "-t", "b"]), "move-pane"),
            (ok(&["break-pane", "-s", "%1"]), "move-pane"),
            (ok(&["swap-pane", "--left"]), "swap-pane"),
            (ok(&["detach-pane"]), "detach-pane"),
            (ok(&["kill", "--all"]), "kill"),
        ] {
            assert_eq!(cmd.name(), name);
            assert_eq!(cmd.exec(), Some(SessionExec::Ctl), "{name}");
        }
        assert_eq!(
            ok(&["move-tab", "-s", "a", "-t", "b", "-H", "box"]).host(),
            Some("box")
        );
        // The session executable gets the canonical word and the words.
        assert_eq!(
            session_argv(
                &ok(&["join-pane", "-s", "%1", "-t", "b"]),
                &words(&["join-pane", "-s", "%1", "-t", "b"])
            ),
            Some(words(&["ctl", "move-pane", "-s", "%1", "-t", "b"]))
        );
        // break-pane reaches the session executable as move-pane --new-tab,
        // which parses to the same command.
        let argv = session_argv(
            &ok(&["break-pane", "-s", "%1"]),
            &words(&["break-pane", "-s", "%1"]),
        )
        .unwrap();
        assert_eq!(argv, words(&["ctl", "move-pane", "--new-tab", "-s", "%1"]));
        assert_eq!(
            parse_session_command(&argv[1..]).unwrap().unwrap(),
            ok(&["break-pane", "-s", "%1"])
        );
        assert_eq!(
            session_argv(
                &ok(&["swap-pane", "-s", "%1", "--down"]),
                &words(&["swap-pane", "-s", "%1", "--down"])
            ),
            Some(words(&["ctl", "swap-pane", "-s", "%1", "--down"]))
        );
    }

    // Broken, this would show a move command accepting what it cannot do
    // (a pane given to move-tab, a session to detach-pane, another
    // account's sessions, a host with a target only this pane names) or
    // `kill --all` mixed with a single target.
    #[test]
    fn the_move_commands_refuse_what_they_cannot_do() {
        for (bad, says) in [
            (&["join"][..], "join needs SRC"),
            (&["join", "a", "b"], "unknown argument"),
            (&["join", "a b"], "join SRC"),
            (&["join", "a", "-t", "x", "-t", "y"], "given once"),
            (&["join", "a", "-H", "box"], "-H HOST needs -t DST"),
            (&["join", "a", "--of", "ann"], "--of is not available"),
            (&["join", "a", "-D", "phone"], "unknown argument"),
            (&["move-tab", "-s", "a"], "move-tab needs -s SRC"),
            (&["move-tab", "-t", "a"], "move-tab needs -s SRC"),
            (&["move-tab", "-s", "%3", "-t", "b"], "names a pane"),
            (&["move-tab", "-s", "a:1.2", "-t", "b"], "names a pane"),
            (&["move-tab", "-s", "a:0", "-t", "b"], "a tab is SESSION:N"),
            (&["move-tab", "-s", "a", "-t", "b:1"], "-t \"b:1\""),
            (
                &["move-tab", "-s", ":2", "-t", "b", "-H", "h"],
                "-H HOST needs",
            ),
            (&["move-tab", "-s", "a", "-t", "b", "--of", "ann"], "--of"),
            (&["move-pane", "-s", "a", "-t", "b"], "does not name a pane"),
            (
                &["move-pane", "-s", "a:2", "-t", "b"],
                "does not name a pane",
            ),
            (&["move-pane", "-s", "%1"], "move-pane needs -s PANE"),
            (&["move-pane", "-t", "b", "--new-tab"], "needs -s PANE"),
            (&["break-pane"], "needs -s PANE"),
            (&["break-pane", "-s", "%1", "-h"], "takes no -h or -v"),
            (
                &["move-pane", "-s", "%1", "--new-tab", "-t", "b:2"],
                "names a session",
            ),
            (&["break-pane", "-s", "%1", "-t", "%4"], "names a session"),
            (&["break-pane", "-s", "%1", "--of", "ann"], "--of"),
            (&["break-pane", "-s", ":1.1", "-H", "h"], "-H HOST needs"),
            (&["swap-pane"], "swap-pane needs a side"),
            (&["swap-pane", "-s", "%1"], "swap-pane needs a side"),
            (&["swap-pane", "--left", "--right"], "give one of"),
            (
                &["swap-pane", "-s", "work", "--left"],
                "does not name a pane",
            ),
            (&["swap-pane", "-s", "@2", "--left"], "does not name a pane"),
            (&["swap-pane", "--up", "-H", "box"], "-H HOST needs"),
            (
                &["swap-pane", "-s", ":1.2", "--up", "-H", "box"],
                "-H HOST needs",
            ),
            (&["swap-pane", "--up", "-y"], "unknown argument"),
            (
                &["move-pane", "-s", "%1", "-t", "b", "-h", "-v"],
                "give one of them",
            ),
            (&["move-pane", "-s", "%1", "-t", "b c"], "a target is"),
            (
                &["move-pane", "-s", "%1", "-t", ":1.1", "-H", "h"],
                "-H HOST needs",
            ),
            (
                &["move-pane", "-s", ":1.2", "-t", "b", "-H", "h"],
                "-H HOST needs",
            ),
            (&["detach-pane", "-t", "work"], "does not name a pane"),
            (&["detach-pane", "-t", "@3"], "does not name a pane"),
            (&["detach-pane", "-n", "a b"], "a session name is"),
            (&["detach-pane", "-n", "tmux:x"], "a session name is"),
            (&["detach-pane", "-H", "box"], "-H HOST needs -t %ID"),
            (
                &["detach-pane", "-t", ":1.1", "-H", "box"],
                "-H HOST needs -t %ID",
            ),
            (&["detach-pane", "-y"], "unknown argument"),
            (&["kill", "--all", "-t", "w"], "takes no -t"),
            (&["kill", "--all", "--idle"], "neither --idle nor --dormant"),
            (&["kill", "--all", "--dormant", "-t", "w"], "neither --idle"),
            (&["kill", "--all", "--grace", "1s"], "no --grace"),
        ] {
            let e = parse(bad).expect_err(&format!("{bad:?}"));
            assert!(e.0.contains(says), "{bad:?}: {e}");
        }
    }

    // Broken, this would show a person asking `--help` of a move command,
    // or of kill for --all, given only the bare usage line with no plain
    // words and no example, or the list of `--help` missing a command.
    #[test]
    fn the_move_commands_explain_themselves() {
        let b = crabitty_brand::BINARY_NAME;
        for (w, example) in [
            ("join", format!("example: {b} join build -t work")),
            (
                "move-tab",
                format!("example: {b} move-tab -s build:2 -t work"),
            ),
            (
                "move-pane",
                format!("example: {b} move-pane -s %12 -t work"),
            ),
            (
                "join-pane",
                format!("example: {b} move-pane -s %12 -t work"),
            ),
            (
                "break-pane",
                format!("example: {b} move-pane -s %12 --new-tab"),
            ),
            ("swap-pane", format!("example: {b} swap-pane -s %12 --left")),
            (
                "detach-pane",
                format!("example: {b} detach-pane -t %12 -n logs"),
            ),
            ("kill", format!("example: {b} kill --all")),
        ] {
            let u = session_command_help(&words(&[w, "--help"])).unwrap();
            assert!(u.starts_with(&format!("usage: {b} ")), "{w}: {u}");
            assert!(u.contains(&example), "{w}: {u}");
            assert!(u.contains("keep") || u.contains("ends every"), "{w}: {u}");
            assert!(!u.contains("exit status"), "{w}: {u}");
        }
        // The placeholders of the moves come with them.
        let u = session_command_help(&words(&["move-tab", "--help"])).unwrap();
        assert!(u.contains("SRC, DST: a SESSION"), "{u}");
        assert!(u.contains("move-tab -s SRC[:TAB] -t DST"), "{u}");
        // `move-pane -h` is the side, not a help request.
        assert_eq!(session_command_help(&words(&["join-pane", "-h"])), None);
        let u = usage();
        for line in [
            format!("{b} join SRC [-t DST]"),
            format!("{b} move-tab -s SRC[:TAB] -t DST"),
            format!("{b} move-pane -s PANE -t DST[:PANE] [-h | -v]"),
            format!("{b} detach-pane [-t PANE] [-n NAME]"),
            format!("{b} kill --all [-H HOST] [-y] [--json]"),
            format!("{b} move-pane -s PANE --new-tab [-t SESSION]"),
            format!("{b} swap-pane [-s PANE] --left|--right|--up|--down"),
            "[join-pane]".to_owned(),
            "[break-pane]".to_owned(),
        ] {
            assert!(u.contains(&line), "{line}");
        }
    }

    // Broken, this would show the note a window shows once lost between
    // the process that asks for the window and the one that opens it, or
    // arriving with escapes a terminal would act on, or longer than the
    // cap.
    #[test]
    fn a_window_note_survives_the_trip_cleaned_and_cut() {
        let w = SessionWindow {
            session: Some("work".into()),
            note: Some(
                "Also open in: the terminal client on box\u{1b}[31m,\n a phone.\u{202e}".into(),
            ),
            ..SessionWindow::default()
        };
        let Ok(Invocation::Run(o)) = parse_args(w.gui_args()) else {
            panic!("{:?}", w.gui_args());
        };
        let got = o.session.unwrap();
        assert_eq!(
            got.note.as_deref(),
            Some("Also open in: the terminal client on box[31m,  a phone.")
        );
        assert_eq!(got.session.as_deref(), Some("work"));
        // A second trip changes nothing.
        let Ok(Invocation::Run(o2)) = parse_args(got.gui_args()) else {
            panic!();
        };
        assert_eq!(o2.session.unwrap(), got);
        // Cut at the cap, at a character boundary.
        let long = "é".repeat(NOTE_MAX);
        let cut = clean_note(&long).unwrap();
        assert!(
            cut.len() <= NOTE_MAX && cut.len() > NOTE_MAX - 2,
            "{}",
            cut.len()
        );
        assert!(cut.chars().all(|c| c == 'é'));
        let w = SessionWindow {
            note: Some(long),
            ..SessionWindow::default()
        };
        let Ok(Invocation::Run(o)) = parse_args(w.gui_args()) else {
            panic!();
        };
        assert_eq!(o.session.unwrap().note, Some(cut));
        // Nothing left: no note, and no option on the command line.
        for empty in ["", "  \n\t", "\u{1b}\u{7}\u{202e}"] {
            assert_eq!(clean_note(empty), None, "{empty:?}");
            let w = SessionWindow {
                note: Some(empty.into()),
                ..SessionWindow::default()
            };
            assert!(
                !w.gui_args().iter().any(|a| a == "--session-note"),
                "{empty:?}"
            );
        }
        // Given on the command line by hand, it is cleaned the same way
        // and implies a session window.
        let Ok(Invocation::Run(o)) = parse_args(words(&["--session-note", "\u{1b}]0;x\u{7}hello"]))
        else {
            panic!();
        };
        assert_eq!(o.session.unwrap().note.as_deref(), Some("]0;xhello"));
        assert!(parse_args(words(&["--session-note"])).is_err());
    }
}

#[cfg(test)]
mod remote_wire_tests {
    use super::*;
    use crate::remote_launch::{RemoteEnv, RemoteLaunch, RemoteMarks};

    /// Broken, this shows a connection's facts changed on their way to the
    /// session daemon (another alias, distribution or marks), or the
    /// daemon taking an alias that ssh would read as an option, a
    /// distribution name with a separator, or uncleaned texts.
    #[test]
    fn a_connection_reaches_the_daemon_whole_and_is_checked_there() {
        for (env, marks) in [
            (RemoteEnv::Native, RemoteMarks::Plain),
            (
                RemoteEnv::Wsl {
                    distro: "Ubuntu-24.04".into(),
                },
                RemoteMarks::Posix,
            ),
            (RemoteEnv::Native, RemoteMarks::PowerShell),
        ] {
            let l = RemoteLaunch::new(
                "me@web",
                env,
                marks,
                Some("me@web.example:22"),
                Some("hop"),
                Some("Clients"),
                "dev.example.ssh",
            )
            .unwrap();
            assert_eq!(remote_from_wire(&remote_to_wire(&l)), Ok(l));
        }
        let ok = remote_to_wire(
            &RemoteLaunch::new(
                "web",
                RemoteEnv::Native,
                RemoteMarks::Posix,
                None,
                None,
                None,
                "dev.example.ssh",
            )
            .unwrap(),
        );
        let mut bad = ok.clone();
        bad.alias = "-oProxyCommand=sh".into();
        assert!(remote_from_wire(&bad).is_err());
        let mut bad = ok.clone();
        bad.wsl_distro = Some("a b".into());
        assert!(remote_from_wire(&bad).is_err());
        let mut dirty = ok.clone();
        dirty.group = Some("Clients\u{1b}[2J\n".into());
        let got = remote_from_wire(&dirty).unwrap().group.unwrap();
        assert!(got.starts_with("Clients"), "{got:?}");
        assert!(!got.chars().any(char::is_control), "{got:?}");
    }
}
