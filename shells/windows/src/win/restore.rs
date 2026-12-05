//! The windows of an earlier run: this process's record of its windows,
//! the question about the records of earlier runs, and bringing their
//! windows back (window-restore spec 3), as the GTK and macOS shells do.
//!
//! What a start does, which windows come back, in which order, the limits
//! and every sentence are the core's (`crabitty_core::window_restore`);
//! this module opens the windows one at a time, shows the question in a bar
//! over the terminal (`offer`), and turns the record on and off with the
//! settings.
//!
//! - A start that restores without a question reads the records before
//!   its first pane is started; the first plain record becomes the start's
//!   own window, filled before its first frame ("in place"), and the
//!   others follow after the first frame. Every other start does its part
//!   from a later turn of the message loop after the first frame.
//! - Windows come back at their recorded size (cells), maximised or in
//!   full screen as they were, and, when the setting is `full`, at their
//!   recorded position (the top left corner of the frame, kept inside the
//!   work area of the monitor it lands on), or centred on their recorded
//!   monitor when the record has no position. A position is not used when
//!   the recorded monitor is gone (`window_restore::placed`).
//! - The kept text of plain windows (`restore.persist_scrollback`) is the
//!   core's: it is read ahead on worker threads and shown above the new
//!   prompt.
//! - A reload that changes the restore keys takes effect at once.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_config::edit::Edit;
use crabitty_config::model::RestorePlacement;
use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::kept_text::Prefetch;
use crabitty_core::launch::SessionWindow;
use crabitty_core::layout::WindowId;
use crabitty_core::window_registry::store::Orphan;
use crabitty_core::window_registry::{
    Document, InstanceId, Recorder, Recording, WindowKind, WindowRecord, WindowState,
};
use crabitty_core::window_restore::{
    self as plan, AtStart, Note, Place, Policy, Question, Reading, Run, Step,
};
use crabitty_core::{LaunchOptions, TerminalWindow};

use super::app::App;
use super::offer::{self, Act};
use super::place;

/// How long the list of sessions may take before the session windows are
/// given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);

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

struct Running {
    run: Run,
    orphans: Vec<Orphan>,
    /// The window opened last.
    last: Option<WindowId>,
    /// The window closed at the end if nothing was done in it.
    spare: Option<WindowId>,
    /// The list of sessions is being fetched (its token).
    listing: Option<u64>,
    /// The next window waits for this window's first frame.
    waiting: Option<WindowId>,
    /// Records were left to ask about: the question follows the restore.
    then_offer: bool,
}

struct State {
    on: bool,
    policy: Policy,
    after: After,
    run: Option<Running>,
    /// A restore that began before the first window, until it is taken.
    begun: Option<(Run, Vec<Orphan>)>,
    /// The kept text of that restore, read ahead.
    text: Option<Prefetch>,
    offer_after: bool,
    /// The question's bar.
    offer: Option<u64>,
    token: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            on: false,
            policy: Policy::OFF,
            after: After::Record,
            run: None,
            begun: None,
            text: None,
            offer_after: false,
            offer: None,
            token: 0,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

fn complain(what: &str, why: &dyn std::fmt::Display) {
    eprintln!("{}: {what}: {why}", crabitty_brand::BINARY_NAME);
}

fn state_dir() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state)
}

fn max_windows(app: &App) -> u32 {
    app.config_now()
        .map(|c| c.restore.max_windows)
        .unwrap_or_else(|| Config::default().restore.max_windows)
}

/// Tabs of a plain window's record (the tab strip's height depends on it).
fn tabs_of(record: &WindowRecord) -> usize {
    match &record.kind {
        WindowKind::Plain { layout, .. } | WindowKind::DefaultSession { layout, .. } => {
            layout.tabs.len()
        }
        _ => 1,
    }
}

// ------------------------------------------------------------- the start

/// Decides for a start with `options` under `config`, before any window.
/// Only a start that restores without a question reads the records here
/// (before the first pane is started, so that no record can look in use
/// because of a program this process starts). Returns the record the
/// start's own window is to show instead of starting a program.
pub(crate) fn decide(options: &LaunchOptions, config: &Config) -> Option<WindowRecord> {
    let on = Recorder::may_record(options);
    let policy = Policy::of(&config.restore);
    with(|s| {
        s.on = on;
        s.policy = policy;
        s.after = After::Record;
    });
    if !on {
        return None;
    }
    match plan::at_start(options, policy) {
        AtStart::Nothing => None,
        AtStart::Forget => {
            with(|s| s.after = After::Forget);
            None
        }
        AtStart::Offer => {
            with(|s| s.after = After::Look);
            None
        }
        AtStart::Restore {
            in_place: false, ..
        } => {
            with(|s| s.after = After::Run);
            None
        }
        AtStart::Restore {
            in_place: true,
            explicit,
        } => look_first(config, policy, explicit),
    }
}

/// The records read before any pane is started.
fn look_first(config: &Config, policy: Policy, explicit: bool) -> Option<WindowRecord> {
    let dir = state_dir()?;
    let reading = if explicit {
        Reading::Everything
    } else {
        Reading::Start
    };
    let mut found = match plan::look(&dir, config.restore.max_windows, policy, reading) {
        Ok(Some(found)) => found,
        Ok(None) => return None,
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return None;
        }
    };
    if !found.any() {
        if found.question.any() {
            with(|s| s.after = After::Look);
        } else if found.running > 0 {
            with(|s| s.after = After::LookLater);
        }
        return None;
    }
    if !(explicit || found.automatic()) {
        with(|s| s.after = After::Look);
        return None;
    }
    if let Err(e) = found.begin() {
        complain("the windows from last time cannot be marked", &e);
        if !explicit {
            with(|s| s.after = After::Look);
            return None;
        }
    }
    let offer_after = found.question.any();
    let (mut windows, orphans) = found.into_parts();
    let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
    let text = Prefetch::start(
        config.restore.persist_scrollback,
        &dir,
        &docs,
        &windows.windows,
    );
    let first = windows.take_first_plain();
    let run = Run::new(windows, config.sessiond.resurrect);
    with(|s| {
        s.begun = Some((run, orphans));
        s.text = text;
        s.offer_after = offer_after;
        s.after = After::Continue;
    });
    first
}

/// The grid and number of tabs the start's own window opens with when it
/// shows `record`.
pub(crate) fn first_size(record: &WindowRecord, config: &Config) -> place::Size {
    let shape = plan::shape(record, config.restore.placement);
    (shape.grid(), tabs_of(record))
}

/// The start's first window (`id`) is open and not yet drawn. With a
/// restore that began before it, takes that restore over; with `record`,
/// makes the window that record's window now.
pub(crate) fn started(app: &mut App, id: WindowId, record: Option<&WindowRecord>) {
    let Some((mut run, orphans)) = with(|s| s.begun.take()) else {
        return;
    };
    let text = with(|s| s.text.take());
    kept_restoring(app, &orphans, text);
    let mut running = Running {
        run: Run::new(plan::Plan::default(), Default::default()),
        orphans,
        last: None,
        spare: None,
        listing: None,
        waiting: None,
        then_offer: with(|s| s.offer_after),
    };
    match record {
        None => running.spare = Some(id),
        Some(record) => {
            if fill(app, id, record) {
                shape_and_place(app, id, record);
                run.opened_in_place();
                running.last = Some(id);
            } else {
                // The window was built to be filled and starts nothing by
                // itself: a usual window takes its place.
                run.failed_in_place(Note::NotOpened);
                let usual = app.new_window(None, None);
                app.with_terminal(id, |_, h| h.close(None));
                running.spare = usual;
            }
        }
    }
    running.run = run;
    with(|s| s.run = Some(running));
}

/// The first frame is on screen: the start's part, from a later turn of
/// the message loop (never inside the process's own work of that frame).
pub(crate) fn after_first_frame(app: &mut App) {
    app.soon(|app| {
        let (on, after) = with(|s| (s.on, s.after));
        if !on {
            return;
        }
        kept_started(app);
        match after {
            After::Record => record_on(app),
            After::Forget => forget(app, false),
            After::Look => {
                look_and_offer(app, false);
                record_on(app);
            }
            After::LookLater => {
                record_on(app);
                look_later(app);
            }
            After::Run => {
                let spare = app.window_ids().first().copied();
                if !begin(app, spare, Reading::Everything) {
                    record_on(app);
                }
            }
            After::Continue => advance(app),
        }
    });
}

/// Whether the question shows or a restore is under way: a project's
/// layout file is not offered then.
pub(crate) fn busy() -> bool {
    STATE.with(|s| {
        s.try_borrow()
            .map_or(true, |s| s.offer.is_some() || s.run.is_some())
    })
}

/// Whether this start restores, or looks at the records once more later:
/// its first window is not offered a project's layout file.
pub(crate) fn claims_start() -> bool {
    with(|s| matches!(s.after, After::LookLater | After::Run | After::Continue))
}

// ------------------------------------------------------------ the record

/// Turns this process's record on, when it keeps one, and reports every
/// open window. Not during a restore: the record is written at its end.
fn record_on(app: &mut App) {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return;
    }
    let Some(dir) = state_dir() else { return };
    if let Err(e) = app
        .instance()
        .process_state()
        .window_registry()
        .set_recording(Recording::On, &dir)
    {
        complain("the open windows are not recorded", &e);
        return;
    }
    for id in app.window_ids() {
        place::report(app, id);
        app.with_terminal(id, |t, _| t.record_window());
    }
}

fn record_off(app: &App) {
    let Some(dir) = state_dir() else { return };
    let process = app.instance().process_state();
    if let Err(e) = process
        .window_registry()
        .set_recording(Recording::Off, &dir)
    {
        complain("the record of the open windows cannot be deleted", &e);
    }
    process.kept_text().recording_stopped();
}

/// Deletes the records no process holds; one more pass follows when any
/// looked held.
fn forget(app: &mut App, second: bool) {
    let Some(dir) = state_dir() else { return };
    let forgotten = plan::forget(&dir);
    kept_records_gone(app);
    match forgotten {
        Ok(0) => {}
        Ok(_) if second => {}
        Ok(_) => app.after(plan::SECOND_LOOK, |app| {
            let (on, records) = with(|s| (s.on, s.policy.records()));
            if on && !records {
                forget(app, true);
            }
        }),
        Err(e) => complain("the windows from last time cannot be deleted", &e),
    }
}

/// Both keys are off from now on: no record, and the records of earlier
/// runs go.
fn turned_off(app: &mut App) {
    with(|s| s.policy = Policy::OFF);
    dismiss_offer(app);
    record_off(app);
    app.instance().process_state().set_restore_available(false);
    forget(app, false);
}

/// A reload brought `config`: the record follows the two keys, a question
/// on screen is asked again under the new keys, and the kept text follows
/// its key.
pub(crate) fn config_reloaded(app: &mut App, config: &Config) {
    if !with(|s| s.on) {
        return;
    }
    let new = Policy::of(&config.restore);
    let old = with(|s| std::mem::replace(&mut s.policy, new));
    if old.records() != new.records() {
        if new.records() {
            record_on(app);
        } else {
            turned_off(app);
        }
    } else if old != new && with(|s| s.offer.is_some()) {
        dismiss_offer(app);
        look_and_offer(app, false);
    }
    kept_config_reloaded(app, config);
}

// ---------------------------------------------------------- the question

/// Reads the records and, when they hold a window whose key is not off,
/// shows the question.
fn look_and_offer(app: &mut App, second: bool) {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return;
    }
    let Some(dir) = state_dir() else { return };
    let found = match plan::look(&dir, max_windows(app), policy, Reading::Offer) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return;
        }
    };
    kept_records_gone(app);
    if found.question.any() {
        app.instance().process_state().set_restore_available(true);
        show_offer(app, found.question, found.asked);
    } else if found.running > 0 && !second {
        look_later(app);
    }
}

fn look_later(app: &mut App) {
    app.after(plan::SECOND_LOOK, |app| look_and_offer(app, true));
}

/// The question in a bar over the most recent window.
fn show_offer(app: &mut App, question: Question, asked: Vec<InstanceId>) {
    dismiss_offer(app);
    let Some(id) = app.recent_id() else { return };
    // The restore question wins: a project's layout offer goes.
    super::project::restore_asks(app);
    let lines = crate::offer_bar::restore_lines(question.title(), question.failed_before);
    let policy = with(|s| s.policy);
    let never_label = question.never_label(policy).to_owned();
    let restore: Act = Rc::new(|app: &mut App, shown: Option<WindowId>| {
        begin(app, shown, Reading::Asked);
    });
    let later: Act = Rc::new(|app: &mut App, _| dismiss_offer(app));
    let turn_off: Act = Rc::new(move |app: &mut App, _| never(app, &question, &asked));
    let bar = offer::show(
        app,
        id,
        &lines,
        vec![
            (plan::OFFER_RESTORE.to_owned(), restore),
            (plan::OFFER_LATER.to_owned(), later),
            (never_label, turn_off),
        ],
    );
    with(|s| s.offer = bar);
}

/// Takes the question away. The records stay.
fn dismiss_offer(app: &mut App) {
    if let Some(b) = with(|s| s.offer.take()) {
        offer::dismiss(app, b);
    }
}

/// A window closed: the question goes with its window.
pub(crate) fn window_closed(app: &mut App, id: WindowId) {
    let here = with(|s| s.offer).is_some_and(|b| offer::owner(app, b) == Some(id));
    if here {
        dismiss_offer(app);
    }
}

/// The question's third answer: of the kinds of record it asked about,
/// each key that is "ask" is turned off in the configuration file, and the
/// records it asked about are deleted.
fn never(app: &mut App, question: &Question, asked: &[InstanceId]) {
    dismiss_offer(app);
    let old = with(|s| s.policy);
    let edits: Vec<Edit> = question
        .never_keys(old)
        .iter()
        .map(|key| Edit::set(key, "off"))
        .collect();
    if !edits.is_empty() {
        if let Err(e) = app.instance_mut().apply_setting(&edits) {
            complain("the setting cannot be saved", &e);
            return;
        }
        let policy = question.never(old);
        if !policy.records() {
            turned_off(app);
            return;
        }
        with(|s| s.policy = policy);
    }
    app.instance().process_state().set_restore_available(false);
    if let Some(dir) = state_dir()
        && let Err(e) = plan::discard(&dir, asked)
    {
        complain("the windows from last time cannot be deleted", &e);
    }
    kept_records_gone(app);
}

// ---------------------------------------------------------------- the run

/// The "Restore Windows" action (`Host::restore_windows`), from the
/// process's queue (the action runs inside its window's borrow).
pub(crate) fn requested(app: &mut App) {
    begin(app, None, Reading::Asked);
}

/// How many windows of the last run a restore would bring back now: none
/// while one is under way, and none where the open windows are not
/// recorded.
pub(crate) fn pending(app: &App) -> u32 {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return 0;
    }
    let Some(dir) = state_dir() else { return 0 };
    match plan::look(&dir, max_windows(app), policy, Reading::Asked) {
        Ok(Some(found)) => u32::try_from(found.plan.windows.len()).unwrap_or(u32::MAX),
        _ => 0,
    }
}

/// A plugin asks for the windows of the last run, as [`requested`] does
/// for the person: how many windows the restore starts to open.
pub(crate) fn requested_by_plugin(app: &mut App) -> u32 {
    let count = pending(app);
    if count > 0 && begin(app, None, Reading::Asked) {
        count
    } else {
        0
    }
}

/// Reads the records for `reading` and starts opening their windows.
/// `false`: nothing to bring back, or a restore is under way.
fn begin(app: &mut App, spare: Option<WindowId>, reading: Reading) -> bool {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || running {
        return false;
    }
    dismiss_offer(app);
    let Some(dir) = state_dir() else { return false };
    let mut found = match plan::look(&dir, max_windows(app), policy, reading) {
        Ok(Some(found)) if found.any() => found,
        Ok(_) => {
            app.instance().process_state().set_restore_available(false);
            return false;
        }
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return false;
        }
    };
    if let Err(e) = found.begin() {
        complain("the windows from last time cannot be marked", &e);
    }
    record_off(app);
    let (windows, orphans) = found.into_parts();
    let config = app.config_now();
    let text = config.as_ref().and_then(|c| {
        let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
        Prefetch::start(c.restore.persist_scrollback, &dir, &docs, &windows.windows)
    });
    kept_restoring(app, &orphans, text);
    let resurrect = config.map(|c| c.sessiond.resurrect).unwrap_or_default();
    with(|s| {
        s.run = Some(Running {
            run: Run::new(windows, resurrect),
            orphans,
            last: None,
            spare,
            listing: None,
            waiting: None,
            then_offer: false,
        });
    });
    advance(app);
    true
}

/// Window `id` presented its first frame: a restore that waits for it goes
/// on.
pub(crate) fn window_shown(app: &mut App, id: WindowId) {
    let go = with(|s| {
        s.run
            .as_mut()
            .is_some_and(|r| r.waiting.take_if(|w| *w == id).is_some())
    });
    if go {
        app.soon(advance);
    }
}

/// The next window of the restore, or its end.
fn advance(app: &mut App) {
    let step = with(|s| {
        let r = s.run.as_mut()?;
        if r.listing.is_some() || r.waiting.is_some() {
            return None;
        }
        Some(r.run.step())
    });
    let Some(step) = step else { return };
    let own = step.own_session();
    let opened = match step {
        Step::Done => return finish(app),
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
        Some(id) => {
            let token = with(|s| {
                s.token += 1;
                if let Some(r) = s.run.as_mut() {
                    r.run.opened();
                    r.last = Some(id);
                    r.waiting = Some(id);
                }
                s.token
            });
            // The next one when this one is on screen, or after a wait.
            app.after(plan::NEXT_WINDOW_WAIT, move |app| {
                let late = with(|s| {
                    s.token == token && s.run.as_mut().is_some_and(|r| r.waiting.take().is_some())
                });
                if late {
                    advance(app);
                }
            });
        }
        None => {
            with(|s| {
                if let Some(r) = s.run.as_mut() {
                    r.run.failed(Note::NotOpened);
                }
            });
            app.soon(advance);
        }
    }
}

fn placement(app: &App) -> RestorePlacement {
    app.config_now()
        .map(|c| c.restore.placement)
        .unwrap_or_default()
}

/// The shape and the place `record` gets with the monitors there now.
fn placed(app: &App, record: &WindowRecord) -> (plan::Shape, Place) {
    let (desktop, monitors) = place::here();
    plan::placed(
        record,
        placement(app),
        plan::Here {
            desktop,
            monitors: &monitors,
        },
    )
}

/// Maximised or in full screen as the record says, and at its position
/// or on its monitor.
fn shape_and_place(app: &mut App, id: WindowId, record: &WindowRecord) {
    let (shape, place_) = placed(app, record);
    let moved = place::put(app, id, &place_);
    if !moved && let Some(m) = &place_.monitor {
        place::put_on_monitor(app, id, m);
    }
    match shape.state {
        WindowState::Normal => {}
        WindowState::Maximized => place::maximize(app, id),
        WindowState::Fullscreen => place::full_screen(app, id),
    }
}

/// Makes window `id` the window `record` describes. `false` when the
/// record cannot be used.
fn fill(app: &App, id: WindowId, record: &WindowRecord) -> bool {
    app.with_terminal(id, |t: &mut TerminalWindow, host| {
        fill_terminal(t, host, record)
    })
    .unwrap_or(false)
}

fn fill_terminal(
    t: &mut TerminalWindow,
    host: &mut dyn crabitty_core::Host,
    record: &WindowRecord,
) -> bool {
    let birth = window_birth(t.config(), &Birth::Restore);
    match birth.and_then(|w| Some((t.layout_session_of(record)?, w.auto))) {
        Some((session, auto)) => {
            t.open_layout_session(host, session, auto, Some(record));
            true
        }
        None => t.restore_plain(host, record),
    }
}

/// A window with the tabs, splits and folders of `record`.
fn open_plain(app: &mut App, record: &WindowRecord) -> Option<WindowId> {
    let (shape, _) = placed(app, record);
    app.size_next(shape.grid(), tabs_of(record));
    let record2 = record.clone();
    let id = app.open_filled(WindowRequest::default(), move |t, host| {
        fill_terminal(t, host, &record2)
    })?;
    shape_and_place(app, id, record);
    Some(id)
}

/// A window attached to session `name` of the local service.
fn open_session(
    app: &mut App,
    name: String,
    read_only: bool,
    independent: bool,
    record: &WindowRecord,
) -> Option<WindowId> {
    let (shape, _) = placed(app, record);
    app.size_next(shape.grid(), 1);
    let request = WindowRequest {
        session: Some(SessionWindow {
            session: Some(name),
            read_only,
            independent,
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    };
    let id = app.open_for_session(request, None)?;
    shape_and_place(app, id, record);
    Some(id)
}

/// A window attached again to the living session it had as its own.
fn open_own(app: &mut App, name: &str, record: &WindowRecord) -> Option<WindowId> {
    let config = app.config_now()?;
    let (shape, _) = placed(app, record);
    app.size_next(shape.grid(), tabs_of(record));
    let request = WindowRequest {
        session: window_birth(&config, &Birth::RestoreOwn { session: name }),
        ..WindowRequest::default()
    };
    let id = app.open_for_session(request, Some(record.clone()))?;
    shape_and_place(app, id, record);
    Some(id)
}

/// Fetches the local service's sessions on a thread of its own.
fn list_sessions(app: &mut App) {
    let token = with(|s| {
        s.token += 1;
        let t = s.token;
        if let Some(r) = s.run.as_mut() {
            r.listing = Some(t);
        }
        t
    });
    let Some(connector) = crabitty_core::instance::session_connector() else {
        return listed(app, token, Err("sessions are not available".to_owned()));
    };
    let started = Instant::now();
    let mail = app.mailbox();
    let spawned = std::thread::Builder::new()
        .name("restore-sessions".to_owned())
        .spawn(move || {
            let list = connector.list_starting();
            mail.send(move |app| listed(app, token, list));
        });
    if let Err(e) = spawned {
        return listed(app, token, Err(e.to_string()));
    }
    app.after(
        SESSIONS_WAIT.saturating_sub(started.elapsed()),
        move |app| {
            listed(
                app,
                token,
                Err("the background session service did not answer".to_owned()),
            );
        },
    );
}

fn listed(
    app: &mut App,
    token: u64,
    list: Result<Vec<crabitty_core::session::SessionInfo>, String>,
) {
    let fresh = with(|s| {
        s.run.as_mut().is_some_and(|r| {
            if r.listing == Some(token) {
                r.listing = None;
                r.run.sessions_listed(list);
                true
            } else {
                false
            }
        })
    });
    if fresh {
        advance(app);
    }
}

/// Every window was handled: this process's record takes the windows
/// over, the old records go, and what did not come back is said once.
fn finish(app: &mut App) {
    let Some(done) = with(|s| s.run.take()) else {
        return;
    };
    record_on(app);
    {
        let process = app.instance().process_state();
        plan::finish(done.orphans, process.window_registry());
        process.set_restore_available(false);
    }
    kept_records_gone(app);
    let summary = done.run.summary();
    let mut spare = done.spare;
    if summary.restored > 0
        && app.window_ids().len() > 1
        && let Some(k) = spare
        && app.with_terminal(k, |t, _| t.untouched()) == Some(true)
    {
        app.with_terminal(k, |_, h| h.close(None));
        spare = None;
    }
    if let Some(text) = summary.text(crabitty_brand::BINARY_NAME) {
        let ids = app.window_ids();
        let target = done
            .last
            .filter(|k| ids.contains(k))
            .or(spare.filter(|k| ids.contains(k)))
            .or_else(|| app.recent_id());
        if let Some(k) = target {
            app.with_terminal(k, |t, h| t.show_restore_summary(h, &text));
        }
    }
    if done.then_offer {
        look_and_offer(app, false);
    }
}

// ------------------------------------------------------- the kept text

/// The first frame is on screen: the setting is applied for the first
/// time, which removes the files it does not keep, on the store's thread.
fn kept_started(app: &App) {
    let (Some(dir), Some(config)) = (state_dir(), app.config_now()) else {
        return;
    };
    app.instance()
        .process_state()
        .kept_text()
        .set_on(config.restore.persist_scrollback, &dir);
}

/// A reload: turned off, every file goes; turned on, every open window
/// reports its panes.
fn kept_config_reloaded(app: &App, config: &Config) {
    let Some(dir) = state_dir() else { return };
    let on = config.restore.persist_scrollback;
    let was = {
        let kept = app.instance().process_state().kept_text();
        let was = kept.is_on();
        kept.set_on(on, &dir);
        was
    };
    if on && !was {
        for id in app.window_ids() {
            app.with_terminal(id, |t, _| t.report_kept_text());
        }
    }
}

/// A restore of `orphans` begins: their windows' panes may show their
/// kept text, read ahead in `text`.
fn kept_restoring(app: &App, orphans: &[Orphan], text: Option<Prefetch>) {
    let (Some(dir), Some(config)) = (state_dir(), app.config_now()) else {
        return;
    };
    let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
    app.instance().process_state().kept_text().restoring(
        config.restore.persist_scrollback,
        &dir,
        &docs,
        text,
    );
}

/// Records were consumed or forgotten: the files no record names go.
fn kept_records_gone(app: &App) {
    app.instance().process_state().kept_text().sweep();
}
