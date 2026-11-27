//! Programs that work on a session through the control calls (feature
//! `CONTROL`): the owner's settings, how the rights of a control attachment
//! are worked out, and the parts of the two calls that only look at a
//! terminal.
//!
//! Nothing here touches a connection or a pane's program. The actor
//! (`actor/control.rs`) does that, and keeps the order of the checks.
//!
//! Every value that comes from a caller is a wish: a label is cleaned and
//! cut, the rights asked for can only take away, a row id or a count is
//! bounded by what the pane holds before anything is built from it.

use crabitty_config::remote::{ControlRight, SessiondControl};
use crabitty_session_proto::command::Refusal;
use crabitty_session_proto::control::{
    CAPTURE_ROWS_MAX, CAPTURE_TEXT_MAX, LABEL_MAX, Rights, RowText, SendMode,
};
use crabitty_session_proto::msg::Role;
use crabitty_session_proto::text;
use crabitty_vt_core::grid::{RowId, RowRef};
use crabitty_vt_core::{Screen, Terminal};

pub mod calls;
pub mod handed;
pub mod tokens;

/// Writes a control attachment may make each second, on average.
pub const WRITES_PER_SEC: u64 = 2;
/// Writes it may make at once after a quiet time.
pub const WRITES_BURST: u64 = 20;
/// Captures a connection may make each second.
pub const CAPTURES_PER_SEC: u32 = 10;
/// How long a write waits for room in the access log before it fails.
pub const LOG_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the captures of one pane by one control attachment are
/// written to the access log, summed.
pub const CAPTURE_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
/// Bytes of a write's text the access log keeps when the setting for it
/// is on.
pub const LOG_TEXT_BYTES: usize = 2048;

/// `sessiond.control` as the daemon uses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlSettings {
    /// The control calls are on.
    pub enabled: bool,
    /// What a connection that shows no token is granted at most.
    pub default_rights: Rights,
    /// The access log keeps the start of what a program writes.
    pub log_text: bool,
    /// Tests only: a shorter wait for the access log, so that a test of a
    /// time-out does not sleep for seconds.
    #[cfg(test)]
    pub(crate) test_waits: Option<TestWaits>,
}

/// The waits a test of this crate may shorten.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TestWaits {
    /// In place of [`LOG_WAIT`].
    pub log: std::time::Duration,
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self::from_config(&SessiondControl::default())
    }
}

impl ControlSettings {
    /// The settings of a configuration.
    #[must_use]
    pub fn from_config(c: &SessiondControl) -> Self {
        let mut bits = 0;
        for r in &c.default_rights {
            bits |= match r {
                ControlRight::ReadScreen => Rights::READ_SCREEN,
                ControlRight::ReadHistory => Rights::READ_HISTORY,
                ControlRight::Write => Rights::WRITE,
            };
        }
        Self {
            enabled: c.enabled,
            default_rights: Rights(bits),
            log_text: c.log_text,
            #[cfg(test)]
            test_waits: None,
        }
    }

    /// How long a write waits for room in the access log before it fails.
    #[must_use]
    pub fn log_wait(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(w) = self.test_waits {
            return w.log;
        }
        LOG_WAIT
    }

    /// What the owner grants a connection that shows no token.
    #[must_use]
    pub const fn grant(&self) -> Rights {
        self.default_rights
    }
}

/// The control settings on their way from the configuration's watcher to
/// the actor.
///
/// A reload can come while the daemon still starts, when there is no actor
/// to post to. Its settings are kept here and posted once the actor can be
/// reached ([`ControlWatch::started`]), so that a change made in that
/// moment (the calls turned off, say) is not lost until the next one. As
/// `crate::sharing::ShareWatch` for the sharing list.
#[derive(Clone, Default)]
pub struct ControlWatch {
    waiting: std::sync::Arc<std::sync::Mutex<Option<ControlSettings>>>,
}

impl ControlWatch {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Option<ControlSettings>> {
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// An applied reload brought `s` (the watcher's thread): posted when
    /// there is an actor to reach, else kept for [`ControlWatch::started`].
    pub fn reloaded(
        &self,
        actor: &std::sync::OnceLock<crate::actor::ActorHandle>,
        s: ControlSettings,
    ) {
        // Kept first and only then looked for the actor, so that a start
        // that finishes in between finds them: one of the two posts them.
        *self.waiting() = Some(s);
        let Some(h) = actor.get() else { return };
        if let Some(s) = self.waiting().take() {
            h.post(crate::msg::ActorMsg::ControlSettings(s));
        }
    }

    /// The actor runs and the watcher can reach it: the settings of a
    /// reload that came while it started are posted now.
    pub fn started(&self, h: &crate::actor::ActorHandle) {
        if let Some(s) = self.waiting().take() {
            h.post(crate::msg::ActorMsg::ControlSettings(s));
        }
    }
}

/// The most a connection can be granted, from the role its transport
/// allows at most and from who is at the other end. A connection that may
/// only watch never gets the right to write, whatever else is said; nor
/// does a paired device that is not an admin of this daemon, since a write
/// is typed at once and nobody is asked.
#[must_use]
pub const fn ceiling(role: Role, paired_not_admin: bool) -> Rights {
    match role {
        Role::ReadWrite if !paired_not_admin => Rights::ALL,
        Role::ReadWrite | Role::ReadOnly => Rights(Rights::READS),
    }
}

/// What decided that a control attachment may not write, for the sentence
/// its refused writes carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoWrite {
    /// A peer from another account.
    pub guest: bool,
    /// The role its transport (or the owner's list) allows at most.
    pub role: Role,
    /// A paired device that is not an admin of this daemon.
    pub paired_not_admin: bool,
    /// It opened with a token (the token's rights were the grant).
    pub token: bool,
    /// The token's rights, or the owner's default.
    pub grant: Rights,
    /// What it asked for.
    pub want: Rights,
}

/// A read-only account of the owner's list wrote.
pub const NO_WRITE_GUEST: &str =
    "this account may only read the owner's sessions, so it cannot type into them";
/// A read-only connection wrote.
pub const NO_WRITE_ROLE: &str = "this connection may only read: its role is read-only";
/// A paired device that is no admin wrote.
pub const NO_WRITE_DEVICE: &str =
    "this device is not an admin of the computer it connects to, so it may read but not type";
/// A token without the right to write.
pub const NO_WRITE_TOKEN: &str = "the token this program opened with does not allow typing";
/// The owner's default leaves writing out.
pub const NO_WRITE_DEFAULT: &str = "this computer's settings let programs without a token read \
     panes but not type into them";
/// The caller did not ask for it.
pub const NO_WRITE_UNASKED: &str =
    "this program did not ask for the right to type when it connected";

/// The sentence for a write of an attachment that holds no right to
/// write: the first of the role, the device, the grant and the wish that
/// took the right away.
#[must_use]
pub const fn no_write(n: NoWrite) -> &'static str {
    if matches!(n.role, Role::ReadOnly) {
        return if n.guest {
            NO_WRITE_GUEST
        } else {
            NO_WRITE_ROLE
        };
    }
    if n.paired_not_admin {
        return NO_WRITE_DEVICE;
    }
    if !n.grant.has(Rights::WRITE) {
        return if n.token {
            NO_WRITE_TOKEN
        } else {
            NO_WRITE_DEFAULT
        };
    }
    if !n.want.has(Rights::WRITE) {
        return NO_WRITE_UNASKED;
    }
    // Every set held it, so it is held: never shown.
    "this connection may not write to panes"
}

/// What a control attachment gets: the rights that the connection's
/// ceiling, the owner's grant and the caller's wish all hold.
#[must_use]
pub const fn granted(ceiling: Rights, grant: Rights, want: Rights) -> Rights {
    ceiling.and(grant).and(want)
}

/// A caller's label as it is kept and shown: control characters and
/// direction marks dropped, at most [`LABEL_MAX`] bytes.
#[must_use]
pub fn label(raw: &str) -> String {
    text::sanitize(raw, LABEL_MAX)
}

/// Why the bytes of a `PaneSend` cannot be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Nothing was given.
    Empty,
    /// A paste that is not UTF-8.
    NotText,
    /// Nothing is left of a paste after the paste filter.
    NothingLeft,
}

impl SendError {
    /// The sentence for the caller.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "there is nothing to write",
            Self::NotText => "a paste has to be UTF-8 text",
            Self::NothingLeft => "nothing of the text is left after the paste filter",
        }
    }
}

/// What can be said of a `PaneSend` before any pane is looked at: that
/// there is something to write, and that a paste is text.
///
/// # Errors
/// [`SendError::Empty`] or [`SendError::NotText`].
pub fn check_send(mode: SendMode, bytes: &[u8]) -> Result<(), SendError> {
    if bytes.is_empty() {
        return Err(SendError::Empty);
    }
    if mode == SendMode::Paste && std::str::from_utf8(bytes).is_err() {
        return Err(SendError::NotText);
    }
    Ok(())
}

/// The bytes that go to the pane's program for a `PaneSend`: as they are,
/// or as a paste (filtered as a paste by a person is, and bracketed when
/// the program asked for bracketed paste).
///
/// # Errors
/// [`SendError`] when there is nothing to write.
pub fn encode_send(t: &Terminal, mode: SendMode, bytes: Vec<u8>) -> Result<Vec<u8>, SendError> {
    if bytes.is_empty() {
        return Err(SendError::Empty);
    }
    match mode {
        SendMode::Raw => Ok(bytes),
        SendMode::Paste => {
            let text = std::str::from_utf8(&bytes).map_err(|_| SendError::NotText)?;
            let mut out = Vec::with_capacity(bytes.len() + 16);
            t.encode_paste(text, &mut out);
            if out.is_empty() {
                return Err(SendError::NothingLeft);
            }
            Ok(out)
        }
    }
}

/// The types of event a control attachment may be told of: what happens
/// in a pane. Nothing about clients, devices, hosts or the daemon, which a
/// control attachment is not to learn of.
const PANE_EVENTS: [&str; 10] = [
    "pane.exited",
    "command.finished",
    "output.matched",
    "activity",
    "silence",
    "bell",
    "osc.notify",
    "shell.prompt",
    "shell.command_started",
    "shell.command_ended",
];

/// Whether an event of type `kind` is about a pane, and so may go to a
/// control attachment of the pane's session.
#[must_use]
pub fn is_pane_event(kind: &str) -> bool {
    PANE_EVENTS.contains(&kind)
}

/// The start of a write's text for the access log: at most
/// [`LOG_TEXT_BYTES`] bytes, bytes that are not UTF-8 replaced, and whether
/// the text was cut.
#[must_use]
pub fn log_text(written: &[u8]) -> (String, bool) {
    let cut = written.len() > LOG_TEXT_BYTES;
    let head = &written[..written.len().min(LOG_TEXT_BYTES)];
    (String::from_utf8_lossy(head).into_owned(), cut)
}

/// A hash as the access log writes it: 64 lower-case hex digits.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for b in crabitty_crypto::sha256(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The hash of captured rows: of their texts joined with one line feed.
#[must_use]
pub fn rows_sha256(rows: &[RowText]) -> String {
    let mut joined = Vec::with_capacity(rows.iter().map(|r| r.text.len() + 1).sum());
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            joined.push(b'\n');
        }
        joined.extend_from_slice(r.text.as_bytes());
    }
    sha256_hex(&joined)
}

/// Which rows a capture takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    /// The screen that is shown, primary or alternate.
    Screen,
    /// The newest rows of the primary grid, scrollback included.
    Tail(u32),
    /// Rows of the primary grid by id.
    Rows {
        /// The geometry epoch the caller believes the id belongs to.
        epoch: u64,
        /// The first row.
        first: u64,
        /// How many rows.
        count: u32,
    },
    /// Rows `first..end` of the primary grid: the output of a command.
    Span {
        /// The geometry epoch the ids were read in.
        epoch: u64,
        /// The first row.
        first: u64,
        /// One past the last row.
        end: u64,
        /// The start of the output is no longer kept.
        clipped: bool,
    },
}

impl Selection {
    /// The right a capture of this kind needs.
    #[must_use]
    pub const fn needs(&self) -> u8 {
        match self {
            Self::Screen => Rights::READ_SCREEN,
            Self::Tail(_) | Self::Rows { .. } | Self::Span { .. } => Rights::READ_HISTORY,
        }
    }
}

/// What a capture read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captured {
    /// The geometry epoch of the grid that was read.
    pub epoch: u64,
    /// The id of the first row returned.
    pub first: u64,
    /// The rows, oldest first.
    pub rows: Vec<RowText>,
    /// The cursor of the screen that is shown: the id of its row in that
    /// screen's grid, and its column.
    pub cursor: (u64, u16),
    /// Columns and rows of the pane.
    pub size: (u16, u16),
    /// The pane shows its alternate screen.
    pub alt_screen: bool,
    /// Rows were left out to fit a limit, or are no longer kept.
    pub truncated: bool,
    /// The geometry epoch `next` belongs to: the primary grid's.
    pub next_epoch: u64,
    /// Where a later read of the primary grid goes on.
    pub next: u64,
    /// Bytes of text in `rows`.
    pub bytes: usize,
}

/// `asked` can only lower `hard`; 0 asks for `hard` itself.
const fn lower(asked: usize, hard: usize) -> usize {
    if asked == 0 || asked > hard {
        hard
    } else {
        asked
    }
}

/// One row as text. A row that ends its line loses its trailing blanks; a
/// row whose line goes on in the next row keeps them, since they are part
/// of the line.
fn row_text(r: &RowRef<'_>) -> RowText {
    let wrapped = r.wrapped();
    let mut text = r.text();
    if !wrapped {
        text.truncate(text.trim_end_matches(' ').len());
    }
    RowText { text, wrapped }
}

/// Cuts `s` to at most `max` bytes at a character boundary.
fn cut_to(s: &mut String, max: usize) {
    if s.len() > max {
        let mut at = max;
        while at > 0 && !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
}

/// Reads the rows `what` names from `t`.
///
/// At most [`CAPTURE_ROWS_MAX`] rows and [`CAPTURE_TEXT_MAX`] bytes of text
/// are returned; `max_rows` and `max_bytes` can only lower these. When a
/// limit cuts the answer, the screen, a tail and a span keep their newest
/// rows and rows by id keep their oldest. The work is bounded by the limits,
/// not by what the caller asked for: no row is turned into text that is not
/// returned, but for the one that did not fit.
///
/// # Errors
/// `Invalid` for a count of zero; `Gap` when rows by id belong to another
/// geometry epoch, are no longer kept or were never written.
pub fn capture(
    t: &Terminal,
    what: Selection,
    max_rows: u16,
    max_bytes: u32,
) -> Result<Captured, Refusal> {
    let alt_screen = t.active_screen() == Screen::Alternate;
    let primary = t.primary_grid();
    let g = match what {
        Selection::Screen => t.grid(),
        _ => primary,
    };
    let screen_rows = g.size().rows.max(1);
    let oldest = g.oldest_row_id().0;
    let top = g.active_row_id(0).0;
    let end = g.active_row_id(screen_rows - 1).0.saturating_add(1);
    let epoch = g.geometry_epoch();

    // The rows wanted, which end survives a cut, and whether rows are
    // missing before any limit is applied.
    let (from, to, keep_newest, mut truncated) = match what {
        Selection::Screen => (top, end, true, false),
        Selection::Tail(0) | Selection::Rows { count: 0, .. } => return Err(Refusal::Invalid),
        Selection::Tail(n) => (
            end.saturating_sub(u64::from(n)).max(oldest),
            end,
            true,
            false,
        ),
        Selection::Rows {
            epoch: e,
            first,
            count,
        } => {
            if e != epoch || first < oldest || first > end {
                return Err(Refusal::Gap);
            }
            let to = first.saturating_add(u64::from(count)).min(end);
            (first, to, false, false)
        }
        Selection::Span {
            epoch: e,
            first,
            end: to,
            clipped,
        } => {
            if e != epoch {
                return Err(Refusal::Gap);
            }
            let from = first.max(oldest).min(end);
            let to = to.min(end).max(from);
            (from, to, true, clipped || first < oldest)
        }
    };

    let row_limit = lower(usize::from(max_rows), CAPTURE_ROWS_MAX);
    let byte_limit = lower(
        usize::try_from(max_bytes).unwrap_or(usize::MAX),
        CAPTURE_TEXT_MAX,
    );
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    let mut id = if keep_newest { to } else { from };
    loop {
        // The next row in the direction that is kept.
        let this = if keep_newest {
            if id == from {
                break;
            }
            id - 1
        } else {
            if id == to {
                break;
            }
            id
        };
        if rows.len() == row_limit {
            truncated = true;
            break;
        }
        let Some(r) = g.row_by_id(RowId(this)) else {
            truncated = true;
            break;
        };
        let mut row = row_text(&r);
        if bytes + row.text.len() > byte_limit {
            truncated = true;
            // A single row longer than the daemon's own limit is returned
            // cut, so that a caller walking the rows always gets on. A
            // limit the caller lowered is kept to the byte.
            if rows.is_empty() && byte_limit == CAPTURE_TEXT_MAX {
                cut_to(&mut row.text, byte_limit);
                bytes = row.text.len();
                rows.push(row);
                id = if keep_newest { this } else { this + 1 };
            }
            break;
        }
        bytes += row.text.len();
        rows.push(row);
        id = if keep_newest { this } else { this + 1 };
    }
    let (first, last_end) = if keep_newest {
        rows.reverse();
        (id, to)
    } else {
        (from, id)
    };

    let c = t.cursor();
    let size = t.size();
    // A later read is of the primary grid. After a capture of the alternate
    // screen it goes on at the end of the primary grid, which is where the
    // program's output appears once the full-screen program has left.
    let (next_epoch, next) = if std::ptr::eq(g, primary) {
        (epoch, last_end)
    } else {
        let rows = primary.size().rows.max(1);
        (
            primary.geometry_epoch(),
            primary.active_row_id(rows - 1).0.saturating_add(1),
        )
    };
    Ok(Captured {
        epoch,
        first,
        rows,
        cursor: (t.grid().active_row_id(c.row).0, c.col),
        size: (size.cols, size.rows),
        alt_screen,
        truncated,
        next_epoch,
        next,
        bytes,
    })
}

#[cfg(test)]
mod tests;
