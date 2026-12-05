//! The seam between a window and a session daemon
//! (`docs/specs/remote-sessions.md` 3.1, 10.1, 12.3; WP-LAYOUT).
//!
//! The core cannot depend on `session-client` (which depends on the
//! core), and must not link the `notify` crate (the Linux launcher
//! links the core). So the window reaches a daemon through
//! [`SessionConnector`] and [`SessionLink`], and reports local panes' events
//! through [`LocalEventSink`]; the GUI executable (`crates/gui` on Linux,
//! `shells/windows` on Windows) creates the implementations and hands them
//! to the core at start.
//!
//! The traits and the plain data here are complete (WP-0); the
//! implementations live in `session-client` (WP-CLIENT), the tmux adapter
//! (WP-TMUXI) and the GUI (WP-GUIB, WP-GUIN).

use std::sync::Arc;

use crabitty_session_proto::intent::{Intent, IntentOutcome, Launch, SizePolicy};
use crabitty_session_proto::layout::{PaneFacts, PaneMetaDoc};
use crabitty_session_proto::msg::{
    ClipboardKind, ConfirmChoice, ConfirmPrompt, GoneReason, Notification,
};

use crate::layout::{PaneId, TabId, WindowId};
use crate::session_layout::SessionLayout;
use crate::{Pane, Waker};

/// How a program reached the daemon and what it may do, as the list of
/// programs that control a session names them.
pub use crabitty_session_proto::control::{CONTROLS_MAX, ControlTransport, Rights};
pub use crabitty_session_proto::msg::{Role, SessionInfo, ViewMode};
pub use crabitty_session_proto::sharing::RosterWho;

pub mod controls;

/// Names an intent sent through a [`SessionLink`], echoed in its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntentId(pub u64);

/// A plugin channel opened through a [`SessionLink`] (spec 6.12).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChannelId(pub u32);

/// A client's presence, in this process's ids (spec 12.4). The link maps
/// it to the wire form.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presence {
    /// The window has focus.
    pub focused: bool,
    /// Milliseconds since the user's last input to this window.
    pub idle_ms: u64,
    /// The panes the window shows now.
    pub visible_panes: Vec<PaneId>,
    /// The tray band is expanded.
    pub tray_expanded: bool,
}

/// One attachment of the session, as the daemon lists who is attached
/// (feature `ROSTER`), in this process's ids. The label is another
/// party's text, already sanitised by the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterMember {
    /// The attachment's client id (the daemon's).
    pub client: u64,
    /// This is the window's own attachment.
    pub me: bool,
    /// The owner, one of the owner's paired devices, or another account.
    pub who: RosterWho,
    /// Its name (at most 64 bytes, no control or bidirectional
    /// formatting characters).
    pub label: String,
    /// Its role.
    pub role: Role,
    /// The pane its keys go to while its window has focus.
    pub focused: Option<PaneId>,
    /// It typed in the last few seconds.
    pub typing: bool,
}

/// One program that controls the session through the control API (a
/// script, an MCP server, another tool), as the daemon lists them
/// (feature `CONTROL`). The label and the token's name are that program's
/// own text, already sanitised by the link and shown only as its claim;
/// the rest is what the daemon measured. Never counted as a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlMember {
    /// The daemon's id of that program's connection: the one thing sent
    /// back, in [`SessionLink::control_kick`].
    pub control: u64,
    /// What the program calls itself (at most 64 bytes; a claim).
    pub label: String,
    /// Its process, on a local connection.
    pub pid: Option<u32>,
    /// Its user id, on a local connection.
    pub uid: Option<u32>,
    /// How its connection reached the daemon.
    pub transport: ControlTransport,
    /// What the daemon granted it.
    pub rights: Rights,
    /// The name of the token it opened with (never the token).
    pub token: Option<String>,
    /// The daemon's wall clock when it connected (ms since the epoch).
    pub opened_ms: u64,
    /// How many writes it made.
    pub writes: u32,
    /// The daemon's wall clock of its last write.
    pub last_write_ms: Option<u64>,
    /// Who is at the other end as the daemon knows it (not the program's
    /// claim): the account of a peer from another account, or the name the
    /// owner gave a paired device (sent to an admin's client only). Cleaned
    /// by the link, at most 64 bytes.
    pub who: Option<String>,
}

/// The daemon's answer to [`SessionLink::control_kick`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KickOutcome {
    /// The program's connection was closed.
    Done,
    /// No such program controls the session (it left already).
    NotFound,
    /// This attachment may not do that.
    Forbidden,
    /// It could not be asked or did not work; the text says why (for
    /// logs; sanitised).
    Failed(String),
}

/// What a session window shows about its link (spec 10.1's chip).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfoView {
    /// Session name.
    pub name: String,
    /// Host label (the daemon's), or the SSH alias before the hello.
    pub host: String,
    /// The SSH alias the window attached through, if remote.
    pub alias: Option<String>,
    /// Role of this attachment.
    pub role: Role,
    /// Follow or independent.
    pub view: ViewMode,
    /// The link's state.
    pub state: ConnectionState,
    /// The session is an adopted or attached tmux session (spec 11).
    pub tmux: bool,
}

/// A link's connection state (spec 6.11, 10.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// Connecting or attaching for the first time.
    Connecting,
    /// Attached and streaming.
    Connected {
        /// Some panes are in screen mode (spec 6.5).
        screen_mode: bool,
    },
    /// The transport was lost; reconnecting.
    Reconnecting {
        /// Milliseconds until the next attempt.
        next_attempt_ms: u64,
        /// Input bytes that may not have arrived (spec 6.10).
        unacked_input: u64,
    },
    /// An SSH prompt waits for an answer (askpass; spec 7.2).
    Prompting,
    /// The link ended (detached, session gone, refused); the text says why.
    Closed(String),
}

/// A new layout for the window, already in this process's ids.
#[derive(Debug)]
pub struct LayoutView {
    /// The session's name (sanitised).
    pub name: String,
    /// The layout (built with `SessionLayout::from_doc`).
    pub layout: SessionLayout,
    /// The document's revision.
    pub rev: u64,
    /// Fixed facts per pane, keyed by this process's id (the `pane` field
    /// inside is the wire id).
    pub facts: Vec<(PaneId, PaneFacts)>,
    /// The daemon's wall clock when it built the document (spec 5.7) and
    /// this process's monotonic time of receipt, for tray elapsed times.
    pub daemon_now_ms: u64,
    /// When the document arrived.
    pub received: std::time::Instant,
}

/// Something that happened on a link, for the window to apply on its
/// thread ([`SessionLink::take_updates`]).
#[derive(Debug)]
pub enum SessionUpdate {
    /// A new layout document.
    Layout(Box<LayoutView>),
    /// A pane's mirror is ready: its [`Pane`] is built over the link's
    /// remote source (`PaneSource::owns_geometry() == false`).
    PaneAdded {
        /// This process's id.
        pane: PaneId,
        /// The pane.
        handle: Box<Pane>,
    },
    /// A pane's stream ended.
    PaneGone {
        /// Pane.
        pane: PaneId,
        /// Why.
        reason: GoneReason,
    },
    /// The session size changed (spec 5.4).
    Size {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Policy.
        policy: SizePolicy,
    },
    /// A pane's variable-size data.
    Meta {
        /// Pane.
        pane: PaneId,
        /// Data.
        meta: PaneMetaDoc,
    },
    /// Preview lines of a parked pane (spec 5.7).
    TrayPreview {
        /// Pane.
        pane: PaneId,
        /// Lines, oldest first.
        lines: Vec<String>,
    },
    /// The answer to an intent.
    IntentResult {
        /// The id [`SessionLink::send_intent`] returned.
        id: IntentId,
        /// Outcome.
        outcome: IntentOutcome,
    },
    /// A desktop-channel delivery (spec 14.4): shown through the window's
    /// Phase 3 notification policy.
    Notify(Notification),
    /// An OSC 52 write from a session pane, for the window's clipboard
    /// policy (spec 5.8).
    ClipboardWrite {
        /// Pane.
        pane: PaneId,
        /// Selection.
        kind: ClipboardKind,
        /// Bytes.
        data: Vec<u8>,
    },
    /// An OSC 52 read: prompt, then answer with
    /// [`ClientAnswer::Clipboard`].
    ClipboardRead {
        /// Request id.
        id: u64,
        /// Pane.
        pane: PaneId,
        /// Selection.
        kind: ClipboardKind,
    },
    /// A plugin or grant question: answer with [`ClientAnswer::Confirm`].
    Confirm(ConfirmPrompt),
    /// A displayed event (feature `EVENTS`), its 12.1 JSON.
    Event(String),
    /// The connection state changed.
    Connection(ConnectionState),
    /// The session ended while attached (`Bye{SessionEnded}`), with the
    /// exit code of its last pane to exit when the link saw one (spec 8.4:
    /// `attach` exits with it; a signal `n` counts as `128 + n`). Followed
    /// by [`SessionUpdate::Connection`] with `Closed`.
    Ended {
        /// Exit code.
        code: Option<i32>,
    },
    /// The daemon detached this client (`Bye{Detach}` after its own
    /// detach, or `Bye{Kicked}`: `detach -s`, another client's
    /// `attach -d`); spec 8.4: `attach` exits 0 on detach. Followed by
    /// [`SessionUpdate::Connection`] with `Closed`.
    Detached {
        /// Another client or a control command detached it (`Kicked`).
        by_other: bool,
    },
    /// The answer to [`SessionLink::list_sessions`]: the daemon's sessions
    /// (names sanitised).
    Sessions(Vec<SessionInfo>),
    /// Who is attached to the session now (feature `ROSTER`): the whole
    /// list each time. A link to a daemon without the feature never sends
    /// it.
    Roster(Vec<RosterMember>),
    /// The programs that control the session now (feature `CONTROL`): the
    /// whole list each time, at most [`CONTROLS_MAX`]. Empty when none
    /// does, and empty again after the connection was lost until the
    /// daemon says otherwise.
    Controls(Vec<ControlMember>),
    /// The answer to [`SessionLink::control_kick`]: what became of the
    /// request to disconnect the program `control`.
    ControlKicked {
        /// The id the request named.
        control: u64,
        /// The daemon's answer.
        outcome: KickOutcome,
    },
    /// A plugin channel opened.
    ChannelOpened(ChannelId),
    /// Data on a plugin channel.
    ChannelData {
        /// Channel.
        chan: ChannelId,
        /// Bytes.
        bytes: Vec<u8>,
    },
    /// The answer to [`SessionLink::break_tab`]: the tab left the session
    /// and is a session of its own now (its panes kept running), or why
    /// not (one sanitised sentence).
    TabBroken {
        /// The tab asked about (this process's id).
        tab: TabId,
        /// The new session, or why there is none.
        result: Result<BrokenTab, String>,
    },
    /// A plugin channel closed or was refused.
    ChannelClosed {
        /// Channel.
        chan: ChannelId,
        /// Why, as a type (what the window maps to the plugin's
        /// `ChannelEnd`).
        cause: ChannelCloseCause,
        /// Why, as text for display and logs (sanitised).
        reason: String,
    },
}

/// The session a tab became ([`SessionUpdate::TabBroken`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokenTab {
    /// The new session's id (the daemon's).
    pub session: crabitty_session_proto::ids::SessionId,
    /// Its name (sanitised).
    pub name: String,
}

/// Why a plugin channel ended, as the link knows it (spec 6.12). The
/// daemon's `ChannelClose` reasons, the link itself ending, a refusal
/// and an error naming the channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelCloseCause {
    /// The daemon's plugin closed it (`ChannelClose{Normal}`).
    Normal,
    /// The daemon's plugin stopped (`ChannelClose{PluginGone}`).
    PluginGone,
    /// A channel limit was exceeded (`ChannelClose{Limit}`).
    Limit,
    /// The daemon detached the channel (`ChannelClose{Detached}`).
    Detached,
    /// The link closed, was lost or was never connected: the client is
    /// gone.
    LinkEnded,
    /// The daemon refused to open it (`ChannelRefused`).
    Refused,
    /// The daemon reported an error naming the channel.
    Error,
}

impl ChannelCloseCause {
    /// Why the channel ended, for the plugin's `closed` handler (spec
    /// 6.12): the daemon's `ChannelClose` reasons map one to one; the link
    /// itself ending means the client is gone (`detached`); a refusal is
    /// `refused`; an error naming the channel is `refused` before the
    /// daemon accepted the channel (`opened`), else `normal`.
    pub fn plugin_end(self, opened: bool) -> crate::plugins::ChannelEnd {
        use crate::plugins::ChannelEnd as E;
        match self {
            Self::Normal => E::Normal,
            Self::PluginGone => E::PluginGone,
            Self::Limit => E::Limit,
            Self::Detached | Self::LinkEnded => E::Detached,
            Self::Refused => E::Refused,
            Self::Error if !opened => E::Refused,
            Self::Error => E::Normal,
        }
    }
}

/// The window's answer to a prompt from the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientAnswer {
    /// The answer to [`SessionUpdate::ClipboardRead`]; `None` refused.
    Clipboard {
        /// Request id.
        id: u64,
        /// Clipboard content.
        data: Option<Vec<u8>>,
    },
    /// The answer to [`SessionUpdate::Confirm`].
    Confirm {
        /// Prompt id.
        id: u64,
        /// Choice.
        choice: ConfirmChoice,
    },
}

/// One session attachment as a window sees it (spec 10.1). Implemented by
/// `session_client::AttachedSession` and the tmux adapter. Every method
/// returns at once; results arrive through [`SessionLink::take_updates`]
/// after the link wakes the window with its [`Waker`].
pub trait SessionLink: Send {
    /// What the window shows about this link.
    fn info(&self) -> SessionInfoView;
    /// Sends a layout intent. Ids in it are this process's ids; the link
    /// maps them to wire ids.
    fn send_intent(&self, i: Intent) -> IntentId;
    /// Everything that happened since the last call, in order.
    fn take_updates(&self) -> Vec<SessionUpdate>;
    /// The window's available area for panes in cells, and its cell size
    /// in pixels (spec 5.3); debounced by the caller.
    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16));
    /// The window's presence (spec 12.4).
    fn presence(&self, p: Presence);
    /// Answers a prompt.
    fn answer(&self, a: ClientAnswer);
    /// Follow or independent (spec 5.5).
    fn set_view(&self, v: ViewMode);
    /// Opens a plugin channel (spec 6.12): the GUI side of a daemon
    /// plugin's channel.
    fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String>;
    /// Sends on a plugin channel.
    fn channel_send(&self, c: ChannelId, bytes: Vec<u8>);
    /// Closes a plugin channel this side opened or accepted (the GUI's
    /// plugin closed it); the daemon's plugin is told. No
    /// [`SessionUpdate::ChannelClosed`] follows for it.
    fn close_channel(&self, c: ChannelId) {
        let _ = c;
    }
    /// Detaches; the session lives on. Idempotent.
    fn detach(&self);

    /// Asks for history rows of `pane` older than its mirror holds, when
    /// the view's top row (a row id of the pane's primary screen) comes
    /// near the oldest one held (spec 6.6). Pages arrive in the pane's
    /// engine and wake the window. `view_top_row == 0` keeps fetching
    /// until the daemon's history is complete or the mirror's caps are
    /// full (a search over the whole history, spec 9.6).
    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        let _ = (pane, view_top_row);
    }

    /// Independent view only: the window's own active tab and focused
    /// pane, so the daemon routes input and visibility by them (spec 5.5).
    fn independent_focus(&self, tab: TabId, pane: PaneId) {
        let _ = (tab, pane);
    }

    /// Asks the daemon for its sessions; the answer arrives as
    /// [`SessionUpdate::Sessions`] (spec 9.4 session picker).
    fn list_sessions(&self) {}

    /// Whether this connection may manage the session: end or rename it,
    /// detach its other clients, set its size policy. The daemon's hello
    /// says so, and the daemon refuses these from anybody else; the
    /// window asks so that it does not offer what would be refused. A
    /// link that cannot know says yes.
    fn admin(&self) -> bool {
        true
    }

    /// Asks the daemon to disconnect the program `control` from the
    /// session (`ControlKick`): its connection closes and what a person
    /// allowed it for the session ends. The answer arrives as
    /// [`SessionUpdate::ControlKicked`]. `false`: this link cannot ask,
    /// and no answer follows.
    fn control_kick(&self, control: u64) -> bool {
        let _ = control;
        false
    }
    /// The account whose session this is, when the link reached another
    /// account's sessions on this machine (`attach --of OWNER`): the name
    /// as it was asked for. `None` for one's own sessions.
    fn guest_of(&self) -> Option<String> {
        None
    }

    /// Asks the daemon to make `tab` a session of its own (`BreakTab`):
    /// its panes keep running, and the new session is named as a new
    /// window's would be: `stem` and the first free number (`stem-1`,
    /// else the next free one, which the daemon picks). The answer arrives
    /// as [`SessionUpdate::TabBroken`]. `false`: this link cannot ask (a
    /// daemon without the feature, a read-only or closed link, another
    /// account's session), and no answer follows.
    fn break_tab(&self, tab: TabId, stem: &str) -> bool {
        let _ = (tab, stem);
        false
    }

    /// A reader of the folder `pane`'s program is in, as the background
    /// session service tells it, for the window's record (only a write of
    /// the record reads it, off the window's thread; a read may wait a
    /// short while for the service). Made at once and asks nothing until
    /// read. The default knows no folder: a link to another host, another
    /// account's session, or a service without the request.
    fn folder_probe(&self, pane: PaneId) -> crate::window_registry::FolderProbe {
        let _ = pane;
        crate::window_registry::FolderProbe::none()
    }

    /// A reader of the process id of `pane`'s program, as this machine's
    /// own background session service tells it (a read may wait a short
    /// while for the service): what a layout saved from the window reads
    /// the program in the pane's foreground from, as an ordinary window
    /// reads it from its own pane. The default knows none: a link to
    /// another host, another account's session, or a service without the
    /// request.
    fn pid_probe(&self, pane: PaneId) -> PidProbe {
        let _ = pane;
        PidProbe::none()
    }

    /// The command line `pane` was started with in place of its profile's
    /// program, when this window asked the service for it (a layout file's
    /// `run`); `None` otherwise, and for a pane started any other way.
    fn started_with(&self, pane: PaneId) -> Option<Vec<String>> {
        let _ = pane;
        None
    }

    /// The attached session's id and when the service made it, once the
    /// link knows them: a link to this machine's own service asks the
    /// service once, at the first call after an attach. `None` until then, and always for a link to
    /// another host, another account's session or a tmux session. The
    /// window records it, so that a restore attaches this session again
    /// and no other of the same name.
    fn made(&self) -> Option<crate::window_registry::SessionStamp> {
        None
    }

    /// The ids of this session and its panes in the service that runs
    /// them, and how this link reaches that service, for plugins
    /// (`sessions3.pane-place`). Asked on plugin threads at each question,
    /// so it follows reconnects. The default cannot tell: plugins hear
    /// that the place is not known.
    fn service_place(&self) -> Option<Arc<dyn crate::plugins::ServicePlace>> {
        None
    }
}

/// Reads the process id of a session pane's program
/// ([`SessionLink::pid_probe`]).
#[derive(Clone)]
pub struct PidProbe(Option<Arc<dyn Fn() -> Option<u32> + Send + Sync>>);

impl PidProbe {
    /// A probe that calls `read` at every read.
    pub fn new(read: impl Fn() -> Option<u32> + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(read)))
    }

    /// A probe that never knows one.
    #[must_use]
    pub fn none() -> Self {
        Self(None)
    }

    /// The process id now; `None` when the probe knows none.
    #[must_use]
    pub fn read(&self) -> Option<u32> {
        self.0.as_ref().and_then(|f| f())
    }
}

impl std::fmt::Debug for PidProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "PidProbe(set)"
        } else {
            "PidProbe(none)"
        })
    }
}

/// A new session of the local daemon with every tab and split of a window
/// at once ([`SessionConnector::attach_layout`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutSession {
    /// The tabs, splits and focus, with the window's own ids.
    pub layout: crabitty_session_proto::layout::LayoutDoc,
    /// What each pane runs: `launches[i]` for `layout.panes[i]`.
    pub launches: Vec<Launch>,
    /// The session's name; `None`: the daemon picks one.
    pub name: Option<String>,
    /// A taken name becomes the next free one (`name-2`, …) instead of a
    /// refusal.
    pub free_name: bool,
    /// What each pane shows above its first prompt, `preludes[i]` for
    /// `layout.panes[i]` (empty, or shorter than the panes: nothing): a
    /// restored window's kept text and its lines about a program that is
    /// not started again or a folder that is gone, as text and colours.
    pub preludes: Vec<Vec<u8>>,
    /// A prelude holds kept text, which must not be lost: a service that
    /// cannot show it is not asked, and the window stays an ordinary one.
    pub kept_text: bool,
}

/// One tab of one pane at `cols` × `rows`, as a layout document for a new
/// session made with `NewSessionLayout` (the window's first pane; its ids
/// are 1). `profile` is the pane's, for the document's facts only: what
/// runs is the launch sent beside it.
#[must_use]
pub fn one_pane_layout(
    cols: u16,
    rows: u16,
    profile: Option<String>,
) -> crabitty_session_proto::layout::LayoutDoc {
    use crabitty_session_proto::ids as wire;
    use crabitty_session_proto::layout::{LayoutDoc, Node, Progress, TabDoc};
    let pane = wire::PaneId(1);
    let tab = wire::TabId(1);
    LayoutDoc {
        rev: 0,
        daemon_now_ms: 0,
        session: wire::SessionId(0),
        name: "window".into(),
        cols: cols.clamp(1, 4096),
        rows: rows.clamp(1, 4096),
        policy: SizePolicy::default(),
        tabs: vec![TabDoc {
            id: tab,
            name: None,
            root: Node::Leaf(pane),
            focused: pane,
            zoomed: None,
            history: vec![pane],
            bell: false,
            activity: false,
            progress: Progress::default(),
        }],
        active_tab: tab,
        tray: Vec::new(),
        panes: vec![PaneFacts {
            pane,
            instance: wire::Instance(1),
            profile,
            program: String::new(),
            integrated: false,
            exited: None,
            command_since_ms: None,
            program_running: None,
            monitor_activity: false,
            monitor_silence_s: 0,
        }],
    }
}

/// What to attach to (spec 8.1, 10.1, 11.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachTarget {
    /// The local daemon.
    Local {
        /// Session name or prefix; `None`: the most recent. With `new`, a
        /// name ending in `-` is a stem: the connector appends `1`, `2`,
        /// ... until the daemon takes one (spec 10.2).
        session: Option<String>,
        /// Create it (with this name, if given).
        new: bool,
        /// A new session's first pane (profile, directory, program);
        /// `None`: the default profile.
        launch: Option<Launch>,
    },
    /// A remote daemon over SSH stdio.
    Ssh {
        /// SSH alias (validated as in spec 7.2).
        alias: String,
        /// Session name or prefix, as for `Local`.
        session: Option<String>,
        /// Create it.
        new: bool,
        /// A new session's first pane, as for `Local`.
        launch: Option<Launch>,
    },
    /// A paired daemon reached through the local daemon's `Dial`
    /// (supporter-services 6.5, 15 "Connect", 16 `attach -D`).
    Paired {
        /// The route and the pinned daemon key (a broker target with an
        /// empty ticket uses the one the local daemon stored at pairing).
        target: crabitty_session_proto::msg::DialTarget,
        /// The daemon's name as the known-daemons file has it (shown).
        name: String,
        /// Session name or prefix, as for `Local`.
        session: Option<String>,
        /// Create it.
        new: bool,
        /// A new session's first pane, as for `Local`.
        launch: Option<Launch>,
    },
    /// A paired daemon named by its name or key id (32 hex digits) in the
    /// local daemon's known-daemons file (`attach -D NAME --window`, the
    /// session picker): the connector asks the local daemon for the list
    /// (`KnownDaemons`) and dials it as [`AttachTarget::Paired`].
    PairedByName {
        /// The daemon's name or key id.
        daemon: String,
        /// How to reach it (`None`: direct when it has an endpoint).
        via: Option<crate::launch::PairedVia>,
        /// Session name or prefix, as for `Local`.
        session: Option<String>,
        /// Create it.
        new: bool,
        /// A new session's first pane, as for `Local`.
        launch: Option<Launch>,
    },
    /// A tmux server through control mode (spec 11.1).
    Tmux {
        /// SSH alias; `None`: this host.
        alias: Option<String>,
        /// tmux session; `None`: tmux's default.
        session: Option<String>,
    },
    /// A session another account of this machine shares with this one,
    /// through that account's shared socket (`attach --of OWNER --window`,
    /// the session picker's "Sessions of another account…"). Never a new
    /// session; no daemon is started, this account's own included.
    Guest {
        /// The account as it was asked for: a name, or `#` and a uid.
        owner: String,
        /// Session name or prefix, among the ones the account shares with
        /// this one; `None`: the most recent of those.
        session: Option<String>,
    },
}

/// Why a connector without the overview refuses
/// ([`SessionConnector::overview`]'s default).
pub const OVERVIEW_UNAVAILABLE: &str = "Sessions are not available in this build";

/// What the overview says when the local daemon does not run: it is never
/// started for the overview.
pub const OVERVIEW_NOT_RUNNING: &str = "The background session service is not running.";

/// Which daemon an overview link reaches: the session picker's daemons.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OverviewTarget {
    /// This machine's daemon of this account (never started for it).
    Local,
    /// A host over SSH: its alias.
    Ssh(String),
    /// A paired daemon through the local daemon's `Dial`.
    Paired {
        /// Its key id (32 hex digits) or name, as
        /// [`AttachTarget::PairedByName`] takes it.
        sel: String,
        /// How it is reached.
        via: Option<crate::launch::PairedVia>,
        /// Its name, shown.
        name: String,
    },
    /// Another account of this machine through its shared socket: the
    /// account as typed (a name, or `#` and a uid).
    Account(String),
}

/// A daemon's answer to [`OverviewLink::ask_tree`]. Every string in it is
/// cleaned by the link (control and bidirectional characters removed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverviewTree {
    /// Its sessions with their tabs, panes and parked panes; `truncated`:
    /// the daemon left parts out to fit.
    Tree {
        /// The sessions.
        sessions: Vec<crabitty_session_proto::overview::TreeSession>,
        /// Parts were left out.
        truncated: bool,
    },
    /// A daemon without the overview: its session list only.
    Flat(Vec<SessionInfo>),
}

/// A daemon's answer to [`OverviewLink::ask_peek`]: the pane's visible
/// screens as a terminal for display only (it parses nothing, answers
/// nothing and refuses the clipboard).
pub struct OverviewPeek {
    /// The pane's columns.
    pub cols: u16,
    /// The pane's rows.
    pub rows: u16,
    /// The screen.
    pub terminal: Box<crabitty_vt_core::Terminal>,
}

impl std::fmt::Debug for OverviewPeek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The screen may hold anything a program printed.
        f.debug_struct("OverviewPeek")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

/// One answer of an [`OverviewLink`]. A failure is one cleaned sentence.
#[derive(Debug)]
pub enum OverviewAnswer {
    /// The tree, or why there is none.
    Tree(Result<OverviewTree, String>),
    /// A peek of `pane` of `session`, or why there is none.
    Peek {
        /// The session asked about.
        session: crabitty_session_proto::ids::SessionId,
        /// The pane asked about (the daemon's id).
        pane: crabitty_session_proto::ids::PaneId,
        /// The screen, or why there is none.
        result: Result<OverviewPeek, String>,
    },
}

/// The overview's link to one daemon ([`SessionConnector::overview`]).
/// Every call returns at once; answers arrive in order through
/// [`OverviewLink::take_answers`] after the link woke the window. A newer
/// request of a kind replaces one of that kind that has not been sent yet.
/// Dropping the link ends it (the connection closes with the last link to
/// its daemon).
pub trait OverviewLink: Send {
    /// Asks for the tree of the daemon's sessions (`dormant`: dormant
    /// sessions too, where the connection may see them).
    fn ask_tree(&mut self, dormant: bool);
    /// Asks for the visible screens of `pane` of `session`.
    fn ask_peek(
        &mut self,
        session: crabitty_session_proto::ids::SessionId,
        pane: crabitty_session_proto::ids::PaneId,
    );
    /// The answers since the last call, oldest first.
    fn take_answers(&mut self) -> Vec<OverviewAnswer>;
}

/// Creates links (spec 3.1); made by the GUI executable and handed to the
/// core at start.
pub trait SessionConnector: Send + Sync {
    /// Lists a host's sessions (`None`: the local daemon, never started for
    /// a list).
    fn list(&self, host: Option<&str>) -> Result<Vec<SessionInfo>, String>;
    /// Lists the local daemon's sessions and starts the daemon when it
    /// does not run, as an attach does (a restore asks this before it
    /// attaches the session windows it brings back). A connector that
    /// cannot start a daemon lists as [`list`](Self::list) does.
    fn list_starting(&self) -> Result<Vec<SessionInfo>, String> {
        self.list(None)
    }
    /// The daemons this desktop paired with, from the local daemon
    /// (`KnownDaemons`; supporter-services 6.5, 15 "Connect"); empty when
    /// the local daemon does not run (never started for it). Desktop only:
    /// the entry type lives in the window's session picker.
    #[cfg(feature = "desktop")]
    fn known_daemons(&self) -> Result<Vec<crate::window::session_picker::KnownDaemon>, String> {
        Ok(Vec::new())
    }
    /// Lists a paired daemon's sessions through the local daemon's `Dial`
    /// (`daemon`: its name or key id, as [`AttachTarget::PairedByName`]).
    fn list_paired(
        &self,
        daemon: &str,
        via: Option<crate::launch::PairedVia>,
    ) -> Result<Vec<SessionInfo>, String> {
        let _ = (daemon, via);
        Err("paired hosts are not available in this build".into())
    }
    /// Lists the sessions the account `owner` (a name, or `#N`) shares with
    /// this one, through its shared socket (session sharing). Every
    /// failure before the daemon answers is one sentence that tells no
    /// more (whether it shares at all, runs at all).
    fn list_of(&self, owner: &str) -> Result<Vec<SessionInfo>, String> {
        let _ = owner;
        Err("sessions of another account are not available in this build".into())
    }
    /// A link for the overview to one daemon (`target`): the tree of its
    /// sessions and peeks at its panes, on an unattached connection of its
    /// own. Returns at once; answers wake `waker`. `Err` is a refusal that
    /// needs no connection (a bad alias, a connector without the overview:
    /// the default). The local daemon is never started for it.
    fn overview(
        &self,
        target: OverviewTarget,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn OverviewLink>, String> {
        let _ = (target, waker);
        Err(OVERVIEW_UNAVAILABLE.into())
    }
    /// Ends idle detached sessions on a host's daemon (`None`: the local
    /// one, never started for it): `KillIdleSession` for each, in order.
    /// The daemon checks each again when it ends it; per session, `Err` is
    /// why it was kept, in the daemon's words (remote-sessions spec 27.5).
    fn kill_idle(
        &self,
        host: Option<&str>,
        sessions: &[crabitty_session_proto::ids::SessionId],
    ) -> Result<Vec<Result<(), String>>, String> {
        let _ = (host, sessions);
        Err("ending sessions is not available in this build".into())
    }
    /// Attaches. Returns at once with a link in the `Connecting` state, or
    /// an error that needs no network to find (a bad alias).
    fn attach(
        &self,
        t: AttachTarget,
        role: Role,
        view: ViewMode,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String>;
    /// Makes a new session of the local daemon from a whole layout (a
    /// restored window, a layout file's window: `NewSessionLayout`) and
    /// attaches to it read-write, following. Returns at once with a link
    /// in the `Connecting` state, as [`attach`](Self::attach) does; a
    /// daemon that cannot make it closes the link with the reason.
    /// Default: refused (a connector without it).
    fn attach_layout(
        &self,
        session: LayoutSession,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn SessionLink>, String> {
        let _ = (session, waker);
        Err("sessions made from a layout are not available in this build".into())
    }
    /// Opens channel `name` of the daemon plugin `plugin` on a connection
    /// that attaches no session (`channels3.open-host`), to the local
    /// daemon (`None`, never started for it) or to the host with this SSH
    /// alias (reached as [`list`](Self::list) reaches it, which may start
    /// the daemon there). Returns at once; the outcome arrives as the link's updates
    /// after `waker` wakes. `Err` is a refusal that needs no connection (a
    /// bad alias). Default: refused (a connector without such channels).
    fn open_channel(
        &self,
        host: Option<&str>,
        plugin: &str,
        name: &str,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn ChannelLink>, String> {
        let _ = (host, plugin, name, waker);
        Err("channels to a host are not available in this build".into())
    }
}

/// What happened on a [`ChannelLink`], in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelUpdate {
    /// The daemon accepted the channel.
    Opened,
    /// A message from the daemon's plugin (untrusted).
    Data(Vec<u8>),
    /// The channel ended or was never opened. Nothing follows.
    Closed {
        /// Why, as a type (mapped to the plugin's `ChannelEnd` as an
        /// attached channel's).
        cause: ChannelCloseCause,
        /// Why, as one cleaned sentence for the plugin's log.
        reason: String,
    },
}

/// One plugin channel on a connection without an attached session
/// ([`SessionConnector::open_channel`]). Every method returns at once.
pub trait ChannelLink: Send {
    /// Everything that happened since the last call, in order.
    fn take_updates(&self) -> Vec<ChannelUpdate>;
    /// Sends one message (at most 64 KiB; dropped before `Opened` and
    /// after `Closed`).
    fn send(&self, bytes: Vec<u8>);
    /// Closes the channel; the daemon's plugin is told. No
    /// [`ChannelUpdate::Closed`] follows. Dropping the link closes it too.
    fn close(&self);
}

/// An event a local (direct-PTY) pane raised (spec 12.2, 12.3), for the GUI
/// executable's `notify` crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalEvent {
    /// What happened.
    pub kind: LocalEventKind,
    /// Window.
    pub window: WindowId,
    /// Tab, if the pane is in one.
    pub tab: Option<TabId>,
    /// Pane.
    pub pane: PaneId,
    /// Tab title (untrusted).
    pub tab_title: String,
    /// Pane title (untrusted).
    pub pane_title: String,
    /// Working directory (OSC 7; untrusted).
    pub cwd: Option<String>,
    /// The pane is parked.
    pub parked: bool,
}

/// The event types a local pane raises (spec 12.2; `session.*`,
/// `client.*`, `transport.*` and `host.*` are never local).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalEventKind {
    /// `pane.exited`.
    PaneExited {
        /// Exit code.
        exit_code: Option<i32>,
        /// Signal.
        signal: Option<i32>,
    },
    /// `command.finished` (the sink applies `notify.long_command`).
    CommandFinished {
        /// Exit code.
        exit_code: Option<i32>,
        /// Duration.
        duration_ms: u64,
        /// Command text, when known (sent only by rules that ask).
        command: Option<String>,
    },
    /// `output.matched`: a completed output line (SGR stripped, at most
    /// 4 KiB) for the sink's triggers.
    OutputLine(String),
    /// `activity`.
    Activity {
        /// Quiet period before it.
        quiet_ms: u64,
    },
    /// `silence`.
    Silence {
        /// Seconds.
        seconds: u32,
    },
    /// `bell`.
    Bell,
    /// `osc.notify`.
    OscNotify {
        /// Title (untrusted).
        title: String,
        /// Body (untrusted).
        body: String,
    },
    /// `plugin:<id>/<name>` from a GUI plugin.
    Plugin {
        /// Plugin id.
        plugin: String,
        /// Event name.
        name: String,
        /// Data as JSON (at most 4 KiB, untrusted).
        data_json: String,
    },
}

/// Receives local panes' events and the window's presence (spec 12.3);
/// implemented by the GUI executable with the `notify` crate (WP-GUIN).
pub trait LocalEventSink: Send + Sync {
    /// An event.
    fn raise(&self, e: LocalEvent);
    /// The window's presence (rule facts for local panes).
    fn presence(&self, p: Presence);
}

/// Giving a plain window's running programs to the local session daemon
/// (window hand-over): the calls the window makes, carried out by the GUI
/// executable. The window drives the transaction; an implementation only
/// moves messages and what names each program (Unix: descriptors;
/// Windows: a claim on the pane's host). Linux, macOS and Windows.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod handover {
    use std::sync::Arc;
    use std::time::Duration;

    use crabitty_pty::WinSize;
    use crabitty_session_proto::layout::LayoutDoc;
    use crabitty_vt_core::EngineParams;
    use crabitty_vt_core::snapshot::SavedState;

    use super::SessionLink;
    use crate::pane::gated::Quiet;
    use crate::{PaneLaunch, Waker};

    /// Why the daemon refused before anything was sent.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Refusal {
        /// A session of that name exists.
        NameTaken,
        /// The window is larger than the daemon's limits.
        Limits,
        /// The daemon is busy with another hand-over or an upgrade.
        Busy,
        /// The two sides do not speak the same version.
        Version,
        /// Anything else.
        Other,
    }

    /// A failed step. Every text is a plain sentence fit for a banner.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum HandoverError {
        /// Hand-over is not possible here (no daemon that takes windows).
        Unsupported(String),
        /// The daemon refused; it holds nothing.
        Refused {
            /// Why.
            reason: Refusal,
            /// The daemon's words.
            text: String,
        },
        /// The daemon said it failed; it holds nothing.
        Failed(String),
        /// The connection failed. After [`HandoverChannel::end`] this means
        /// the outcome is not known.
        Channel(String),
    }

    impl HandoverError {
        /// The sentence to show.
        #[must_use]
        pub fn text(&self) -> &str {
            match self {
                Self::Unsupported(t) | Self::Failed(t) | Self::Channel(t) => t,
                Self::Refused { text, .. } => text,
            }
        }
    }

    /// What the window asks the daemon to reserve.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Reserve {
        /// The session's name.
        pub name: String,
        /// The session's size in cells.
        pub cols: u16,
        /// See `cols`.
        pub rows: u16,
        /// Tabs.
        pub tabs: u32,
        /// Panes in tabs.
        pub panes: u32,
        /// Parked panes.
        pub parked: u32,
        /// A taken name is replaced by the daemon with the first free one
        /// after it (`name-2`, …), as a new window's session is named;
        /// without it the daemon refuses a taken name.
        pub free_name: bool,
    }

    /// The ids the daemon reserved: `tabs` tab ids and `panes + parked`
    /// pane ids.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Reserved {
        /// The session.
        pub session: u64,
        /// One per tab.
        pub tab_ids: Vec<u64>,
        /// One per pane, parked panes included.
        pub pane_ids: Vec<u64>,
        /// The name the daemon held when it chose one (`free_name`);
        /// `None`: the name asked for.
        pub name: Option<String>,
    }

    /// What a pane was started with, for the daemon's records.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PaneStart {
        /// The reserved pane id.
        pub pane: u64,
        /// Its profile.
        pub profile: Option<String>,
        /// Program and arguments (empty: the profile's own).
        pub argv: Vec<String>,
        /// Its folder.
        pub cwd: Option<String>,
        /// Its title.
        pub title: String,
    }

    /// One quiesced pane as it is sent.
    #[derive(Debug)]
    pub struct PaneOffer<'a> {
        /// The reserved session.
        pub session: u64,
        /// The reserved pane id.
        pub pane: u64,
        /// The PTY's size.
        pub size: WinSize,
        /// How the pane was started.
        pub launch: &'a PaneLaunch,
        /// Unwritten input and what names the program for the daemon.
        pub quiet: &'a Quiet,
        /// The engine's state with its whole history.
        pub state: &'a SavedState,
        /// The engine's parameters.
        pub params: &'a EngineParams,
        /// The stream position the state reflects.
        pub seq: u64,
    }

    /// The daemon runs the session.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Bound {
        /// The session.
        pub session: u64,
        /// Panes the daemon could not start and has let go without a
        /// signal: they stay the window's.
        pub not_started: Vec<u64>,
    }

    /// The answer to a question about a hand-over whose end was not heard.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Query {
        /// The daemon runs the session.
        Bound(Bound),
        /// The daemon has no such session: it holds nothing.
        Unknown,
    }

    /// One hand-over connection, used by one thread that is not the UI
    /// thread: every call may block.
    pub trait HandoverChannel: Send {
        /// Reserves the name and the ids.
        fn reserve(&mut self, r: &Reserve) -> Result<Reserved, HandoverError>;
        /// Sends the layout with the reserved ids and the panes' facts.
        fn send_session(
            &mut self,
            doc: LayoutDoc,
            facts: Vec<PaneStart>,
        ) -> Result<(), HandoverError>;
        /// Sends one pane with its descriptors.
        fn send_pane(&mut self, p: &PaneOffer<'_>) -> Result<(), HandoverError>;
        /// Ends the transfer and waits for the daemon's answer. From this
        /// call on the window cannot take the transfer back.
        fn end(&mut self) -> Result<Bound, HandoverError>;
        /// Tells the daemon the window gave up (before
        /// [`HandoverChannel::end`]): the daemon lets everything go
        /// without a signal.
        fn abandon(&mut self, why: &str);
        /// Asks on a new connection whether the daemon runs `session`.
        /// Only an answer decides: an error of any kind leaves the
        /// question open.
        fn query(&mut self, session: u64) -> Result<Query, HandoverError>;
        /// Waits at most `wait` for the daemon's process (as it was when
        /// this channel connected) to end; whether it has ended.
        fn daemon_exited(&mut self, wait: Duration) -> bool;
    }

    /// Makes hand-over connections; installed by the GUI executable
    /// ([`crate::instance::set_handover_connector`]).
    pub trait HandoverConnector: Send + Sync {
        /// Connects to the local daemon's hand-over endpoint, starting the
        /// daemon when it does not run.
        fn connect(&self) -> Result<Box<dyn HandoverChannel>, HandoverError>;
        /// Attaches to the local session `name`, read-write and following
        /// (the window binds to the session it has just made).
        fn attach(&self, name: &str, waker: Arc<dyn Waker>)
        -> Result<Box<dyn SessionLink>, String>;
    }
}
