//! What the embedder must act on.
//!
//! Three channels leave the engine after [`Terminal::advance`](crate::Terminal::advance):
//!
//! 1. **Events** ([`Event`]), drained with
//!    [`Terminal::drain_events`](crate::Terminal::drain_events). Bounded by
//!    [`Limits::events_max`](crate::config::Limits::events_max).
//! 2. **Reply bytes** for the PTY (device reports, colour and clipboard query
//!    answers), taken with [`Terminal::take_replies`](crate::Terminal::take_replies).
//!    They are a byte buffer, not events, because they must be written to the
//!    PTY in order and on the hot path. Bounded by
//!    [`Limits::replies_max_bytes`](crate::config::Limits::replies_max_bytes).
//! 3. **Damage** for the renderer, read with
//!    [`Terminal::damage`](crate::Terminal::damage) and cleared with
//!    [`Terminal::clear_damage`](crate::Terminal::clear_damage).
//!
//! Events carry no state the embedder could read from the terminal instead
//! (the title, the working directory, the modes); they say "this changed".

use crate::grid::{PromptKind, RowId};

/// OSC 52 selection targets (xterm ctlseqs, "Manipulate Selection Data").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ClipboardTargets {
    /// `c`: the clipboard.
    pub clipboard: bool,
    /// `p`: the primary selection.
    pub primary: bool,
    /// `q`: the secondary selection.
    pub secondary: bool,
    /// `s`: the selection (xterm's configurable default).
    pub select: bool,
    /// `0`..`7`: cut buffers, as a bit set.
    pub cut_buffers: u8,
}

/// Identifies an OSC 52 read awaiting the embedder's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardRequestId(pub u32);

/// Where a desktop notification came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotificationSource {
    /// `OSC 9 ; text` (iTerm2 form). `OSC 9 ; 4 ; …` is the progress
    /// report ([`Event::Progress`]), never a notification.
    Osc9,
    /// `OSC 777 ; notify ; title ; body` (urxvt form).
    Osc777,
    /// `OSC 99 ; metadata ; payload` (kitty desktop notifications;
    /// `docs/specs/daily-driver.md` section 13). Chunks (`d=0`) are
    /// reassembled per identifier (`i`), at most 8 notifications in
    /// assembly at once (the oldest is dropped for a new one); `p=title`,
    /// `p=body` and base64 payloads (`e=1`) are read, and a `p=?` query is
    /// answered; the urgency `u=0|1|2` is carried as
    /// [`Event::Notification::urgency`]. Other keys (icons, buttons, close
    /// reports) are ignored.
    Osc99,
}

/// State of a progress report (`OSC 9 ; 4 ; state ; percent`, the
/// ConEmu/Windows Terminal form; `docs/specs/daily-driver.md` section 13),
/// carried by [`Event::Progress`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProgressState {
    /// `0`: remove the progress indicator.
    Hidden,
    /// `1`: normal progress at `percent`.
    Normal,
    /// `2`: error state.
    Error,
    /// `3`: indeterminate.
    Indeterminate,
    /// `4`: paused / warning.
    Paused,
}

/// An event for the embedder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// BEL (0x07) in the ground state. Consecutive bells between drains
    /// coalesce into one.
    Bell,
    /// The window title changed; read it with
    /// [`Terminal::title`](crate::Terminal::title). Coalesces.
    TitleChanged,
    /// The icon title changed. Coalesces.
    IconTitleChanged,
    /// OSC 7 set the working directory; read it with
    /// [`Terminal::working_directory`](crate::Terminal::working_directory).
    WorkingDirectoryChanged,
    /// An OSC 133 mark was recorded on the primary grid.
    PromptMark {
        /// Mark kind.
        kind: PromptKind,
        /// Row the mark is on.
        row: RowId,
        /// Exit status for [`PromptKind::CommandEnd`].
        exit_code: Option<i32>,
        /// The mark carried the key the embedder set for this terminal
        /// ([`Terminal::set_mark_key`](crate::Terminal::set_mark_key)):
        /// it came from the shell the terminal started, not from a
        /// program that does not know the key. Always `false` without a
        /// key.
        signed: bool,
    },
    /// OSC 52 write, allowed by policy. `data` is the decoded payload (any
    /// bytes; usually UTF-8). Empty `data` means the program asked to clear
    /// the selection (ctlseqs: a payload that is neither `?` nor valid base64).
    /// At most 3/4 of [`Limits::osc_max_bytes`](crate::config::Limits::osc_max_bytes),
    /// because the parser caps the base64 text.
    ClipboardWrite {
        /// Targets.
        targets: ClipboardTargets,
        /// Decoded bytes.
        data: Vec<u8>,
    },
    /// OSC 52 read. The embedder answers with
    /// [`Terminal::answer_clipboard_read`](crate::Terminal::answer_clipboard_read)
    /// (after prompting the user when the policy is
    /// [`ClipboardAccess::Ask`](crate::config::ClipboardAccess::Ask)). At most
    /// [`Limits::clipboard_requests_max`](crate::config::Limits::clipboard_requests_max)
    /// reads are outstanding; further reads are refused without an event.
    ClipboardReadRequest {
        /// Request id.
        id: ClipboardRequestId,
        /// Targets.
        targets: ClipboardTargets,
    },
    /// A desktop notification request (spec 5.5, 5.10). Title plus body are
    /// at most [`Limits::notification_max_bytes`](crate::config::Limits::notification_max_bytes),
    /// cut at a character boundary, with control characters removed.
    Notification {
        /// Origin.
        source: NotificationSource,
        /// Title; empty for OSC 9.
        title: String,
        /// Body.
        body: String,
        /// OSC 99 `u`: 0 low, 1 normal, 2 critical (kitty "Desktop
        /// notifications"); `None` when absent or not one of those values,
        /// and always for OSC 9 and OSC 777.
        urgency: Option<u8>,
    },
    /// The program changed the grid size itself (DECCOLM with mode 40 set).
    /// The engine has already resized; the embedder should resize the window
    /// to match or call [`Terminal::resize`](crate::Terminal::resize) back.
    SizeChanged {
        /// New columns.
        cols: u16,
        /// New rows.
        rows: u16,
    },
    /// Synchronized output (mode 2026) began (`true`) or ended (`false`).
    /// The engine reads no clock: the renderer applies the timeout the
    /// terminal-wg synchronized-output specification recommends.
    SynchronizedOutput(bool),
    /// Mouse tracking, focus reporting, bracketed paste, keypad or keyboard
    /// protocol modes changed; the shell re-reads them (pointer shape, focus
    /// event plumbing). Coalesces.
    InputModesChanged,
    /// The active screen switched (alternate screen entered or left).
    ScreenChanged,
    /// RIS: the terminal was reset by the program.
    Reset,
    /// `OSC 9 ; 4 ; state ; percent`: the program reports progress (tab
    /// indicator, Windows taskbar). Coalesces to the latest value per
    /// drain.
    Progress {
        /// State.
        state: ProgressState,
        /// 0..=100 for [`ProgressState::Normal`], `Error` and `Paused`.
        percent: Option<u8>,
    },
    /// `OSC 22 ; name`: the program asks for a pointer shape by CSS cursor
    /// name. Only names on the allow-list in `docs/specs/daily-driver.md`
    /// section 13 are emitted; an empty name restores the default.
    /// Coalesces to the latest per drain.
    PointerShape(PointerShapeName),
    /// `OSC 6133 ; payload`: a shell-integration script reports the shell's
    /// job table (`docs/specs/background-tasks.md` section 7.1). The engine
    /// does not interpret the payload (the embedder validates it, including
    /// a per-pane token); it is at most [`JOBS_REPORT_MAX`] bytes and only
    /// accepted while the primary screen is active. Coalesces to the latest
    /// per drain.
    ShellJobs(Vec<u8>),
}

/// The longest `OSC 6133` payload passed on as [`Event::ShellJobs`]; a
/// longer one is dropped whole.
pub const JOBS_REPORT_MAX: usize = 4096;

/// A CSS cursor name from the OSC 22 allow-list (at most 32 ASCII bytes,
/// lowercase letters and `-`). Empty means "the terminal's default".
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PointerShapeName(pub String);
