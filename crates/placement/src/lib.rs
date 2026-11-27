//! Where a window goes on the desktop.
//!
//! A terminal window that comes back after a restart should come back on
//! its workspace and its monitor. A toolkit cannot do that on Wayland, so
//! the shell asks the desktop itself, through an adapter: one
//! implementation of [`Placer`] per desktop. This crate holds the trait,
//! the report of what an adapter can do ([`Caps`]), the choice of the
//! adapter from the environment ([`Env`], [`expected`], [`open`]), the
//! adapter for desktops that offer nothing ([`Toolkit`]), and the adapters
//! for Hyprland, sway, i3 and other X11 window managers. It links no
//! toolkit: what only the toolkit knows (a window's X11 id) comes with
//! [`Expect`], and what only the toolkit can do on X11 goes through
//! [`X11Calls`], which the shell implements.
//!
//! # Rules every adapter obeys
//!
//! - A socket is used only when its directory and the socket itself
//!   belong to this user, and the process behind it runs as this user.
//! - A name is sent to a desktop only when [`names::name_ok`] accepts it,
//!   and the encoder escapes it as well.
//! - A reply is input from outside: at most [`MAX_REPLY_BYTES`] long, at
//!   most [`MAX_DEPTH`] levels deep, read within [`REQUEST_DEADLINE`].
//!   Only what describes this process's own windows is kept, and nothing
//!   of a reply is logged.
//! - A request that fails never holds a window back. After
//!   [`MAX_FAILURES`] failures in a row the adapter turns itself off until
//!   the program starts again.
//! - An adapter never switches the visible workspace and never asks for
//!   the focus.
//!
//! A request can take as long as its deadline, so the shell runs an
//! adapter that speaks to a socket on a thread of its own (`Worker`, on
//! Linux).

use std::time::{Duration, Instant};

pub mod fuzz;
pub mod i3ipc;
pub mod names;
pub mod reply;

#[cfg(target_os = "linux")]
mod hyprland;
#[cfg(target_os = "linux")]
mod i3;
mod select;
#[cfg(target_os = "linux")]
mod socket;
#[cfg(target_os = "linux")]
mod sway;
mod text;
mod toolkit;
#[cfg(target_os = "linux")]
mod worker;
mod x11;

#[cfg(all(test, target_os = "linux"))]
mod i3_tests;
#[cfg(all(test, target_os = "linux"))]
mod sway_tests;
#[cfg(all(test, target_os = "linux"))]
mod tests;

pub use select::{Env, expected, has_adapter, open, promised};
pub use text::describe;
pub use toolkit::Toolkit;
#[cfg(target_os = "linux")]
pub use worker::{Report, Worker};
pub use x11::{ALL_DESKTOPS, Desktops, X11Calls, desktop_of_workspace, workspace_of_desktop};

/// How long an adapter looks for a window that was just shown.
pub const BIND_WAIT: Duration = Duration::from_secs(2);

/// How long one request may take, from the connect to the end of the
/// reply.
pub const REQUEST_DEADLINE: Duration = Duration::from_millis(250);

/// The longest reply that is read.
pub const MAX_REPLY_BYTES: usize = 4 << 20;

/// The deepest nesting of a reply that is read.
pub const MAX_DEPTH: usize = 32;

/// The longest window title that is compared to tell windows apart; a
/// longer one is not used, on either side.
pub const MAX_TITLE_BYTES: usize = reply::MAX_TEXT_BYTES;

/// So many failed requests in a row turn an adapter off.
pub const MAX_FAILURES: u8 = 3;

/// The oldest Hyprland the adapter speaks to. Hyprland's manual for 0.55
/// lists no way to name the window in the calls that move one to a
/// workspace, to a monitor or to a position; from 0.56 on it does. A
/// call without the window would move whichever window has the focus.
pub const HYPRLAND_MINIMUM: Version = Version {
    major: 0,
    minor: 56,
    patch: 0,
};

/// A desktop an adapter is chosen for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DesktopKind {
    /// Hyprland.
    Hyprland,
    /// sway.
    Sway,
    /// i3.
    I3,
    /// Another X11 window manager.
    X11,
    /// KDE on Wayland.
    Kde,
    /// GNOME on Wayland.
    Gnome,
    /// Any other desktop.
    Other,
}

/// A version number as a desktop reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    /// The first number.
    pub major: u32,
    /// The second number.
    pub minor: u32,
    /// The third number; 0 when the desktop gave none.
    pub patch: u32,
}

/// Why a desktop that has an adapter of its own is served without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// The adapter for this desktop is not built yet.
    NotBuilt,
    /// The desktop is older than the adapter needs.
    TooOld,
    /// The desktop's socket failed a check or did not answer.
    NoAnswer,
    /// The desktop does not offer what the adapter needs (an X11 window
    /// manager without `_NET_WM_DESKTOP`).
    Unsupported,
}

/// The desktop an adapter serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desktop {
    /// Which desktop.
    pub kind: DesktopKind,
    /// Its version, when the adapter asked for it.
    pub version: Option<Version>,
    /// The desktop's own name for [`DesktopKind::Other`], from the
    /// environment and reduced to plain characters.
    pub name: Option<String>,
    /// Whether the session is a Wayland session.
    pub wayland: bool,
    /// Why the desktop's own adapter is not in use.
    pub limit: Option<Limit>,
}

/// When an adapter can set one part of a window's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetWhen {
    /// Never.
    No,
    /// Once the window is on screen: it shows where the desktop put it
    /// and is moved then.
    AfterShow,
    /// Before the window shows.
    BeforeShow,
}

/// A window's state as a desktop has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Neither maximised nor full screen.
    Normal,
    /// Maximised.
    Maximized,
    /// Full screen.
    Fullscreen,
}

/// What an adapter can do with one part of a window's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Whether it can read the part.
    pub read: bool,
    /// When it can set the part.
    pub set: SetWhen,
}

impl Cap {
    /// Neither read nor set.
    pub const NONE: Self = Self {
        read: false,
        set: SetWhen::No,
    };

    const fn new(read: bool, set: SetWhen) -> Self {
        Self { read, set }
    }
}

/// What an adapter can really do on this desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// The workspace.
    pub workspace: Cap,
    /// The monitor.
    pub monitor: Cap,
    /// The position of a floating window.
    pub position: Cap,
    /// The size.
    pub size: Cap,
    /// Whether the window floats.
    pub floating: Cap,
    /// Whether it is maximised or full screen, where the desktop's own
    /// word is better than the toolkit's (Hyprland tells the toolkit that
    /// every window is maximised).
    pub state: Cap,
}

impl Caps {
    /// Nothing at all: an adapter that turned itself off.
    pub const NONE: Self = Self {
        workspace: Cap::NONE,
        monitor: Cap::NONE,
        position: Cap::NONE,
        size: Cap::NONE,
        floating: Cap::NONE,
        state: Cap::NONE,
    };

    /// What the toolkit alone offers: it tells the monitor and the size,
    /// and a window can be given its size before it shows.
    #[must_use]
    pub const fn toolkit() -> Self {
        Self {
            workspace: Cap::NONE,
            monitor: Cap::new(true, SetWhen::No),
            position: Cap::NONE,
            size: Cap::new(true, SetWhen::BeforeShow),
            floating: Cap::NONE,
            state: Cap::NONE,
        }
    }

    /// What the Hyprland adapter offers: every part is read; the workspace
    /// is set before the window shows (a rule that waits for the window's
    /// first title), the rest once the window is on screen, the state too
    /// (maximised; full screen is left to the toolkit, whose word on it
    /// Hyprland keeps right).
    #[must_use]
    pub const fn hyprland() -> Self {
        let after = Cap::new(true, SetWhen::AfterShow);
        Self {
            workspace: Cap::new(true, SetWhen::BeforeShow),
            monitor: after,
            position: after,
            size: after,
            floating: after,
            state: after,
        }
    }

    /// What the sway adapter offers: every part but the state is read,
    /// and set once the window is on screen. Nothing is set before:
    /// sway(5) says a `for_window` rule runs when a window "appears", not
    /// that this is before it is drawn, and a rule added at run time stays
    /// until the configuration is reloaded.
    #[must_use]
    pub const fn sway() -> Self {
        let after = Cap::new(true, SetWhen::AfterShow);
        Self {
            workspace: after,
            monitor: after,
            position: after,
            size: after,
            floating: after,
            state: Cap::NONE,
        }
    }

    /// What the i3 adapter offers: the workspace, the monitor, floating
    /// and the size are read and set once the window is on screen. The
    /// position is neither: i3's user's guide does not say whether `move
    /// position` counts from the output or from all outputs.
    #[must_use]
    pub const fn i3() -> Self {
        let after = Cap::new(true, SetWhen::AfterShow);
        Self {
            workspace: after,
            monitor: after,
            position: Cap::NONE,
            size: after,
            floating: after,
            state: Cap::NONE,
        }
    }

    /// What the adapter for other X11 window managers offers: the
    /// workspace, read and set once the window is on screen; the rest is
    /// what the toolkit offers. Whether GDK's move may be asked before the
    /// window shows is not documented, so it is not.
    #[must_use]
    pub const fn x11() -> Self {
        let toolkit = Self::toolkit();
        Self {
            workspace: Cap::new(true, SetWhen::AfterShow),
            ..toolkit
        }
    }

    /// Whether the adapter can do nothing.
    #[must_use]
    pub fn is_none(&self) -> bool {
        *self == Self::NONE
    }

    /// Whether any part is set before the window shows by the desktop
    /// (the size a toolkit gives a window is not counted).
    #[must_use]
    pub fn sets_before_show(&self) -> bool {
        [self.workspace, self.monitor, self.position, self.floating]
            .iter()
            .any(|c| c.set == SetWhen::BeforeShow)
    }
}

/// A workspace as the desktop names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    /// The workspace's name.
    pub name: String,
    /// Its number, where the desktop has one (1 or more).
    pub number: Option<i32>,
}

/// Where a window should go. A part that is `None` is left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    /// The workspace.
    pub workspace: Option<Workspace>,
    /// The monitor's connector, such as `DP-1`.
    pub monitor: Option<String>,
    /// Whether the window floats.
    pub floating: Option<bool>,
    /// The position of a floating window, in the desktop's coordinates.
    pub position: Option<(i32, i32)>,
    /// The size of a floating window in pixels.
    pub size: Option<(u32, u32)>,
    /// The state, for an adapter whose [`Caps::state`] is set; only
    /// [`Shown::Maximized`] is acted on.
    pub state: Option<Shown>,
}

impl Placement {
    /// Whether nothing is asked for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What the shell tells an adapter about a window it is about to show.
#[derive(Clone, Debug)]
pub struct Expect {
    /// Taken just before the window is shown: the adapter looks for a
    /// window that appeared at or after this moment.
    pub since: Instant,
    /// The window is on screen already (the first window of a start,
    /// shown before the adapter was ready).
    pub mapped: bool,
    /// The title the window starts with, when it ends in a token of this
    /// start. Only an adapter that sets a place before the window shows
    /// uses it, and never for a window that is on screen already.
    pub title: Option<String>,
    /// For a window that is on screen already: its title as the toolkit
    /// has it now. An adapter that finds such a window in the desktop's
    /// list uses it to tell this process's windows apart, byte for byte.
    /// It is text a program in the terminal chose: it is never sent to a
    /// desktop and never logged.
    pub title_now: Option<String>,
    /// The window's X11 id, when the toolkit's display is an X11 display
    /// and the window is realized. Only the toolkit gives it, for a
    /// surface of this process; it is never read from anywhere else.
    pub xid: Option<u32>,
}

impl Expect {
    /// A window that is shown right after this call.
    #[must_use]
    pub fn now() -> Self {
        Self {
            since: Instant::now(),
            mapped: false,
            title: None,
            title_now: None,
            xid: None,
        }
    }

    /// A window that is on screen already.
    #[must_use]
    pub fn mapped() -> Self {
        Self {
            since: Instant::now(),
            mapped: true,
            title: None,
            title_now: None,
            xid: None,
        }
    }
}

/// A window an adapter was told about and has not found yet.
// Read by the adapters that look for a window; none is built off Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
pub struct Ticket {
    pub(crate) since: Instant,
    pub(crate) mapped: bool,
    /// The rule that waits for this window, for an adapter that set one
    /// before the window showed.
    pub(crate) rule: Option<usize>,
    /// The first title of a window that has a rule: the desktop announces
    /// the window with it, which tells it from another window of this
    /// process that opens in the meantime.
    pub(crate) first_title: Option<String>,
    /// The title of a window that is on screen already, within
    /// [`MAX_TITLE_BYTES`].
    pub(crate) title_now: Option<String>,
}

impl Ticket {
    /// The ticket for `w`, with no rule.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn of(w: &Expect) -> Self {
        Self {
            since: w.since,
            mapped: w.mapped,
            rule: None,
            first_title: None,
            title_now: w
                .title_now
                .clone()
                .filter(|t| w.mapped && !t.is_empty() && t.len() <= MAX_TITLE_BYTES),
        }
    }
}

/// A window an adapter has found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handle(pub(crate) u64);

/// What became of one part of a wanted place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// It was not wanted, or this adapter leaves it to the shell.
    NotAsked,
    /// The window has it.
    Applied,
    /// It could not be given.
    Failed,
}

/// What an adapter reads of a window. A part it cannot read is `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The workspace.
    pub workspace: Option<Workspace>,
    /// Whether the window floats.
    pub floating: Option<bool>,
    /// The position; kept only for a floating window.
    pub position: Option<(i32, i32)>,
    /// The size in pixels; kept only for a floating window.
    pub size: Option<(u32, u32)>,
    /// Maximised, full screen or neither, where the desktop tells.
    pub state: Option<Shown>,
}

/// A window was found; which parts of the wanted place it was given, and
/// where it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    /// The window, for [`Placer::forget`] and for [`Change`].
    pub window: Handle,
    /// The workspace.
    pub workspace: Part,
    /// The monitor.
    pub monitor: Part,
    /// Floating.
    pub floating: Part,
    /// The position.
    pub position: Part,
    /// The size.
    pub size: Part,
    /// The state.
    pub state: Part,
    /// Where the window is now.
    pub facts: Facts,
}

impl Done {
    /// Whether no wanted part failed.
    #[must_use]
    pub fn complete(&self) -> bool {
        [
            self.workspace,
            self.monitor,
            self.floating,
            self.position,
            self.size,
            self.state,
        ]
        .iter()
        .all(|p| *p != Part::Failed)
    }
}

/// What changed for a window an adapter has found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// The window moved to another workspace, changed between floating
    /// and tiled, or was read again: where it is now.
    Moved(Facts),
    /// The window is gone.
    Closed,
}

/// A change of one of this process's windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// The window.
    pub window: Handle,
    /// What changed.
    pub what: What,
}

/// Why a window was not placed. None of these holds a window back, and
/// none carries text of a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceError {
    /// The adapter is off.
    Off,
    /// A wanted name is not one that may be sent to a desktop.
    BadName,
    /// No window of this process appeared in time.
    NotFound,
    /// The window that appeared is not one of this process.
    NotOurs,
    /// The socket or its directory failed a check.
    Untrusted,
    /// The reply did not come in time.
    Timeout,
    /// The reply was longer than [`MAX_REPLY_BYTES`].
    TooLarge,
    /// The reply was not what the desktop documents.
    Malformed,
    /// The desktop refused the request.
    Refused,
    /// The socket could not be used.
    Io,
}

/// One desktop's way to read and set where a window is.
///
/// The shell calls [`before_show`](Self::before_show) just before it
/// shows a window and [`after_show`](Self::after_show) right after; the
/// second call may wait up to [`BIND_WAIT`] for the window to appear. One
/// window at a time: a ticket is used before the next one is taken.
pub trait Placer {
    /// Which desktop this adapter serves, with the version it asked for.
    fn desktop(&self) -> Desktop;

    /// What the adapter can really do here, now.
    fn caps(&self) -> Caps;

    /// A window is about to show and should go to `want`.
    ///
    /// # Errors
    ///
    /// The adapter is off, or a name in `want` may not be sent.
    fn before_show(&mut self, w: &Expect, want: &Placement) -> Result<Ticket, PlaceError>;

    /// The window was shown: find it and give it what `want` asks for.
    ///
    /// # Errors
    ///
    /// The window was not found or is not ours, or the desktop did not
    /// answer. A part that could not be given is not an error: it is
    /// [`Part::Failed`] in the result.
    fn after_show(&mut self, t: Ticket, want: &Placement) -> Result<Done, PlaceError>;

    /// Changes of this process's windows since the last call. Never
    /// waits.
    fn poll(&mut self) -> Vec<Change>;

    /// The window closed.
    fn forget(&mut self, w: Handle);

    /// The window a ticket is for will not be shown after all (it closed
    /// before it was mapped, or the shell gave up on it): whatever was set
    /// up for it before show is undone.
    fn cancel(&mut self, t: Ticket) {
        let _ = t;
    }

    /// The states of windows this adapter found before, asked for
    /// together at the end of a run that opened several windows: a
    /// desktop may end one window's state when the next window maps
    /// (Hyprland ends a window's maximised state when another opens on
    /// its workspace). `windows` are in the run's order; the answer has
    /// one part per window, in the same order. A window that closed
    /// meanwhile, a state the adapter does not set, and a window whose
    /// state a later one of the list takes over (one maximised window
    /// per workspace) are [`Part::NotAsked`]. Only an adapter whose
    /// [`Caps::state`] is set acts; the others answer [`Part::NotAsked`]
    /// for every window.
    fn set_states(&mut self, windows: &[(Handle, Shown)]) -> Vec<Part> {
        vec![Part::NotAsked; windows.len()]
    }

    /// Whether a window of this process that the adapter saw in the
    /// desktop's list and could not bind has closed since the last call:
    /// the desktop no longer counts it, so the windows that could not be
    /// told apart may be told apart now. Never waits.
    fn take_unbound_gone(&mut self) -> bool {
        false
    }

    /// A descriptor that is readable when [`poll`](Self::poll) has
    /// something to report, for an adapter that listens to the desktop.
    #[cfg(unix)]
    fn events(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }
}
