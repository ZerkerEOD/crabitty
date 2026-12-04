//! The windows of an earlier run: bringing them back, the question about
//! them, and this process's own record of its windows.
//!
//! What to do at a start, which windows come back, the limits and every
//! sentence are the core's (`crabitty_core::window_restore`). This module
//! is the part that needs the toolkit: it opens the windows one at a
//! time, shows the question, and turns the record on and off with the
//! setting.
//!
//! Before the first frame only a start that restores without a question
//! reads the records, and it reads them before the first pane is started.
//! Every other start does its part from a turn of the main loop after the
//! first frame. No record is held while the question shows.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crabitty_config::Config;
use crabitty_config::edit::Edit;
use crabitty_config::model::RestorePlacement;
use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::kept_text::Prefetch;
use crabitty_core::launch::SessionWindow;
use crabitty_core::session::SessionInfo;
use crabitty_core::window_registry::store::Orphan;
use crabitty_core::window_registry::{
    Document, InstanceId, Recorder, Recording, WindowKind, WindowRecord, WindowState,
};
use crabitty_core::window_restore::{
    self as plan, AtStart, Note, Policy, Question, Reading, Run, Step,
};
use crabitty_core::{LaunchOptions, Waker};
use gtk4::glib;
use gtk4::prelude::*;

use super::app::App;
use super::offer_bar::{Act, OfferBar};
use super::window::Shell;

/// How long the list of sessions may take before the session windows are
/// given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);

/// How often, and how many times, the list of sessions waits for a window
/// of this process that is making its session to learn its name.
const NAMES_WAIT_STEP: Duration = Duration::from_millis(50);
const NAMES_WAIT_STEPS: u32 = 100;

/// What a start does once its first frame is on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum After {
    /// Nothing but this process's own record.
    #[default]
    Record,
    /// The records are deleted.
    Forget,
    /// The records are read and their windows offered.
    Look,
    /// The records looked in use before the first window: they are read
    /// once more later, and offered.
    LookLater,
    /// The records are read and their windows opened next to the window
    /// the start asked for.
    Run,
    /// A restore began before the first window and goes on.
    Continue,
}

/// What a start decided before its first window.
#[derive(Debug)]
pub(crate) struct Start {
    /// Restore and the record play no part in this process.
    inert: bool,
    policy: Policy,
    after: After,
    begun: Option<(Run, Vec<Orphan>)>,
    /// Records were left to ask about when the restore that began is
    /// over.
    offer_after: bool,
    /// The kept text of the restore that began, read ahead.
    text: Option<Prefetch>,
    /// The first window is built from this record instead of starting
    /// the program a start would.
    pub(crate) first: Option<WindowRecord>,
}

impl Start {
    /// Neither restore nor a record (the smoke tests).
    pub(crate) fn none() -> Self {
        Self {
            inert: true,
            policy: Policy::OFF,
            after: After::Record,
            begun: None,
            offer_after: false,
            text: None,
            first: None,
        }
    }

    /// Decides for a start with `options` under `config`. Only a start
    /// that restores without a question touches the state folder here.
    pub(crate) fn decide(options: &LaunchOptions, config: &Config) -> Self {
        Self::decide_in(options, config, state_dir)
    }

    /// [`decide`](Self::decide) with the state folder from `state`, which
    /// is asked only when the records are read.
    fn decide_in(
        options: &LaunchOptions,
        config: &Config,
        state: impl FnOnce() -> Option<PathBuf>,
    ) -> Self {
        let mut start = Self {
            inert: !Recorder::may_record(options),
            policy: Policy::of(&config.restore),
            after: After::Record,
            begun: None,
            offer_after: false,
            text: None,
            first: None,
        };
        if start.inert {
            return start;
        }
        match plan::at_start(options, start.policy) {
            AtStart::Nothing => {}
            AtStart::Forget => start.after = After::Forget,
            AtStart::Offer => start.after = After::Look,
            AtStart::Restore {
                in_place: false, ..
            } => start.after = After::Run,
            AtStart::Restore {
                in_place: true,
                explicit,
            } => start.look_first(config, explicit, state()),
        }
        start
    }

    /// Reads the records before any pane is started, so that no record
    /// can look in use because of a program this process starts. The
    /// records whose key says so come back now; the others are asked
    /// about after the first frame, or after this restore.
    fn look_first(&mut self, config: &Config, explicit: bool, state: Option<PathBuf>) {
        let Some(dir) = state else {
            return;
        };
        let reading = if explicit {
            Reading::Everything
        } else {
            Reading::Start
        };
        let max = config.restore.max_windows;
        let mut found = match plan::look(&dir, max, self.policy, reading) {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(e) => {
                complain("the windows from last time cannot be read", &e);
                return;
            }
        };
        if !found.any() {
            if found.question.any() {
                self.after = After::Look;
            } else if found.running > 0 {
                self.after = After::LookLater;
            }
            return;
        }
        if !(explicit || found.automatic()) {
            // Asked about after the first frame; nothing is held until
            // then.
            self.after = After::Look;
            return;
        }
        if let Err(e) = found.begin() {
            complain("the windows from last time cannot be marked", &e);
            if !explicit {
                self.after = After::Look;
                return;
            }
        }
        self.offer_after = found.question.any();
        let (mut windows, orphans) = found.into_parts();
        // The kept text of every window, the first included, is read on
        // worker threads from now on, while the toolkit starts.
        let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
        self.text = Prefetch::start(
            config.restore.persist_scrollback,
            &dir,
            &docs,
            &windows.windows,
        );
        self.first = windows.take_first_plain();
        self.begun = Some((Run::new(windows, config.sessiond.resurrect), orphans));
        self.after = After::Continue;
    }
}

/// A restore under way.
struct Running {
    run: Run,
    /// The records, held until the end.
    orphans: Vec<Orphan>,
    /// The window opened last.
    last: Option<Weak<Shell>>,
    /// The window that is closed at the end if nothing was done in it.
    spare: Option<Weak<Shell>>,
    /// The list of sessions, while it is being fetched.
    sessions: Option<mpsc::Receiver<Result<Vec<SessionInfo>, String>>>,
    /// Records were left to ask about: the question follows the restore.
    then_offer: bool,
}

/// The process's part of restore (one per [`App`]).
#[derive(Default)]
pub(crate) struct State {
    /// Set by [`started`]; without it nothing here does anything.
    on: Cell<bool>,
    /// `restore.after_crash` and `restore.after_quit` as last seen.
    policy: Cell<Policy>,
    after: Cell<After>,
    run: RefCell<Option<Running>>,
    offer: RefCell<Option<OfferBar>>,
    /// Counts the windows a restore has opened: a window that is mapped
    /// after its wait ran out does not start the next one twice.
    step: Cell<u64>,
    /// The restore waits for the desktop's answer about the window it
    /// opened last.
    held: Cell<bool>,
    /// Where the windows are on the desktop.
    place: super::placement::State,
    /// Times the list of sessions waited for a window's session name.
    naming_waits: Cell<u32>,
}

impl State {
    /// Whether restore and the record play a part in this process.
    pub(crate) fn on(&self) -> bool {
        self.on.get()
    }

    /// Whether the open windows are recorded under the settings.
    pub(crate) fn records(&self) -> bool {
        self.on.get() && self.policy.get().records()
    }

    /// The part that knows where the windows are on the desktop.
    pub(crate) fn place(&self) -> &super::placement::State {
        &self.place
    }

    /// Whether the question shows or a restore is under way: a project's
    /// layout file is not offered then.
    pub(crate) fn busy(&self) -> bool {
        self.offer.try_borrow().map_or(true, |o| o.is_some())
            || self.run.try_borrow().map_or(true, |r| r.is_some())
    }

    /// Whether this start restores, or looks at the records once more
    /// later: its first window is not offered a project's layout file.
    pub(crate) fn claims_start(&self) -> bool {
        matches!(
            self.after.get(),
            After::LookLater | After::Run | After::Continue
        )
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("on", &self.on.get())
            .field("policy", &self.policy.get())
            .finish_non_exhaustive()
    }
}

/// One line on standard error.
fn complain(what: &str, why: &dyn std::fmt::Display) {
    eprintln!("{}: {what}: {why}", crabitty_brand::BINARY_NAME);
}

/// The user's state folder.
fn state_dir() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state)
}

/// Tabs of a plain window's record (the strip's height depends on it).
fn tabs_of(record: &WindowRecord) -> usize {
    match &record.kind {
        WindowKind::Plain { layout, .. } | WindowKind::DefaultSession { layout, .. } => {
            layout.tabs.len()
        }
        _ => 1,
    }
}

/// The grid and the number of tabs the first window is sized for when it
/// is built from `record`.
pub(crate) fn first_size(record: &WindowRecord, config: &Config) -> (Option<(u16, u16)>, usize) {
    (
        plan::shape(record, config.restore.placement).grid(),
        tabs_of(record),
    )
}

/// The shape and the place `record` gets on this desktop, with the
/// monitors that are there now.
fn placed(record: &WindowRecord, setting: RestorePlacement) -> (plan::Shape, plan::Place) {
    let (desktop, monitors) = super::placement::here();
    let here = plan::Here {
        desktop,
        monitors: &monitors,
    };
    plan::placed(record, setting, here)
}

/// Maximised or full screen, before the window is shown; full screen on
/// the monitor the record or the layout names when that monitor is there.
pub(crate) fn set_state(shell: &Shell, state: WindowState, monitor: Option<&str>) {
    match state {
        WindowState::Normal => {}
        WindowState::Maximized => shell.window.maximize(),
        WindowState::Fullscreen => match monitor.and_then(super::placement::monitor_named) {
            Some(monitor) => shell.window.fullscreen_on_monitor(&monitor),
            None => shell.window.fullscreen(),
        },
    }
}

/// Makes `shell` the window `record` describes; its shape and its place
/// when it did.
///
/// While new windows are kept running (`instance::window_birth` with
/// `Birth::Restore`), the window becomes a new session of the local
/// service with every tab and split of the record at once; it falls back
/// to the plain window of the record when the session cannot be made. A
/// window with kept text stays an ordinary window: its text cannot travel
/// to a session.
fn fill(app: &App, shell: &Rc<Shell>, record: &WindowRecord) -> Option<(plan::Shape, plan::Place)> {
    let kept_text = app
        .instance
        .borrow()
        .process_state()
        .kept_text()
        .holds(record);
    shell
        .with_term(|t, host| {
            let placement = t.config().restore.placement;
            let birth = window_birth(t.config(), &Birth::Restore { kept_text });
            let session = birth.and_then(|w| Some((t.layout_session_of(record)?, w.auto)));
            let filled = match session {
                Some((session, auto)) => {
                    t.open_layout_session(host, session, auto, Some(record));
                    true
                }
                None => t.restore_plain(host, record),
            };
            filled.then(|| placed(record, placement))
        })
        .flatten()
}

// ------------------------------------------------------------- the start

/// The first window is built (not yet shown). Takes over what the start
/// decided; with a record, makes the first window that record's window.
/// Returns the window to show first when it is not `shell`.
pub(crate) fn started(
    app: &Rc<App>,
    start: Start,
    shell: &Rc<Shell>,
    record: Option<&WindowRecord>,
) -> Option<Rc<Shell>> {
    let st = &app.restore;
    st.on.set(!start.inert);
    st.policy.set(start.policy);
    st.after.set(start.after);
    let text = start.text;
    let (mut run, orphans) = start.begun?;
    // The window built here counts when a record fills it.
    super::placement::run_begins(app, run.left() + usize::from(record.is_some()) > 1);
    let mut running = Running {
        run: Run::new(plan::Plan::default(), Default::default()),
        orphans,
        last: None,
        spare: None,
        sessions: None,
        then_offer: start.offer_after,
    };
    super::kept_text::restoring(app, &running.orphans, text);
    let mut other = None;
    match record {
        // Only session windows come back: the window a start opens is
        // closed at the end if nothing was done in it.
        None => running.spare = Some(Rc::downgrade(shell)),
        Some(record) => match fill(app, shell, record) {
            Some((shape, place)) => {
                set_state(shell, shape.state, place.monitor.as_deref());
                super::placement::want(app, shell, place);
                run.opened_in_place();
                running.last = Some(Rc::downgrade(shell));
            }
            None => {
                // The window was built to be filled and starts nothing
                // by itself: a usual window takes its place.
                run.failed_in_place(Note::NotOpened);
                if let Ok(usual) = app.open_window(&WindowRequest::default()) {
                    shell.discard();
                    running.spare = Some(Rc::downgrade(&usual));
                    other = Some(usual);
                }
            }
        },
    }
    running.run = run;
    *st.run.borrow_mut() = Some(running);
    other
}

/// The first frame is on screen: the start's part runs from a fresh turn
/// of the main loop.
pub(crate) fn after_first_frame(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    glib::idle_add_local_once(move || {
        let Some(app) = weak.upgrade() else { return };
        let st = &app.restore;
        if !st.on.get() {
            return;
        }
        super::kept_text::started(&app);
        // The desktop's adapter, when the setting asks for one: the first
        // window is found before a restore opens the next.
        let setting = config(&app).map(|c| c.restore.placement);
        super::placement::begin(&app, setting.unwrap_or_default());
        match st.after.get() {
            After::Record => record_on(&app),
            After::Forget => forget(&app, false),
            After::Look => {
                // Before this process has a record of its own, so that
                // only other processes' records can look in use.
                look_and_offer(&app, false);
                record_on(&app);
            }
            After::LookLater => {
                record_on(&app);
                look_later(&app);
            }
            After::Run => {
                if !begin(&app, None, Reading::Everything) {
                    record_on(&app);
                }
            }
            After::Continue => advance(&app),
        }
    });
}

// ------------------------------------------------------------ the record

/// Turns this process's record on, if it keeps one, and reports every
/// open window. Not during a restore: the record is written at its end.
fn record_on(app: &Rc<App>) {
    let st = &app.restore;
    if !st.on.get() || !plan::records(&app.base, st.policy.get()) || st.run.borrow().is_some() {
        return;
    }
    let Some(dir) = state_dir() else { return };
    {
        let instance = app.instance.borrow();
        let recorder = instance.process_state().window_registry();
        if let Err(e) = recorder.set_recording(Recording::On, &dir) {
            complain("the open windows are not recorded", &e);
            return;
        }
    }
    for s in app.shells() {
        s.with_term(|t, _| t.record_window());
    }
}

/// Turns this process's record off and deletes it.
fn record_off(app: &Rc<App>) {
    let Some(dir) = state_dir() else { return };
    {
        let instance = app.instance.borrow();
        let recorder = instance.process_state().window_registry();
        if let Err(e) = recorder.set_recording(Recording::Off, &dir) {
            complain("the record of the open windows cannot be deleted", &e);
        }
    }
    super::kept_text::recording_stopped(app);
}

/// Deletes the records no process holds. A record can look held for a
/// moment (a program that is being started carries the mark of its
/// parent until it runs), so one more pass follows when any did.
fn forget(app: &Rc<App>, second: bool) {
    let Some(dir) = state_dir() else { return };
    let forgotten = plan::forget(&dir);
    super::kept_text::records_gone(app);
    match forgotten {
        Ok(0) => {}
        Ok(_) if second => {}
        Ok(_) => {
            let weak = Rc::downgrade(app);
            glib::timeout_add_local_once(plan::SECOND_LOOK, move || {
                if let Some(app) = weak.upgrade()
                    && app.restore.on.get()
                    && !app.restore.policy.get().records()
                {
                    forget(&app, true);
                }
            });
        }
        Err(e) => complain("the windows from last time cannot be deleted", &e),
    }
}

/// Both keys are off from now on: no record, and the records of earlier
/// runs go.
fn turned_off(app: &Rc<App>) {
    app.restore.policy.set(Policy::OFF);
    dismiss_offer(app);
    record_off(app);
    app.instance
        .borrow()
        .process_state()
        .set_restore_available(false);
    forget(app, false);
}

/// A reload brought `config`: the record follows the two keys. It is
/// kept while either is on; a record of a kind whose key was turned off
/// is deleted at the next look. A question that shows is asked again, so
/// that it never offers what its buttons no longer do.
pub(crate) fn config_reloaded(app: &Rc<App>, config: &Config) {
    let st = &app.restore;
    if !st.on.get() {
        return;
    }
    let new = Policy::of(&config.restore);
    let old = st.policy.replace(new);
    if old.records() != new.records() {
        if new.records() {
            record_on(app);
        } else {
            turned_off(app);
        }
    } else if old != new && st.offer.borrow().is_some() {
        // The question on screen was asked under the old keys: it is asked
        // again under the new ones (and goes if they leave nothing to ask).
        dismiss_offer(app);
        look_and_offer(app, false);
    }
    super::placement::setting_changed(app, config.restore.placement);
    super::kept_text::config_reloaded(app, config);
}

// ---------------------------------------------------------- the question

/// The configuration in force.
fn config(app: &App) -> Option<Config> {
    app.config_in_force()
}

/// Reads the records and, when they hold a window whose key is not off,
/// shows the question. Nothing is held afterwards. Records that looked in
/// use and gave nothing are read once more later (`second`: this is that
/// time).
fn look_and_offer(app: &Rc<App>, second: bool) {
    let st = &app.restore;
    if !st.on.get() || !st.policy.get().records() || st.run.borrow().is_some() {
        return;
    }
    let (Some(dir), Some(config)) = (state_dir(), config(app)) else {
        return;
    };
    let max = config.restore.max_windows;
    let found = match plan::look(&dir, max, st.policy.get(), Reading::Offer) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return;
        }
    };
    // The look deleted the records whose key is off: their kept text goes
    // with them. No restore is under way here.
    super::kept_text::records_gone(app);
    if found.question.any() {
        app.instance
            .borrow()
            .process_state()
            .set_restore_available(true);
        show_offer(app, found.question, found.asked);
    } else if found.running > 0 && !second {
        look_later(app);
    }
}

/// One more look, later: it can lead to the question, never to windows
/// that open by themselves.
fn look_later(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(plan::SECOND_LOOK, move || {
        if let Some(app) = weak.upgrade() {
            look_and_offer(&app, true);
        }
    });
}

/// Shows the question in the most recent window: a bar at the top of the
/// terminal that never takes the keyboard. `asked` are the records the
/// question is about: the third button deletes these and no other.
fn show_offer(app: &Rc<App>, question: Question, asked: Vec<InstanceId>) {
    dismiss_offer(app);
    let Some(shell) = app
        .most_recent()
        .or_else(|| app.shells().into_iter().next())
    else {
        return;
    };
    // The restore question wins: a project's layout offer goes.
    super::project::restore_asks(app);
    let mut lines = vec![question.title(), plan::OFFER_BODY.to_owned()];
    if question.failed_before {
        lines.push(plan::OFFER_FAILED.to_owned());
    }
    let restore: Act = Rc::new(|app: &Rc<App>, shell: Option<Rc<Shell>>| {
        begin(app, shell.as_ref(), Reading::Asked);
    });
    let later: Act = Rc::new(|app: &Rc<App>, _: Option<Rc<Shell>>| dismiss_offer(app));
    let turn_off: Act = Rc::new(move |app: &Rc<App>, _: Option<Rc<Shell>>| {
        never(app, question, &asked);
    });
    let bar = OfferBar::show(
        app,
        &shell,
        &lines,
        vec![
            (plan::OFFER_RESTORE, restore),
            (plan::OFFER_LATER, later),
            (question.never_label(app.restore.policy.get()), turn_off),
        ],
    );
    *app.restore.offer.borrow_mut() = Some(bar);
}

/// Takes the question away. The records stay.
pub(crate) fn dismiss_offer(app: &App) {
    let taken = app.restore.offer.borrow_mut().take();
    if let Some(bar) = taken {
        bar.dismiss();
    }
}

/// The main loop ended: nothing here opens a window or reads a record
/// any more. A restore that was under way lets go of its records; they
/// stay for the next start.
pub(crate) fn stop(app: &App) {
    app.restore.on.set(false);
    dismiss_offer(app);
    app.restore.run.borrow_mut().take();
    super::placement::stop(app);
}

/// A window closed: the question goes with its window.
pub(crate) fn window_closed(app: &App, shell: &Rc<Shell>) {
    let here = app
        .restore
        .offer
        .borrow()
        .as_ref()
        .is_some_and(|o| o.is_in(shell));
    if here {
        dismiss_offer(app);
    }
    super::placement::closed(app, shell);
}

/// The question's third button: of the kinds of record it asked about,
/// each key that is "ask" is turned off in the configuration file (a key
/// that restores is left alone; with none, no setting is written), and
/// the records it asked about are deleted (those of `asked` that no process
/// holds now; a record that appeared after the question showed stays).
/// With both keys off nothing is recorded any more.
fn never(app: &Rc<App>, question: Question, asked: &[InstanceId]) {
    dismiss_offer(app);
    let old = app.restore.policy.get();
    let edits: Vec<Edit> = question
        .never_keys(old)
        .iter()
        .map(|key| Edit::set(key, "off"))
        .collect();
    if !edits.is_empty() {
        let written = app.instance.borrow_mut().apply_setting(&edits);
        if let Err(e) = written {
            // The records stay: the question comes back at the next start.
            complain("the setting cannot be saved", &e);
            return;
        }
        let policy = question.never(old);
        if !policy.records() {
            turned_off(app);
            return;
        }
        app.restore.policy.set(policy);
    }
    app.instance
        .borrow()
        .process_state()
        .set_restore_available(false);
    let Some(dir) = state_dir() else {
        return;
    };
    // Every record the question asked about goes, whatever key was
    // turned off, and their kept text goes with them.
    if let Err(e) = plan::discard(&dir, asked) {
        complain("the windows from last time cannot be deleted", &e);
    }
    super::kept_text::records_gone(app);
}

// ---------------------------------------------------------------- the run

/// The action that brings the windows back, from a window's menu, the
/// palette or a key.
pub(crate) fn requested(app: &Rc<App>) {
    begin(app, None, Reading::Asked);
}

/// How many windows of the last run a restore would bring back now: none
/// while one is under way, and none where the open windows are not
/// recorded.
pub(crate) fn pending(app: &Rc<App>) -> u32 {
    let st = &app.restore;
    if !st.records() || st.run.try_borrow().map_or(true, |r| r.is_some()) {
        return 0;
    }
    let (Some(dir), Some(config)) = (state_dir(), config(app)) else {
        return 0;
    };
    let max = config.restore.max_windows;
    match plan::look(&dir, max, st.policy.get(), Reading::Asked) {
        Ok(Some(found)) => u32::try_from(found.plan.windows.len()).unwrap_or(u32::MAX),
        _ => 0,
    }
}

/// A plugin asks for the windows of the last run, as [`requested`] does
/// for the user: how many windows the restore starts to open.
pub(crate) fn requested_by_plugin(app: &Rc<App>) -> u32 {
    let count = pending(app);
    if count > 0 && begin(app, None, Reading::Asked) {
        count
    } else {
        0
    }
}

/// Reads the records again for `reading` (the person asked, or
/// `--restore`) and starts opening their windows. `spare`: the window
/// that showed the question, closed at the end if nothing was done in it.
/// `false`: there is nothing to bring back, or a restore is already under
/// way.
fn begin(app: &Rc<App>, spare: Option<&Rc<Shell>>, reading: Reading) -> bool {
    let st = &app.restore;
    if !st.on.get() || st.run.borrow().is_some() {
        return false;
    }
    dismiss_offer(app);
    let (Some(dir), Some(config)) = (state_dir(), config(app)) else {
        return false;
    };
    let max = config.restore.max_windows;
    let mut found = match plan::look(&dir, max, st.policy.get(), reading) {
        Ok(Some(found)) if found.any() => found,
        Ok(_) => {
            app.instance
                .borrow()
                .process_state()
                .set_restore_available(false);
            return false;
        }
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return false;
        }
    };
    if let Err(e) = found.begin() {
        // The user asked: the windows open all the same.
        complain("the windows from last time cannot be marked", &e);
    }
    // This process's own record is taken away while the windows open and
    // written again at the end: a restore that ends the process then
    // leaves the old records and nothing else.
    record_off(app);
    let (windows, orphans) = found.into_parts();
    // Every window's kept text is read on worker threads at once, so that
    // the windows after the first find theirs ready.
    let text = super::kept_text::read_ahead(app, &orphans, &windows.windows);
    super::kept_text::restoring(app, &orphans, text);
    let run = Run::new(windows, config.sessiond.resurrect);
    super::placement::run_begins(app, run.left() > 1);
    *st.run.borrow_mut() = Some(Running {
        run,
        orphans,
        last: None,
        spare: spare.map(Rc::downgrade),
        sessions: None,
        then_offer: false,
    });
    advance(app);
    true
}

/// Runs `f` on the restore under way.
fn with_run<R>(app: &App, f: impl FnOnce(&mut Running) -> R) -> Option<R> {
    app.restore.run.try_borrow_mut().ok()?.as_mut().map(f)
}

/// A window of the restore was not put back where it was.
pub(crate) fn not_placed(app: &App) {
    with_run(app, |r| r.run.unplaced());
}

/// The desktop answered about the window opened last: a restore that
/// waited for it goes on.
pub(crate) fn go_on(app: &Rc<App>) {
    if app.restore.held.replace(false) {
        advance(app);
    }
}

/// The next window of the restore, or its end. One window at a time is
/// looked for on the desktop, so the next one waits for the answer about
/// the one before.
fn advance(app: &Rc<App>) {
    if super::placement::busy(app) {
        app.restore.held.set(true);
        return;
    }
    let Some(step) = with_run(app, |r| r.sessions.is_none().then(|| r.run.step())).flatten() else {
        return;
    };
    // The window's own living session: attached again as its own.
    let own = step.own_session();
    let opened = match step {
        Step::Done => {
            // The states held back are asked for now; the end waits for
            // the answer.
            if super::placement::run_ends(app) {
                app.restore.held.set(true);
                return;
            }
            return finish(app);
        }
        Step::ListSessions => return list_sessions(app),
        Step::Plain(record) => open_plain(app, &record),
        Step::Session { name, record, .. } if own => open_own(app, &name, &record),
        Step::Session {
            name,
            read_only,
            independent,
            record,
        } => open_session(app, name, read_only, independent, &record),
    };
    match opened {
        Ok(shell) => {
            with_run(app, |r| {
                r.run.opened();
                r.last = Some(Rc::downgrade(&shell));
            });
            // The next one when this one is on screen, or after a wait.
            let token = app.restore.step.get() + 1;
            app.restore.step.set(token);
            let weak = Rc::downgrade(app);
            shell.window.connect_map(move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || next_after(&weak, token));
            });
            let weak = Rc::downgrade(app);
            glib::timeout_add_local_once(plan::NEXT_WINDOW_WAIT, move || next_after(&weak, token));
            shell.present_with(None);
        }
        Err(e) => {
            complain("a window from last time cannot be opened", &e);
            with_run(app, |r| r.run.failed(Note::NotOpened));
            let weak = Rc::downgrade(app);
            glib::idle_add_local_once(move || {
                if let Some(app) = weak.upgrade() {
                    advance(&app);
                }
            });
        }
    }
}

/// Goes on after window `token`, once.
fn next_after(app: &Weak<App>, token: u64) {
    if let Some(app) = app.upgrade()
        && app.restore.step.get() == token
    {
        app.restore.step.set(token + 1);
        advance(&app);
    }
}

/// A window with the tabs, splits and folders of `record`, not yet shown:
/// a plain window, or a session made from the record ([`fill`]).
fn open_plain(app: &Rc<App>, record: &WindowRecord) -> Result<Rc<Shell>, String> {
    let placement = config(app).map(|c| c.restore.placement).unwrap_or_default();
    let (shape, place) = placed(record, placement);
    // The window starts nothing by itself: its panes come from the record.
    let shell = app.build_blank(shape.grid(), tabs_of(record))?;
    if fill(app, &shell, record).is_none() {
        shell.discard();
        return Err("its record cannot be used".to_owned());
    }
    set_state(&shell, shape.state, place.monitor.as_deref());
    super::placement::want(app, &shell, place);
    shell.mark_mapped_on_map();
    Ok(shell)
}

/// A window attached to session `name` of the local daemon, not yet
/// shown. What only the attach can find out shows in that window.
fn open_session(
    app: &Rc<App>,
    name: String,
    read_only: bool,
    independent: bool,
    record: &WindowRecord,
) -> Result<Rc<Shell>, String> {
    let placement = config(app).map(|c| c.restore.placement).unwrap_or_default();
    let (shape, place) = placed(record, placement);
    let request = WindowRequest {
        session: Some(SessionWindow {
            session: Some(name),
            read_only,
            independent,
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    };
    let shell = app.build_window(&request, shape.grid())?;
    set_state(&shell, shape.state, place.monitor.as_deref());
    super::placement::want(app, &shell, place);
    shell.mark_mapped_on_map();
    Ok(shell)
}

/// A window attached again to the living session it had as its own (a
/// window that was a session only because new windows were kept running),
/// not yet shown: `Birth::RestoreOwn`, whatever the setting says now. When
/// that attach fails before its first layout, the window becomes the plain
/// window of its record.
fn open_own(app: &Rc<App>, name: &str, record: &WindowRecord) -> Result<Rc<Shell>, String> {
    let config = config(app).ok_or("no configuration")?;
    let (shape, place) = placed(record, config.restore.placement);
    let request = WindowRequest {
        session: window_birth(&config, &Birth::RestoreOwn { session: name }),
        ..WindowRequest::default()
    };
    let shell = app.build_window_for(&request, shape.grid(), Some(record))?;
    set_state(&shell, shape.state, place.monitor.as_deref());
    super::placement::want(app, &shell, place);
    shell.mark_mapped_on_map();
    Ok(shell)
}

/// Fetches the local daemon's sessions on a thread of its own; the
/// answer arrives with a wake ([`on_wake`]) or is given up after
/// [`SESSIONS_WAIT`].
fn list_sessions(app: &Rc<App>) {
    let Some(connector) = crabitty_core::instance::session_connector() else {
        return listed(app, Err("sessions are not available".to_owned()));
    };
    let (tx, rx) = mpsc::channel();
    // Held from now on: the restore waits for this answer.
    with_run(app, |r| r.sessions = Some(rx));
    app.restore.naming_waits.set(0);
    read_sessions(app, connector, tx);
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(SESSIONS_WAIT, move || {
        let Some(app) = weak.upgrade() else { return };
        if with_run(&app, |r| r.sessions.take().is_some()) == Some(true) {
            listed(
                &app,
                Err("the background session service did not answer".to_owned()),
            );
        }
    });
}

/// Reads the list on a thread of its own. A window of this process that is
/// making its own session (the start's window, while new windows are kept
/// running) may take the name a record names: the list is read once each
/// such session has its name ([`listed`] leaves them out), or after
/// [`NAMES_WAIT_STEPS`] waits.
fn read_sessions(
    app: &Rc<App>,
    connector: Arc<dyn crabitty_core::session::SessionConnector>,
    tx: mpsc::Sender<Result<Vec<SessionInfo>, String>>,
) {
    let naming = app.shells().iter().any(|s| {
        s.with_term(|t, _| t.is_session() && t.session_size().is_none())
            .unwrap_or(false)
    });
    let waited = app.restore.naming_waits.get();
    if naming && waited < NAMES_WAIT_STEPS {
        app.restore.naming_waits.set(waited + 1);
        let weak = Rc::downgrade(app);
        glib::timeout_add_local_once(NAMES_WAIT_STEP, move || {
            if let Some(app) = weak.upgrade() {
                read_sessions(&app, connector, tx);
            }
        });
        return;
    }
    let waker = app.waker.clone();
    let thread = std::thread::Builder::new()
        .name("restore-sessions".to_owned())
        .spawn(move || {
            let _ = tx.send(connector.list_starting());
            Waker::wake(&*waker);
        });
    if let Err(e) = thread
        && with_run(app, |r| r.sessions.take().is_some()) == Some(true)
    {
        listed(app, Err(e.to_string()));
    }
}

/// A wake: the list of sessions may be there.
pub(crate) fn on_wake(app: &Rc<App>) {
    super::placement::on_wake(app);
    let got = with_run(app, |r| {
        let got = match r.sessions.as_ref()?.try_recv() {
            Ok(list) => list,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("the list of sessions could not be read".to_owned())
            }
        };
        r.sessions = None;
        Some(got)
    })
    .flatten();
    if let Some(list) = got {
        listed(app, list);
    }
}

/// The list of sessions, or why there is none: the restore goes on.
///
/// The sessions this process's own windows show are left out: they were
/// made now, so none of them is the living session a record of the last
/// run names, even when it took the same name.
fn listed(app: &Rc<App>, list: Result<Vec<SessionInfo>, String>) {
    let shown: Vec<String> = app
        .shells()
        .iter()
        .filter_map(|s| {
            s.with_term(|t, _| t.session_info().map(|i| i.name))
                .flatten()
        })
        .collect();
    let list = list.map(|l| l.into_iter().filter(|s| !shown.contains(&s.name)).collect());
    with_run(app, |r| r.run.sessions_listed(list));
    advance(app);
}

/// Every window was handled: this process's record takes the windows
/// over, the old records go, and what did not come back is said once.
/// Records that were left to ask about are asked about now.
fn finish(app: &Rc<App>) {
    let Some(done) = app.restore.run.borrow_mut().take() else {
        return;
    };
    record_on(app);
    {
        let instance = app.instance.borrow();
        let process = instance.process_state();
        plan::finish(done.orphans, process.window_registry());
        process.set_restore_available(false);
    }
    super::kept_text::records_gone(app);
    let summary = done.run.summary();
    let last = done.last.and_then(|w| w.upgrade());
    let mut spare = done.spare.and_then(|w| w.upgrade());
    if summary.restored > 0
        && app.shells().len() > 1
        && let Some(s) = &spare
        && s.with_term(|t, _| t.untouched()) == Some(true)
    {
        s.close_later();
        spare = None;
    }
    if let Some(text) = summary.text(crabitty_brand::BINARY_NAME)
        && let Some(shell) = last
            .or(spare)
            .or_else(|| app.most_recent())
            .or_else(|| app.shells().into_iter().next())
    {
        shell.with_term(|t, host| t.show_restore_summary(host, &text));
    }
    if done.then_offer {
        look_and_offer(app, false);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use crabitty_config::model::RestoreWhen;

    use super::*;

    /// A state folder that does not exist and is never made.
    fn nowhere() -> PathBuf {
        std::env::temp_dir().join(format!("restore-start-none-{}", std::process::id()))
    }

    const WHENS: [RestoreWhen; 3] = [RestoreWhen::Restore, RestoreWhen::Ask, RestoreWhen::Off];

    fn config(after_crash: RestoreWhen, after_quit: RestoreWhen) -> Config {
        let mut c = Config::default();
        c.restore.after_crash = after_crash;
        c.restore.after_quit = after_quit;
        c
    }

    /// The start under the two keys with `options`; whether it read the
    /// state folder.
    fn decide(options: &LaunchOptions, keys: (RestoreWhen, RestoreWhen)) -> (Start, bool) {
        let asked = Cell::new(false);
        let start = Start::decide_in(options, &config(keys.0, keys.1), || {
            asked.set(true);
            Some(nowhere())
        });
        assert!(!nowhere().exists(), "deciding made the state folder");
        (start, asked.get())
    }

    #[test]
    fn a_start_reads_the_records_only_when_a_key_restores_without_a_question() {
        let plain = LaunchOptions::default();
        for crash in WHENS {
            for quit in WHENS {
                let (start, asked) = decide(&plain, (crash, quit));
                let restores = crash == RestoreWhen::Restore || quit == RestoreWhen::Restore;
                let (after, reads) = if crash == RestoreWhen::Off && quit == RestoreWhen::Off {
                    (After::Forget, false)
                } else if restores {
                    // Nothing is there: the start records and that is all.
                    (After::Record, true)
                } else {
                    (After::Look, false)
                };
                assert!(!start.inert);
                assert_eq!(start.after, after, "{crash:?} {quit:?}");
                assert_eq!(asked, reads, "{crash:?} {quit:?}");
                assert!(start.first.is_none() && start.begun.is_none());
                assert!(!start.offer_after);
            }
        }
    }

    #[test]
    fn the_flags_win_over_the_settings() {
        for crash in WHENS {
            for quit in WHENS {
                let keys = (crash, quit);
                let no = LaunchOptions {
                    restore: Some(false),
                    ..LaunchOptions::default()
                };
                let (start, asked) = decide(&no, keys);
                assert_eq!((start.after, asked), (After::Record, false), "{keys:?}");

                let yes = LaunchOptions {
                    restore: Some(true),
                    ..LaunchOptions::default()
                };
                let (start, asked) = decide(&yes, keys);
                assert_eq!((start.after, asked), (After::Record, true), "{keys:?}");

                // With a window of its own the start opens that window
                // first and reads the records after its first frame.
                let both = LaunchOptions {
                    restore: Some(true),
                    command: vec![OsString::from("true")],
                    ..LaunchOptions::default()
                };
                let (start, asked) = decide(&both, keys);
                assert_eq!((start.after, asked), (After::Run, false), "{keys:?}");
            }
        }
    }

    #[test]
    fn a_window_of_its_own_turns_a_restoring_key_into_the_question() {
        let own = LaunchOptions {
            working_directory: Some(PathBuf::from("/")),
            ..LaunchOptions::default()
        };
        for keys in [
            (RestoreWhen::Restore, RestoreWhen::Ask),
            (RestoreWhen::Off, RestoreWhen::Restore),
            (RestoreWhen::Restore, RestoreWhen::Restore),
        ] {
            let (start, asked) = decide(&own, keys);
            assert_eq!((start.after, asked), (After::Look, false), "{keys:?}");
        }
    }

    #[test]
    fn a_one_off_process_takes_no_part() {
        let one_off = LaunchOptions {
            overrides: vec!["restore.after_crash=restore".to_owned()],
            restore: Some(true),
            ..LaunchOptions::default()
        };
        let (start, asked) = decide(&one_off, (RestoreWhen::Restore, RestoreWhen::Restore));
        assert!(start.inert);
        assert!(!asked && start.first.is_none() && start.begun.is_none());
        let none = Start::none();
        assert!(none.inert && none.first.is_none());
        assert_eq!(none.policy, Policy::OFF);
    }
}
