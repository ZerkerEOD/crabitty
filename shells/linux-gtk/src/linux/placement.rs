//! Where a window is on the desktop: the monitor the toolkit tells, and
//! the workspace, the floating state, the position and the size a
//! desktop's own adapter tells and sets (the placement crate).
//!
//! The adapter speaks to the desktop's sockets on a thread of its own;
//! nothing here waits for it. It is started after the first frame, and
//! only under `restore.placement = "full"`: while the windows are
//! recorded, and while a layout that names a workspace or a monitor is
//! being applied ([`lend`]). Under `state` and `off`, and in a process
//! that takes no part in restore, no socket of a desktop is opened.
//!
//! One window at a time is with the adapter. A window that is shown
//! while another is being found waits its turn, and a restore opens its
//! next window when the one before has its answer. A desktop that does
//! not answer costs the place and nothing else: the adapter is dropped
//! and every window opens where the desktop puts it.
//!
//! Two callers ask for a place: a restore, which counts the windows that
//! did not get theirs, and a layout that is being applied, whose answer
//! names what each window got ([`want_of_layout`]). Each hears only
//! about the windows it asked for.
//!
//! On an X11 display the window's X11 id goes with it to the adapter (i3
//! finds its window by it), and the adapter for other X11 window managers
//! reaches GDK's X11 part through [`gdk_x11::Calls`], which runs each call
//! on the thread that runs GDK. Built without the `x11` feature, i3 and
//! other X11 desktops are served as not built.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crabitty_config::model::RestorePlacement;
use crabitty_core::instance::layouts::Placed as Confirmed;
use crabitty_core::window_registry::{
    Desktop as RecordDesktop, MonitorRecord, WindowState, WorkspaceRecord,
};
use crabitty_core::window_restore::Place;
use crabitty_core::{DesktopPlace, TerminalWindow, Waker};
use crabitty_placement::{
    self as engine, BIND_WAIT, Caps, Desktop, DesktopKind, Env, Expect, Facts, Handle, Limit, Part,
    PlaceError, Placement, REQUEST_DEADLINE, Report, SetWhen, Shown, What, Worker, Workspace,
    X11Calls,
};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::chrome::Backend;
use super::window::Shell;

/// How long the answer for one window may take before the adapter is
/// given up: the time a window may take to appear and the requests that
/// follow, each with its own deadline, fit well inside it.
const ANSWER_WAIT: Duration = BIND_WAIT.saturating_add(Duration::from_secs(3));

/// How long a window that gets a rule before it shows waits for the
/// adapter's word that the rule is set: the request deadline and 50 ms
/// for the hand-off between the threads. The window is shown then
/// whether or not the word came, and the move after show corrects it.
pub(crate) const RULE_WAIT: Duration = REQUEST_DEADLINE.saturating_add(Duration::from_millis(50));

/// How long the answer of a layout waits for the desktop's word about
/// one window, from when that window is on screen: the time the adapter
/// gives a window to appear, and half a second for its requests. A word
/// that comes later is not waited for, and the place is then reported as
/// not applied.
pub(crate) const LAYOUT_WAIT: Duration = BIND_WAIT.saturating_add(Duration::from_millis(500));

/// How many times in all a window that is on screen already is handed to
/// the adapter when the adapter cannot tell it apart from another.
const MAX_TRIES: u8 = 4;

/// Windows on screen already that the adapter could not tell apart, with
/// how many tries each has had. They are tried again when that can have
/// changed: after another window of this process was bound or closed.
/// No timer: a window whose tries are spent stays unbound.
#[derive(Debug)]
struct Unsure<T> {
    list: Vec<(T, u8)>,
}

impl<T> Default for Unsure<T> {
    fn default() -> Self {
        Self { list: Vec::new() }
    }
}

impl<T> Unsure<T> {
    /// A try of `who` failed; `tries` counts the tries so far, this one
    /// included. `false`: no try is left and it is not kept.
    fn failed(&mut self, who: T, tries: u8) -> bool {
        if tries >= MAX_TRIES {
            return false;
        }
        self.list.push((who, tries));
        true
    }

    /// Everything kept, to be tried again, and the list empty.
    fn release(&mut self) -> Vec<(T, u8)> {
        std::mem::take(&mut self.list)
    }

    /// Drops what `gone` says is gone.
    fn drop_where(&mut self, gone: impl Fn(&T) -> bool) {
        self.list.retain(|(t, _)| !gone(t));
    }

    fn clear(&mut self) {
        self.list.clear();
    }
}

/// A window of a restore whose maximised state is asked for at the end of
/// the restore ([`run_ends`]).
#[derive(Debug)]
struct Late {
    /// The window as the adapter knows it.
    window: Handle,
    shell: Weak<Shell>,
    /// It was counted as not placed already, at its own answer.
    counted: bool,
}

/// Whether the maximised state a window asks for is held back to the end
/// of its run: only for a restore that opens several windows. A desktop
/// that ends a window's maximised state when the next window maps
/// (Hyprland) would otherwise end it for every window but the last. A
/// record asks the desktop for maximised only where the desktop owns that
/// state (Hyprland).
fn holds_state(several: bool, owes: Owes, want: &Placement) -> bool {
    several && owes == Owes::Restore && want.state == Some(Shown::Maximized)
}

/// Whether a state that failed at the end of a run is counted as not
/// placed: only when the window was not counted at its own answer.
fn counts_late(part: Part, counted: bool) -> bool {
    part == Part::Failed && !counted
}

/// Who hears what became of the place a window was to get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owes {
    /// Nobody: nothing was asked of the desktop.
    Nobody,
    /// A restore, which counts the windows that did not get their place.
    Restore,
    /// The layout that is being applied, whose answer names what each
    /// window got.
    Layout,
    /// The plugin that opened the window, whose answer names the parts
    /// the window got.
    Plugin,
}

impl Owes {
    /// For a window a restore opens with `place`.
    const fn restore(place: &Place) -> Self {
        if place.asks() {
            Self::Restore
        } else {
            Self::Nobody
        }
    }
}

/// What a layout's answer may say of a window the adapter found: a part
/// counts only when the adapter says the window has it. A part it did
/// not ask the desktop for, or that failed, does not.
fn confirmed(workspace: Part, monitor: Part) -> Confirmed {
    Confirmed {
        workspace: workspace == Part::Applied,
        monitor: monitor == Part::Applied,
    }
}

/// Where a window that is with the adapter is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// A rule is being set for it; it is not shown yet.
    Ruling,
    /// It is being shown; the adapter waits for it to be on screen.
    Showing,
    /// It is on screen and the adapter looks for it.
    Placing,
    /// Not a window: the states held back during a restore are asked for
    /// at its end ([`run_ends`]).
    States,
}

/// The window that is with the adapter.
struct Flight {
    key: u64,
    shell: Weak<Shell>,
    stage: Stage,
    /// Who hears what the desktop did for it.
    owes: Owes,
    /// The window was on screen already when it was handed over.
    mapped: bool,
    /// How many times it has been handed over, this time included.
    tries: u8,
    /// Its maximised state was held back to the end of its run.
    late: bool,
}

/// The process's part of placement (one per [`App`]).
#[derive(Default)]
pub(crate) struct State {
    /// The first frame is on screen and the setting was looked at.
    begun: Cell<bool>,
    /// The adapter was given up: none until the next start.
    gave_up: Cell<bool>,
    worker: RefCell<Option<Worker>>,
    /// The desktop and what its adapter can do, as last told.
    told: RefCell<Option<(Desktop, Caps)>>,
    next_key: Cell<u64>,
    flight: RefCell<Option<Flight>>,
    /// Windows that are on screen and wait for their turn, with the tries
    /// each has had.
    waiting: RefCell<VecDeque<(Weak<Shell>, u8)>>,
    /// Windows on screen the adapter could not tell apart.
    unsure: RefCell<Unsure<Weak<Shell>>>,
    /// The windows the adapter has found.
    bound: RefCell<Vec<(Handle, Weak<Shell>)>>,
    /// Where windows that are not found yet should go, and who asked.
    wants: RefCell<Vec<(Weak<Shell>, Place, Owes)>>,
    /// A layout that names a workspace or a monitor is being applied.
    lent: Cell<bool>,
    /// A restore that opens several windows is under way ([`run_begins`]).
    several: Cell<bool>,
    /// Windows of that restore whose maximised state waits for its end.
    late: RefCell<Vec<Late>>,
    /// Those whose states were asked for, while the answer is out.
    asked_late: RefCell<Vec<Late>>,
}

impl State {
    fn is(shell: &Rc<Shell>, other: &Weak<Shell>) -> bool {
        std::ptr::eq(Rc::as_ptr(shell), other.as_ptr())
    }

    /// Whether `shell` is found already, or is waiting to be.
    fn knows(&self, shell: &Rc<Shell>) -> bool {
        self.bound.borrow().iter().any(|(_, s)| Self::is(shell, s))
            || self
                .waiting
                .borrow()
                .iter()
                .any(|(s, _)| Self::is(shell, s))
            || self
                .flight
                .borrow()
                .as_ref()
                .is_some_and(|f| Self::is(shell, &f.shell))
    }

    fn take_want(&self, shell: &Rc<Shell>) -> Option<(Place, Owes)> {
        let mut wants = self.wants.borrow_mut();
        let at = wants.iter().position(|(s, _, _)| Self::is(shell, s))?;
        let (_, place, owes) = wants.swap_remove(at);
        Some((place, owes))
    }

    fn take_flight(&self, key: u64) -> Option<Flight> {
        let mut flight = self.flight.borrow_mut();
        if flight.as_ref().is_some_and(|f| f.key == key) {
            flight.take()
        } else {
            None
        }
    }

    fn shell_of(&self, window: Handle) -> Option<Rc<Shell>> {
        self.bound
            .borrow()
            .iter()
            .find(|(h, _)| *h == window)
            .and_then(|(_, s)| s.upgrade())
    }

    fn forget(&self, window: Handle) {
        if let Some(worker) = self.worker.borrow().as_ref() {
            worker.forget(window);
        }
    }

    /// The windows the adapter could not tell apart wait for another try.
    fn try_unsure_again(&self) {
        let again = self.unsure.borrow_mut().release();
        self.waiting.borrow_mut().extend(again);
    }
}

fn state(app: &App) -> &State {
    app.restore.place()
}

// ------------------------------------------------------------ the desktop

/// What the environment and the toolkit say about the desktop. Nothing
/// is opened.
fn env(display: &gdk::Display) -> Env {
    let backend = Backend::of(display);
    Env::from_process(backend == Backend::X11, backend == Backend::Wayland)
}

/// The desktop the environment names, as [`engine::expected`] has it,
/// with i3 and other X11 desktops not built when this shell is built
/// without GDK's X11 part.
fn expected(env: &Env) -> Desktop {
    let mut desktop = engine::expected(env);
    if !cfg!(feature = "x11")
        && desktop.limit.is_none()
        && matches!(desktop.kind, DesktopKind::I3 | DesktopKind::X11)
    {
        desktop.limit = Some(Limit::NotBuilt);
    }
    desktop
}

/// The desktop as a record names it.
const fn record_desktop(kind: DesktopKind) -> Option<RecordDesktop> {
    match kind {
        DesktopKind::Hyprland => Some(RecordDesktop::Hyprland),
        DesktopKind::Sway => Some(RecordDesktop::Sway),
        DesktopKind::I3 => Some(RecordDesktop::I3),
        DesktopKind::X11 => Some(RecordDesktop::X11),
        DesktopKind::Kde => Some(RecordDesktop::Kde),
        DesktopKind::Gnome => Some(RecordDesktop::Gnome),
        DesktopKind::Other => None,
    }
}

/// The desktop a restore runs on and the connectors of its monitors. The
/// desktop is the one the environment names, whether or not its adapter
/// works: a window that asks for a place and gets none is counted.
pub(crate) fn here() -> (Option<RecordDesktop>, Vec<String>) {
    let Some(display) = gdk::Display::default() else {
        return (None, Vec::new());
    };
    let desktop = record_desktop(expected(&env(&display)).kind);
    let monitors = display.monitors();
    let connectors = (0..monitors.n_items())
        .filter_map(|i| monitors.item(i).and_downcast::<gdk::Monitor>())
        .filter_map(|m| m.connector())
        .map(|c| c.to_string())
        .collect();
    (desktop, connectors)
}

/// The monitor with this connector.
pub(crate) fn monitor_named(connector: &str) -> Option<gdk::Monitor> {
    let monitors = gdk::Display::default()?.monitors();
    (0..monitors.n_items())
        .filter_map(|i| monitors.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c == connector))
}

/// What the settings page says about this desktop: what reopened windows
/// get here, and why not more.
pub(crate) fn note(app: &App) -> Option<String> {
    if let Some((desktop, caps)) = state(app).told.borrow().as_ref() {
        return Some(engine::describe(desktop, caps));
    }
    // The adapter is not running: what the desktop offers when it is.
    let desktop = expected(&env(&gdk::Display::default()?));
    Some(engine::describe(&desktop, &engine::promised(&desktop)))
}

// ----------------------------------------------------------- the adapter

/// The first frame is on screen: the adapter may start.
pub(crate) fn begin(app: &Rc<App>, setting: RestorePlacement) {
    state(app).begun.set(true);
    follow(app, setting);
}

/// `restore.placement` or another `restore` key may have changed.
pub(crate) fn setting_changed(app: &Rc<App>, setting: RestorePlacement) {
    if state(app).begun.get() {
        follow(app, setting);
    }
}

/// A layout that names a workspace or a monitor is being applied (`on`),
/// or is done. While one is, the adapter runs under `restore.placement =
/// "full"` whether or not the windows are recorded.
pub(crate) fn lend(app: &Rc<App>, on: bool) {
    let st = state(app);
    if st.lent.replace(on) == on || !st.begun.get() {
        return;
    }
    let setting = app.config_in_force().map(|c| c.restore.placement);
    follow(app, setting.unwrap_or_default());
}

fn follow(app: &Rc<App>, setting: RestorePlacement) {
    let st = state(app);
    let wanted = setting == RestorePlacement::Full
        && (app.restore.records() || (st.lent.get() && app.restore.on()));
    let running = st.worker.borrow().is_some();
    if wanted && !running && !st.gave_up.get() {
        start(app);
    } else if !wanted && running {
        drop_adapter(app);
        st.told.borrow_mut().take();
    }
    if st.worker.borrow().is_none() {
        settle(app);
    }
}

fn start(app: &Rc<App>) {
    let st = state(app);
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let env = env(&display);
    let desktop = expected(&env);
    if !engine::has_adapter(&desktop) {
        // No adapter for this desktop: no thread and no socket.
        *st.told.borrow_mut() = Some((desktop, Caps::toolkit()));
        return;
    }
    let waker = app.waker.clone();
    let pid = std::process::id();
    let calls = x11_calls(desktop.kind);
    let made = Worker::start(
        move || engine::open(&env, pid, crabitty_brand::APP_ID, calls),
        move || Waker::wake(&*waker),
    );
    match made {
        Ok(worker) => {
            *st.worker.borrow_mut() = Some(worker);
            // The windows that are on screen already, one after another.
            let mapped = app.shells().into_iter().filter(|s| s.window.is_mapped());
            st.waiting
                .borrow_mut()
                .extend(mapped.map(|s| (Rc::downgrade(&s), 0)));
            pump(app);
        }
        Err(_) => give_up(app, desktop),
    }
}

/// The adapter is of no use any more: none until the next start.
fn give_up(app: &Rc<App>, desktop: Desktop) {
    let st = state(app);
    st.gave_up.set(true);
    let limit = desktop.limit.or(Some(Limit::NoAnswer));
    *st.told.borrow_mut() = Some((Desktop { limit, ..desktop }, Caps::NONE));
    drop_adapter(app);
    refresh_settings(app);
}

/// Ends the adapter's thread. No window keeps a place that nobody tells
/// any more, and what waited for the adapter goes on without it.
fn drop_adapter(app: &Rc<App>) {
    let st = state(app);
    if st.worker.borrow_mut().take().is_none() {
        return;
    }
    st.waiting.borrow_mut().clear();
    st.unsure.borrow_mut().clear();
    st.bound.borrow_mut().clear();
    let flight = st.flight.borrow_mut().take();
    if let Some(flight) = flight {
        if flight.stage == Stage::States {
            // The states asked for at the end of a restore: each window
            // not counted yet did not get its state.
            let asked = std::mem::take(&mut *st.asked_late.borrow_mut());
            for late in asked {
                if counts_late(Part::Failed, late.counted) {
                    super::restore::not_placed(app);
                }
            }
        } else {
            let_go(&flight);
            refuse(app, flight.owes, &flight.shell);
        }
    }
    for shell in app.shells() {
        tell(&shell, |t| t.set_desktop_place(None));
    }
    settle(app);
    super::restore::go_on(app);
}

/// The main loop ended.
pub(crate) fn stop(app: &App) {
    let st = state(app);
    st.worker.borrow_mut().take();
    st.flight.borrow_mut().take();
    st.waiting.borrow_mut().clear();
    st.unsure.borrow_mut().clear();
    st.bound.borrow_mut().clear();
    st.wants.borrow_mut().clear();
    st.late.borrow_mut().clear();
    st.asked_late.borrow_mut().clear();
}

/// Without an adapter no window is waited for: the windows whose records
/// asked for a place are counted now, and a layout hears that its
/// windows got none.
fn settle(app: &Rc<App>) {
    let wants = std::mem::take(&mut *state(app).wants.borrow_mut());
    for (shell, _, owes) in wants {
        refuse(app, owes, &shell);
    }
}

/// Whoever asked for the place of `shell` hears that it was not given.
fn refuse(app: &Rc<App>, owes: Owes, shell: &Weak<Shell>) {
    match owes {
        Owes::Nobody => {}
        Owes::Restore => super::restore::not_placed(app),
        Owes::Layout => {
            if let Some(shell) = shell.upgrade() {
                super::layouts::placed(app, &shell, Confirmed::default());
            }
        }
        Owes::Plugin => {
            if let Some(shell) = shell.upgrade() {
                super::plugin_windows::placed(app, &shell, None);
            }
        }
    }
}

fn refresh_settings(app: &App) {
    if let Some(settings) = app.settings.borrow().as_ref() {
        settings.refresh_later();
    }
}

// ------------------------------------------------------------ the windows

/// A window was built: its monitor is followed, and the adapter is told
/// when it is shown.
pub(crate) fn watch(shell: &Rc<Shell>) {
    let weak = Rc::downgrade(shell);
    shell.window.connect_realize(move |window| {
        let Some(surface) = window.surface() else {
            return;
        };
        let entered = weak.clone();
        surface.connect_enter_monitor(move |surface, monitor| {
            if let Some(shell) = entered.upgrade() {
                monitor_changed(&shell, surface, Some(monitor));
            }
        });
        let left = weak.clone();
        surface.connect_leave_monitor(move |surface, _| {
            if let Some(shell) = left.upgrade() {
                monitor_changed(&shell, surface, None);
            }
        });
    });
    let weak = Rc::downgrade(shell);
    shell.window.connect_map(move |window| {
        let Some(shell) = weak.upgrade() else { return };
        if let Some(surface) = window.surface() {
            monitor_changed(&shell, &surface, None);
        }
        shown(&shell);
    });
    // X11 tells this process nothing when a window goes to another
    // desktop: the adapter reads it again when the window is active.
    let weak = Rc::downgrade(shell);
    shell.window.connect_is_active_notify(move |window| {
        if !window.is_active() {
            return;
        }
        if let Some(app) = weak.upgrade().and_then(|shell| shell.app()) {
            refresh(&app);
        }
    });
}

/// The adapter for other X11 window managers reads its windows again.
fn refresh(app: &App) {
    let st = state(app);
    let x11 = st
        .told
        .borrow()
        .as_ref()
        .is_some_and(|(d, _)| d.kind == DesktopKind::X11);
    if x11 && let Some(worker) = st.worker.borrow().as_ref() {
        worker.refresh();
    }
}

/// Tells the window's record which monitor the window is on. A window
/// that is on no monitor (it is being closed) keeps the last one.
fn monitor_changed(shell: &Rc<Shell>, surface: &gdk::Surface, entered: Option<&gdk::Monitor>) {
    if !shell.app().is_some_and(|app| app.restore.on()) {
        return;
    }
    let monitor = surface
        .display()
        .monitor_at_surface(surface)
        .or_else(|| entered.cloned());
    let Some(record) = monitor.and_then(|m| {
        Some(MonitorRecord {
            connector: m.connector()?.to_string(),
            description: m.description().map(|d| d.to_string()).unwrap_or_default(),
        })
    }) else {
        return;
    };
    tell(shell, move |t| t.set_monitor(Some(record)));
}

/// Runs `f` on the window's terminal; from a fresh turn of the main loop
/// when the window is in a call of its own.
fn tell(shell: &Rc<Shell>, f: impl FnOnce(&mut TerminalWindow) + 'static) {
    let mut f = Some(f);
    let done = shell
        .with_term(|t, _| {
            if let Some(f) = f.take() {
                f(t);
            }
        })
        .is_some();
    if done {
        return;
    }
    let weak = Rc::downgrade(shell);
    glib::idle_add_local_once(move || {
        if let (Some(shell), Some(f)) = (weak.upgrade(), f.take()) {
            shell.with_term(|t, _| f(t));
        }
    });
}

/// A restored window, not yet shown, should go to `place`.
pub(crate) fn want(app: &Rc<App>, shell: &Rc<Shell>, place: Place) {
    let st = state(app);
    if st.begun.get() && st.worker.borrow().is_none() {
        if place.asks() {
            super::restore::not_placed(app);
        }
        return;
    }
    if place != Place::default() {
        let owes = Owes::restore(&place);
        st.wants
            .borrow_mut()
            .push((Rc::downgrade(shell), place, owes));
    }
}

/// A window of a layout, not yet shown, should go to `place`.
///
/// `true`: the adapter is asked when the window is shown, and
/// [`layouts::placed`](super::layouts::placed) is called once with what
/// it says the window got, or with nothing when it says nothing. `false`:
/// nobody will say (nothing is asked, this process does not talk to a
/// desktop, or its desktop has no adapter), and the place counts as not
/// given.
pub(crate) fn want_of_layout(app: &Rc<App>, shell: &Rc<Shell>, place: Place) -> bool {
    let st = state(app);
    if place == Place::default() || !app.restore.on() {
        return false;
    }
    if st.begun.get() && st.worker.borrow().is_none() {
        return false;
    }
    st.wants
        .borrow_mut()
        .push((Rc::downgrade(shell), place, Owes::Layout));
    true
}

/// A window a plugin opens, not yet shown, should go to `place`.
///
/// `true`: the adapter is asked when the window is shown, and
/// [`plugin_windows::placed`](super::plugin_windows::placed) is called
/// once with what it says. `false`: nobody will say, as for
/// [`want_of_layout`]. The adapter is not started for a plugin: it is
/// asked only while it runs for the user's own windows.
pub(crate) fn want_of_plugin(app: &Rc<App>, shell: &Rc<Shell>, place: Place) -> bool {
    let st = state(app);
    if place == Place::default() || !app.restore.on() {
        return false;
    }
    if st.worker.borrow().is_none() {
        return false;
    }
    st.wants
        .borrow_mut()
        .push((Rc::downgrade(shell), place, Owes::Plugin));
    true
}

/// The desktop and what its adapter can do, while the adapter runs.
pub(crate) fn told(app: &App) -> Option<(Desktop, Caps)> {
    state(app).told.borrow().clone()
}

/// The window is being shown: the adapter looks for it.
fn shown(shell: &Rc<Shell>) {
    let Some(app) = shell.app() else { return };
    let st = state(&app);
    if !app.restore.on() || st.worker.borrow().is_none() {
        return;
    }
    // A window that had its rule set up before it was shown: the adapter
    // looks for it now, with the ticket it kept.
    let ruled = {
        let mut flight = st.flight.borrow_mut();
        match flight.as_mut() {
            Some(f) if State::is(shell, &f.shell) && f.stage != Stage::Placing => {
                f.stage = Stage::Placing;
                Some(f.key)
            }
            _ => None,
        }
    };
    if let Some(key) = ruled {
        let expect = Expect {
            xid: x11_id(&shell.window),
            ..Expect::now()
        };
        if let Some(worker) = st.worker.borrow().as_ref() {
            worker.place(key, expect, Placement::default());
        }
        return;
    }
    if st.knows(shell) {
        return;
    }
    if st.flight.borrow().is_some() {
        st.waiting.borrow_mut().push_back((Rc::downgrade(shell), 0));
    } else {
        let xid = x11_id(&shell.window);
        send(
            &app,
            shell,
            Expect {
                xid,
                ..Expect::now()
            },
            1,
        );
    }
}

/// A window is about to be presented. When it should go to a workspace
/// and the adapter can put it there before it shows, the window is given
/// a first title that ends in a token of this start, the adapter is asked
/// for a rule that waits for that title, and the window is presented when
/// the adapter says the rule is set, or after [`RULE_WAIT`]: `true`, the
/// window is presented from here. `false`: present it now.
pub(crate) fn before_present(shell: &Rc<Shell>) -> bool {
    let Some(app) = shell.app() else {
        return false;
    };
    let st = state(&app);
    let sets_before = st
        .told
        .borrow()
        .as_ref()
        .is_some_and(|(_, caps)| caps.workspace.set == SetWhen::BeforeShow);
    let has_workspace = st
        .wants
        .borrow()
        .iter()
        .any(|(s, place, _)| State::is(shell, s) && place.workspace.is_some());
    if !app.restore.on()
        || !sets_before
        || !has_workspace
        || shell.window.is_mapped()
        || st.flight.borrow().is_some()
        || st.worker.borrow().is_none()
    {
        return false;
    }
    let Some(token) = crabitty_core::jobs::new_token() else {
        return false;
    };
    let Some((place, owes)) = st.take_want(shell) else {
        return false;
    };
    let title = first_title(&token);
    shell.hold_title(&title);
    let key = st.next_key.get() + 1;
    st.next_key.set(key);
    let expect = Expect {
        title: Some(title),
        ..Expect::now()
    };
    let mut want = placement_of(place);
    let late = holds_state(st.several.get(), owes, &want);
    if late {
        want.state = None;
    }
    if let Some(worker) = st.worker.borrow().as_ref() {
        worker.rule(key, expect, want);
    }
    *st.flight.borrow_mut() = Some(Flight {
        key,
        shell: Rc::downgrade(shell),
        stage: Stage::Ruling,
        owes,
        mapped: false,
        tries: 1,
        late,
    });
    let weak = Rc::downgrade(&app);
    glib::timeout_add_local_once(RULE_WAIT, move || {
        if let Some(app) = weak.upgrade() {
            present_held(&app, key);
        }
    });
    let weak = Rc::downgrade(&app);
    glib::timeout_add_local_once(ANSWER_WAIT, move || {
        if let Some(app) = weak.upgrade() {
            overdue(&app, key);
        }
    });
    true
}

/// The first title of a window that gets a rule before it shows: the
/// program's name and a token of 32 hex digits, which only that rule
/// matches.
fn first_title(token: &str) -> String {
    format!("{}-{token}", crabitty_brand::BINARY_NAME)
}

/// The window under `key` that waits for its rule is presented, once.
fn present_held(app: &Rc<App>, key: u64) {
    let shell = {
        let mut flight = state(app).flight.borrow_mut();
        match flight.as_mut() {
            Some(f) if f.key == key && f.stage == Stage::Ruling => {
                f.stage = Stage::Showing;
                f.shell.upgrade()
            }
            _ => None,
        }
    };
    if let Some(shell) = shell {
        shell.window.present();
    }
}

/// A window leaves the adapter: one that was held back is shown, and its
/// own title replaces the token.
fn let_go(flight: &Flight) {
    if let Some(shell) = flight.shell.upgrade() {
        if flight.stage == Stage::Ruling {
            shell.window.present();
        }
        shell.release_title();
    }
}

/// Whether a window is with the adapter: the next window of a restore
/// waits for its answer.
pub(crate) fn busy(app: &App) -> bool {
    state(app).flight.borrow().is_some()
}

fn placement_of(place: Place) -> Placement {
    Placement {
        workspace: place.workspace.map(|w| Workspace {
            name: w.name,
            number: w.number,
        }),
        monitor: place.monitor,
        floating: place.floating.then_some(true),
        position: place.position,
        size: place.pixel_size,
        state: place.maximized.then_some(Shown::Maximized),
    }
}

/// Hands `shell` to the adapter; `tries` counts this time.
fn send(app: &Rc<App>, shell: &Rc<Shell>, expect: Expect, tries: u8) {
    let st = state(app);
    let (mut want, owes) = match st.take_want(shell) {
        Some((place, owes)) => (placement_of(place), owes),
        None => (Placement::default(), Owes::Nobody),
    };
    let late = holds_state(st.several.get(), owes, &want);
    if late {
        want.state = None;
    }
    let key = st.next_key.get() + 1;
    st.next_key.set(key);
    let mapped = expect.mapped;
    match st.worker.borrow().as_ref() {
        Some(worker) => worker.place(key, expect, want),
        None => return,
    }
    *st.flight.borrow_mut() = Some(Flight {
        key,
        shell: Rc::downgrade(shell),
        stage: Stage::Placing,
        owes,
        mapped,
        tries,
        late,
    });
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(ANSWER_WAIT, move || {
        if let Some(app) = weak.upgrade() {
            overdue(&app, key);
        }
    });
}

/// A restore starts; `several`: its plan has two windows or more. While
/// it runs, the maximised state of its windows is held back to its end.
pub(crate) fn run_begins(app: &App, several: bool) {
    let st = state(app);
    st.several.set(several);
    st.late.borrow_mut().clear();
}

/// The restore has handled its last window and none is with the adapter.
/// The maximised states held back are asked for now, in the restore's
/// order, in one request. `true`: the restore waits for the answer, and
/// [`restore::go_on`](super::restore::go_on) is called when it is there
/// (or when the adapter is given up). `false`: nothing to wait for.
pub(crate) fn run_ends(app: &Rc<App>) -> bool {
    let st = state(app);
    st.several.set(false);
    let late: Vec<Late> = std::mem::take(&mut *st.late.borrow_mut())
        .into_iter()
        .filter(|l| l.shell.strong_count() > 0)
        .collect();
    if late.is_empty() {
        return false;
    }
    let key = st.next_key.get() + 1;
    let sent = match st.worker.borrow().as_ref() {
        Some(worker) => {
            let windows = late.iter().map(|l| (l.window, Shown::Maximized)).collect();
            worker.states(key, windows);
            true
        }
        None => false,
    };
    if !sent {
        // The adapter was given up meanwhile: the states were not set.
        for l in late {
            if counts_late(Part::Failed, l.counted) {
                super::restore::not_placed(app);
            }
        }
        return false;
    }
    st.next_key.set(key);
    *st.asked_late.borrow_mut() = late;
    *st.flight.borrow_mut() = Some(Flight {
        key,
        shell: Weak::new(),
        stage: Stage::States,
        owes: Owes::Restore,
        mapped: false,
        tries: 1,
        late: false,
    });
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(ANSWER_WAIT, move || {
        if let Some(app) = weak.upgrade() {
            overdue(&app, key);
        }
    });
    true
}

/// No answer for window `key` in time: the adapter is given up.
fn overdue(app: &Rc<App>, key: u64) {
    let st = state(app);
    if !st.flight.borrow().as_ref().is_some_and(|f| f.key == key) {
        return;
    }
    let desktop = st.told.borrow().as_ref().map(|(d, _)| d.clone());
    let desktop =
        desktop.or_else(|| gdk::Display::default().map(|display| expected(&env(&display))));
    match desktop {
        Some(desktop) => give_up(app, desktop),
        None => {
            st.gave_up.set(true);
            drop_adapter(app);
        }
    }
}

/// The next window that waits, when the adapter is free.
fn pump(app: &Rc<App>) {
    let st = state(app);
    while st.flight.borrow().is_none() && st.worker.borrow().is_some() {
        let Some((next, tries)) = st.waiting.borrow_mut().pop_front() else {
            return;
        };
        if let Some(shell) = next.upgrade()
            && shell.window.is_mapped()
            && !st.knows(&shell)
        {
            let xid = x11_id(&shell.window);
            // The title as the toolkit has it now tells this window from
            // the others of this process in the desktop's list.
            let title_now = Some(
                shell
                    .window
                    .title()
                    .map(|t| t.to_string())
                    .unwrap_or_default(),
            );
            send(
                app,
                &shell,
                Expect {
                    xid,
                    title_now,
                    ..Expect::mapped()
                },
                tries.saturating_add(1),
            );
        }
    }
}

/// A window closed.
pub(crate) fn closed(app: &App, shell: &Rc<Shell>) {
    let st = state(app);
    // Closed before it was on screen: what was set up for it is undone,
    // and the adapter answers for it.
    let waiting_key = {
        let mut flight = st.flight.borrow_mut();
        match flight.as_mut() {
            Some(f) if State::is(shell, &f.shell) && f.stage != Stage::Placing => {
                // Not to be shown any more when the answer comes.
                f.stage = Stage::Placing;
                Some(f.key)
            }
            _ => None,
        }
    };
    if let Some(key) = waiting_key
        && let Some(worker) = st.worker.borrow().as_ref()
    {
        worker.cancel(key);
    }
    st.wants
        .borrow_mut()
        .retain(|(s, _, _)| !State::is(shell, s));
    st.waiting
        .borrow_mut()
        .retain(|(s, _)| !State::is(shell, s));
    st.late.borrow_mut().retain(|l| !State::is(shell, &l.shell));
    st.unsure
        .borrow_mut()
        .drop_where(|s| State::is(shell, s) || s.strong_count() == 0);
    let mut gone = Vec::new();
    st.bound.borrow_mut().retain(|(handle, s)| {
        let ours = State::is(shell, s);
        if ours {
            gone.push(*handle);
        }
        !ours
    });
    for handle in gone {
        st.forget(handle);
    }
    // The windows the adapter could not tell apart are tried again when
    // the desktop says this one is gone (`Closed` for a bound window,
    // `UnboundGone` for one that was not), not now: the desktop may list
    // it still, and a try spent on that list is lost.
}

/// Tells the window's record where the desktop has the window.
fn feed(shell: &Rc<Shell>, desktop: RecordDesktop, facts: Facts) {
    let place = DesktopPlace {
        desktop,
        workspace: facts.workspace.map(|w| WorkspaceRecord {
            name: w.name,
            number: w.number.filter(|n| *n >= 1),
        }),
        floating: facts.floating,
        position: facts.position,
        pixel_size: facts.size,
        state: facts.state.map(|s| match s {
            Shown::Normal => WindowState::Normal,
            Shown::Maximized => WindowState::Maximized,
            Shown::Fullscreen => WindowState::Fullscreen,
        }),
    };
    tell(shell, move |t| t.set_desktop_place(Some(place)));
}

/// A wake: the adapter may have reported.
pub(crate) fn on_wake(app: &Rc<App>) {
    let st = state(app);
    let reports = match st.worker.borrow().as_ref() {
        Some(worker) => worker.reports(),
        None => return,
    };
    let mut answered = false;
    for report in reports {
        // The desktop as the windows' records name it.
        let named = st
            .told
            .borrow()
            .as_ref()
            .and_then(|(d, _)| record_desktop(d.kind));
        match report {
            Report::State { desktop, caps } => {
                if caps.workspace.set == SetWhen::No {
                    // It cannot put a window on a workspace: of no use.
                    give_up(app, desktop);
                    return;
                }
                *st.told.borrow_mut() = Some((desktop, caps));
                refresh_settings(app);
            }
            Report::Ruled { key, .. } => present_held(app, key),
            Report::Placed { key, done } => {
                let Some(flight) = st.take_flight(key) else {
                    st.forget(done.window);
                    continue;
                };
                answered = true;
                let_go(&flight);
                let (Some(shell), Some(desktop)) = (flight.shell.upgrade(), named) else {
                    st.forget(done.window);
                    if flight.owes == Owes::Layout {
                        refuse(app, flight.owes, &flight.shell);
                    }
                    continue;
                };
                match flight.owes {
                    Owes::Restore if !done.complete() => super::restore::not_placed(app),
                    Owes::Layout => {
                        let said = confirmed(done.workspace, done.monitor);
                        super::layouts::placed(app, &shell, said);
                    }
                    Owes::Plugin => super::plugin_windows::placed(app, &shell, Some(&done)),
                    Owes::Restore | Owes::Nobody => {}
                }
                st.bound
                    .borrow_mut()
                    .push((done.window, Rc::downgrade(&shell)));
                if flight.late {
                    // Its state is asked for at the end of the restore.
                    st.late.borrow_mut().push(Late {
                        window: done.window,
                        shell: Rc::downgrade(&shell),
                        counted: !done.complete(),
                    });
                }
                feed(&shell, desktop, done.facts);
                // One unbound window fewer: try the unsure ones again.
                st.try_unsure_again();
            }
            Report::Unplaced { key, error } => {
                if let Some(flight) = st.take_flight(key) {
                    answered = true;
                    let_go(&flight);
                    refuse(app, flight.owes, &flight.shell);
                    if flight.mapped && error == PlaceError::NotFound {
                        st.unsure
                            .borrow_mut()
                            .failed(flight.shell.clone(), flight.tries);
                    }
                }
            }
            Report::Changed(change) => match change.what {
                What::Moved(facts) => {
                    if let (Some(shell), Some(desktop)) = (st.shell_of(change.window), named) {
                        feed(&shell, desktop, facts);
                    }
                }
                What::Closed => {
                    st.bound.borrow_mut().retain(|(h, _)| *h != change.window);
                    st.late.borrow_mut().retain(|l| l.window != change.window);
                    st.try_unsure_again();
                    answered = true;
                }
            },
            Report::States { key, parts } => {
                if st.take_flight(key).is_none() {
                    continue;
                }
                answered = true;
                let asked = std::mem::take(&mut *st.asked_late.borrow_mut());
                for (window, part) in parts {
                    let counted = asked
                        .iter()
                        .find(|l| l.window == window)
                        .is_none_or(|l| l.counted);
                    if counts_late(part, counted) {
                        super::restore::not_placed(app);
                    }
                }
            }
            // One unbound window fewer, by the desktop's word.
            Report::UnboundGone => {
                st.try_unsure_again();
                answered = true;
            }
        }
    }
    if answered {
        pump(app);
        if !busy(app) {
            super::restore::go_on(app);
        }
    }
}

// ---------------------------------------------------------- GDK's X11 part

/// The X11 id of a realized window, on an X11 display only.
fn x11_id(window: &gtk4::Window) -> Option<u32> {
    #[cfg(feature = "x11")]
    {
        window.surface().as_ref().and_then(gdk_x11::id_of)
    }
    #[cfg(not(feature = "x11"))]
    {
        let _ = window;
        None
    }
}

/// The calls into GDK's X11 part, for the adapter that needs them.
fn x11_calls(kind: DesktopKind) -> Option<Box<dyn X11Calls>> {
    #[cfg(feature = "x11")]
    if kind == DesktopKind::X11 {
        return Some(Box::new(gdk_x11::Calls::new()));
    }
    let _ = kind;
    None
}

/// GDK's X11 part, as thin as it can be: the calls the adapter for other
/// X11 window managers makes, each run on the thread that runs GDK.
///
/// GDK's documents (<https://docs.gtk.org/gdk4-x11/>, read 2026-11-26):
/// `gdk_x11_surface_get_xid`, `gdk_x11_surface_lookup_for_display`,
/// `gdk_x11_surface_get_desktop`, `gdk_x11_surface_move_to_desktop`,
/// `gdk_x11_display_get_screen`, `gdk_x11_screen_supports_net_wm_hint` and
/// `gdk_x11_screen_get_number_of_desktops`. The desktop and screen calls
/// are marked "Deprecated since: 4.18" there; they are what GTK 4 offers
/// for workspaces, and GTK up to 4.24 still has them. The bindings mark
/// them deprecated only with their `v4_18` feature, which is not on.
#[cfg(feature = "x11")]
mod gdk_x11 {
    use std::sync::mpsc;

    use crabitty_placement::{Desktops, PlaceError, REQUEST_DEADLINE, X11Calls};
    use gdk4_x11::{X11Display, X11Surface};
    use gtk4::prelude::*;
    use gtk4::{gdk, glib};

    /// The X11 id of `surface`, when it is an X11 surface.
    pub(super) fn id_of(surface: &gdk::Surface) -> Option<u32> {
        let surface = surface.downcast_ref::<X11Surface>()?;
        u32::try_from(surface.xid()).ok().filter(|id| *id != 0)
    }

    /// Runs each call on the main context GDK runs on, and waits for it
    /// at most [`REQUEST_DEADLINE`] on the adapter's thread. The thread
    /// that draws never waits for the adapter.
    pub(super) struct Calls {
        context: glib::MainContext,
    }

    impl Calls {
        pub(super) fn new() -> Self {
            Self {
                context: glib::MainContext::default(),
            }
        }

        fn on_gdk<T: Send + 'static>(
            &self,
            f: impl FnOnce() -> Result<T, PlaceError> + Send + 'static,
        ) -> Result<T, PlaceError> {
            let (tx, rx) = mpsc::sync_channel(1);
            self.context.invoke(move || {
                let _ = tx.send(f());
            });
            rx.recv_timeout(REQUEST_DEADLINE)
                .unwrap_or(Err(PlaceError::Timeout))
        }
    }

    fn display() -> Result<X11Display, PlaceError> {
        gdk::Display::default()
            .and_then(|d| d.downcast::<X11Display>().ok())
            .ok_or(PlaceError::Io)
    }

    /// The surface of this process with this id; GDK looks only among
    /// its own.
    fn surface(xid: u32) -> Result<X11Surface, PlaceError> {
        X11Surface::lookup_for_display(&display()?, xid.into()).ok_or(PlaceError::NotOurs)
    }

    impl X11Calls for Calls {
        fn desktops(&mut self) -> Result<Desktops, PlaceError> {
            self.on_gdk(|| {
                let screen = display()?.screen();
                Ok(Desktops {
                    supported: screen.supports_net_wm_hint("_NET_WM_DESKTOP"),
                    count: screen.number_of_desktops(),
                })
            })
        }

        fn desktop_of(&mut self, xid: u32) -> Result<u32, PlaceError> {
            self.on_gdk(move || Ok(surface(xid)?.desktop()))
        }

        fn move_to_desktop(&mut self, xid: u32, desktop: u32) -> Result<(), PlaceError> {
            self.on_gdk(move || {
                surface(xid)?.move_to_desktop(desktop);
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_names_every_desktop_an_adapter_can_know() {
        for (kind, named) in [
            (DesktopKind::Hyprland, Some(RecordDesktop::Hyprland)),
            (DesktopKind::Sway, Some(RecordDesktop::Sway)),
            (DesktopKind::I3, Some(RecordDesktop::I3)),
            (DesktopKind::X11, Some(RecordDesktop::X11)),
            (DesktopKind::Kde, Some(RecordDesktop::Kde)),
            (DesktopKind::Gnome, Some(RecordDesktop::Gnome)),
            (DesktopKind::Other, None),
        ] {
            assert_eq!(record_desktop(kind), named, "{kind:?}");
        }
    }

    #[test]
    fn the_adapter_is_asked_for_what_the_place_holds() {
        let place = Place {
            monitor: Some("DP-1".to_owned()),
            workspace: Some(WorkspaceRecord {
                name: "five".to_owned(),
                number: Some(5),
            }),
            floating: true,
            position: Some((10, -20)),
            pixel_size: Some((640, 480)),
            maximized: false,
        };
        let want = Placement {
            workspace: Some(Workspace {
                name: "five".to_owned(),
                number: Some(5),
            }),
            monitor: Some("DP-1".to_owned()),
            floating: Some(true),
            position: Some((10, -20)),
            size: Some((640, 480)),
            state: None,
        };
        assert_eq!(placement_of(place), want);
    }

    #[test]
    fn a_maximised_window_is_asked_of_the_desktop() {
        let place = Place {
            maximized: true,
            ..Place::default()
        };
        assert!(place.asks());
        assert_eq!(Owes::restore(&place), Owes::Restore);
        assert_eq!(placement_of(place).state, Some(Shown::Maximized));
        assert_eq!(placement_of(Place::default()).state, None);
    }

    #[test]
    fn a_layout_hears_only_what_the_adapter_says_it_did() {
        let said = |workspace, monitor| {
            let c = confirmed(workspace, monitor);
            (c.workspace, c.monitor)
        };
        assert_eq!(said(Part::Applied, Part::Applied), (true, true));
        // With a workspace the adapter does not ask for the monitor: the
        // monitor is then not said to be applied.
        assert_eq!(said(Part::Applied, Part::NotAsked), (true, false));
        assert_eq!(said(Part::NotAsked, Part::Applied), (false, true));
        assert_eq!(said(Part::Failed, Part::Failed), (false, false));
        assert_eq!(said(Part::Failed, Part::Applied), (false, true));
        assert_eq!(said(Part::NotAsked, Part::NotAsked), (false, false));
    }

    #[test]
    fn a_restore_hears_only_of_a_place_it_asked_the_desktop_for() {
        // The monitor alone is the toolkit's: nobody is owed an answer.
        let monitor = Place {
            monitor: Some("DP-1".to_owned()),
            ..Place::default()
        };
        assert_eq!(Owes::restore(&monitor), Owes::Nobody);
        assert_eq!(Owes::restore(&Place::default()), Owes::Nobody);
        let floating = Place {
            floating: true,
            ..Place::default()
        };
        assert_eq!(Owes::restore(&floating), Owes::Restore);
        let workspace = Place {
            workspace: Some(WorkspaceRecord {
                name: "3".to_owned(),
                number: Some(3),
            }),
            ..Place::default()
        };
        assert_eq!(Owes::restore(&workspace), Owes::Restore);
    }

    #[test]
    fn the_answer_of_a_layout_waits_two_and_a_half_seconds_for_a_window() {
        // The number is in the user's documentation. It is longer than
        // the adapter gives a window to appear, and shorter than the wait
        // after which the adapter is given up.
        assert_eq!(LAYOUT_WAIT, Duration::from_millis(2500));
        assert_eq!(
            LAYOUT_WAIT.checked_sub(BIND_WAIT),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            ANSWER_WAIT.checked_sub(LAYOUT_WAIT),
            Some(Duration::from_millis(2500))
        );
    }

    #[test]
    fn a_tiled_window_is_never_asked_to_tile() {
        // Nothing is asked: the floating state is left alone, not set off.
        assert_eq!(placement_of(Place::default()), Placement::default());
        let tiled = Place {
            workspace: Some(WorkspaceRecord {
                name: "3".to_owned(),
                number: Some(3),
            }),
            ..Place::default()
        };
        assert_eq!(placement_of(tiled).floating, None);
    }

    #[test]
    fn a_window_that_could_not_be_told_apart_has_four_tries_in_all() {
        let mut unsure = Unsure::default();
        // The first try failed: kept for a second.
        assert!(unsure.failed("a", 1));
        assert!(unsure.failed("b", 1));
        // Nothing is tried again by itself; another window bound or
        // closed releases every kept one, with its count.
        let again = unsure.release();
        assert_eq!(again, vec![("a", 1), ("b", 1)]);
        assert!(unsure.release().is_empty());
        assert!(unsure.failed("a", 2));
        assert!(unsure.failed("a", 3));
        // The fourth try was the last one.
        assert!(!unsure.failed("a", MAX_TRIES));
        assert!(!unsure.failed("a", MAX_TRIES + 1));
        assert_eq!(unsure.release(), vec![("a", 2), ("a", 3)]);
        assert_eq!(MAX_TRIES, 4);
    }

    #[test]
    fn a_closed_window_leaves_the_retry_list() {
        let mut unsure = Unsure::default();
        assert!(unsure.failed("a", 1));
        assert!(unsure.failed("b", 1));
        unsure.drop_where(|w| *w == "a");
        assert_eq!(unsure.release(), vec![("b", 1)]);
        assert!(unsure.failed("c", 2));
        unsure.clear();
        assert!(unsure.release().is_empty());
    }

    #[test]
    fn a_first_title_ends_in_a_token_a_rule_can_match_as_it_is() {
        let token = crabitty_core::jobs::new_token().expect("random bytes");
        assert_eq!(token.len(), 32);
        let title = first_title(&token);
        assert!(title.starts_with(crabitty_brand::BINARY_NAME));
        assert!(title.ends_with(&format!("-{token}")));
        assert!(
            title
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{title}"
        );
        assert!(title.len() <= 128);
        // Two windows never share one.
        let other = crabitty_core::jobs::new_token().expect("random bytes");
        assert_ne!(first_title(&other), title);
    }

    #[test]
    fn the_maximised_state_waits_for_the_end_only_in_a_restore_of_several_windows() {
        let maximised = Placement {
            state: Some(Shown::Maximized),
            ..Placement::default()
        };
        assert!(holds_state(true, Owes::Restore, &maximised));
        // One window by itself keeps the path of a window found.
        assert!(!holds_state(false, Owes::Restore, &maximised));
        // Nor is a window of a layout or a plugin held back.
        for owes in [Owes::Layout, Owes::Plugin, Owes::Nobody] {
            assert!(!holds_state(true, owes, &maximised), "{owes:?}");
        }
        // Nothing to hold back for a window that is not maximised.
        assert!(!holds_state(true, Owes::Restore, &Placement::default()));
        let fullscreen = Placement {
            state: Some(Shown::Fullscreen),
            ..Placement::default()
        };
        assert!(!holds_state(true, Owes::Restore, &fullscreen));
    }

    #[test]
    fn a_window_is_counted_as_not_placed_once_at_most() {
        // A state that failed at the end counts, unless the window was
        // counted at its own answer for another part.
        assert!(counts_late(Part::Failed, false));
        assert!(!counts_late(Part::Failed, true));
        // Taken over by a later window on its workspace, or gone: not an
        // error.
        assert!(!counts_late(Part::NotAsked, false));
        assert!(!counts_late(Part::Applied, false));
    }

    #[test]
    fn a_window_is_held_back_no_longer_than_the_request_deadline_and_a_little() {
        assert_eq!(RULE_WAIT, Duration::from_millis(300));
        assert!(RULE_WAIT < LAYOUT_WAIT);
    }
}
