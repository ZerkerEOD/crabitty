//! The control-mode line protocol (tmux manual, CONTROL MODE).
//!
//! What the manual documents and this parser relies on:
//! - tmux writes LF-terminated lines; a trailing CR is tolerated (ADR 0107).
//! - Every command produces one output block: a `%begin` line, the body,
//!   then `%end` (success) or `%error` (failure). These three lines carry
//!   the same three arguments: a time in seconds since the epoch, a command
//!   number and flags. Notifications never appear inside a block.
//! - Every other line starting with `%` is a notification.
//! - `%output` and `%extended-output` escape bytes below 0x20 and the
//!   backslash as a backslash and three octal digits; all other bytes are
//!   raw.
//!
//! Block bodies are not escaped, so pane text in a `capture-pane` reply may
//! contain a line that looks like a terminator. The parser therefore ends a
//! block only on a `%end`/`%error` whose three arguments equal the pending
//! `%begin`'s, and for replies whose body length the caller fixed
//! ([`Expect::Lines`]) only at exactly that line (ADR 0107).
//!
//! A capture of a pane that closed after it was listed fails with a short
//! `%error` block, which [`Expect::Lines`] cannot tell from forged pane
//! text. [`Expect::Fenced`] captures are followed by a fence command whose
//! one-line reply is a random value no pane can know: the capture's reply
//! ends at the last matching terminator before the fence's reply (pane
//! text comes before tmux's own terminator; nothing tmux writes between a
//! reply and the next one is a terminator line), so a failed capture fails
//! that capture only.

use std::collections::VecDeque;

/// Largest line the parser accepts (bytes); longer lines are an error.
pub const MAX_LINE: usize = 1 << 20;

/// Largest command reply body, in lines (default of [`Limits`]).
pub const MAX_BLOCK_LINES: usize = 1 << 18;

/// Largest command reply body, in bytes (default of [`Limits`]).
pub const MAX_BLOCK_BYTES: usize = 64 << 20;

/// Most expectations that may be queued (commands in flight).
pub const MAX_PENDING: usize = 4096;

/// Bounds the parser enforces on hostile input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest line in bytes, terminator excluded.
    pub line: usize,
    /// Most body lines of one reply.
    pub block_lines: usize,
    /// Most body bytes of one reply.
    pub block_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            line: MAX_LINE,
            block_lines: MAX_BLOCK_LINES,
            block_bytes: MAX_BLOCK_BYTES,
        }
    }
}

/// What the caller knows about the reply to a command it sent; queued in
/// sending order with [`ControlParser::expect`] (tmux answers in order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expect {
    /// Any body; the block ends on the first matching terminator.
    #[default]
    Any,
    /// Exactly this many body lines (a `capture-pane` with explicit `-S`
    /// and `-E`): lines before it are body whatever they contain, and the
    /// line after them must be the matching terminator. A failed command
    /// (`%error` earlier) therefore desynchronises the stream and is
    /// refused rather than trusted.
    Lines(usize),
    /// A capture sent with a fence right after it
    /// ([`crate::Commands::capture_pane_fenced`]): its reply ends at the last
    /// terminator matching its `%begin` before the fence's reply
    /// (`%begin G2`, the fence's hex, `%end G2`). A successful reply must
    /// have exactly `lines` body lines; a failed one (`%error`: the pane
    /// went away) any number up to the limits.
    Fenced {
        /// Body lines of a successful reply.
        lines: usize,
        /// The fence value (printed as 32 lowercase hex digits).
        fence: [u8; 16],
    },
}

/// The line a fence's reply carries: `fence` as 32 lowercase hex digits.
#[must_use]
pub fn fence_line(fence: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(32);
    for b in fence {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// One control-mode notification or command reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notification {
    /// `%begin … %end` / `%error`: a command's reply.
    Reply {
        /// The command number tmux echoed.
        number: u64,
        /// `%error` rather than `%end`.
        error: bool,
        /// Body lines.
        lines: Vec<Vec<u8>>,
    },
    /// `%output %P …` (unescaped bytes).
    Output {
        /// tmux pane id (`%P`).
        pane: u32,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// `%extended-output %P AGE … : …` (flow control on, tmux 3.2).
    ExtendedOutput {
        /// tmux pane id.
        pane: u32,
        /// Milliseconds tmux buffered the output.
        age_ms: u64,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// `%layout-change @W LAYOUT [VISIBLE-LAYOUT [FLAGS]]`.
    LayoutChange {
        /// tmux window id (`@W`).
        window: u32,
        /// The window layout string.
        layout: String,
        /// `window_zoomed_flag` (`Z` in the window flags).
        zoomed: bool,
    },
    /// `%exit [REASON]`.
    Exit {
        /// Reason, if tmux gave one.
        reason: Option<String>,
    },
    /// `%pause %P`: tmux stopped sending output for the pane.
    Pause {
        /// tmux pane id.
        pane: u32,
    },
    /// `%continue %P`: output for the pane resumes; what was dropped while
    /// paused must be recaptured.
    Continue {
        /// tmux pane id.
        pane: u32,
    },
    /// `%pane-mode-changed %P`.
    PaneModeChanged {
        /// tmux pane id.
        pane: u32,
    },
    /// `%window-add @W` (a window linked to the attached session).
    WindowAdd {
        /// tmux window id.
        window: u32,
    },
    /// `%window-close @W`.
    WindowClose {
        /// tmux window id.
        window: u32,
    },
    /// `%window-renamed @W NAME`.
    WindowRenamed {
        /// tmux window id.
        window: u32,
        /// New name (control characters replaced).
        name: String,
    },
    /// `%window-pane-changed @W %P`: the window's active pane.
    WindowPaneChanged {
        /// tmux window id.
        window: u32,
        /// tmux pane id.
        pane: u32,
    },
    /// `%unlinked-window-add @W`, `-close`, `-renamed`: a window not in the
    /// attached session (kept so the caller can ignore it knowingly).
    UnlinkedWindow {
        /// tmux window id.
        window: u32,
    },
    /// `%session-changed $S NAME`: the client is now attached to `$S`.
    SessionChanged {
        /// tmux session id.
        session: u32,
        /// Session name.
        name: String,
    },
    /// `%session-renamed [$S] NAME`.
    SessionRenamed {
        /// tmux session id, when tmux gave it.
        session: Option<u32>,
        /// New name.
        name: String,
    },
    /// `%session-window-changed $S @W`: the session's current window.
    SessionWindowChanged {
        /// tmux session id.
        session: u32,
        /// tmux window id.
        window: u32,
    },
    /// `%sessions-changed`: a session was created or destroyed.
    SessionsChanged,
    /// `%client-session-changed CLIENT $S NAME` (another client).
    ClientSessionChanged {
        /// Client name.
        client: String,
        /// tmux session id.
        session: u32,
        /// Session name.
        name: String,
    },
    /// `%client-detached CLIENT`.
    ClientDetached {
        /// Client name.
        client: String,
    },
    /// `%message TEXT` (tmux 3.4).
    Message(String),
    /// `%config-error TEXT` (tmux 3.4).
    ConfigError(String),
    /// `%paste-buffer-changed NAME` / `%paste-buffer-deleted NAME`.
    PasteBuffer {
        /// Buffer name.
        name: String,
        /// Deleted rather than changed.
        deleted: bool,
    },
    /// `%subscription-changed NAME $S @W INDEX %P … : VALUE` (3.2).
    SubscriptionChanged {
        /// Subscription name.
        name: String,
        /// Session id.
        session: Option<u32>,
        /// Window id (`-` when the subscription is not per window).
        window: Option<u32>,
        /// Window index.
        window_index: Option<u32>,
        /// Pane id (`-` when the subscription is not per pane).
        pane: Option<u32>,
        /// Value (control characters replaced).
        value: String,
    },
    /// A `%` notification this crate does not map (ignored and counted).
    Other(Vec<u8>),
}

/// Why the control stream was refused. After an error the parser stays
/// failed: the caller drops the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A line over [`MAX_LINE`], a forged `%end`, a bad escape.
    Malformed(&'static str),
    /// Not implemented by this build (WP-0 skeleton; no longer produced).
    Unsupported,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "malformed tmux control stream: {why}"),
            Self::Unsupported => f.write_str("not implemented"),
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug)]
struct Block {
    guard: (u64, u64, u64),
    expect: Expect,
    lines: Vec<Vec<u8>>,
    bytes: usize,
    /// [`Expect::Fenced`]: the fence's line, compared as bytes.
    fence: Option<Vec<u8>>,
}

/// Lines a fenced capture may collect beyond its body: tmux's
/// notifications between the capture's reply and the fence's.
const FENCE_SLACK_LINES: usize = 4096;

/// The strict control-mode parser.
#[derive(Debug, Default)]
pub struct ControlParser {
    limits: Limits,
    partial: Vec<u8>,
    block: Option<Block>,
    pending: VecDeque<Expect>,
    failed: Option<ParseError>,
    ignored: u64,
}

impl ControlParser {
    /// A parser with the default [`Limits`].
    pub fn new() -> Self {
        Self::default()
    }

    /// A parser with explicit limits (tests use small ones).
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Queues what the reply to the next command sent will look like. Call
    /// once per command, in sending order; replies without a queued
    /// expectation (the startup reply) are [`Expect::Any`].
    pub fn expect(&mut self, e: Expect) -> Result<(), ParseError> {
        if self.pending.len() >= MAX_PENDING {
            return Err(ParseError::Malformed("too many commands in flight"));
        }
        self.pending.push_back(e);
        Ok(())
    }

    /// Notifications that were not mapped, and lines outside blocks that
    /// were not notifications; both are ignored.
    pub fn ignored(&self) -> u64 {
        self.ignored
    }

    /// `true` while a reply block is open.
    pub fn in_block(&self) -> bool {
        self.block.is_some()
    }

    /// Feeds bytes from tmux's standard output.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Notification>, ParseError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let mut out = Vec::new();
        let r = self.feed_inner(bytes, &mut out);
        match r {
            Ok(()) => Ok(out),
            Err(e) => {
                self.partial = Vec::new();
                self.block = None;
                self.failed = Some(e.clone());
                Err(e)
            }
        }
    }

    fn feed_inner(
        &mut self,
        mut bytes: &[u8],
        out: &mut Vec<Notification>,
    ) -> Result<(), ParseError> {
        while !bytes.is_empty() {
            match bytes.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    if self.partial.len() + i > self.limits.line + 1 {
                        return Err(ParseError::Malformed("line too long"));
                    }
                    let line = if self.partial.is_empty() {
                        bytes[..i].to_vec()
                    } else {
                        let mut l = std::mem::take(&mut self.partial);
                        l.extend_from_slice(&bytes[..i]);
                        l
                    };
                    bytes = &bytes[i + 1..];
                    self.line(line, out)?;
                }
                None => {
                    // +1: a CR that the next chunk's LF will turn into a
                    // tolerated line ending.
                    if self.partial.len() + bytes.len() > self.limits.line + 1 {
                        return Err(ParseError::Malformed("line too long"));
                    }
                    self.partial.extend_from_slice(bytes);
                    bytes = &[];
                }
            }
        }
        Ok(())
    }

    fn line(&mut self, mut line: Vec<u8>, out: &mut Vec<Notification>) -> Result<(), ParseError> {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > self.limits.line {
            return Err(ParseError::Malformed("line too long"));
        }
        if let Some(block) = &mut self.block
            && block.fence.is_some()
        {
            return self.fenced_line(line, out);
        }
        if let Some(block) = &mut self.block {
            let terminator = terminator(&line);
            let at_end = match block.expect {
                Expect::Fenced { .. } => unreachable!("fenced blocks are handled above"),
                Expect::Any => terminator.is_some_and(|(_, g)| g == block.guard),
                Expect::Lines(n) => {
                    if block.lines.len() == n {
                        match terminator {
                            Some((_, g)) if g == block.guard => true,
                            _ => return Err(ParseError::Malformed("reply longer than expected")),
                        }
                    } else {
                        false
                    }
                }
            };
            if at_end {
                let Some((error, _)) = terminator else {
                    unreachable!("at_end implies a terminator")
                };
                let Some(b) = self.block.take() else {
                    unreachable!("block is open")
                };
                out.push(Notification::Reply {
                    number: b.guard.1,
                    error,
                    lines: b.lines,
                });
                return Ok(());
            }
            if block.lines.len() >= self.limits.block_lines
                || block.bytes + line.len() > self.limits.block_bytes
            {
                return Err(ParseError::Malformed("reply too large"));
            }
            block.bytes += line.len();
            block.lines.push(line);
            return Ok(());
        }
        if line.starts_with(b"%begin") {
            let guard = line
                .strip_prefix(b"%begin ")
                .and_then(guard)
                .ok_or(ParseError::Malformed("bad %begin"))?;
            let expect = self.pending.pop_front().unwrap_or_default();
            if let Expect::Lines(n) | Expect::Fenced { lines: n, .. } = expect
                && n > self.limits.block_lines
            {
                return Err(ParseError::Malformed("expected reply too large"));
            }
            let fence = match expect {
                Expect::Fenced { fence, .. } => Some(fence_line(&fence).into_bytes()),
                _ => None,
            };
            self.block = Some(Block {
                guard,
                expect,
                lines: Vec::new(),
                bytes: 0,
                fence,
            });
            return Ok(());
        }
        if terminator(&line).is_some() || line.starts_with(b"%end") || line.starts_with(b"%error") {
            return Err(ParseError::Malformed("terminator outside a reply"));
        }
        if line.first() != Some(&b'%') {
            self.ignored += 1;
            return Ok(());
        }
        let n = notification(&line)?;
        if matches!(n, Notification::Other(_)) {
            self.ignored += 1;
        }
        out.push(n);
        Ok(())
    }
}

impl ControlParser {
    /// One line of an open fenced capture: collected until the fence's
    /// reply closes it, then split into the capture's reply and the lines
    /// tmux wrote after it.
    fn fenced_line(
        &mut self,
        line: Vec<u8>,
        out: &mut Vec<Notification>,
    ) -> Result<(), ParseError> {
        let Some(block) = &mut self.block else {
            unreachable!("a fenced block is open")
        };
        let Expect::Fenced { lines: want, .. } = block.expect else {
            unreachable!("a fenced block expects a fence")
        };
        // The fence's reply: `%begin G2`, the fence, then this `%end G2`.
        let n = block.lines.len();
        let closes = n >= 2
            && terminator(&line).is_some_and(|(error, g)| {
                !error
                    && g != block.guard
                    && block.fence.as_deref() == Some(block.lines[n - 1].as_slice())
                    && block.lines[n - 2]
                        .strip_prefix(b"%begin ")
                        .and_then(guard)
                        == Some(g)
            });
        if !closes {
            if block.lines.len() >= self.limits.block_lines.saturating_add(FENCE_SLACK_LINES)
                || block.bytes + line.len() > self.limits.block_bytes
            {
                return Err(ParseError::Malformed("reply too large"));
            }
            block.bytes += line.len();
            block.lines.push(line);
            return Ok(());
        }
        let Some(mut b) = self.block.take() else {
            unreachable!("block is open")
        };
        let fence_begin = b.lines.len() - 2;
        let mut fence_reply = b.lines.split_off(fence_begin);
        fence_reply.push(line);
        // tmux's own terminator is the last one with the capture's guard:
        // pane text inside the body comes before it.
        let Some(end) = b
            .lines
            .iter()
            .rposition(|l| terminator(l).is_some_and(|(_, g)| g == b.guard))
        else {
            return Err(ParseError::Malformed("capture reply without its end"));
        };
        let after = b.lines.split_off(end + 1);
        let Some(last) = b.lines.pop() else {
            unreachable!("end is a line")
        };
        let error = terminator(&last).is_some_and(|(e, _)| e);
        if !error && b.lines.len() != want {
            return Err(ParseError::Malformed("capture reply of another length"));
        }
        out.push(Notification::Reply {
            number: b.guard.1,
            error,
            lines: b.lines,
        });
        // What tmux wrote between the two replies, then the fence's reply,
        // as if they had just arrived.
        for l in after.into_iter().chain(fence_reply) {
            self.line(l, out)?;
        }
        Ok(())
    }
}

/// `%end G` / `%error G` with a well-formed guard.
fn terminator(line: &[u8]) -> Option<(bool, (u64, u64, u64))> {
    if let Some(rest) = line.strip_prefix(b"%end ") {
        return guard(rest).map(|g| (false, g));
    }
    if let Some(rest) = line.strip_prefix(b"%error ") {
        return guard(rest).map(|g| (true, g));
    }
    None
}

/// `TIME NUMBER FLAGS`, decimal, exactly three.
fn guard(rest: &[u8]) -> Option<(u64, u64, u64)> {
    let mut it = rest.split(|&b| b == b' ');
    let t = dec(it.next()?)?;
    let n = dec(it.next()?)?;
    let f = dec(it.next()?)?;
    if it.next().is_some() {
        return None;
    }
    Some((t, n, f))
}

fn dec(s: &[u8]) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(s).ok()?.parse().ok()
}

/// An id with its sigil (`%3`, `@1`, `$0`).
fn id(s: &[u8], sigil: u8) -> Option<u32> {
    let rest = s.strip_prefix(&[sigil])?;
    let v = dec(rest)?;
    u32::try_from(v).ok()
}

fn opt_id(s: Option<&[u8]>, sigil: u8) -> Result<Option<u32>, ParseError> {
    match s {
        None | Some(b"-") | Some(b"") => Ok(None),
        Some(s) => id(s, sigil)
            .map(Some)
            .ok_or(ParseError::Malformed("bad id")),
    }
}

/// Splits off the first space-separated word.
fn word(s: &[u8]) -> (&[u8], Option<&[u8]>) {
    match s.iter().position(|&b| b == b' ') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    }
}

/// Text for display: lossy UTF-8 with C0, DEL and C1 controls replaced.
pub(crate) fn clean_text(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// Undoes `%output`'s escaping: `\ooo` (three octal digits, at most 0o377)
/// becomes the byte; any other backslash is malformed.
pub fn unescape_output(v: &[u8]) -> Result<Vec<u8>, ParseError> {
    let mut out = Vec::with_capacity(v.len());
    let mut i = 0;
    while i < v.len() {
        let b = v[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let d = v
            .get(i + 1..i + 4)
            .ok_or(ParseError::Malformed("short escape"))?;
        if !d.iter().all(|c| (b'0'..=b'7').contains(c)) {
            return Err(ParseError::Malformed("bad escape"));
        }
        let n = u32::from(d[0] - b'0') * 64 + u32::from(d[1] - b'0') * 8 + u32::from(d[2] - b'0');
        out.push(u8::try_from(n).map_err(|_| ParseError::Malformed("escape out of range"))?);
        i += 4;
    }
    Ok(out)
}

fn notification(line: &[u8]) -> Result<Notification, ParseError> {
    let (name, args) = word(line);
    let bad = ParseError::Malformed;
    let n = match name {
        b"%output" => {
            let (p, v) = word(args.ok_or(bad("short %output"))?);
            Notification::Output {
                pane: id(p, b'%').ok_or(bad("bad pane in %output"))?,
                bytes: unescape_output(v.unwrap_or_default())?,
            }
        }
        b"%extended-output" => {
            let (p, rest) = word(args.ok_or(bad("short %extended-output"))?);
            let pane = id(p, b'%').ok_or(bad("bad pane in %extended-output"))?;
            let (age, mut rest) = word(rest.ok_or(bad("short %extended-output"))?);
            let age_ms = dec(age).ok_or(bad("bad age in %extended-output"))?;
            // Arguments up to a lone `:` are reserved and skipped.
            loop {
                let (w, r) = word(rest.ok_or(bad("no ':' in %extended-output"))?);
                rest = r;
                if w == b":" {
                    break;
                }
            }
            Notification::ExtendedOutput {
                pane,
                age_ms,
                bytes: unescape_output(rest.unwrap_or_default())?,
            }
        }
        b"%layout-change" => {
            let (w, rest) = word(args.ok_or(bad("short %layout-change"))?);
            let window = id(w, b'@').ok_or(bad("bad window in %layout-change"))?;
            let (layout, rest) = word(rest.ok_or(bad("short %layout-change"))?);
            if layout.is_empty() || !layout.is_ascii() {
                return Err(bad("bad layout in %layout-change"));
            }
            // VISIBLE-LAYOUT then FLAGS; older servers sent fewer.
            let flags = rest.map(word).and_then(|(_, f)| f).unwrap_or_default();
            Notification::LayoutChange {
                window,
                layout: String::from_utf8_lossy(layout).into_owned(),
                zoomed: flags.contains(&b'Z'),
            }
        }
        b"%exit" => Notification::Exit {
            reason: args.filter(|a| !a.is_empty()).map(clean_text),
        },
        b"%pause" | b"%continue" | b"%pane-mode-changed" => {
            let (p, _) = word(args.ok_or(bad("missing pane"))?);
            let pane = id(p, b'%').ok_or(bad("bad pane"))?;
            match name {
                b"%pause" => Notification::Pause { pane },
                b"%continue" => Notification::Continue { pane },
                _ => Notification::PaneModeChanged { pane },
            }
        }
        b"%window-add"
        | b"%window-close"
        | b"%unlinked-window-add"
        | b"%unlinked-window-close"
        | b"%unlinked-window-renamed" => {
            let (w, _) = word(args.ok_or(bad("missing window"))?);
            let window = id(w, b'@').ok_or(bad("bad window"))?;
            match name {
                b"%window-add" => Notification::WindowAdd { window },
                b"%window-close" => Notification::WindowClose { window },
                _ => Notification::UnlinkedWindow { window },
            }
        }
        b"%window-renamed" => {
            let (w, n) = word(args.ok_or(bad("missing window"))?);
            Notification::WindowRenamed {
                window: id(w, b'@').ok_or(bad("bad window"))?,
                name: clean_text(n.unwrap_or_default()),
            }
        }
        b"%window-pane-changed" => {
            let (w, rest) = word(args.ok_or(bad("missing window"))?);
            let (p, _) = word(rest.ok_or(bad("missing pane"))?);
            Notification::WindowPaneChanged {
                window: id(w, b'@').ok_or(bad("bad window"))?,
                pane: id(p, b'%').ok_or(bad("bad pane"))?,
            }
        }
        b"%session-changed" => {
            let (s, n) = word(args.ok_or(bad("missing session"))?);
            Notification::SessionChanged {
                session: id(s, b'$').ok_or(bad("bad session"))?,
                name: clean_text(n.unwrap_or_default()),
            }
        }
        b"%session-renamed" => {
            let a = args.unwrap_or_default();
            let (s, n) = word(a);
            match id(s, b'$') {
                Some(session) => Notification::SessionRenamed {
                    session: Some(session),
                    name: clean_text(n.unwrap_or_default()),
                },
                None => Notification::SessionRenamed {
                    session: None,
                    name: clean_text(a),
                },
            }
        }
        b"%session-window-changed" => {
            let (s, rest) = word(args.ok_or(bad("missing session"))?);
            let (w, _) = word(rest.ok_or(bad("missing window"))?);
            Notification::SessionWindowChanged {
                session: id(s, b'$').ok_or(bad("bad session"))?,
                window: id(w, b'@').ok_or(bad("bad window"))?,
            }
        }
        b"%sessions-changed" => Notification::SessionsChanged,
        b"%client-session-changed" => {
            let (c, rest) = word(args.ok_or(bad("missing client"))?);
            let (s, n) = word(rest.ok_or(bad("missing session"))?);
            Notification::ClientSessionChanged {
                client: clean_text(c),
                session: id(s, b'$').ok_or(bad("bad session"))?,
                name: clean_text(n.unwrap_or_default()),
            }
        }
        b"%client-detached" => Notification::ClientDetached {
            client: clean_text(args.unwrap_or_default()),
        },
        b"%message" => Notification::Message(clean_text(args.unwrap_or_default())),
        b"%config-error" => Notification::ConfigError(clean_text(args.unwrap_or_default())),
        b"%paste-buffer-changed" | b"%paste-buffer-deleted" => Notification::PasteBuffer {
            name: clean_text(args.unwrap_or_default()),
            deleted: name == b"%paste-buffer-deleted",
        },
        b"%subscription-changed" => {
            let (sub, rest) = word(args.ok_or(bad("missing name"))?);
            let mut fields: Vec<&[u8]> = Vec::new();
            let mut rest = rest;
            loop {
                let (w, r) = word(rest.ok_or(bad("no ':' in %subscription-changed"))?);
                rest = r;
                if w == b":" {
                    break;
                }
                if fields.len() < 8 {
                    fields.push(w);
                }
            }
            let index = match fields.get(2).copied() {
                None | Some(b"-") => None,
                Some(i) => Some(
                    dec(i)
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or(bad("bad window index"))?,
                ),
            };
            Notification::SubscriptionChanged {
                name: clean_text(sub),
                session: opt_id(fields.first().copied(), b'$')?,
                window: opt_id(fields.get(1).copied(), b'@')?,
                window_index: index,
                pane: opt_id(fields.get(3).copied(), b'%')?,
                value: clean_text(rest.unwrap_or_default()),
            }
        }
        _ => Notification::Other(line.to_vec()),
    };
    Ok(n)
}
