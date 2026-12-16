//! The window's status bar (`[status_bar]`): one row under the tab strip
//! (`show = "top"`) or along the window's bottom edge (`show = "bottom"`,
//! below the tray), drawn from the shared model
//! ([`crate::status_bar`]) in the strip's colours. With `show = "off"`, the
//! default, nothing here runs and the window is as it was without a bar.
//!
//! **What it shows.** The window fills a [`BarInput`] from what it knows:
//! the session's name (a plain window's own name) with the label's tooltip,
//! the computer, the tabs, the parked tasks, the focused pane's jobs,
//! folder and program, the marks of a session window (who else sees or
//! drives it, read-only, the state of its link), the plugins' status
//! items, the time in the person's own zone, the figures of the computer
//! the session runs on and the first line of the person's commands.
//!
//! **Where the figures come from.**
//! - A session window asks its session's daemon through the link
//!   ([`SessionLink::stats_subscribe`](crate::session::SessionLink::stats_subscribe))
//!   while a list holds a figure or a command the daemon's computer runs
//!   (`on = "session"`), and ends the request when no list does any more,
//!   when the session ends or the window detaches, and when the window
//!   closes. A daemon that is older answers that it cannot: every figure
//!   then shows `–` with a tooltip that says why, never this computer's
//!   figures in their place. Another account's session is asked for no
//!   disk and no command.
//! - A plain window reads this computer's figures from one sampler shared
//!   by every window of the process ([`Hub`]), on a thread of its own (a
//!   disk of a hung network mount blocks that thread, never a window),
//!   which runs only while some window shows a figure.
//! - Commands with `on = "here"` run on this computer through the figures
//!   crate's runner, each on a thread of its own and never twice at once,
//!   at the command's interval. A read-only attachment and another
//!   account's session run none.
//!
//! **When it is drawn.** The line is made again at every wake and every
//! frame, and the window asks for a frame only when its text changed. A
//! frame says when the bar must be drawn again (the next minute or second
//! a time item shows, the next run of a command) through its wake time, so
//! a window that is not drawn (minimised, hidden) asks for nothing more,
//! and while a changed line waits for its frame the shared sampler does
//! not wake the window and no command is started for it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crabitty_config::status_bar::{BarCommand, BarItem, BarShow, StatusBar};
use crabitty_hoststat::command::{self, Output, RunError, Slot, Spec};
use crabitty_hoststat::{Disk, MAX_DISKS, Sample, Sampler, What};
use crabitty_render::ChromeItem;

use super::TerminalWindow;
use super::session::SessionEnd;
use crate::chrome::{BarLayout, ChromeHit, ChromeState};
use crate::layout::Rect;
use crate::session::{CallRefused, ConnectionState, HostFigures, Role, StatsSpec};
use crate::shown_time::Zone;
use crate::status_bar::{
    BarFigures, BarHit, BarInput, BarLine, BarMarks, BarNeeds, BarPlugin, BarSpec, BarTab,
    control_mark_text, next_wake, render, shared_text, what_to_sample,
};
use crate::{Host, Waker};

/// What runs a command: the figures crate's runner, or a test's.
pub(super) type Runner = Arc<dyn Fn(&Spec, Duration) -> Result<Output, RunError> + Send + Sync>;

/// Most characters of a command's last output in its tooltip.
const COMMAND_TOOLTIP_CHARS: usize = 256;

/// Most characters of the session's name and the computer's.
const NAME_CHARS: usize = 64;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Milliseconds since 1970 by this computer's clock.
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// What a command entry runs: its words without a shell, else its line
/// through the system shell when `shell` is set; `None` when it names
/// nothing to run.
pub(super) fn command_spec(c: &BarCommand) -> Option<Spec> {
    if !c.argv.is_empty() {
        return Some(Spec::Argv(c.argv.clone()));
    }
    if c.shell {
        return c
            .command
            .clone()
            .filter(|l| !l.trim().is_empty())
            .map(Spec::Shell);
    }
    None
}

/// A `disk:PATH` folder as this computer reads it: `~` at its start is
/// the account's home folder.
fn expand_home(path: &str) -> PathBuf {
    let Some(home) = super::title::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return PathBuf::from(home);
    }
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => PathBuf::from(home).join(rest),
        None => PathBuf::from(path),
    }
}

// ============================================================ the sampler

/// Where the shared sampler's samples come from.
#[derive(Clone, Debug)]
pub(super) enum Source {
    /// This computer ([`Sampler`]).
    Computer,
    /// Always this sample (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    Fixed(Sample),
}

/// One window's wish for figures.
struct HubWish {
    id: u64,
    what: What,
    disks: Vec<PathBuf>,
    every: Duration,
    waker: Arc<dyn Waker>,
    /// The newest sample, until the window takes it.
    fresh: Option<Sample>,
    /// A changed line waits for its frame: the window is not woken.
    quiet: bool,
}

#[derive(Default)]
struct HubState {
    next: u64,
    wishes: Vec<HubWish>,
    /// The sampling thread runs.
    thread: bool,
    /// Changes when a wish comes or goes (the thread looks again).
    generation: u64,
    /// Samples taken (tests).
    samples: u64,
}

/// The process's sampler of this computer's figures, shared by every plain
/// window: one thread, which runs only while some window has a wish, reads
/// what all the wishes together ask for at the shortest of their
/// intervals, and wakes each window with a new sample.
pub(super) struct Hub {
    state: Mutex<HubState>,
    changed: Condvar,
    source: Source,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    /// A sampler of its own (tests use one each).
    pub(super) fn new(source: Source) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HubState::default()),
            changed: Condvar::new(),
            source,
        })
    }

    /// The process's sampler.
    pub(super) fn shared() -> Arc<Self> {
        static HUB: OnceLock<Arc<Hub>> = OnceLock::new();
        HUB.get_or_init(|| Self::new(Source::Computer)).clone()
    }

    /// Adds a wish; the thread starts when it is the first.
    pub(super) fn subscribe(
        self: &Arc<Self>,
        what: What,
        disks: Vec<String>,
        every: Duration,
        waker: Arc<dyn Waker>,
    ) -> Ticket {
        let mut st = lock(&self.state);
        st.next += 1;
        let id = st.next;
        st.wishes.push(HubWish {
            id,
            what,
            disks: disks.iter().map(|d| expand_home(d)).collect(),
            every: every.max(Duration::from_secs(1)),
            waker,
            fresh: None,
            quiet: false,
        });
        st.generation = st.generation.wrapping_add(1);
        if !st.thread {
            let hub = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("status-figures".into())
                .spawn(move || hub.run());
            st.thread = spawned.is_ok();
        }
        drop(st);
        self.changed.notify_all();
        Ticket {
            hub: Arc::clone(self),
            id,
            what,
            disks,
            every,
        }
    }

    fn unsubscribe(&self, id: u64) {
        let mut st = lock(&self.state);
        st.wishes.retain(|w| w.id != id);
        st.generation = st.generation.wrapping_add(1);
        drop(st);
        self.changed.notify_all();
    }

    /// Whether the sampling thread runs (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn sampling(&self) -> bool {
        lock(&self.state).thread
    }

    /// Waits until the thread has ended, at most `limit` (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn wait_idle(&self, limit: Duration) -> bool {
        let st = lock(&self.state);
        let (st, _) = self
            .changed
            .wait_timeout_while(st, limit, |st| st.thread)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !st.thread
    }

    /// Waits until at least `n` samples were taken, at most `limit`
    /// (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn wait_samples(&self, n: u64, limit: Duration) -> bool {
        let st = lock(&self.state);
        let (st, _) = self
            .changed
            .wait_timeout_while(st, limit, |st| st.samples < n)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.samples >= n
    }

    /// The sampling thread: until no wish is left.
    fn run(self: Arc<Self>) {
        let mut sampler: Option<Sampler> = None;
        loop {
            let (what, disks, every) = {
                let mut st = lock(&self.state);
                if st.wishes.is_empty() {
                    st.thread = false;
                    drop(st);
                    self.changed.notify_all();
                    return;
                }
                let mut what = What::NONE;
                let mut disks: Vec<PathBuf> = Vec::new();
                let mut every = Duration::MAX;
                for w in &st.wishes {
                    what.cpu |= w.what.cpu;
                    what.load |= w.what.load;
                    what.memory |= w.what.memory;
                    what.battery |= w.what.battery;
                    what.uptime |= w.what.uptime;
                    for d in &w.disks {
                        if !disks.contains(d) && disks.len() < MAX_DISKS {
                            disks.push(d.clone());
                        }
                    }
                    every = every.min(w.every);
                }
                (what, disks, every)
            };
            // Read with no lock held: a disk may block for long.
            let sample = match &self.source {
                Source::Computer => {
                    let s = sampler.get_or_insert_with(|| Sampler::new(what, disks.clone()));
                    s.reconfigure(what, disks);
                    s.sample()
                }
                Source::Fixed(s) => s.clone(),
            };
            let mut st = lock(&self.state);
            st.samples += 1;
            let mut wake = Vec::new();
            for w in &mut st.wishes {
                w.fresh = Some(sample.clone());
                if !w.quiet {
                    wake.push(Arc::clone(&w.waker));
                }
            }
            let generation = st.generation;
            drop(st);
            self.changed.notify_all();
            for w in wake {
                w.wake();
            }
            // The interval, or less when a wish came or went.
            let st = lock(&self.state);
            let (st, _) = self
                .changed
                .wait_timeout_while(st, every, |st| {
                    st.generation == generation && !st.wishes.is_empty()
                })
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(st);
        }
    }
}

/// A window's wish at the [`Hub`]; dropping it takes the wish back.
pub(super) struct Ticket {
    hub: Arc<Hub>,
    id: u64,
    what: What,
    /// The `disk:PATH` folders as the items name them.
    disks: Vec<String>,
    every: Duration,
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket").field("id", &self.id).finish()
    }
}

impl Ticket {
    /// Whether this wish is the one asked for.
    fn is_for(&self, what: What, disks: &[String], every: Duration) -> bool {
        self.what == what && self.disks == disks && self.every == every
    }

    /// The newest sample not taken yet, its disks named as the items name
    /// them (and only those).
    pub(super) fn take(&self) -> Option<Sample> {
        let mut sample = {
            let mut st = lock(&self.hub.state);
            st.wishes
                .iter_mut()
                .find(|w| w.id == self.id)
                .and_then(|w| w.fresh.take())?
        };
        let read = std::mem::take(&mut sample.disks);
        sample.disks = self
            .disks
            .iter()
            .map(|named| {
                let path = expand_home(named);
                Disk {
                    path: PathBuf::from(named),
                    space: read.iter().find(|d| d.path == path).and_then(|d| d.space),
                }
            })
            .collect();
        Some(sample)
    }

    /// Whether a new sample wakes the window.
    fn set_quiet(&self, quiet: bool) {
        let mut st = lock(&self.hub.state);
        if let Some(w) = st.wishes.iter_mut().find(|w| w.id == self.id) {
            w.quiet = quiet;
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.id);
    }
}

// ============================================================== the state

/// One command this computer runs (`on = "here"`).
struct Local {
    name: String,
    spec: Option<Spec>,
    interval: Duration,
    timeout: Duration,
    /// At most one run of it at a time.
    slot: Slot,
    /// When it runs next; `None` while the window runs no commands.
    due: Option<Instant>,
}

/// Where the figures come from now.
#[derive(Debug, Default)]
enum Feed {
    /// Nowhere: no list holds a figure (or the bar is off).
    #[default]
    Off,
    /// The session's daemon. `asked`: the request the link took;
    /// `refused`: the request an older daemon could not take (not asked
    /// again until the lists change).
    Session {
        asked: Option<StatsSpec>,
        refused: Option<StatsSpec>,
    },
    /// This computer, through the shared sampler.
    Local(Ticket),
}

/// The line drawn last, where it was drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Drawn {
    bar: Rect,
    top: bool,
    line: BarLine,
}

/// The window's status bar.
pub(super) struct BarState {
    /// What it shows; `None` while `show = "off"`.
    spec: Option<BarSpec>,
    /// The spec without its interval, for the next time a time item
    /// changes; `None` without a time or date item.
    clock: Option<BarSpec>,
    needs: BarNeeds,
    figures: BarFigures,
    /// The latest first line of each command, by name.
    commands: BTreeMap<String, String>,
    zone: Option<Arc<Zone>>,
    local: Vec<Local>,
    /// Lines of finished local runs, for the window's thread.
    done: Arc<Mutex<Vec<(String, String)>>>,
    runner: Runner,
    feed: Feed,
    /// The sampler of plain windows; the process's unless a test set one.
    hub: Option<Arc<Hub>>,
    drawn: Option<Drawn>,
    /// A changed line waits for its frame.
    waiting: bool,
    /// The window may run commands (not read-only, not another account's
    /// session).
    may_run: bool,
    /// The window closed: nothing starts again.
    stopped: bool,
    /// Height last reported through `Host::chrome_changed`.
    pub(super) height: u32,
    /// A fixed clock, milliseconds since 1970 (tests).
    now_ms: Option<u64>,
    /// Runs of local commands started (tests).
    runs: usize,
}

impl std::fmt::Debug for BarState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BarState")
            .field("spec", &self.spec)
            .field("feed", &self.feed)
            .finish_non_exhaustive()
    }
}

impl BarState {
    /// The bar of `bar` (`[status_bar]`).
    pub(super) fn new(bar: &StatusBar) -> Self {
        let mut s = Self {
            spec: None,
            clock: None,
            needs: BarNeeds::default(),
            figures: BarFigures::Waiting,
            commands: BTreeMap::new(),
            zone: None,
            local: Vec::new(),
            done: Arc::new(Mutex::new(Vec::new())),
            runner: Arc::new(command::run),
            feed: Feed::Off,
            hub: None,
            drawn: None,
            waiting: false,
            may_run: true,
            stopped: false,
            height: 0,
            now_ms: None,
            runs: 0,
        };
        s.configure(bar);
        s
    }

    /// Takes the lists, formats, interval and commands of `bar`. Lines of
    /// commands still listed are kept; the figures are waited for again
    /// when what is read changed. The feed follows at the next wake.
    fn configure(&mut self, bar: &StatusBar) {
        let spec = (bar.show != BarShow::Off).then(|| BarSpec::from_config(bar));
        let needs = spec.as_ref().map(what_to_sample).unwrap_or_default();
        if needs.what != self.needs.what || needs.disks != self.needs.disks {
            self.figures = BarFigures::Waiting;
        }
        self.clock = spec.as_ref().and_then(|s| {
            s.items()
                .any(|i| matches!(i, BarItem::Time | BarItem::Date))
                .then(|| BarSpec {
                    interval: Duration::MAX,
                    ..s.clone()
                })
        });
        self.local = needs
            .local_commands()
            .map(|c| Local {
                name: c.name.clone(),
                spec: command_spec(c),
                interval: c.interval.as_std().max(Duration::from_secs(1)),
                timeout: c.timeout.as_std(),
                slot: Slot::new(),
                due: None,
            })
            .collect();
        self.commands
            .retain(|name, _| needs.commands.iter().any(|c| c.name == *name));
        if spec.is_some() && self.zone.is_none() {
            self.zone = Zone::try_local_shared();
        }
        self.needs = needs;
        self.spec = spec;
        self.drawn = None;
        self.waiting = false;
    }

    fn hub(&mut self) -> Arc<Hub> {
        Arc::clone(self.hub.get_or_insert_with(Hub::shared))
    }

    /// Whether figures (not only commands) are listed.
    fn wants_figures(&self) -> bool {
        self.needs.what.any() || !self.needs.disks.is_empty()
    }

    fn set_figures(&mut self, figures: BarFigures) {
        self.figures = figures;
    }
}

// ============================================================ the window

impl TerminalWindow {
    // --------------------------------------------------------- the strip

    /// The status bar shows the window's label (`session` in a list): the
    /// label leaves the strip, and a session window's strip follows
    /// `tabs.show` as any window's.
    pub(super) fn label_in_bar(&self) -> bool {
        self.bar
            .spec
            .as_ref()
            .is_some_and(|s| s.has(&BarItem::Session))
    }

    /// The places in the whole status list (the window's label and marks,
    /// then the plugins' segments) the strip keeps, in order; `None` when
    /// it keeps every one (the bar is off or takes none of them). The
    /// label leaves with `session` in a list, every plugin's segments with
    /// `plugins`, one plugin's with `plugin:ID`.
    pub(super) fn strip_status_kept(&self) -> Option<Vec<usize>> {
        let spec = self.bar.spec.as_ref()?;
        let label = spec.has(&BarItem::Session);
        let every_plugin = spec.has(&BarItem::Plugins);
        let plugins: Vec<&str> = spec
            .items()
            .filter_map(|i| match i {
                BarItem::Plugin(id) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        if !label && !every_plugin && plugins.is_empty() {
            return None;
        }
        let own = self.session_status().len();
        let mut kept: Vec<usize> = (0..own).filter(|i| !(label && *i == 0)).collect();
        for (k, seg) in self.plugin_status().iter().enumerate() {
            if !every_plugin && !plugins.contains(&seg.plugin.as_str()) {
                kept.push(own + k);
            }
        }
        Some(kept)
    }

    /// The place in the whole status list of the strip's status item `i`.
    pub(super) fn status_index_of_strip(&self, i: usize) -> usize {
        self.strip_status_kept()
            .and_then(|kept| kept.get(i).copied())
            .unwrap_or(i)
    }

    /// The pointer's state with status items numbered as the strip has
    /// them (the window keeps them numbered in the whole list).
    pub(super) fn strip_state(&self) -> ChromeState {
        let Some(kept) = self.strip_status_kept() else {
            return self.chrome_state;
        };
        let map = |h: Option<ChromeHit>| match h {
            Some(ChromeHit::Status(i)) => kept.iter().position(|k| *k == i).map(ChromeHit::Status),
            other => other,
        };
        ChromeState {
            hover: map(self.chrome_state.hover),
            pressed: map(self.chrome_state.pressed),
        }
    }

    // ---------------------------------------------------------- the line

    fn bar_now_ms(&self) -> u64 {
        self.bar.now_ms.unwrap_or_else(wall_ms)
    }

    /// What the bar shows now.
    fn bar_input(&self, now_ms: u64) -> BarInput {
        let (icon_side, icon_gap) =
            crate::chrome::bar_icon_metrics(self.renderer.geometry().surface.scale.0);
        let chrome = self.chrome_model();
        let tabs = chrome
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| BarTab {
                title: t.title.clone(),
                active: i == chrome.active,
                zoomed: t.zoomed,
                bell: t.bell,
                activity: t.activity,
            })
            .collect();
        let focused = self.panes.get(&self.focused_pane());
        let local = self.session.is_none() || self.session_of_this_machine();
        let folder = focused.and_then(|st| {
            let cwd = st.cwd.as_ref()?;
            // The account's home only for a folder of this computer.
            let here = cwd.host.as_deref().is_none_or(|h| {
                h.eq_ignore_ascii_case("localhost")
                    || super::actions::local_host_name().is_some_and(|l| h.eq_ignore_ascii_case(&l))
            });
            let home = (local && here).then(super::title::home_dir).flatten();
            Some(super::overview_model::tilde(&cwd.path, home.as_deref()))
        });
        let program = focused.map(|st| {
            let facts = Self::title_facts(st);
            facts.foreground.unwrap_or(facts.shell)
        });
        let jobs = focused.map_or(0, |st| st.jobs.live().count());
        let mode = self.search_has_keyboard().then(|| "SEARCH".to_owned());
        let (session, host, marks) = match &self.session {
            Some(s) => {
                let name = crate::notify::sanitize(&s.info.name, NAME_CHARS);
                let name = if name.is_empty() {
                    "session".to_owned()
                } else {
                    name
                };
                let guest_of = s.guest_of();
                let connection = match &s.end {
                    Some(SessionEnd::Ended(_)) => ConnectionState::Closed("ended".into()),
                    Some(SessionEnd::Detached { .. }) => ConnectionState::Closed("detached".into()),
                    Some(SessionEnd::Closed(why)) => ConnectionState::Closed(why.clone()),
                    None => s.info.state.clone(),
                };
                // The programs mark is held as the strip's is (`calm`).
                let held = self.calm.held;
                let marks = BarMarks {
                    viewport: self.session_part().is_some(),
                    shared: shared_text(&s.roster, guest_of.as_deref(), s.info.role),
                    control: held.and_then(|h| control_mark_text(h.count, h.can_type)),
                    shared_count: s.others_count(),
                    control_count: held.map(|h| (h.count, h.can_type)),
                    read_only: s.info.role == Role::ReadOnly,
                    connection: Some(connection),
                };
                (
                    name,
                    crate::notify::sanitize(&s.info.host, NAME_CHARS),
                    marks,
                )
            }
            None => (
                crate::notify::sanitize(self.window_name(), NAME_CHARS),
                super::actions::local_host_name()
                    .map(|h| crate::notify::sanitize(&h, NAME_CHARS))
                    .unwrap_or_default(),
                BarMarks::default(),
            ),
        };
        BarInput {
            session,
            session_tooltip: Some(self.chip_tooltip()),
            host,
            tabs,
            tray: self.tray.tasks().iter().map(|t| t.state).collect(),
            jobs,
            mode,
            marks,
            prefix: None,
            folder,
            program,
            figures: self.bar.figures.clone(),
            commands: self.bar.commands.clone(),
            plugins: self.plugin_status().iter().map(BarPlugin::from).collect(),
            now_ms,
            zone: self.bar.zone.clone(),
            icons: self.icons(),
            icon_side,
            icon_gap,
        }
    }

    /// The bar's box and its line now; `None` while it is off or has no
    /// room.
    fn bar_view(&self) -> Option<(BarLayout, BarLine)> {
        let spec = self.bar.spec.as_ref()?;
        let g = self.renderer.geometry();
        let bands = self.bands();
        let rect = bands.bar(g.surface.width, g.surface.height)?;
        let scale = g.surface.scale.0;
        let input = self.bar_input(self.bar_now_ms());
        let width = BarLayout::line_width(rect[2], scale);
        let mut line = render(spec, &input, width, &|s| self.renderer.chrome_text_width(s));
        // A command's item shows its whole last output as its tooltip.
        for seg in line
            .left
            .iter_mut()
            .chain(line.center.iter_mut())
            .chain(line.right.iter_mut())
        {
            if let BarHit::Command(name) = &seg.hit {
                seg.tooltip = self
                    .bar
                    .commands
                    .get(name)
                    .map(|l| crate::notify::sanitize(l, COMMAND_TOOLTIP_CHARS))
                    .filter(|l| !l.is_empty());
            }
        }
        let layout = BarLayout::compute(rect, bands.bar_top > 0, &line, scale);
        Some((layout, line))
    }

    /// The bar's items for the frame: the line the frame made.
    pub(super) fn bar_items(&self) -> Vec<ChromeItem> {
        let (layout, line) = match &self.bar.drawn {
            Some(d) => {
                let scale = self.renderer.geometry().surface.scale.0;
                (
                    BarLayout::compute(d.bar, d.top, &d.line, scale),
                    d.line.clone(),
                )
            }
            None => match self.bar_view() {
                Some(v) => v,
                None => return Vec::new(),
            },
        };
        let scale = self.renderer.geometry().surface.scale.0;
        crate::chrome::bar_items(
            &line,
            &layout,
            &self.chrome_colors(),
            &self.chrome_state,
            scale,
            self.focused,
            self.transparent_strip,
        )
    }

    // ------------------------------------------------------------ pointer

    /// What the bar has at `(x, y)`: `None` outside it (or while a
    /// selection or a divider is dragged, which the bar does not take).
    pub(super) fn bar_hit(&self, x: f64, y: f64) -> Option<ChromeHit> {
        if self.bar.spec.is_none() || self.mouse.selecting.is_some() || self.mouse.divider.is_some()
        {
            return None;
        }
        // The pointer over the panes asks no line to be made.
        let g = self.renderer.geometry();
        let [rx, ry, rw, rh] = self
            .bands()
            .bar(g.surface.width, g.surface.height)?
            .map(f64::from);
        if x < rx || x >= rx + rw || y < ry || y >= ry + rh {
            return None;
        }
        let (layout, _) = self.bar_view()?;
        layout.hit(x, y)
    }

    /// The tooltip of the bar's segment `i`: the label's for the session,
    /// a plugin's own, a command's whole last output, the whole text of a
    /// segment that was cut.
    pub(super) fn bar_tooltip(&self, i: usize) -> Option<String> {
        let (_, line) = self.bar_view()?;
        line.segments().nth(i)?.tooltip.clone()
    }

    /// A click on the bar's segment `i` at `(x, y)`: the session's opens
    /// the label's menu, a tab's selects the tab, a plugin's runs its
    /// action as in the strip. A command's does nothing (its tooltip
    /// shows its output).
    pub(super) fn bar_clicked(&mut self, host: &mut dyn Host, i: usize, x: f64, y: f64) {
        let Some((_, line)) = self.bar_view() else {
            return;
        };
        let Some(hit) = line.segments().nth(i).map(|s| s.hit.clone()) else {
            return;
        };
        match hit {
            BarHit::Session => host.show_menu(&self.chip_menu(), x, y),
            BarHit::Tab(k) => {
                if let Some(id) = self.chrome_model().tabs.get(k).map(|t| t.id) {
                    self.select_tab_id(host, id);
                }
            }
            BarHit::Plugin { plugin, item } => {
                let own = self.session_status().len();
                if let Some(k) = self
                    .plugin_status()
                    .iter()
                    .position(|s| s.plugin == plugin && s.item == item)
                {
                    self.status_clicked(host, own + k);
                }
            }
            BarHit::Command(_) | BarHit::Nothing => {}
        }
    }

    // ------------------------------------------------------------ figures

    /// A sample from the session's daemon. Whether to redraw is decided
    /// when the line is made again (`bar_wake`).
    pub(super) fn bar_host_stats(&mut self, f: HostFigures) -> bool {
        let Feed::Session {
            asked: Some(asked), ..
        } = &self.bar.feed
        else {
            // Not asked for (any more): dropped.
            return false;
        };
        // Only the commands this window asked the session's computer for:
        // a daemon names no item of its own choosing and never replaces
        // the line of a command this computer runs.
        let lines: Vec<(String, String)> = f
            .commands
            .into_iter()
            .filter(|(name, _)| asked.commands.contains(name))
            .collect();
        self.bar.set_figures(BarFigures::Sample(f.sample));
        self.bar.commands.extend(lines);
        false
    }

    /// The feed follows the lists and the window: a session window asks
    /// its daemon, a plain window the shared sampler, and either stops
    /// asking when no list holds a figure, when the session ended or the
    /// window detached, when the bar is off and when the window closed.
    fn bar_feed(&mut self, now: Instant) {
        let wanted = self.bar.spec.is_some() && !self.bar.stopped;
        let figures = wanted && self.bar.wants_figures();
        let every = self
            .bar
            .spec
            .as_ref()
            .map_or(Duration::from_secs(2), |s| s.interval);
        let needs = self.bar.needs.clone();
        let may_run;
        match &self.session {
            Some(s) => {
                let guest = s.guest_of().is_some();
                may_run = wanted && !guest && s.info.role != Role::ReadOnly;
                let commands = if may_run {
                    needs.session_commands()
                } else {
                    Vec::new()
                };
                let want =
                    (wanted && s.end.is_none() && (figures || !commands.is_empty())).then(|| {
                        StatsSpec {
                            every_ms: u32::try_from(every.as_millis()).unwrap_or(u32::MAX),
                            what: needs.what,
                            // Another account's daemon is told of no folder.
                            disks: if guest {
                                Vec::new()
                            } else {
                                needs.disks.clone()
                            },
                            commands,
                        }
                    });
                if !matches!(self.bar.feed, Feed::Session { .. }) {
                    // A plain window became a session's: this computer's
                    // figures are not the session's.
                    self.bar.feed = Feed::Session {
                        asked: None,
                        refused: None,
                    };
                    self.bar.figures = BarFigures::Waiting;
                }
                let Feed::Session { asked, refused } = &mut self.bar.feed else {
                    return;
                };
                if *asked != want {
                    match &want {
                        None => {
                            if asked.take().is_some() {
                                s.link.stats_unsubscribe();
                            }
                        }
                        Some(w) if refused.as_ref() == Some(w) => {}
                        Some(w) => match s.link.stats_subscribe(w.clone()) {
                            Ok(()) => {
                                *asked = Some(w.clone());
                                *refused = None;
                                if self.bar.figures == BarFigures::OlderDaemon {
                                    self.bar.figures = BarFigures::Waiting;
                                }
                            }
                            Err(CallRefused::Unsupported) => {
                                if asked.take().is_some() {
                                    s.link.stats_unsubscribe();
                                }
                                *refused = Some(w.clone());
                                self.bar.figures = BarFigures::OlderDaemon;
                            }
                            // Asked again at the next wake.
                            Err(CallRefused::NotConnected) => {}
                        },
                    }
                }
            }
            None => {
                may_run = wanted;
                if figures {
                    let keep = matches!(
                        &self.bar.feed,
                        Feed::Local(t) if t.is_for(needs.what, &needs.disks, every)
                    );
                    if !keep {
                        let waker = self.pane().waker().clone();
                        let hub = self.bar.hub();
                        // The old wish goes before the new one comes.
                        self.bar.feed = Feed::Off;
                        self.bar.feed = Feed::Local(hub.subscribe(
                            needs.what,
                            needs.disks.clone(),
                            every,
                            waker,
                        ));
                        if self.bar.figures == BarFigures::OlderDaemon {
                            self.bar.figures = BarFigures::Waiting;
                        }
                    }
                } else if !matches!(self.bar.feed, Feed::Off) {
                    self.bar.feed = Feed::Off;
                }
            }
        }
        if !wanted {
            // Anything asked for was taken back above.
            self.bar.feed = Feed::Off;
        }
        self.bar.may_run = may_run;
        for l in &mut self.bar.local {
            if !may_run {
                l.due = None;
            } else if l.due.is_none() {
                l.due = Some(now);
            }
        }
    }

    /// Takes in what came since: lines of finished local runs, a sample of
    /// the shared sampler.
    fn bar_collect(&mut self) {
        for (name, line) in std::mem::take(&mut *lock(&self.bar.done)) {
            self.bar.commands.insert(name, line);
        }
        if let Feed::Local(t) = &self.bar.feed
            && let Some(s) = t.take()
        {
            self.bar.figures = BarFigures::Sample(s);
        }
    }

    /// Starts every local command that is due and not running yet.
    fn bar_tick(&mut self, now: Instant) {
        if !self.bar.may_run || self.bar.stopped {
            return;
        }
        let waker = self.pane().waker().clone();
        let bar = &mut self.bar;
        for l in &mut bar.local {
            let Some(due) = l.due else {
                continue;
            };
            if due > now {
                continue;
            }
            l.due = Some(now + l.interval);
            let Some(spec) = l.spec.clone() else {
                continue;
            };
            // Still running from the last time: this turn is skipped.
            let Some(taken) = l.slot.try_take() else {
                continue;
            };
            let (name, timeout) = (l.name.clone(), l.timeout);
            let (runner, done, waker) = (bar.runner.clone(), bar.done.clone(), waker.clone());
            let spawned = std::thread::Builder::new()
                .name("status-command".into())
                .spawn(move || {
                    let line = runner(&spec, timeout).map_or_else(|_| String::new(), |o| o.line);
                    drop(taken);
                    lock(&done).push((name, line));
                    waker.wake();
                });
            if spawned.is_ok() {
                bar.runs += 1;
            }
        }
    }

    /// When the bar must be drawn again at the latest: the next minute or
    /// second a time item shows, the next run of a command. Figures need
    /// no time of their own: they wake the window when they come.
    fn bar_next(&self, now: Instant) -> Option<Instant> {
        let clock = self
            .bar
            .clock
            .as_ref()
            .map(|c| now + next_wake(c, self.bar_now_ms()));
        self.bar
            .local
            .iter()
            .filter_map(|l| l.due)
            .chain(clock)
            .min()
    }

    // -------------------------------------------------------- the rhythm

    /// At every wake: the feed follows the window, what came is taken in,
    /// due commands start, and the line is made again. Returns whether its
    /// text changed (then a frame is asked for, and until it comes the
    /// window is not woken for figures and starts no command).
    pub(super) fn bar_wake(&mut self, now: Instant) -> bool {
        if self.bar.spec.is_none() {
            // Off: a feed left from before goes.
            if !matches!(self.bar.feed, Feed::Off) {
                self.bar_feed(now);
            }
            return false;
        }
        self.bar_feed(now);
        self.bar_collect();
        if !self.bar.waiting {
            self.bar_tick(now);
        }
        let view = self.bar_view();
        let same = match (&view, &self.bar.drawn) {
            (Some((layout, line)), Some(d)) => d.bar == layout.bar && d.line == *line,
            (None, None) => true,
            _ => false,
        };
        if same {
            return false;
        }
        self.bar.waiting = true;
        if let Feed::Local(t) = &self.bar.feed {
            t.set_quiet(true);
        }
        true
    }

    /// At every frame: the line of this frame, whether it differs from the
    /// last one drawn, and when the bar must be drawn again.
    pub(super) fn bar_frame(&mut self, now: Instant) -> (bool, Option<Instant>) {
        if self.bar.spec.is_none() {
            return (self.bar.drawn.take().is_some(), None);
        }
        self.bar_feed(now);
        self.bar_collect();
        self.bar_tick(now);
        self.bar.waiting = false;
        if let Feed::Local(t) = &self.bar.feed {
            t.set_quiet(false);
        }
        let drawn = self.bar_view().map(|(layout, line)| Drawn {
            bar: layout.bar,
            top: layout.top,
            line,
        });
        let changed = drawn != self.bar.drawn;
        self.bar.drawn = drawn;
        (changed, self.bar_next(now))
    }

    /// `[status_bar]` changed: the new lists, formats, place and interval
    /// show at once; a changed set of figures, disks or commands is asked
    /// for again (or no more).
    pub(super) fn bar_reloaded(&mut self, host: &mut dyn Host, old: &crabitty_config::Config) {
        if old.status_bar == self.config.status_bar {
            return;
        }
        let bar = self.config.status_bar.clone();
        self.bar.configure(&bar);
        self.bar_feed(Instant::now());
        self.chrome_update(host);
        self.sync_grid();
    }

    /// The window closes: the request for figures ends, the window leaves
    /// the shared sampler, and no command starts again.
    pub(super) fn bar_stop(&mut self) {
        self.bar.stopped = true;
        // With nothing wanted, a session's request ends and a plain
        // window's wish goes.
        self.bar_feed(Instant::now());
        self.bar.feed = Feed::Off;
    }

    // --------------------------------------------------------------- tests

    /// Replaces the shared sampler (tests).
    #[cfg(test)]
    pub(super) fn set_bar_hub(&mut self, hub: Arc<Hub>) {
        self.bar.hub = Some(hub);
        self.bar.feed = Feed::Off;
    }

    /// Replaces the runner of local commands (tests).
    #[cfg(test)]
    pub(super) fn set_bar_runner(&mut self, runner: Runner) {
        self.bar.runner = runner;
    }

    /// Fixes the bar's clock and zone (tests).
    #[cfg(test)]
    pub(super) fn set_bar_clock(&mut self, now_ms: u64, zone: Option<Arc<Zone>>) {
        self.bar.now_ms = Some(now_ms);
        self.bar.zone = zone;
    }

    /// Sets a command's last line as if a run gave it (tests).
    #[cfg(test)]
    pub(super) fn set_bar_command_line(&mut self, name: &str, line: &str) {
        self.bar.commands.insert(name.to_owned(), line.to_owned());
    }

    /// A command's last line as the bar holds it (tests).
    #[cfg(test)]
    pub(super) fn bar_command_line(&self, name: &str) -> Option<&str> {
        self.bar.commands.get(name).map(String::as_str)
    }

    /// The bar's figures now (tests).
    #[cfg(test)]
    pub(super) fn bar_figures(&self) -> &BarFigures {
        &self.bar.figures
    }

    /// Whether the window has a wish at the shared sampler (tests).
    #[cfg(test)]
    pub(super) fn bar_samples_locally(&self) -> bool {
        matches!(self.bar.feed, Feed::Local(_))
    }

    /// Runs of local commands started (tests).
    #[cfg(test)]
    pub(super) fn bar_runs(&self) -> usize {
        self.bar.runs
    }

    /// The line the bar shows now (tests).
    #[cfg(test)]
    pub(super) fn bar_line(&self) -> Option<BarLine> {
        self.bar_view().map(|(_, l)| l)
    }

    /// The bar's segment boxes now (tests).
    #[cfg(test)]
    pub(super) fn bar_layout(&self) -> Option<BarLayout> {
        self.bar_view().map(|(l, _)| l)
    }
}
