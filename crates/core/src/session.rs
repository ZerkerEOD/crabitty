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
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    ClipboardKind, ConfirmChoice, ConfirmPrompt, GoneReason, Notification,
};

use crate::layout::{PaneId, TabId, WindowId};
use crate::session_layout::SessionLayout;
use crate::{Pane, Waker};

/// The figures crate, whose types a subscription ([`StatsSpec::what`]) and
/// a sample ([`HostFigures::sample`]) are in.
pub use crabitty_hoststat as hoststat;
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

/// This account's own session daemon on this machine, as a link last heard
/// it ([`SessionLink::local_daemon`]): its greeting, and whether it could
/// read the config file. The texts are the daemon's, cleaned by the link;
/// a window shows them as text and nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDaemon {
    /// Random per daemon life: another value is another start of the
    /// daemon.
    pub epoch: u64,
    /// Its build stamp (`crabitty_brand::VERSION_TEXT` of its build; a
    /// package version alone from a daemon built before the stamp), for
    /// `crabitty_brand::compare_builds`. At most 64 bytes.
    pub version: String,
    /// Why it does not run with what the config file says (one sentence),
    /// as it last said; `None` when it does, before it answered, and from
    /// a daemon too old to say.
    pub config_problem: Option<String>,
}

/// What a window says when its connector cannot update the session daemon
/// ([`SessionConnector::update_daemon`]'s default).
pub const UPDATE_UNAVAILABLE: &str = "The session daemon cannot be updated from this window.";

/// What a window says when the session program is not where this program
/// looks for it, so the update cannot run.
pub const UPDATE_NO_PROGRAM: &str = "The session program was not found beside this program, so \
                                     the session daemon cannot be updated from this window.";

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
    /// The answer to [`SessionLink::move_in`] or [`SessionLink::break_pane`]
    /// (feature `MOVE_IN`): what the call numbered `call` came to. The ids
    /// in a `Done` are the daemon's (as the overview names sessions, tabs
    /// and panes); texts are cleaned. Every call that returned `Ok` gets
    /// exactly one: a call the link could not send, or whose connection
    /// was lost before the answer, gets a `Refused` that says so.
    MovedIn {
        /// The number the call returned.
        call: u32,
        /// What it came to.
        outcome: MoveOutcome,
    },
    /// The attached session was brought into another session of the same
    /// daemon and went away (feature `MOVE_IN`); `Ended` and a closed
    /// connection follow.
    Merged {
        /// The session that holds its tabs and panes now (the daemon's
        /// id).
        into: crabitty_session_proto::ids::SessionId,
        /// Its name (cleaned).
        into_name: String,
    },
    /// Another client asked the daemon to bring this window to the front
    /// (feature `SHOWN`, after [`SessionLink::client_place`] said it can
    /// be raised).
    RaiseAsked {
        /// The asking window's activation token (1 to 256 bytes of
        /// printable ASCII), for the desktop; `None` without one or when the
        /// daemon sent one that is not.
        token: Option<ActivationToken>,
        /// The tab and pane to show, in this process's ids; `None` when not
        /// asked or not in this session.
        focus: Option<(TabId, PaneId)>,
    },
    /// A sample of the figures of the session's machine (feature
    /// `HOST_STATS`, after [`SessionLink::stats_subscribe`]).
    HostStats(Box<HostFigures>),
}

/// A desktop's activation token as another client passed it on
/// ([`SessionUpdate::RaiseAsked`]): 1 to 256 bytes of printable ASCII, the
/// desktop's to interpret. Left out of `Debug` output.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ActivationToken(pub String);

impl std::fmt::Debug for ActivationToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActivationToken(..)")
    }
}

/// Why a call that needs a feature the daemon negotiates was not sent
/// ([`SessionLink::move_in`], [`SessionLink::break_pane`],
/// [`SessionLink::client_place`], [`SessionLink::stats_subscribe`],
/// [`OverviewLink::raise_view`]). Nothing was sent and no answer follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallRefused {
    /// The link cannot ask: the daemon is older and did not offer the
    /// feature, the session is another account's (where the feature is
    /// never offered), or the link is of a kind that has no such call (a
    /// tmux session).
    Unsupported,
    /// The link is not connected: not yet, or no more.
    NotConnected,
}

/// Which figures of the session's machine a window or the terminal client
/// asks its daemon for ([`SessionLink::stats_subscribe`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct StatsSpec {
    /// The period in milliseconds (the daemon keeps it within 1 s to 60 s).
    pub every_ms: u32,
    /// The figures besides disks.
    pub what: crabitty_hoststat::What,
    /// Folders on the daemon's machine whose disks to report, at most 4;
    /// none goes to another account's daemon.
    pub disks: Vec<String>,
    /// Names of commands the daemon's machine defines in its own
    /// configuration, at most 8; none goes to another account's daemon.
    pub commands: Vec<String>,
}

impl StatsSpec {
    /// The spec as it is sent: the period clamped, disks that may not
    /// travel and those after the fourth left out, command names that are
    /// not names and those after the eighth left out (duplicates too), and
    /// no disk and no command at all for another account's daemon
    /// (`guest`).
    #[must_use]
    pub fn cleaned(&self, guest: bool) -> Self {
        use crabitty_session_proto::host_stats as hs;
        let mut disks: Vec<String> = Vec::new();
        let mut commands: Vec<String> = Vec::new();
        if !guest {
            for d in self.disks.iter().filter(|d| hs::disk_path_ok(d)) {
                if disks.len() < hs::STATS_DISKS_MAX && !disks.contains(d) {
                    disks.push(d.clone());
                }
            }
            for c in self.commands.iter().filter(|c| hs::command_name_ok(c)) {
                if commands.len() < hs::STATS_COMMANDS_MAX && !commands.contains(c) {
                    commands.push(c.clone());
                }
            }
        }
        Self {
            every_ms: hs::clamp_every(self.every_ms),
            what: self.what,
            disks,
            commands,
        }
    }

    /// `StatsSubscribe.what` for this spec: one bit per figure, and the disk
    /// bit when it names a disk.
    #[must_use]
    pub fn what_bits(&self) -> u32 {
        use crabitty_session_proto::host_stats as hs;
        let w = self.what;
        [
            (w.cpu, hs::STATS_CPU),
            (w.load, hs::STATS_LOAD),
            (w.memory, hs::STATS_MEM),
            (!self.disks.is_empty(), hs::STATS_DISK),
            (w.battery, hs::STATS_BATTERY),
            (w.uptime, hs::STATS_UPTIME),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |bits, (_, b)| bits | b)
    }

    /// The `StatsSubscribe` request of this spec, cleaned as
    /// [`StatsSpec::cleaned`] cleans it.
    #[must_use]
    pub fn request(&self, guest: bool) -> crabitty_session_proto::msg::ControlMsg {
        let s = self.cleaned(guest);
        crabitty_session_proto::msg::ControlMsg::StatsSubscribe {
            every_ms: s.every_ms,
            what: s.what_bits(),
            disks: s.disks,
            commands: s.commands,
        }
    }
}

/// One sample of the figures of a session's machine as a window or the
/// terminal client uses it ([`SessionUpdate::HostStats`]): the figures in
/// the figures crate's own types, as the local sampler gives them, so that
/// a status bar reads one type whichever machine it shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HostFigures {
    /// When the daemon took it, its wall clock in milliseconds since the
    /// Unix epoch.
    pub at_ms: u64,
    /// The figures. Each disk of the subscription has an entry, in the
    /// order of the subscription, with its space `None` when the daemon
    /// sent none for it.
    pub sample: crabitty_hoststat::Sample,
    /// Each command of the subscription the daemon's machine defines, by
    /// name, with the first line of its last output (cleaned again here).
    pub commands: Vec<(String, String)>,
}

/// The conversion between the figures as the protocol carries them
/// (`HostSample`) and as the figures crate reads them
/// ([`crabitty_hoststat::Sample`]), both ways. It lives here because this
/// module is the one place that knows both: the session client calls
/// [`host_figures`] for every sample it receives, and the daemon (which
/// links this crate) can call [`host_sample`] for every sample it sends.
///
/// The one difference: the figures crate knows a battery that is on mains
/// power and neither full nor filling (`NotCharging`, a charge limit); the
/// protocol does not. It travels as `Unknown`, which a bar shows as no
/// state, rather than as `Full`, which would be untrue at 80 percent; the
/// daemon sends it the same way.
pub mod figures {
    use crabitty_hoststat::{Battery, BatteryState, Disk, Load, Sample, Space};
    use crabitty_session_proto::host_stats::{
        self as hs, Battery as WireBattery, BatteryState as WireState, DiskStat, HostSample,
    };

    use super::HostFigures;

    /// The protocol's battery state of the figures crate's.
    #[must_use]
    pub fn state_to_wire(s: BatteryState) -> WireState {
        match s {
            BatteryState::Charging => WireState::Charging,
            BatteryState::Discharging => WireState::Discharging,
            BatteryState::Full => WireState::Full,
            BatteryState::NotCharging | BatteryState::Unknown => WireState::Unknown,
        }
    }

    /// The figures crate's battery state of the protocol's.
    #[must_use]
    pub fn state_from_wire(s: WireState) -> BatteryState {
        match s {
            WireState::Charging => BatteryState::Charging,
            WireState::Discharging => BatteryState::Discharging,
            WireState::Full => BatteryState::Full,
            WireState::Unknown => BatteryState::Unknown,
        }
    }

    /// A received sample in the figures crate's types. `disks` are the
    /// folders of the subscription as it was sent: a disk the sample names
    /// by its place in that list gets that folder; a place outside it is
    /// dropped. Memory and swap need both their numbers, and swap of no
    /// size is none (the machine has none). Every number is kept within
    /// its range again and every command name and output cleaned again:
    /// the daemon is another machine's.
    #[must_use]
    pub fn host_figures(s: &HostSample, disks: &[String]) -> HostFigures {
        let space = |total: Option<u64>, free: Option<u64>| Some(Space::new(total?, free?));
        let disks = disks
            .iter()
            .enumerate()
            .map(|(i, path)| Disk {
                path: std::path::PathBuf::from(path),
                space: s
                    .disks
                    .iter()
                    .find(|d| usize::from(d.index) == i)
                    .and_then(|d| space(d.total, d.free)),
            })
            .collect();
        let sample = Sample {
            cpu_permille: s.cpu_permille.map(|p| p.min(1000)),
            load: s
                .load_x100
                .map(|[one, five, fifteen]| Load { one, five, fifteen }),
            memory: space(s.mem_total, s.mem_avail),
            swap: space(s.swap_total, s.swap_free).filter(|sw| sw.total > 0),
            disks,
            battery: s.battery.map(|b| Battery {
                percent: b.percent.min(100),
                state: state_from_wire(b.state),
            }),
            uptime_secs: s.uptime_s,
        };
        let commands = s
            .commands
            .iter()
            .filter(|(name, _)| hs::command_name_ok(name))
            .take(hs::STATS_COMMANDS_MAX)
            .map(|(name, out)| (name.clone(), hs::command_output(out)))
            .collect();
        HostFigures {
            at_ms: s.at_ms,
            sample,
            commands,
        }
    }

    /// A sample to send, taken at `at_ms` (the daemon's wall clock) with
    /// the outputs of `commands`: each disk of `s` is named by its place in
    /// `s.disks` (the subscription's order), at most four; a disk that
    /// could not be read has no numbers. Commands are kept to the eighth,
    /// with names that are names and outputs cleaned.
    #[must_use]
    pub fn host_sample(s: &Sample, at_ms: u64, commands: &[(String, String)]) -> HostSample {
        HostSample {
            at_ms,
            cpu_permille: s.cpu_permille.map(|p| p.min(1000)),
            load_x100: s.load.map(|l| [l.one, l.five, l.fifteen]),
            mem_total: s.memory.map(|m| m.total),
            mem_avail: s.memory.map(|m| m.free),
            swap_total: s.swap.map(|m| m.total),
            swap_free: s.swap.map(|m| m.free),
            disks: s
                .disks
                .iter()
                .take(hs::STATS_DISKS_MAX)
                .enumerate()
                .map(|(i, d)| DiskStat {
                    index: u8::try_from(i).unwrap_or(u8::MAX),
                    free: d.space.map(|sp| sp.free),
                    total: d.space.map(|sp| sp.total),
                })
                .collect(),
            battery: s.battery.map(|b| WireBattery {
                percent: b.percent.min(100),
                state: state_to_wire(b.state),
            }),
            uptime_s: s.uptime_secs,
            commands: commands
                .iter()
                .filter(|(name, _)| hs::command_name_ok(name))
                .take(hs::STATS_COMMANDS_MAX)
                .map(|(name, out)| (name.clone(), hs::command_output(out)))
                .collect(),
        }
    }
}

/// This process's tag in `ClientPlace` (feature `SHOWN`): 16 random bytes
/// chosen once for the life of the process, the same for every window and
/// link of it, so that the overview can tell its own views from those of
/// another process. Without a random source (never on a supported system)
/// the tag is a hash of the process id and the time it was first asked
/// for, which still differs between processes.
#[must_use]
pub fn process_tag() -> [u8; crabitty_session_proto::shown::PROCESS_TAG_LEN] {
    use crabitty_session_proto::shown::PROCESS_TAG_LEN;
    static TAG: std::sync::OnceLock<[u8; PROCESS_TAG_LEN]> = std::sync::OnceLock::new();
    *TAG.get_or_init(|| {
        let mut t = [0u8; PROCESS_TAG_LEN];
        if getrandom::getrandom(&mut t).is_ok() && t != [0u8; PROCESS_TAG_LEN] {
            return t;
        }
        use sha2::Digest as _;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut h = sha2::Sha256::new();
        h.update(std::process::id().to_le_bytes());
        h.update(nanos.to_le_bytes());
        let d = h.finalize();
        t.copy_from_slice(&d[..PROCESS_TAG_LEN]);
        t
    })
}

/// One session of a host as the question asked when a window closes shows
/// it ([`SessionConnector::session_summaries`]). Every string in it is
/// cleaned by the connector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    /// Its entry as the daemon lists it: id, name, attached clients
    /// (`clients`), whether a program other than a shell runs
    /// (`running`), whether it is a tmux session.
    pub info: SessionInfo,
    /// The names of the programs other than a shell that run in its panes,
    /// as the daemon knows them, each once, in the order of its panes;
    /// empty when none runs, and from a daemon without the overview (which
    /// says only `info.running`).
    pub programs: Vec<String>,
    /// Who shows it (feature `SHOWN`): every view of it, this window's own
    /// included (its `process` is [`process_tag`]); `None` from a daemon
    /// without the feature.
    pub views: Option<Vec<crabitty_session_proto::shown::ShownView>>,
}

impl SessionSummary {
    /// The summary of a listed session, without programs or views.
    #[must_use]
    pub fn from_info(info: SessionInfo) -> Self {
        Self {
            info,
            programs: Vec::new(),
            views: None,
        }
    }

    /// The kinds of client that show it, each once, in the order of their
    /// views (connected views only); `None` from a daemon without `SHOWN`.
    #[must_use]
    pub fn kinds(&self) -> Option<Vec<crabitty_session_proto::msg::ClientKind>> {
        let views = self.views.as_ref()?;
        let mut out = Vec::new();
        for v in views.iter().filter(|v| v.connected) {
            if !out.contains(&v.kind) {
                out.push(v.kind);
            }
        }
        Some(out)
    }
}

/// What [`SessionConnector::kill_all`] did on one host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndAll {
    /// The sessions that ended (those that had ended already by the time
    /// they were asked about too).
    pub ended: Vec<SessionInfo>,
    /// The sessions that were kept, each with the daemon's reason (cleaned)
    /// or why it could not be asked.
    pub refused: Vec<(SessionInfo, String)>,
    /// Sessions that were made while the others were being ended: left
    /// running, so that nothing a person did not see is ended.
    pub appeared: Vec<SessionInfo>,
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
    /// Sends a layout intent that opens a pane (`NewTab` or `Split`) whose
    /// program the daemon builds from the connection `remote`
    /// (`IntentSsh`, feature `REMOTE_MARKS`); the answer arrives as for
    /// [`Self::send_intent`]. `None`: this link cannot (a daemon without
    /// the feature, a link of another kind), and nothing was sent.
    fn send_intent_ssh(
        &self,
        i: Intent,
        remote: crabitty_session_proto::remote::RemoteSpawn,
    ) -> Option<IntentId> {
        let _ = (i, remote);
        None
    }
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

    /// The feature bits this link's connection negotiated with its daemon
    /// (`crabitty_session_proto::features`), from which the window and the
    /// terminal client tell an older daemon (`MOVE_IN`, `SHOWN`,
    /// `HOST_STATS` and the rest). Replaced by each reconnect's hello. 0
    /// when not known: not connected yet, or a link of another kind (a
    /// tmux session).
    fn features(&self) -> u64 {
        0
    }

    /// Asks the daemon to bring a session, a tab or a pane of the same
    /// daemon into this attached session (`MoveIn` into the attachment):
    /// the panes keep running with their ids. In `what`, the session, tab
    /// and pane are the daemon's ids (as the overview names them); a
    /// pane's `beside` is this process's id of a pane of this session (the
    /// link maps it; `None`: the focused pane). `select`: what moved
    /// becomes the active tab and focused pane. `confirmed`: the person
    /// agreed to what an earlier `NeedsConfirm` asked. Returns the call's
    /// number; the answer arrives as [`SessionUpdate::MovedIn`] with it.
    /// `Err`: nothing was sent and no answer follows (a daemon without
    /// `MOVE_IN`, another account's session, a closed link).
    fn move_in(&self, what: MoveWhat, select: bool, confirmed: bool) -> Result<u32, CallRefused> {
        let _ = (what, select, confirmed);
        Err(CallRefused::Unsupported)
    }

    /// As [`SessionLink::move_in`], but into another session of the same
    /// daemon, named by the daemon's id (`MoveIn` into that session): how
    /// a window gives a tab or a pane of its own session to another
    /// window. In `what`, the session, tab and pane are the daemon's ids;
    /// a pane's `beside` is the daemon's id of a pane of the target, or
    /// `None`. The answer arrives as [`SessionUpdate::MovedIn`] with the
    /// returned number. `Err` as [`SessionLink::move_in`]; also
    /// `Unsupported` for [`MoveWhat::PaneAsTab`] and [`MoveWhat::TabAt`]
    /// from a daemon without pane moves ([`SessionLink::pane_moves`]).
    fn move_to(
        &self,
        into: crabitty_session_proto::ids::SessionId,
        what: MoveWhat,
        select: bool,
        confirmed: bool,
    ) -> Result<u32, CallRefused> {
        let _ = (into, what, select, confirmed);
        Err(CallRefused::Unsupported)
    }

    /// Whether the daemon applies pane moves (feature `PANE_MOVES`: a pane
    /// to a tab, into another tab, swapped with a neighbour, or into
    /// another session as a tab). `false`: the window greys those actions
    /// and says why.
    fn pane_moves(&self) -> bool {
        false
    }

    /// The daemon's id of the attached session, once the link knows it
    /// (what [`SessionLink::move_to`] names as the source, and what
    /// another window of the same daemon names as the target). `None`
    /// before the attach, and for a link of another kind.
    fn daemon_session(&self) -> Option<crabitty_session_proto::ids::SessionId> {
        None
    }

    /// The daemon's id of `tab`, a tab of this process in the attached
    /// session; `None` for a tab it does not have.
    fn daemon_tab(&self, tab: TabId) -> Option<crabitty_session_proto::ids::TabId> {
        let _ = tab;
        None
    }

    /// The daemon's id of `pane`, a pane of this process in the attached
    /// session (shown or parked); `None` for a pane it does not have.
    fn daemon_pane(&self, pane: PaneId) -> Option<crabitty_session_proto::ids::PaneId> {
        let _ = pane;
        None
    }

    /// Asks the daemon to make `pane` (this process's id) a session of its
    /// own with one tab (`BreakPane`): it keeps running with its id. The
    /// new session is named `name` when it is a valid session name (`None`
    /// or invalid: the daemon picks one), or with `free_name` the next free
    /// name after a taken one. Returns the call's number; the answer
    /// arrives as [`SessionUpdate::MovedIn`] (its `Done` names the new
    /// session, its tab and the pane). `Err` as [`SessionLink::move_in`].
    fn break_pane(
        &self,
        pane: PaneId,
        name: Option<&str>,
        free_name: bool,
    ) -> Result<u32, CallRefused> {
        let _ = (pane, name, free_name);
        Err(CallRefused::Unsupported)
    }

    /// Tells the daemon which process and window shows this attachment
    /// (`ClientPlace` with [`process_tag`]): `window` is the caller's own
    /// number for its window, `raise` says it brings that window to the
    /// front when another client asks ([`SessionUpdate::RaiseAsked`]). The
    /// link keeps it and says it again after every reconnect; a later call
    /// replaces it. Never sent on another account's session (that daemon
    /// passes none of it on). `Err(Unsupported)`: the daemon does not have
    /// `SHOWN` (the place is kept for a reconnect to one that has).
    fn client_place(&self, window: u64, raise: bool) -> Result<(), CallRefused> {
        let _ = (window, raise);
        Err(CallRefused::Unsupported)
    }

    /// Asks the daemon for the figures of its machine at the period
    /// `spec` names (`StatsSubscribe`, cleaned as
    /// [`StatsSpec::cleaned`]), replacing an earlier subscription; samples
    /// arrive as [`SessionUpdate::HostStats`]. The link subscribes again
    /// after every reconnect. `Err(Unsupported)`: the daemon does not have
    /// `HOST_STATS` (a status bar then says it is older, and never shows
    /// this machine's figures in its place).
    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        let _ = spec;
        Err(CallRefused::Unsupported)
    }

    /// Ends the subscription of [`SessionLink::stats_subscribe`]
    /// (`StatsUnsubscribe`); no sample follows. Does nothing without one.
    fn stats_unsubscribe(&self) {}

    /// A reader of the folder `pane`'s program is in, as the session
    /// daemon tells it, for the window's record (only a write of
    /// the record reads it, off the window's thread; a read may wait a
    /// short while for the service). Made at once and asks nothing until
    /// read. The default knows no folder: a link to another host, another
    /// account's session, or a service without the request.
    fn folder_probe(&self, pane: PaneId) -> crate::window_registry::FolderProbe {
        let _ = pane;
        crate::window_registry::FolderProbe::none()
    }

    /// A reader of the process id of `pane`'s program, as this machine's
    /// own session daemon tells it (a read may wait a short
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

    /// The daemon this link reached, when it is this account's own session
    /// daemon on this machine: its greeting (the current connection's:
    /// each reconnect's replaces it) and its last word on the config file.
    /// `None` for a link to another host (over SSH or a pairing), to
    /// another account's session, to a tmux session, and before the link
    /// is connected. Read on every wake; a change wakes the window.
    fn local_daemon(&self) -> Option<LocalDaemon> {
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
    /// The panes that are connections a plugin contributes: `(i, facts)`
    /// for `launches[i]`, always without command marks (`LayoutRemotes`,
    /// feature `REMOTE_MARKS`; a service without the bit is not sent them
    /// and runs the launches as they are).
    pub remotes: Vec<(u32, crabitty_session_proto::remote::RemoteSpawn)>,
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
pub const OVERVIEW_NOT_RUNNING: &str = "The session daemon is not running.";

/// What a window or the command line says when the daemon is too old to
/// move tabs or panes between sessions (no `MOVE_IN`).
pub fn move_in_older() -> String {
    format!(
        "The session daemon is older and cannot move tabs or panes between sessions. {}",
        update_daemon_advice()
    )
}

/// What a window or the terminal client says when the daemon is too old
/// to move panes: to a tab of their own, into another tab, swapped with a
/// neighbour or into another window (no `PANE_MOVES`).
pub fn pane_moves_older() -> String {
    format!(
        "The session daemon is older and cannot move panes. {}",
        update_daemon_advice()
    )
}

/// How a person updates a session daemon that is too old for something,
/// without ending a session: the live upgrade, as a command.
pub fn update_daemon_advice() -> String {
    format!(
        "Update it with `{} sessiond --upgrade`; your sessions keep running.",
        crabitty_brand::BINARY_NAME
    )
}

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
    /// Who shows each session (feature `SHOWN`): every view the daemon has
    /// of the sessions of the tree. A daemon with the feature sends it
    /// after every tree, and the link hands it over in the same batch of
    /// answers as that tree, right after it; a daemon without it sends
    /// none.
    Shown(Vec<crabitty_session_proto::shown::ShownSession>),
    /// The answer to [`OverviewLink::raise_view`] number `call`: `Ok(true)`
    /// the daemon passed the request on to the client (whether its window
    /// came forward is that desktop's to decide); `Ok(false)` it did not
    /// (no such client, or one that cannot be raised), or a newer raise
    /// replaced this one before it was sent; `Err` it could not be asked
    /// (a daemon without `SHOWN`: `Unsupported`; no connection:
    /// `NotConnected`).
    RaiseDone {
        /// The number `raise_view` returned.
        call: u32,
        /// What became of it.
        result: Result<bool, CallRefused>,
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
    /// Asks the daemon to bring the window of `client` that shows
    /// `session` to the front (`RaiseView`), with the asking window's
    /// activation token (left out when it is not 1 to 256 bytes of
    /// printable ASCII) and the tab and pane to show (the daemon's ids).
    /// Returns the call's number; the answer arrives as
    /// [`OverviewAnswer::RaiseDone`] with it. A newer raise replaces one not
    /// sent yet, which is answered `Ok(false)`. The default cannot ask.
    fn raise_view(
        &mut self,
        session: crabitty_session_proto::ids::SessionId,
        client: crabitty_session_proto::ids::ClientId,
        token: Option<String>,
        focus: Option<(
            crabitty_session_proto::ids::TabId,
            crabitty_session_proto::ids::PaneId,
        )>,
    ) -> Result<u32, CallRefused> {
        let _ = (session, client, token, focus);
        Err(CallRefused::Unsupported)
    }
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
    /// Ends every running session of a host's daemon that this account may
    /// end (`None`: the local daemon, never started for it), with the
    /// daemon's list and `KillSession` for each, then lists again: a
    /// session that appeared meanwhile is left running and reported. A
    /// daemon that is not running has nothing to end (an empty outcome).
    /// Blocks: call it on a thread. `Err` is one sentence: the daemon could
    /// not be reached or listed.
    fn kill_all(&self, host: Option<&str>) -> Result<EndAll, String> {
        let _ = host;
        Err("ending sessions is not available in this build".into())
    }
    /// Every running session of a host's daemon (`None`: the local daemon,
    /// never started for it) with what the question asked when a window
    /// closes shows: name, whether a program runs and which, how many
    /// clients and, from a daemon with `SHOWN`, who shows it. Blocks: call
    /// it on a thread. A daemon that is not running has no sessions (an
    /// empty list, not an error). The default lists as
    /// [`list`](Self::list) does, without programs or views.
    fn session_summaries(&self, host: Option<&str>) -> Result<Vec<SessionSummary>, String> {
        Ok(self
            .list(host)?
            .into_iter()
            .filter(|s| !s.dormant)
            .map(SessionSummary::from_info)
            .collect())
    }
    /// Ends session `session` of a host's daemon (`None`: the local one,
    /// never started for it) on a connection that attaches nothing
    /// (`KillSession` by its id; the overview's Delete). Blocks: call it
    /// on a thread. `Err` is one sentence: the daemon could not be reached,
    /// or refused.
    fn end_session(
        &self,
        host: Option<&str>,
        session: crabitty_session_proto::ids::SessionId,
    ) -> Result<(), String> {
        let _ = (host, session);
        Err("ending sessions is not available in this build".into())
    }
    /// Renames session `session` of a host's daemon to `name` (`None`: the
    /// local daemon, never started for it) on a connection that attaches
    /// nothing (`RenameSession` by its id; the overview's F2). Blocks: call
    /// it on a thread. `Err` is one sentence, as
    /// [`end_session`](Self::end_session).
    fn rename_session(
        &self,
        host: Option<&str>,
        session: crabitty_session_proto::ids::SessionId,
        name: &str,
    ) -> Result<(), String> {
        let _ = (host, session, name);
        Err("renaming sessions is not available in this build".into())
    }
    /// Brings a session, a tab or a pane of a host's daemon into its
    /// session `into` on a connection that attaches nothing (`MoveIn` into
    /// a named session; the command line's form; the local daemon is never
    /// started for it). The ids are the daemon's. Blocks: call it on a
    /// thread. `Err` is one sentence: the daemon could not be reached, or
    /// is older and cannot move (the outcome's `Refused` is the daemon's
    /// own refusal).
    fn move_in(
        &self,
        host: Option<&str>,
        into: crabitty_session_proto::ids::SessionId,
        what: MoveWhat,
        confirmed: bool,
    ) -> Result<MoveOutcome, String> {
        let _ = (host, into, what, confirmed);
        Err("moving tabs and panes between sessions is not available in this build".into())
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

    /// [`open_channel`](Self::open_channel) to the host with this SSH
    /// alias without any question to the person (`channels4.open-host-quiet`,
    /// plugin API 1.6): no password, passphrase or host key window, and
    /// given up after `timeout_ms` (1000 to 30000) without `Opened`; why it
    /// closed comes with a kind ([`ChannelUpdate::Closed`]). Default: an
    /// ordinary [`open_channel`](Self::open_channel).
    fn open_channel_quiet(
        &self,
        host: &str,
        plugin: &str,
        name: &str,
        timeout_ms: u32,
        waker: Arc<dyn Waker>,
    ) -> Result<Box<dyn ChannelLink>, String> {
        let _ = timeout_ms;
        self.open_channel(Some(host), plugin, name, waker)
    }

    /// Updates this account's own session daemon on this machine to the
    /// program installed now, by a hand-over: its sessions and their
    /// programs keep running. The connector runs this program's own
    /// session program with fixed arguments; nothing a daemon, a host, the
    /// config file or the environment says goes into the program's path or
    /// its arguments. Blocks until the hand-over ended: call it on a worker
    /// thread. `Ok`: what the update said; `Err`: why it did not happen (the
    /// session program's own sentences, cleaned). The default cannot.
    fn update_daemon(&self) -> Result<String, String> {
        Err(UPDATE_UNAVAILABLE.to_owned())
    }

    /// The configuration in force now, given at every reload: the next
    /// connection reads `[session]` from it (`session.lost_after`,
    /// `session.subscribe`, `session.host`). The default keeps nothing.
    fn configure(&self, config: &crabitty_config::Config) {
        let _ = config;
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
        /// Why, as a kind (`channels4.close-kind`), when the connector
        /// knows one.
        kind: Option<crate::plugins::ReachKind>,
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
    /// Each problem in the notification rules, channels and triggers of
    /// `config` (`[notify]`), one sentence each, as the sink notes them in
    /// its log when it starts. Empty when there is none, and from a sink
    /// that cannot tell.
    fn notify_problems(&self, config: &crabitty_config::Config) -> Vec<String> {
        let _ = config;
        Vec::new()
    }
}

/// Whether this program's own file was replaced since it started: an
/// install while the program runs. One program serves the windows opened
/// after an install, and they would run the older build without a word.
/// Linux compares the file it runs (`/proc/self/exe`, which names the
/// running file even after its name was taken by another) with the file at
/// its path now; macOS and Windows compare the file at the start path with
/// what was there when [`program_file::note_start`] first ran.
pub mod program_file {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    /// What tells two program files apart: device, file number, change
    /// time and size on Linux and macOS; creation time, write time and size
    /// on Windows (an install renames the running program aside and puts
    /// the new one at its name).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FileStamp([u64; 4]);

    impl FileStamp {
        /// The stamp of a file's metadata.
        #[must_use]
        pub fn of(m: &std::fs::Metadata) -> Self {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                Self([m.dev(), m.ino(), m.mtime().cast_unsigned(), m.size()])
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt as _;
                Self([m.creation_time(), m.last_write_time(), m.file_size(), 0])
            }
            #[cfg(not(any(unix, windows)))]
            {
                Self([m.len(), 0, 0, 0])
            }
        }

        /// The stamp of the file at `path` (links followed); `None` when
        /// there is no file there.
        #[must_use]
        pub fn read(path: &Path) -> Option<Self> {
            std::fs::metadata(path)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|m| Self::of(&m))
        }
    }

    static START: OnceLock<Option<FileStamp>> = OnceLock::new();

    /// Notes the program file as it is now, once per process: the GUI
    /// executable calls it at start (the first check does too). Linux needs
    /// no note: it asks the running file itself.
    pub fn note_start() {
        let _ = start();
    }

    fn start() -> Option<FileStamp> {
        *START.get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                FileStamp::read(Path::new("/proc/self/exe"))
            }
            #[cfg(not(target_os = "linux"))]
            {
                installed_path().and_then(|p| FileStamp::read(&p))
            }
        })
    }

    /// The path this program was started from: Linux names a running
    /// program whose file was replaced or removed with " (deleted)" after
    /// it, which is taken off.
    #[must_use]
    pub fn installed_path() -> Option<PathBuf> {
        let p = std::env::current_exe().ok()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let b = p.as_os_str().as_bytes();
            if let Some(stem) = b.strip_suffix(b" (deleted)") {
                return Some(PathBuf::from(std::ffi::OsStr::from_bytes(stem)));
            }
        }
        Some(p)
    }

    /// Whether another program file than the one this program started from
    /// is at its path now. A path with no file (the program was removed,
    /// not updated) and a start that could not be read say no.
    #[must_use]
    pub fn replaced_since_start() -> bool {
        match (start(), installed_path()) {
            (Some(s), Some(p)) => replaced(s, &p),
            _ => false,
        }
    }

    /// Whether the file at `path` is another file than `start`; no file
    /// there says no.
    #[must_use]
    pub fn replaced(start: FileStamp, path: &Path) -> bool {
        FileStamp::read(path).is_some_and(|now| now != start)
    }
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
        /// A command mark had come on the pane's connection
        /// (`launch.remote`): its marks mode goes with it.
        pub marked: bool,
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

#[cfg(test)]
mod figures_tests {
    use super::figures::{host_figures, host_sample, state_from_wire, state_to_wire};
    use super::{HostFigures, StatsSpec, process_tag};
    use crabitty_hoststat::{Battery, BatteryState, Disk, Load, Sample, Space, What};
    use crabitty_session_proto::host_stats::{
        self as hs, Battery as WireBattery, BatteryState as WireState, DiskStat, HostSample,
    };
    use std::path::PathBuf;

    fn wire() -> HostSample {
        HostSample {
            at_ms: 77,
            cpu_permille: Some(250),
            load_x100: Some([52, 40, 31]),
            mem_total: Some(1000),
            mem_avail: Some(400),
            swap_total: Some(0),
            swap_free: Some(0),
            disks: vec![
                DiskStat {
                    index: 1,
                    free: Some(5),
                    total: Some(9),
                },
                // A place the subscription does not have.
                DiskStat {
                    index: 3,
                    free: Some(1),
                    total: Some(2),
                },
            ],
            battery: Some(WireBattery {
                percent: 80,
                state: WireState::Discharging,
            }),
            uptime_s: Some(3600),
            commands: vec![
                ("weather".into(), "sunny\x1b[31m\nsecond".into()),
                ("rm -rf".into(), "never".into()),
            ],
        }
    }

    /// Broken, this shows a sample read with the wrong units (load not in
    /// hundredths, memory free taken as used), a disk given the folder of
    /// another place in the subscription, a place outside it kept, swap of
    /// no size shown as a swap, or a daemon's command name that is not a
    /// name or its escape sequences passed to a status bar.
    #[test]
    fn a_received_sample_becomes_the_figures_crate_s_sample() {
        let disks = vec!["/".to_owned(), "/home".to_owned()];
        let f = host_figures(&wire(), &disks);
        assert_eq!(
            f,
            HostFigures {
                at_ms: 77,
                sample: Sample {
                    cpu_permille: Some(250),
                    load: Some(Load {
                        one: 52,
                        five: 40,
                        fifteen: 31,
                    }),
                    memory: Some(Space {
                        total: 1000,
                        free: 400,
                    }),
                    swap: None,
                    disks: vec![
                        Disk {
                            path: PathBuf::from("/"),
                            space: None,
                        },
                        Disk {
                            path: PathBuf::from("/home"),
                            space: Some(Space { total: 9, free: 5 }),
                        },
                    ],
                    battery: Some(Battery {
                        percent: 80,
                        state: BatteryState::Discharging,
                    }),
                    uptime_secs: Some(3600),
                },
                commands: vec![("weather".into(), "sunny[31m".into())],
            }
        );
    }

    /// Broken, this shows a sample sent with disks out of the
    /// subscription's order, memory available taken from the wrong field,
    /// more than four disks, or a battery the figures crate calls
    /// not-charging sent as something a person reads as draining.
    #[test]
    fn a_sample_to_send_keeps_the_subscription_s_order_and_limits() {
        let s = Sample {
            cpu_permille: Some(1000),
            load: None,
            memory: Some(Space::new(8, 3)),
            swap: Some(Space::new(4, 4)),
            disks: (0..6)
                .map(|i| Disk {
                    path: PathBuf::from(format!("/d{i}")),
                    space: (i != 1).then(|| Space::new(10, i)),
                })
                .collect(),
            battery: Some(Battery {
                percent: 79,
                state: BatteryState::NotCharging,
            }),
            uptime_secs: None,
        };
        let w = host_sample(
            &s,
            5,
            &[("x".into(), "a\nb".into()), ("a;b".into(), String::new())],
        );
        assert_eq!(w.at_ms, 5);
        assert_eq!((w.mem_total, w.mem_avail), (Some(8), Some(3)));
        assert_eq!((w.swap_total, w.swap_free), (Some(4), Some(4)));
        assert_eq!(w.disks.len(), hs::STATS_DISKS_MAX);
        assert_eq!(
            w.disks[1],
            DiskStat {
                index: 1,
                free: None,
                total: None,
            }
        );
        assert_eq!(w.disks[3].index, 3);
        assert_eq!(w.disks[3].free, Some(3));
        assert_eq!(w.battery.unwrap().state, WireState::Unknown);
        assert_eq!(w.commands, vec![("x".to_owned(), "a".to_owned())]);
        // And back: what travels comes back the same.
        let paths: Vec<String> = (0..4).map(|i| format!("/d{i}")).collect();
        let back = host_figures(&w, &paths);
        assert_eq!(back.sample.memory, s.memory);
        assert_eq!(back.sample.disks[..], s.disks[..4]);
        assert_eq!(back.sample.battery.unwrap().state, BatteryState::Unknown);
    }

    /// Broken, this shows a battery state mapped to another one, either
    /// way.
    #[test]
    fn battery_states_map_one_to_one_but_not_charging() {
        for (f, w) in [
            (BatteryState::Charging, WireState::Charging),
            (BatteryState::Discharging, WireState::Discharging),
            (BatteryState::Full, WireState::Full),
            (BatteryState::Unknown, WireState::Unknown),
        ] {
            assert_eq!(state_to_wire(f), w);
            assert_eq!(state_from_wire(w), f);
        }
        assert_eq!(state_to_wire(BatteryState::NotCharging), WireState::Unknown);
    }

    /// Broken, this shows a subscription that sends a folder or command to
    /// another account's daemon, more than four disks or eight commands,
    /// a command line in place of a name, a period outside one second to
    /// one minute, or the disk bit without a disk.
    #[test]
    fn a_subscription_is_cleaned_before_it_is_sent() {
        let spec = StatsSpec {
            every_ms: 10,
            what: What {
                cpu: true,
                load: false,
                memory: true,
                battery: false,
                uptime: true,
            },
            disks: ["/", "", "/a", "/", "/b", "/c", "/d"]
                .map(String::from)
                .to_vec(),
            commands: (0..12)
                .map(|i| format!("c{i}"))
                .chain(["rm -rf /".to_owned()])
                .collect(),
        };
        let own = spec.cleaned(false);
        assert_eq!(own.every_ms, hs::STATS_EVERY_MIN_MS);
        assert_eq!(own.disks, ["/", "/a", "/b", "/c"]);
        assert_eq!(own.commands.len(), hs::STATS_COMMANDS_MAX);
        assert!(own.commands.iter().all(|c| hs::command_name_ok(c)));
        assert_eq!(
            own.what_bits(),
            hs::STATS_CPU | hs::STATS_MEM | hs::STATS_DISK | hs::STATS_UPTIME
        );
        let guest = spec.cleaned(true);
        assert!(guest.disks.is_empty() && guest.commands.is_empty());
        assert_eq!(guest.what_bits() & hs::STATS_DISK, 0);
        let crabitty_session_proto::msg::ControlMsg::StatsSubscribe {
            every_ms,
            disks,
            commands,
            ..
        } = spec.request(true)
        else {
            panic!("not a request for figures");
        };
        assert_eq!(every_ms, 1000);
        assert!(disks.is_empty() && commands.is_empty());
    }

    /// Broken, this shows two windows of one process with different tags
    /// (the overview would call this window's own view another
    /// program's), or a tag of zeros.
    #[test]
    fn the_process_tag_is_one_for_the_process() {
        let a = process_tag();
        let b = std::thread::spawn(process_tag).join().unwrap();
        assert_eq!(a, b);
        assert_ne!(a, [0; 16]);
    }
}

#[cfg(test)]
mod program_file_tests {
    use super::program_file::{FileStamp, replaced};

    /// A private folder of this test under the system's temporary folder.
    fn folder(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "{}-program-file-{name}-{}",
            crabitty_brand::BINARY_NAME,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Broken, this shows a window saying "restart to use the update"
    /// while nothing was installed, staying quiet after an install put a
    /// new program file at the path by rename (as the install scripts do
    /// on Linux, macOS and Windows) or wrote the file in place, or taking
    /// a program that was removed (not updated) for an update.
    #[test]
    fn a_program_file_put_at_the_path_is_told_from_the_one_started() {
        let d = folder("replace");
        let path = d.join("program");
        std::fs::write(&path, b"the build that started").unwrap();
        let start = FileStamp::read(&path).expect("a stamp");
        assert!(!replaced(start, &path), "nothing was installed");
        // Another file by rename, of another size.
        let next = d.join("program.new");
        std::fs::write(&next, b"the build installed while it ran").unwrap();
        std::fs::rename(&next, &path).unwrap();
        assert!(replaced(start, &path), "a file put there by rename");
        // Written in place: the same file with another size.
        let start = FileStamp::read(&path).unwrap();
        std::fs::write(&path, b"in place, longer than before it was").unwrap();
        assert!(replaced(start, &path), "a file written in place");
        // Removed, not updated.
        std::fs::remove_file(&path).unwrap();
        assert!(!replaced(start, &path), "a removed program is no update");
        // A folder at the path is no program.
        std::fs::create_dir(&path).unwrap();
        assert!(!replaced(start, &path));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Broken, this shows the running test program counted as replaced
    /// (every window would say so at start).
    #[test]
    fn the_running_program_is_not_replaced() {
        assert!(!super::program_file::replaced_since_start());
        let p = super::program_file::installed_path().expect("this program's path");
        assert!(!p.to_string_lossy().ends_with(" (deleted)"), "{p:?}");
    }
}
