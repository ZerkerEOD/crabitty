//! The behaviour of the plugin part: the actions that open the screen, and
//! the branch mark that follows the focused pane of each window.
//!
//! Rules of the mark:
//! - The state of a repository is asked when the focus or a pane's folder
//!   changes, and every [`TICK`] for the focused pane of the window that has
//!   the keyboard. Nothing is asked for a window in the background.
//! - At most one question in one call of the host, so that a slow
//!   repository cannot hold a call longer than the host waits for it, and at
//!   least [`SPACING`] between two. What has to wait is asked from a timer.
//! - A question the host refuses for being one too many is asked again at
//!   the next tick, never sooner.
//! - A repository that is slow to read is asked for less often ([`PATIENCE`]).
//! - With the setting off there is no item, no question and no timer.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::hosts::Placement;

use super::events::{Event, PANE_STATE, PANES, SETTINGS};
use super::host::Host;
use super::mark::{self, Shown};
use crate::SCREEN_WORD;

/// How often the focused pane is asked for again, in milliseconds.
pub const TICK: u32 = 5_000;
/// The least time between two questions, in milliseconds.
pub const SPACING: u64 = 500;
/// How long the item says why the screen did not open, in milliseconds.
pub const TOLD: u32 = 8_000;
/// The tick leaves a repository alone for this many times as long as its
/// last read took.
pub const PATIENCE: u64 = 10;
/// A read that took longer than this leaves too little of the host's
/// patience for opening the screen in the same call, in milliseconds.
const SLOW: u64 = 2_000;
/// Longest folder given on.
const MAX_FOLDER: usize = 4096;

/// The settings this part uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Settings {
    open_in: Placement,
    mark: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            open_in: Placement::NewTab,
            mark: true,
        }
    }
}

impl Settings {
    fn read(list: &[(String, String)]) -> Self {
        let get = |key: &str| {
            let text = &list.iter().find(|(k, _)| k == key)?.1;
            toml::from_str::<toml::Table>(&format!("v = {text}"))
                .ok()?
                .remove("v")
        };
        let d = Self::default();
        Self {
            open_in: match get("open_in").as_ref().and_then(toml::Value::as_str) {
                Some("split") => Placement::SplitRight,
                Some("window") => Placement::NewWindow,
                // The screen's own pane cannot be meant from outside it.
                _ => Placement::NewTab,
            },
            mark: get("branch_mark")
                .and_then(|v| v.as_bool())
                .unwrap_or(d.mark),
        }
    }
}

/// What is known of a pane's folder.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Known {
    /// The folder the pane had reported when it was asked for.
    folder: Option<String>,
    /// The folder is one of this computer.
    here: bool,
    /// The mark, when it is in a repository.
    mark: Option<Shown>,
}

/// The screen to open.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Opening {
    args: Vec<String>,
    folder: Option<String>,
    window: Option<u64>,
}

/// The plugin part.
#[derive(Debug, Default)]
pub struct App {
    settings: Settings,
    /// Events and the tick run: the mark is on.
    following: bool,
    /// The focused pane of each window, as far as it is known.
    focused: BTreeMap<u64, u64>,
    /// The window whose pane got the focus last.
    last: Option<u64>,
    known: HashMap<u64, Known>,
    /// Windows whose pane is to be asked for as soon as may be.
    waiting: BTreeSet<u64>,
    /// Windows whose pane is asked for at the next tick.
    later: BTreeSet<u64>,
    /// The pane and mark each window has.
    marks: HashMap<u64, (u64, Option<Shown>)>,
    /// Why the screen did not open, shown over the mark: by window, with the
    /// timer that ends it.
    told: HashMap<u64, (Shown, Option<u64>)>,
    /// What each window shows now.
    shown: HashMap<u64, Shown>,
    /// The repeating timer.
    tick: Option<u64>,
    /// The timer for what waits.
    soon: Option<u64>,
    /// Openings put off to a call of their own.
    openings: Vec<Opening>,
    /// When the next question may be asked.
    next_ms: u64,
    /// Before this the tick asks nothing.
    rest_ms: u64,
    /// An error already in the log.
    logged: Option<String>,
}

impl App {
    /// The plugin starts.
    pub fn activate(&mut self, h: &mut dyn Host) {
        if let Some(list) = h.settings() {
            self.settings = Settings::read(&list);
        }
        if self.settings.mark {
            self.follow(h);
        } else {
            self.rest(h);
        }
    }

    /// The mark is on: events, the tick, and the pane that has the focus.
    fn follow(&mut self, h: &mut dyn Host) {
        self.following = true;
        self.subscribe(h, PANES | PANE_STATE | SETTINGS);
        if self.tick.is_none() {
            self.tick = h.timer(TICK, true);
        }
        self.look(h);
        // Not in this call: the host waits for the start.
        if !self.waiting.is_empty() {
            self.wake(h, 0);
        }
    }

    /// The mark is off.
    fn rest(&mut self, h: &mut dyn Host) {
        self.following = false;
        for t in [self.tick.take(), self.soon.take()].into_iter().flatten() {
            h.cancel(t);
        }
        self.subscribe(h, SETTINGS);
        self.focused.clear();
        self.known.clear();
        self.waiting.clear();
        self.later.clear();
        self.last = None;
        let windows: Vec<u64> = self.marks.drain().map(|(w, _)| w).collect();
        for w in windows {
            self.draw(h, w);
        }
        // An opening that waited for that timer still opens.
        if !self.openings.is_empty() {
            self.wake(h, 0);
        }
    }

    fn subscribe(&mut self, h: &mut dyn Host, kinds: u8) {
        if let Err(e) = h.subscribe(kinds) {
            h.log(&format!("no events: {e}"));
        }
    }

    /// Finds the pane that has the focus now.
    fn look(&mut self, h: &mut dyn Host) {
        let panes = h.panes();
        let gone: Vec<u64> = self
            .focused
            .values()
            .copied()
            .filter(|p| !panes.iter().any(|i| i.id == *p))
            .collect();
        for p in gone {
            self.forget(h, p);
        }
        if let Some(p) = panes.iter().find(|p| p.focused) {
            self.focus(p.window, p.id, h);
        }
    }

    fn focus(&mut self, window: u64, pane: u64, h: &mut dyn Host) {
        // A pane that was moved is no longer the other window's.
        let left: Vec<u64> = self
            .focused
            .iter()
            .filter(|(w, p)| **p == pane && **w != window)
            .map(|(w, _)| *w)
            .collect();
        for w in left {
            self.leave(h, w);
        }
        self.focused.insert(window, pane);
        self.last = Some(window);
        self.waiting.insert(window);
    }

    /// A window has no known pane any more.
    fn leave(&mut self, h: &mut dyn Host, window: u64) {
        self.focused.remove(&window);
        self.waiting.remove(&window);
        self.later.remove(&window);
        if self.marks.remove(&window).is_some() {
            self.draw(h, window);
        }
        if self.last == Some(window) {
            self.last = None;
        }
    }

    /// A pane is gone.
    fn forget(&mut self, h: &mut dyn Host, pane: u64) {
        self.known.remove(&pane);
        let windows: Vec<u64> = self
            .focused
            .iter()
            .filter(|(_, p)| **p == pane)
            .map(|(w, _)| *w)
            .collect();
        for w in windows {
            self.leave(h, w);
        }
    }

    /// Events of the terminal.
    pub fn on_events(&mut self, h: &mut dyn Host, batch: &[Event]) {
        if batch.contains(&Event::Settings) {
            self.settings_changed(h);
        }
        if !self.following {
            return;
        }
        if batch.contains(&Event::Lost) {
            self.look(h);
        }
        // Of several panes that had the focus in one batch, only the last of
        // each window counts.
        let mut to: BTreeMap<u64, u64> = BTreeMap::new();
        // Closed panes are forgotten after the new focus is applied: a
        // window whose focused pane closed and whose other pane took the
        // focus in the same batch keeps its place in the strip, and shows
        // what is known of that pane at once.
        let mut closed: Vec<u64> = Vec::new();
        for e in batch {
            match *e {
                Event::Focused(p) => {
                    if let Some(i) = h.pane(p) {
                        to.insert(i.window, p);
                        self.last = Some(i.window);
                    }
                }
                Event::Folder(p) => {
                    self.known.remove(&p);
                    let windows = self.focused.iter().filter(|(_, q)| **q == p);
                    self.waiting.extend(windows.map(|(w, _)| *w));
                }
                Event::Closed(p) => {
                    to.retain(|_, q| *q != p);
                    closed.push(p);
                }
                Event::Settings | Event::Lost | Event::Other => {}
            }
        }
        let last = self.last;
        for (w, p) in to {
            self.focus(w, p, h);
        }
        for p in closed {
            self.forget(h, p);
        }
        self.last = last.filter(|w| self.focused.contains_key(w)).or(self.last);
        self.serve(h);
    }

    fn settings_changed(&mut self, h: &mut dyn Host) {
        let Some(list) = h.settings() else { return };
        let now = Settings::read(&list);
        let was = std::mem::replace(&mut self.settings, now);
        match (was.mark, now.mark) {
            (false, true) => self.follow(h),
            (true, false) => self.rest(h),
            _ => {}
        }
    }

    /// A timer ran out.
    pub fn on_timer(&mut self, h: &mut dyn Host, id: u64) {
        if self.soon == Some(id) {
            self.soon = None;
            // Opening waits for the window, so it has the call to itself.
            if !self.openings.is_empty() {
                let o = self.openings.remove(0);
                self.open(h, &o);
                if !self.openings.is_empty() || !self.waiting.is_empty() {
                    self.wake(h, 0);
                }
                return;
            }
            self.serve(h);
        } else if self.tick == Some(id) {
            self.waiting.append(&mut self.later);
            if h.now_ms() >= self.rest_ms
                && let Some(w) = self.last
                && let Some(p) = self.focused.get(&w)
                && h.pane(*p).is_some_and(|i| i.focused)
            {
                self.waiting.insert(w);
            }
            self.serve(h);
        } else if let Some(w) = self
            .told
            .iter()
            .find(|(_, (_, t))| *t == Some(id))
            .map(|(w, _)| *w)
        {
            self.told.remove(&w);
            self.draw(h, w);
        }
    }

    /// Wakes this part up after `ms`, or as soon as a timer can.
    fn wake(&mut self, h: &mut dyn Host, ms: u64) {
        if self.soon.is_none() {
            self.soon = h.timer(u32::try_from(ms).unwrap_or(TICK).max(100), false);
        }
    }

    /// Asks for one window that waits, when it may, and sees to the others.
    fn serve(&mut self, h: &mut dyn Host) {
        let now = h.now_ms();
        if !self.waiting.is_empty() && now >= self.next_ms {
            // The window in use first.
            let w = self
                .last
                .filter(|w| self.waiting.contains(w))
                .or_else(|| self.waiting.first().copied());
            if let Some(w) = w {
                self.waiting.remove(&w);
                self.ask(h, w);
            }
        }
        // A pane that has to wait must not stand under another one's mark.
        let waits: Vec<u64> = self.waiting.union(&self.later).copied().collect();
        for w in waits {
            let Some(p) = self.focused.get(&w).copied() else {
                continue;
            };
            if self.marks.get(&w).is_some_and(|(q, _)| *q != p) {
                let mark = self.known.get(&p).and_then(|k| k.mark.clone());
                self.put(h, w, p, mark);
            }
        }
        if !self.waiting.is_empty() {
            let wait = self.next_ms.saturating_sub(h.now_ms());
            self.wake(h, wait);
        }
    }

    /// Asks for the pane of `window` and shows the answer.
    fn ask(&mut self, h: &mut dyn Host, window: u64) {
        let Some(pane) = self.focused.get(&window).copied() else {
            return;
        };
        let Some(info) = h.pane(pane) else {
            self.forget(h, pane);
            return;
        };
        if info.window != window {
            // It moved. The pane that has the focus here now, and in the
            // other window, is told by an event.
            self.leave(h, window);
            return;
        }
        if self.question(h, pane, info.cwd).is_some() {
            let mark = self.known.get(&pane).and_then(|k| k.mark.clone());
            self.put(h, window, pane, mark);
        } else if self.focused.contains_key(&window) {
            self.later.insert(window);
        }
    }

    /// Asks the host for the state of `pane`, whose folder is `folder`.
    /// Whether the folder is one of this computer; `None`: no answer now.
    fn question(&mut self, h: &mut dyn Host, pane: u64, folder: Option<String>) -> Option<bool> {
        let begun = h.now_ms();
        let answer = h.pane_state(pane);
        let took = h.now_ms().saturating_sub(begun);
        self.next_ms = begun.saturating_add(SPACING);
        self.rest_ms = begun.saturating_add(took.saturating_mul(PATIENCE));
        let (here, mark) = match answer {
            Ok(Some(s)) => (true, Some(mark::of(&s))),
            Ok(None) => (true, None),
            Err(WitError::Limited) => return None,
            Err(WitError::Gone) => {
                self.forget(h, pane);
                return None;
            }
            // Not known, or on another computer.
            Err(WitError::Unsupported(_)) => (false, None),
            Err(e) => {
                let text = format!("the branch of a pane could not be asked for: {e}");
                if self.logged.as_ref() != Some(&text) {
                    h.log(&text);
                    self.logged = Some(text);
                }
                (false, None)
            }
        };
        self.known.insert(pane, Known { folder, here, mark });
        Some(here)
    }

    fn put(&mut self, h: &mut dyn Host, window: u64, pane: u64, mark: Option<Shown>) {
        self.marks.insert(window, (pane, mark));
        self.draw(h, window);
    }

    /// Shows what the window should show, when that is something else.
    fn draw(&mut self, h: &mut dyn Host, window: u64) {
        let want = self
            .told
            .get(&window)
            .map(|(s, _)| s)
            .or_else(|| self.marks.get(&window)?.1.as_ref())
            .cloned();
        if self.shown.get(&window) == want.as_ref() {
            return;
        }
        h.show(window, want.as_ref());
        match want {
            Some(s) => self.shown.insert(window, s),
            None => self.shown.remove(&window),
        };
    }

    /// Runs an action. A reason not to open is told in the status item, not
    /// here; an error here is an action or argument that makes no sense.
    ///
    /// # Errors
    /// What the action's banner says.
    pub fn run_action(
        &mut self,
        h: &mut dyn Host,
        id: &str,
        argument: Option<&str>,
        window: Option<u64>,
        pane: Option<u64>,
    ) -> Result<(), String> {
        let activity = match id {
            "open" => false,
            "activity" => true,
            _ => return Err("there is no such action".to_owned()),
        };
        let begun = h.now_ms();
        let folder = match argument {
            Some(a) => Some(usable(a).ok_or("the folder must be a whole path that can be shown")?),
            None => pane.and_then(|p| self.folder_of(h, p)),
        };
        let mut args = vec![SCREEN_WORD.to_owned()];
        if let Some(f) = &folder {
            args.extend(["--at".to_owned(), f.clone()]);
        }
        if activity {
            args.extend(["--page".to_owned(), "activity".to_owned()]);
        }
        let opening = Opening {
            args,
            folder,
            window,
        };
        if h.now_ms().saturating_sub(begun) > SLOW {
            self.openings.push(opening);
            // The timer that runs may be for later: this must not wait.
            if let Some(t) = self.soon.take() {
                h.cancel(t);
            }
            self.wake(h, 0);
        } else {
            self.open(h, &opening);
        }
        Ok(())
    }

    /// The folder of a pane, when it is known to be one of this computer.
    fn folder_of(&mut self, h: &mut dyn Host, pane: u64) -> Option<String> {
        let info = h.pane(pane)?;
        let folder = usable(info.cwd.as_deref()?)?;
        // What is known is kept right only while the events come.
        let here = match self.known.get(&pane) {
            Some(k) if self.following && k.folder == info.cwd => k.here,
            _ => {
                let here = self.question(h, pane, info.cwd);
                if !self.following {
                    self.known.remove(&pane);
                }
                here?
            }
        };
        here.then_some(folder)
    }

    fn open(&mut self, h: &mut dyn Host, o: &Opening) {
        let r = h.open(
            &o.args,
            o.folder.as_deref(),
            self.settings.open_in,
            o.window,
        );
        let why = match r {
            Ok(_) => return,
            // A new window's pane is not known yet, which the host tells as
            // an error although the window opens.
            Err(WitError::Other(m)) if m.contains(crabitty_core::plugins::OPENED_IN_NEW_WINDOW) => {
                return;
            }
            Err(WitError::Limited) => "there were too many requests at once".to_owned(),
            Err(WitError::Denied(_)) => "it is not allowed to open a pane".to_owned(),
            Err(WitError::Gone) => "the window is not there any more".to_owned(),
            Err(WitError::Quota | WitError::Cancelled) => String::new(),
            Err(WitError::Invalid(m) | WitError::Unsupported(m) | WitError::Other(m)) => m,
        };
        let item = mark::refused(&why);
        h.log(&item.tooltip);
        let Some(window) = o.window.or(self.last) else {
            return;
        };
        let timer = h.timer(TOLD, false);
        if let Some((_, Some(old))) = self.told.remove(&window) {
            h.cancel(old);
        }
        // Without a timer it would stay for good.
        if timer.is_some() {
            self.told.insert(window, (item, timer));
        }
        self.draw(h, window);
    }
}

/// A folder as an argument for the screen: a whole path of this system
/// without control characters. A pane on Windows reports `/C:/folder`.
fn usable(folder: &str) -> Option<String> {
    let b = folder.as_bytes();
    let drive = b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':';
    let f = if cfg!(windows) && drive {
        &folder[1..]
    } else {
        folder
    };
    (f.len() <= MAX_FOLDER
        && !f.chars().any(char::is_control)
        && std::path::Path::new(f).is_absolute())
    .then(|| f.to_owned())
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
