//! The adapter for other X11 window managers: the workspace of a window,
//! through the Extended Window Manager Hints (EWMH), and nothing else.
//!
//! Sources, read 2026-11-26 (through a web reader that quotes short
//! passages and summarises the rest):
//! EWMH, application window properties,
//! <https://specifications.freedesktop.org/wm/latest/ar01s05.html>; root
//! window properties,
//! <https://specifications.freedesktop.org/wm/latest/ar01s03.html>; GDK's
//! X11 part, <https://docs.gtk.org/gdk4-x11/> (`X11Surface.get_desktop`,
//! `X11Surface.move_to_desktop`, `X11Screen.supports_net_wm_hint`,
//! `X11Screen.get_number_of_desktops`, `X11Surface.lookup_for_display`).
//!
//! - `_NET_WM_DESKTOP` numbers a window's desktop from 0;
//!   "0xFFFFFFFF indicates that the window SHOULD appear on all desktops"
//!   (EWMH). The window manager "MUST keep this property updated on all
//!   windows".
//! - A client asks for another desktop of a window that is not withdrawn
//!   with a message to the root window (EWMH). GDK's
//!   `move_to_desktop` "Moves the surface to the given workspace when
//!   running under a window manager that supports multiple workspaces, as
//!   described in the Extended Window Manager Hints specification"; its
//!   page does not say whether it may be called before the surface is
//!   shown. So the move is asked once the window is on screen, and the
//!   adapter says so ([`Caps::x11`]).
//! - Whether the window manager offers desktops at all is
//!   `supports_net_wm_hint("_NET_WM_DESKTOP")`, which "indicates whether
//!   the window manager supports a certain hint" (GDK), and
//!   `get_number_of_desktops`, "0 if workspaces are not supported" (GDK).
//!
//! The window manager answers a move when it gets to it, not when GDK
//! returns, so the desktop is read again a few times within a short time
//! ([`X11::settle`]); a window that is not on its desktop by then is
//! counted as not put back.
//!
//! A workspace here is a number. The registry names it by its place
//! counted from 1, as desktops are shown to people; `_NET_WM_DESKTOP` 0 is
//! workspace `1`. A wanted workspace is used only when its name is a plain
//! decimal from 1 to the number of desktops the window manager has now;
//! anything else is not put back, and nothing is asked.
//!
//! Every call goes through [`X11Calls`], which the shell implements with
//! GDK's own connection to the X server: no second connection, no X11
//! client library, no position and no size. A window is named by the X11
//! id GDK gave for a surface of this process; GDK looks the surface up by
//! that id among its own, so no other program's window can be named.

use std::time::{Duration, Instant};

use crate::{
    Caps, Change, Desktop, DesktopKind, Done, Expect, Facts, Handle, Limit, MAX_FAILURES, Part,
    PlaceError, Placement, Placer, Ticket, What, Workspace,
};

/// `_NET_WM_DESKTOP` of a window that is on all desktops (EWMH).
pub const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

/// The longest name a wanted workspace may have here: `u32::MAX` has ten
/// digits.
const MAX_DIGITS: usize = 10;

/// How often the desktop is read again after a move, at most.
const SETTLE_READS: u32 = 5;

/// What the window manager offers, as GDK tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desktops {
    /// `_NET_WM_DESKTOP` is among the hints it supports.
    pub supported: bool,
    /// How many desktops it has; 0 when it has none.
    pub count: u32,
}

/// The calls into GDK's X11 part that the adapter makes. The shell
/// implements them on the thread that runs GDK; a test fakes them. A
/// window is always named by the X11 id the toolkit gave for one of this
/// process's surfaces.
pub trait X11Calls: Send {
    /// What the window manager offers now.
    ///
    /// # Errors
    ///
    /// The toolkit did not answer in time, or its display is not an X11
    /// display.
    fn desktops(&mut self) -> Result<Desktops, PlaceError>;

    /// `_NET_WM_DESKTOP` of the window, as GDK reads it.
    ///
    /// # Errors
    ///
    /// [`PlaceError::NotOurs`] when no surface of this process has the id
    /// (it closed); else as [`desktops`](Self::desktops).
    fn desktop_of(&mut self, xid: u32) -> Result<u32, PlaceError>;

    /// Asks the window manager to put the window on desktop `desktop`
    /// (from 0).
    ///
    /// # Errors
    ///
    /// As [`desktop_of`](Self::desktop_of).
    fn move_to_desktop(&mut self, xid: u32, desktop: u32) -> Result<(), PlaceError>;
}

/// The workspace of `_NET_WM_DESKTOP` `index` when the window manager has
/// `count` desktops: named by its place from 1. `None` for a window on all
/// desktops and for an index out of range.
#[must_use]
pub fn workspace_of_desktop(index: u32, count: u32) -> Option<Workspace> {
    if index == ALL_DESKTOPS || index >= count {
        return None;
    }
    let place = index.checked_add(1)?;
    Some(Workspace {
        name: place.to_string(),
        number: i32::try_from(place).ok(),
    })
}

/// The desktop (from 0) a wanted workspace names, when its name is a plain
/// decimal from 1 to `count`: digits only, no sign, no leading zero, no
/// space. Its `number` is not looked at: the name is what was recorded.
#[must_use]
pub fn desktop_of_workspace(workspace: &Workspace, count: u32) -> Option<u32> {
    let name = workspace.name.as_str();
    let plain = (1..=MAX_DIGITS).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_digit())
        && !name.starts_with('0');
    if !plain {
        return None;
    }
    let place: u32 = name.parse().ok()?;
    (1..=count).contains(&place).then(|| place - 1)
}

#[derive(Debug)]
struct Bound {
    window: Handle,
    xid: u32,
    facts: Facts,
}

/// The adapter. See the module text.
pub(crate) struct X11 {
    calls: Box<dyn X11Calls>,
    off: bool,
    failures: u8,
    /// The X11 id of the window the ticket is for.
    pending: Option<u32>,
    bound: Vec<Bound>,
    changes: Vec<Change>,
    next: u64,
    /// How long a move is given to show in the window's desktop.
    pub(crate) settle: Duration,
}

impl std::fmt::Debug for X11 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11")
            .field("off", &self.off)
            .field("bound", &self.bound.len())
            .finish_non_exhaustive()
    }
}

fn not_asked_unless(wanted: bool) -> Part {
    if wanted { Part::Failed } else { Part::NotAsked }
}

impl X11 {
    /// Asks what the window manager offers.
    ///
    /// # Errors
    ///
    /// [`Limit::NoAnswer`] when the toolkit did not answer,
    /// [`Limit::Unsupported`] when the window manager has no desktops or
    /// does not list `_NET_WM_DESKTOP` among its hints.
    pub(crate) fn connect(mut calls: Box<dyn X11Calls>) -> Result<Self, Limit> {
        let desktops = calls.desktops().map_err(|_| Limit::NoAnswer)?;
        if !desktops.supported || desktops.count == 0 {
            return Err(Limit::Unsupported);
        }
        Ok(Self {
            calls,
            off: false,
            failures: 0,
            pending: None,
            bound: Vec::new(),
            changes: Vec::new(),
            next: 1,
            settle: Duration::from_millis(250),
        })
    }

    fn turn_off(&mut self) {
        self.off = true;
        self.pending = None;
        self.bound.clear();
    }

    /// One call. A window that is gone is not a failure of the adapter;
    /// every other error is, and [`MAX_FAILURES`] in a row turn it off.
    fn call<T>(
        &mut self,
        f: impl FnOnce(&mut dyn X11Calls) -> Result<T, PlaceError>,
    ) -> Result<T, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let result = f(self.calls.as_mut());
        match result {
            Ok(_) | Err(PlaceError::NotOurs) => self.failures = 0,
            Err(_) => {
                self.failures = self.failures.saturating_add(1);
                if self.failures >= MAX_FAILURES {
                    self.turn_off();
                }
            }
        }
        result
    }

    /// The number of desktops, while the window manager still offers
    /// them. One that stopped offering them turns the adapter off.
    fn count(&mut self) -> Result<u32, PlaceError> {
        let desktops = self.call(|c| c.desktops())?;
        if !desktops.supported || desktops.count == 0 {
            self.turn_off();
            return Err(PlaceError::Off);
        }
        Ok(desktops.count)
    }

    /// Asks for desktop `target` and reads the window's desktop again
    /// until it is there or [`X11::settle`] has passed. The desktop last
    /// read, or `None` when no read worked.
    fn move_and_wait(&mut self, xid: u32, target: u32) -> Option<u32> {
        if self.call(|c| c.move_to_desktop(xid, target)).is_err() {
            return None;
        }
        let until = Instant::now() + self.settle;
        let step = self.settle / SETTLE_READS;
        let mut last = None;
        for _ in 0..SETTLE_READS {
            std::thread::sleep(step.min(until.saturating_duration_since(Instant::now())));
            match self.call(|c| c.desktop_of(xid)) {
                Ok(now) => {
                    last = Some(now);
                    if now == target {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        last
    }
}

impl Placer for X11 {
    fn desktop(&self) -> Desktop {
        Desktop {
            kind: DesktopKind::X11,
            version: None,
            name: None,
            wayland: false,
            limit: None,
        }
    }

    fn caps(&self) -> Caps {
        if self.off { Caps::NONE } else { Caps::x11() }
    }

    /// Takes the window's X11 id. Nothing is sent before the window
    /// shows.
    fn before_show(&mut self, w: &Expect, _want: &Placement) -> Result<Ticket, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        self.pending = w.xid;
        Ok(Ticket {
            since: w.since,
            mapped: w.mapped,
            rule: None,
        })
    }

    /// Reads the window's desktop and, when another one is wanted and the
    /// wanted one exists, asks for it once. A floating state and a
    /// position fail; the monitor and the size are the shell's own
    /// business with the toolkit.
    fn after_show(&mut self, _t: Ticket, want: &Placement) -> Result<Done, PlaceError> {
        if self.off {
            return Err(PlaceError::Off);
        }
        let xid = self.pending.take().ok_or(PlaceError::NotFound)?;
        let count = self.count()?;
        let now = self.call(|c| c.desktop_of(xid))?;
        let mut facts = Facts {
            workspace: workspace_of_desktop(now, count),
            ..Facts::default()
        };
        let workspace = match &want.workspace {
            None => Part::NotAsked,
            Some(wanted) => match desktop_of_workspace(wanted, count) {
                None => Part::Failed,
                Some(target) if target == now => Part::Applied,
                // A window on every desktop is left there.
                Some(_) if now == ALL_DESKTOPS => Part::Failed,
                Some(target) => {
                    let last = self.move_and_wait(xid, target);
                    if let Some(last) = last {
                        facts.workspace = workspace_of_desktop(last, count);
                    }
                    if last == Some(target) {
                        Part::Applied
                    } else {
                        Part::Failed
                    }
                }
            },
        };
        let window = Handle(self.next);
        self.next += 1;
        self.bound.push(Bound {
            window,
            xid,
            facts: facts.clone(),
        });
        Ok(Done {
            window,
            workspace,
            monitor: Part::NotAsked,
            floating: not_asked_unless(want.floating == Some(true)),
            position: not_asked_unless(want.position.is_some()),
            size: Part::NotAsked,
            facts,
        })
    }

    /// Reads the desktop of every window it found, and reports those that
    /// moved and those that are gone. The X server sends this process no
    /// word of a move, so this is read when the shell wakes the adapter.
    fn poll(&mut self) -> Vec<Change> {
        if self.off || self.bound.is_empty() {
            return std::mem::take(&mut self.changes);
        }
        let Ok(count) = self.count() else {
            return std::mem::take(&mut self.changes);
        };
        let mut i = 0;
        while i < self.bound.len() {
            let xid = self.bound[i].xid;
            match self.call(|c| c.desktop_of(xid)) {
                Ok(now) => {
                    let facts = Facts {
                        workspace: workspace_of_desktop(now, count),
                        ..Facts::default()
                    };
                    let b = &mut self.bound[i];
                    if facts != b.facts {
                        b.facts = facts.clone();
                        self.changes.push(Change {
                            window: b.window,
                            what: What::Moved(facts),
                        });
                    }
                    i += 1;
                }
                Err(PlaceError::NotOurs) => {
                    let gone = self.bound.swap_remove(i);
                    self.changes.push(Change {
                        window: gone.window,
                        what: What::Closed,
                    });
                }
                Err(_) => break,
            }
        }
        std::mem::take(&mut self.changes)
    }

    fn forget(&mut self, w: Handle) {
        self.bound.retain(|b| b.window != w);
    }
}

#[cfg(test)]
#[path = "x11_tests.rs"]
mod tests;
