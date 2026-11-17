//! Control-mode command lines (spec 11.2; ADR 0107).
//!
//! Every command is built from tmux ids (`$S`, `@W`, `%P`), numbers and
//! fixed words. The only free text that ever reaches a command line is a
//! window name for `rename-window`, which must pass [`valid_name`] and is
//! then single-quoted. Pane input is always hex (`send-keys -H`). Nothing
//! here is ever given to a shell: the lines are written to `tmux -C`'s
//! standard input and parsed by tmux's own command parser.

use crate::parser::Expect;

/// Smallest tmux this client supports (ADR 0107).
pub const MIN_VERSION: TmuxVersion = TmuxVersion { major: 3, minor: 2 };

/// Most input bytes per `send-keys -H` line (longer input is split).
pub const SEND_KEYS_CHUNK: usize = 512;

/// Longest window name we send (spec 11.2, our choice).
pub const MAX_NAME: usize = 64;

/// Longest session name we put on an ssh command line (spec 11.1).
pub const MAX_SSH_SESSION_NAME: usize = 64;

/// `list-sessions` format: id, then the name (last, may hold spaces).
pub const SESSIONS_FORMAT: &str = "#{session_id} #{session_name}";

/// `list-windows` format: session id, window id, index, active flag, zoomed
/// flag, layout, then the name (last, may hold spaces).
pub const WINDOWS_FORMAT: &str = "#{session_id} #{window_id} #{window_index} #{window_active} \
#{window_zoomed_flag} #{window_layout} #{window_name}";

/// `list-panes` format: pane id, window id, active flag, width, height, in a
/// mode, alternate screen on, cursor x, cursor y, history size, and the
/// process id of the pane's first process (`pane_pid`, tmux manual,
/// FORMATS; may be empty).
pub const PANES_FORMAT: &str = "#{pane_id} #{window_id} #{pane_active} #{pane_width} \
#{pane_height} #{pane_in_mode} #{alternate_on} #{cursor_x} #{cursor_y} #{history_size} \
#{pane_pid}";

/// A tmux version as `#{version}` prints it (`3.2a`, `3.4`, `next-3.6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TmuxVersion {
    /// Major number.
    pub major: u16,
    /// Minor number (a letter suffix is ignored).
    pub minor: u16,
}

impl TmuxVersion {
    /// Parses `3.2a`, `3.4`, `next-3.6` and `openbsd-7.4`-style strings; the
    /// last has no tmux version and is refused.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix("next-").unwrap_or(s);
        let (maj, rest) = s.split_once('.')?;
        let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if maj.is_empty() || !maj.chars().all(|c| c.is_ascii_digit()) || minor.is_empty() {
            return None;
        }
        Some(Self {
            major: maj.parse().ok()?,
            minor: minor.parse().ok()?,
        })
    }

    /// At least [`MIN_VERSION`].
    pub fn supported(self) -> bool {
        self >= MIN_VERSION
    }

    /// Per-window client sizes (`refresh-client -C @W:WxH`, 3.3).
    pub fn window_sizes(self) -> bool {
        self >= Self { major: 3, minor: 3 }
    }

    /// `%message` and `%config-error` (3.4).
    pub fn messages(self) -> bool {
        self >= Self { major: 3, minor: 4 }
    }

    /// The JSON layout format (3.8; not requested in v1, ADR 0107).
    pub fn json_layouts(self) -> bool {
        self >= Self { major: 3, minor: 8 }
    }
}

/// One command line and what its reply looks like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The line, ending in exactly one `\n`.
    pub line: String,
    /// Queue this with [`crate::ControlParser::expect`] when sending.
    pub expect: Expect,
}

impl Command {
    fn any(line: String) -> Self {
        Self {
            line,
            expect: Expect::Any,
        }
    }
}

/// Why a command was not built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// The name is not acceptable (see [`valid_name`]).
    BadName,
    /// Needs a newer tmux than the server's.
    Unsupported,
    /// A number out of range (sizes, line bounds).
    Range,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BadName => {
                "names must be printable, at most 64 bytes, without quotes, \\, #, ;, $, ~, { or }"
            }
            Self::Unsupported => "needs a newer tmux",
            Self::Range => "value out of range",
        })
    }
}

impl std::error::Error for CommandError {}

/// A direction for `resize-pane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// `-L`.
    Left,
    /// `-R`.
    Right,
    /// `-U`.
    Up,
    /// `-D`.
    Down,
}

/// Flow-control state for `refresh-client -A` (3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneOutput {
    /// Send output.
    On,
    /// Send no output.
    Off,
    /// Resume a paused pane.
    Continue,
    /// Pause the pane.
    Pause,
}

/// The named layouts we apply (spec 11.3: only these map to `equalize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedLayout {
    /// `even-horizontal`.
    EvenHorizontal,
    /// `even-vertical`.
    EvenVertical,
}

/// A window name we accept for tmux (spec 11.2, our choice): 1 to
/// [`MAX_NAME`] bytes of printable text without characters tmux's command
/// parser or format expansion treat specially (quotes, backslash, `#`, `;`,
/// `$`, `~`, braces).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.chars().all(|c| {
            !c.is_control() && !matches!(c, '\'' | '"' | '\\' | '#' | ';' | '$' | '~' | '{' | '}')
        })
        && !name.starts_with('-')
}

/// A session name that may appear on an ssh command line (spec 11.1):
/// `[A-Za-z0-9._-]{1,64}`, not starting with `-`. Any other name is reached
/// with `switch-client -t $ID` after attaching without `-t`.
pub fn ssh_safe_session_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SSH_SESSION_NAME
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Builds control-mode command lines from ids and validated values only
/// (spec 11.2); never interpolates free text.
#[derive(Clone, Debug, Default)]
pub struct Commands {
    version: Option<TmuxVersion>,
}

impl Commands {
    /// A builder for a server of `version` (`None` until it is known: gated
    /// commands are refused).
    pub fn new(version: Option<TmuxVersion>) -> Self {
        Self { version }
    }

    /// The server version this builder gates on.
    pub fn version(&self) -> Option<TmuxVersion> {
        self.version
    }

    fn at_least(&self, ok: fn(TmuxVersion) -> bool) -> Result<(), CommandError> {
        match self.version {
            Some(v) if ok(v) => Ok(()),
            _ => Err(CommandError::Unsupported),
        }
    }

    /// `display-message -p '#{version}'`: one body line.
    pub fn query_version(&self) -> Command {
        Command {
            line: "display-message -p '#{version}'\n".into(),
            expect: Expect::Lines(1),
        }
    }

    /// `list-sessions` with [`SESSIONS_FORMAT`].
    pub fn list_sessions(&self) -> Command {
        Command::any(format!("list-sessions -F '{SESSIONS_FORMAT}'\n"))
    }

    /// `list-windows -t $S` with [`WINDOWS_FORMAT`].
    pub fn list_windows(&self, session: u32) -> Command {
        Command::any(format!(
            "list-windows -t '${session}' -F '{WINDOWS_FORMAT}'\n"
        ))
    }

    /// `list-panes -s -t $S` with [`PANES_FORMAT`] (every pane of the
    /// session).
    pub fn list_panes(&self, session: u32) -> Command {
        Command::any(format!(
            "list-panes -s -t '${session}' -F '{PANES_FORMAT}'\n"
        ))
    }

    /// `capture-pane -p -e -t %P -S START -E END [-a]`: lines `start..=end`
    /// (negative = history) with attributes. The reply has exactly
    /// `end - start + 1` lines, which the parser enforces (ADR 0107); the
    /// caller picks bounds inside the pane's history and height.
    pub fn capture_pane(
        &self,
        pane: u32,
        start: i32,
        end: i32,
        alternate: bool,
    ) -> Result<Command, CommandError> {
        if end < start {
            return Err(CommandError::Range);
        }
        let n = usize::try_from(i64::from(end) - i64::from(start) + 1)
            .ok()
            .filter(|&n| n <= crate::parser::MAX_BLOCK_LINES)
            .ok_or(CommandError::Range)?;
        let a = if alternate { " -a" } else { "" };
        Ok(Command {
            line: format!("capture-pane -p -e -t '%{pane}' -S {start} -E {end}{a}\n"),
            expect: Expect::Lines(n),
        })
    }

    /// [`Commands::capture_pane`] followed by its fence,
    /// `display-message -p '<hex>'` (send both, in this order, at once):
    /// the capture's reply is read with [`Expect::Fenced`], so a pane that
    /// closed after it was listed fails this capture only. `fence` must be
    /// random and fresh (no pane may know it).
    pub fn capture_pane_fenced(
        &self,
        pane: u32,
        start: i32,
        end: i32,
        alternate: bool,
        fence: [u8; 16],
    ) -> Result<(Command, Command), CommandError> {
        let mut c = self.capture_pane(pane, start, end, alternate)?;
        let Expect::Lines(lines) = c.expect else {
            unreachable!("a capture has a fixed length")
        };
        c.expect = Expect::Fenced { lines, fence };
        let f = Command {
            line: format!(
                "display-message -p '{}'\n",
                crate::parser::fence_line(&fence)
            ),
            expect: Expect::Lines(1),
        };
        Ok((c, f))
    }

    /// `send-keys -t %P -H XX …`: input bytes as hex, split into lines of at
    /// most [`SEND_KEYS_CHUNK`] bytes. Empty input gives no command.
    pub fn send_keys(&self, pane: u32, bytes: &[u8]) -> Vec<Command> {
        bytes
            .chunks(SEND_KEYS_CHUNK)
            .map(|chunk| {
                let mut line = format!("send-keys -t '%{pane}' -H");
                for b in chunk {
                    line.push_str(&format!(" {b:02x}"));
                }
                line.push('\n');
                Command::any(line)
            })
            .collect()
    }

    /// `refresh-client -C WxH`: the client's size.
    pub fn client_size(&self, cols: u16, rows: u16) -> Result<Command, CommandError> {
        check_size(cols, rows)?;
        Ok(Command::any(format!("refresh-client -C {cols}x{rows}\n")))
    }

    /// `refresh-client -C @W:WxH` (3.3).
    pub fn window_size(&self, window: u32, cols: u16, rows: u16) -> Result<Command, CommandError> {
        self.at_least(TmuxVersion::window_sizes)?;
        check_size(cols, rows)?;
        Ok(Command::any(format!(
            "refresh-client -C '@{window}:{cols}x{rows}'\n"
        )))
    }

    /// `refresh-client -f pause-after=N` (3.2): tmux pauses a pane whose
    /// output is more than `seconds` behind.
    pub fn pause_after(&self, seconds: u32) -> Command {
        Command::any(format!("refresh-client -f pause-after={seconds}\n"))
    }

    /// `refresh-client -A '%P:STATE'` (3.2).
    pub fn pane_output(&self, pane: u32, state: PaneOutput) -> Command {
        let s = match state {
            PaneOutput::On => "on",
            PaneOutput::Off => "off",
            PaneOutput::Continue => "continue",
            PaneOutput::Pause => "pause",
        };
        Command::any(format!("refresh-client -A '%{pane}:{s}'\n"))
    }

    /// `switch-client -t $S`.
    pub fn switch_client(&self, session: u32) -> Command {
        Command::any(format!("switch-client -t '${session}'\n"))
    }

    /// `split-window -t %P -h|-v`: `horizontal` puts the new pane beside.
    pub fn split_window(&self, pane: u32, horizontal: bool) -> Command {
        let d = if horizontal { "-h" } else { "-v" };
        Command::any(format!("split-window -t '%{pane}' {d}\n"))
    }

    /// `kill-pane -t %P`.
    pub fn kill_pane(&self, pane: u32) -> Command {
        Command::any(format!("kill-pane -t '%{pane}'\n"))
    }

    /// `select-pane -t %P`.
    pub fn select_pane(&self, pane: u32) -> Command {
        Command::any(format!("select-pane -t '%{pane}'\n"))
    }

    /// `select-window -t @W`.
    pub fn select_window(&self, window: u32) -> Command {
        Command::any(format!("select-window -t '@{window}'\n"))
    }

    /// `resize-pane -Z -t %P` (toggles zoom).
    pub fn toggle_zoom(&self, pane: u32) -> Command {
        Command::any(format!("resize-pane -Z -t '%{pane}'\n"))
    }

    /// `resize-pane -t %P -L|-R|-U|-D N`.
    pub fn resize_pane(
        &self,
        pane: u32,
        dir: Direction,
        cells: u16,
    ) -> Result<Command, CommandError> {
        if cells == 0 || cells > crate::layout::MAX_SIDE {
            return Err(CommandError::Range);
        }
        let d = match dir {
            Direction::Left => "-L",
            Direction::Right => "-R",
            Direction::Up => "-U",
            Direction::Down => "-D",
        };
        Ok(Command::any(format!(
            "resize-pane -t '%{pane}' {d} {cells}\n"
        )))
    }

    /// `new-window -t $S` (tmux picks the index).
    pub fn new_window(&self, session: u32) -> Command {
        Command::any(format!("new-window -t '${session}'\n"))
    }

    /// `kill-window -t @W`.
    pub fn kill_window(&self, window: u32) -> Command {
        Command::any(format!("kill-window -t '@{window}'\n"))
    }

    /// `rename-window -t @W -- 'NAME'` with a [`valid_name`].
    pub fn rename_window(&self, window: u32, name: &str) -> Result<Command, CommandError> {
        if !valid_name(name) {
            return Err(CommandError::BadName);
        }
        Ok(Command::any(format!(
            "rename-window -t '@{window}' -- '{name}'\n"
        )))
    }

    /// `move-window -s @W -t $S:INDEX`.
    pub fn move_window(&self, window: u32, session: u32, index: u32) -> Command {
        Command::any(format!(
            "move-window -s '@{window}' -t '${session}:{index}'\n"
        ))
    }

    /// `select-layout -t @W even-horizontal|even-vertical`.
    pub fn select_layout(&self, window: u32, layout: NamedLayout) -> Command {
        let l = match layout {
            NamedLayout::EvenHorizontal => "even-horizontal",
            NamedLayout::EvenVertical => "even-vertical",
        };
        Command::any(format!("select-layout -t '@{window}' {l}\n"))
    }

    /// `detach-client`.
    pub fn detach(&self) -> Command {
        Command::any("detach-client\n".into())
    }
}

fn check_size(cols: u16, rows: u16) -> Result<(), CommandError> {
    if cols == 0 || rows == 0 || cols > crate::layout::MAX_SIDE || rows > crate::layout::MAX_SIDE {
        Err(CommandError::Range)
    } else {
        Ok(())
    }
}
