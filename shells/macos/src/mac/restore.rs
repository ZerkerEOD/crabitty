//! The windows of an earlier run: this process's record of its windows,
//! the question about the records of earlier runs, and bringing their
//! windows back (window-restore spec 3), as the GTK shell does.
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
//!   from a turn of the main queue after the first frame.
//! - Windows come back at their recorded size (cells), zoomed or in full
//!   screen as they were, and at their place on the screen when the
//!   setting is `full` and that place is on a screen that is there now
//!   (`place`).
//! - The kept text of plain windows (`restore.persist_scrollback`) is the
//!   core's: it is read ahead on worker threads and shown above the new
//!   prompt.
//! - A reload that changes the restore keys takes effect at once: the
//!   record is turned on or off, a question on screen is asked again
//!   under the new keys, the kept text follows its key.
//!
//! While new windows are kept running, a plain record comes back as a new
//! session with every tab and split (`Birth::Restore`), unless it has kept
//! text; a window that was a session by default and whose session lives
//! attaches to it again (`Birth::RestoreOwn`); a session window attaches to
//! its session.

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
use crabitty_core::window_registry::store::Orphan;
use crabitty_core::window_registry::{
    Document, InstanceId, Recorder, Recording, WindowKind, WindowRecord, WindowState,
};
use crabitty_core::window_restore::{
    self as plan, AtStart, Note, Place, Policy, Question, Reading, Run, Step,
};
use crabitty_core::{LaunchOptions, TerminalWindow};
use dispatch2::{DispatchQueue, DispatchTime};

use super::offer::{Act, Bar};
use super::{app, place, sys, window};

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
    last: Option<u64>,
    /// The window closed at the end if nothing was done in it.
    spare: Option<u64>,
    /// The list of sessions is being fetched (its token).
    listing: Option<u64>,
    /// The next window waits for this window's first frame (its key).
    waiting: Option<u64>,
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
    offer: Option<Bar>,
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

fn config() -> Option<Config> {
    app::with_app(|a| a.config_now()).flatten()
}

fn max_windows() -> u32 {
    config()
        .map(|c| c.restore.max_windows)
        .unwrap_or_else(|| Config::default().restore.max_windows)
}

/// Tabs of a plain window's record (the tab bar's height depends on it).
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

/// The records read before any pane is started. The records whose key
/// says so come back now; the others are asked about after the first
/// frame, or after this restore.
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
    // Every window's kept text is read on worker threads from now on,
    // while AppKit starts.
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

/// The size the start's own window opens at when it shows `record`.
pub(crate) fn first_size(record: &WindowRecord, config: &Config) {
    let shape = plan::shape(record, config.restore.placement);
    place::size_next(shape.grid(), tabs_of(record));
}

/// The start's first window (`key`) is open and not yet drawn. With a
/// restore that began before it, takes that restore over; with `record`,
/// makes the window that record's window now.
pub(crate) fn started(key: u64, record: Option<&WindowRecord>) {
    let Some((mut run, orphans)) = with(|s| s.begun.take()) else {
        return;
    };
    let text = with(|s| s.text.take());
    kept_restoring(&orphans, text);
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
        None => running.spare = Some(key),
        Some(record) => {
            if fill(key, record) {
                shape_and_place(key, record);
                run.opened_in_place();
                running.last = Some(key);
            } else {
                // The window was built to be filled and starts nothing by
                // itself: a usual window takes its place.
                run.failed_in_place(Note::NotOpened);
                let usual = app::with_app(|a| a.new_window(None, None)).flatten();
                window::with_shell(key, |s| s.with_terminal(|_, h| h.close(None)));
                if usual.is_some() {
                    running.spare = window::cells().last().map(|c| c.key);
                }
            }
        }
    }
    running.run = run;
    with(|s| s.run = Some(running));
}

/// The first frame is on screen: the start's part, from a fresh turn of
/// the main queue (never inside the process's own borrow).
pub(crate) fn after_first_frame() {
    DispatchQueue::main().exec_async(|| {
        let (on, after) = with(|s| (s.on, s.after));
        if !on {
            return;
        }
        kept_started();
        match after {
            After::Record => record_on(),
            After::Forget => forget(false),
            After::Look => {
                // Before this process has a record of its own.
                look_and_offer(false);
                record_on();
            }
            After::LookLater => {
                record_on();
                look_later();
            }
            After::Run => {
                let spare = window::cells().first().map(|c| c.key);
                if !begin(spare, Reading::Everything) {
                    record_on();
                }
            }
            After::Continue => advance(),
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

fn recorder_do(f: impl FnOnce(&Recorder)) {
    app::with_app(|a| f(a.instance().process_state().window_registry()));
}

/// Turns this process's record on, when it keeps one, and reports every
/// open window. Not during a restore: the record is written at its end.
fn record_on() {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return;
    }
    let Some(dir) = state_dir() else { return };
    let mut ok = true;
    recorder_do(|r| {
        if let Err(e) = r.set_recording(Recording::On, &dir) {
            complain("the open windows are not recorded", &e);
            ok = false;
        }
    });
    if ok {
        for c in window::cells() {
            place::report(c.key);
            window::with_shell(c.key, |s| {
                if let Some(t) = s.terminal() {
                    t.record_window();
                }
            });
        }
    }
}

fn record_off() {
    let Some(dir) = state_dir() else { return };
    recorder_do(|r| {
        if let Err(e) = r.set_recording(Recording::Off, &dir) {
            complain("the record of the open windows cannot be deleted", &e);
        }
    });
    app::with_app(|a| a.instance().process_state().kept_text().recording_stopped());
}

/// Deletes the records no process holds; one more pass follows when any
/// looked held (a program being started carries its parent's mark for a
/// moment).
fn forget(second: bool) {
    let Some(dir) = state_dir() else { return };
    let forgotten = plan::forget(&dir);
    kept_records_gone();
    match forgotten {
        Ok(0) => {}
        Ok(_) if second => {}
        Ok(_) => after(plan::SECOND_LOOK, || {
            let (on, records) = with(|s| (s.on, s.policy.records()));
            if on && !records {
                forget(true);
            }
        }),
        Err(e) => complain("the windows from last time cannot be deleted", &e),
    }
}

/// Both keys are off from now on: no record, and the records of earlier
/// runs go.
fn turned_off() {
    with(|s| s.policy = Policy::OFF);
    dismiss_offer();
    record_off();
    app::with_app(|a| a.instance().process_state().set_restore_available(false));
    forget(false);
}

/// A reload brought `config`: the record follows the two keys, a question
/// on screen is asked again under the new keys, and the kept text follows
/// its key.
pub(crate) fn config_reloaded(config: &Config) {
    if !with(|s| s.on) {
        return;
    }
    let new = Policy::of(&config.restore);
    let old = with(|s| std::mem::replace(&mut s.policy, new));
    if old.records() != new.records() {
        if new.records() {
            record_on();
        } else {
            turned_off();
        }
    } else if old != new && with(|s| s.offer.is_some()) {
        dismiss_offer();
        look_and_offer(false);
    }
    kept_config_reloaded(config);
}

// ---------------------------------------------------------- the question

/// Reads the records and, when they hold a window whose key is not off,
/// shows the question. Records that looked in use and gave nothing are
/// read once more later (`second`: this is that time).
fn look_and_offer(second: bool) {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return;
    }
    let Some(dir) = state_dir() else { return };
    let found = match plan::look(&dir, max_windows(), policy, Reading::Offer) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            complain("the windows from last time cannot be read", &e);
            return;
        }
    };
    kept_records_gone();
    if found.question.any() {
        app::with_app(|a| a.instance().process_state().set_restore_available(true));
        show_offer(found.question, found.asked);
    } else if found.running > 0 && !second {
        look_later();
    }
}

fn look_later() {
    after(plan::SECOND_LOOK, || look_and_offer(true));
}

/// The question in a bar over the most recent window.
fn show_offer(question: Question, asked: Vec<InstanceId>) {
    dismiss_offer();
    let Some(key) = window::key_cell().map(|c| c.key) else {
        return;
    };
    // The restore question wins: a project's layout offer goes.
    super::project::restore_asks();
    let mut lines = vec![question.title(), plan::OFFER_BODY.to_owned()];
    if question.failed_before {
        lines.push(plan::OFFER_FAILED.to_owned());
    }
    let policy = with(|s| s.policy);
    let never_label = question.never_label(policy).to_owned();
    let restore: Act = Rc::new(|shown: Option<u64>| {
        begin(shown, Reading::Asked);
    });
    let later: Act = Rc::new(|_| dismiss_offer());
    let turn_off: Act = Rc::new(move |_| never(&question, &asked));
    let bar = Bar::show(
        key,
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
fn dismiss_offer() {
    if let Some(b) = with(|s| s.offer.take()) {
        b.dismiss();
    }
}

/// The question's text, when it shows (tests).
pub(crate) fn offer_text() -> Vec<String> {
    with(|s| s.offer.as_ref().map(Bar::text)).unwrap_or_default()
}

/// A window closed: the question goes with its window.
pub(crate) fn window_closed(key: u64) {
    let here = with(|s| s.offer.as_ref().is_some_and(|b| b.is_in(key)));
    if here {
        dismiss_offer();
    }
}

/// The question's third answer: of the kinds of record it asked about,
/// each key that is "ask" is turned off in the configuration file, and the
/// records it asked about are deleted.
fn never(question: &Question, asked: &[InstanceId]) {
    dismiss_offer();
    let old = with(|s| s.policy);
    let edits: Vec<Edit> = question
        .never_keys(old)
        .iter()
        .map(|key| Edit::set(key, "off"))
        .collect();
    if !edits.is_empty() {
        let written = app::with_app(|a| a.instance_mut().apply_setting(&edits));
        if let Some(Err(e)) = written {
            complain("the setting cannot be saved", &e);
            return;
        }
        let policy = question.never(old);
        if !policy.records() {
            turned_off();
            return;
        }
        with(|s| s.policy = policy);
    }
    app::with_app(|a| a.instance().process_state().set_restore_available(false));
    if let Some(dir) = state_dir()
        && let Err(e) = plan::discard(&dir, asked)
    {
        complain("the windows from last time cannot be deleted", &e);
    }
    kept_records_gone();
}

// ---------------------------------------------------------------- the run

/// The "Restore Windows" action (`Host::restore_windows`), from a fresh
/// turn of the main queue (the action runs inside its window's borrow).
pub(crate) fn requested() {
    DispatchQueue::main().exec_async(|| {
        begin(None, Reading::Asked);
    });
}

/// How many windows of the last run a restore would bring back now: none
/// while one is under way, and none where the open windows are not
/// recorded (as the GTK shell counts them).
pub(crate) fn pending() -> u32 {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running {
        return 0;
    }
    let Some(dir) = state_dir() else { return 0 };
    match plan::look(&dir, max_windows(), policy, Reading::Asked) {
        Ok(Some(found)) => u32::try_from(found.plan.windows.len()).unwrap_or(u32::MAX),
        _ => 0,
    }
}

/// A plugin asks for the windows of the last run, as [`requested`] does
/// for the person: how many windows the restore starts to open. Called
/// from a fresh turn of the main queue.
pub(crate) fn requested_by_plugin() -> u32 {
    let count = pending();
    if count > 0 && begin(None, Reading::Asked) {
        count
    } else {
        0
    }
}

/// Reads the records for `reading` and starts opening their windows.
/// `false`: nothing to bring back, or a restore is under way.
fn begin(spare: Option<u64>, reading: Reading) -> bool {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || running {
        return false;
    }
    dismiss_offer();
    let Some(dir) = state_dir() else { return false };
    let mut found = match plan::look(&dir, max_windows(), policy, reading) {
        Ok(Some(found)) if found.any() => found,
        Ok(_) => {
            app::with_app(|a| a.instance().process_state().set_restore_available(false));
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
    record_off();
    let (windows, orphans) = found.into_parts();
    // Every window's kept text is read on worker threads at once.
    let text = config().and_then(|c| {
        let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
        Prefetch::start(c.restore.persist_scrollback, &dir, &docs, &windows.windows)
    });
    kept_restoring(&orphans, text);
    let resurrect = config().map(|c| c.sessiond.resurrect).unwrap_or_default();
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
    advance();
    true
}

/// The window with key `key` presented its first frame: a restore that
/// waits for it goes on.
pub(crate) fn window_shown(key: u64) {
    let go = with(|s| {
        s.run
            .as_mut()
            .is_some_and(|r| r.waiting.take_if(|w| *w == key).is_some())
    });
    if go {
        DispatchQueue::main().exec_async(advance);
    }
}

/// The next window of the restore, or its end.
fn advance() {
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
        Step::Done => return finish(),
        Step::ListSessions => return list_sessions(),
        Step::Plain(record) => open_plain(&record),
        Step::Session { name, record, .. } if own => open_own(&name, &record),
        Step::Session {
            name,
            read_only,
            independent,
            record,
        } => open_session(name, read_only, independent, &record),
    };
    match opened {
        Some(key) => {
            let token = with(|s| {
                s.token += 1;
                if let Some(r) = s.run.as_mut() {
                    r.run.opened();
                    r.last = Some(key);
                    r.waiting = Some(key);
                }
                s.token
            });
            // The next one when this one is on screen, or after a wait.
            after(plan::NEXT_WINDOW_WAIT, move || {
                let late = with(|s| {
                    s.token == token && s.run.as_mut().is_some_and(|r| r.waiting.take().is_some())
                });
                if late {
                    advance();
                }
            });
        }
        None => {
            with(|s| {
                if let Some(r) = s.run.as_mut() {
                    r.run.failed(Note::NotOpened);
                }
            });
            DispatchQueue::main().exec_async(advance);
        }
    }
}

fn after(d: Duration, f: impl FnOnce() + Send + 'static) {
    match DispatchTime::try_from(d) {
        Ok(when) => {
            let _ = DispatchQueue::main().after(when, f);
        }
        Err(()) => DispatchQueue::main().exec_async(f),
    }
}

fn placement() -> RestorePlacement {
    config().map(|c| c.restore.placement).unwrap_or_default()
}

/// The shape and the place `record` gets with the screens there now.
fn placed(record: &WindowRecord) -> (plan::Shape, Place) {
    let (desktop, monitors) = place::here();
    plan::placed(
        record,
        placement(),
        plan::Here {
            desktop,
            monitors: &monitors,
        },
    )
}

/// Zoomed or in full screen as the record says, and at its place.
fn shape_and_place(key: u64, record: &WindowRecord) {
    let (shape, place_) = placed(record);
    place::put(key, &place_);
    let Some(c) = window::cell(key) else { return };
    match shape.state {
        WindowState::Normal => {}
        WindowState::Maximized => sys::window_action(&c.window, objc2::sel!(performZoom:)),
        WindowState::Fullscreen => sys::window_action(&c.window, objc2::sel!(toggleFullScreen:)),
    }
}

/// Makes window `key` the window `record` describes: a new session made
/// from it while new windows are kept running (its kept text travels with
/// it), else the plain window of the record. `false` when the record cannot be
/// used.
fn fill(key: u64, record: &WindowRecord) -> bool {
    window::with_shell(key, |s| {
        s.with_terminal(|t: &mut TerminalWindow, host| {
            let birth = window_birth(t.config(), &Birth::Restore);
            match birth.and_then(|w| Some((t.layout_session_of(record)?, w.auto))) {
                Some((session, auto)) => {
                    t.open_layout_session(host, session, auto, Some(record));
                    true
                }
                None => t.restore_plain(host, record),
            }
        })
    })
    .flatten()
    .unwrap_or(false)
}

/// A window with the tabs, splits and folders of `record`.
fn open_plain(record: &WindowRecord) -> Option<u64> {
    let (shape, _) = placed(record);
    place::size_next(shape.grid(), tabs_of(record));
    let record2 = record.clone();
    let key = app::with_app(|a| {
        a.open_filled(WindowRequest::default(), move |t, host| {
            let birth = window_birth(t.config(), &Birth::Restore);
            match birth.and_then(|w| Some((t.layout_session_of(&record2)?, w.auto))) {
                Some((session, auto)) => {
                    t.open_layout_session(host, session, auto, Some(&record2));
                    true
                }
                None => t.restore_plain(host, &record2),
            }
        })
    })
    .flatten()?;
    shape_and_place(key, record);
    Some(key)
}

/// A window attached to session `name` of the local service.
fn open_session(
    name: String,
    read_only: bool,
    independent: bool,
    record: &WindowRecord,
) -> Option<u64> {
    let (shape, _) = placed(record);
    place::size_next(shape.grid(), 1);
    let request = WindowRequest {
        session: Some(SessionWindow {
            session: Some(name),
            read_only,
            independent,
            ..SessionWindow::default()
        }),
        ..WindowRequest::default()
    };
    let key = app::with_app(|a| a.open_for_session(request, None)).flatten()?;
    shape_and_place(key, record);
    Some(key)
}

/// A window attached again to the living session it had as its own.
fn open_own(name: &str, record: &WindowRecord) -> Option<u64> {
    let config = config()?;
    let (shape, _) = placed(record);
    place::size_next(shape.grid(), tabs_of(record));
    let request = WindowRequest {
        session: window_birth(&config, &Birth::RestoreOwn { session: name }),
        ..WindowRequest::default()
    };
    let key = app::with_app(|a| a.open_for_session(request, Some(record.clone()))).flatten()?;
    shape_and_place(key, record);
    Some(key)
}

/// Fetches the local service's sessions on a thread of its own.
fn list_sessions() {
    let token = with(|s| {
        s.token += 1;
        let t = s.token;
        if let Some(r) = s.run.as_mut() {
            r.listing = Some(t);
        }
        t
    });
    let Some(connector) = crabitty_core::instance::session_connector() else {
        return listed(token, Err("sessions are not available".to_owned()));
    };
    let started = Instant::now();
    let spawned = std::thread::Builder::new()
        .name("restore-sessions".to_owned())
        .spawn(move || {
            let list = connector.list_starting();
            DispatchQueue::main().exec_async(move || listed(token, list));
        });
    if let Err(e) = spawned {
        return listed(token, Err(e.to_string()));
    }
    after(SESSIONS_WAIT.saturating_sub(started.elapsed()), move || {
        listed(
            token,
            Err("the background session service did not answer".to_owned()),
        );
    });
}

fn listed(token: u64, list: Result<Vec<crabitty_core::session::SessionInfo>, String>) {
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
        advance();
    }
}

/// Every window was handled: this process's record takes the windows
/// over, the old records go, and what did not come back is said once.
/// Records that were left to ask about are asked about now.
fn finish() {
    let Some(done) = with(|s| s.run.take()) else {
        return;
    };
    record_on();
    app::with_app(|a| {
        let process = a.instance().process_state();
        plan::finish(done.orphans, process.window_registry());
        process.set_restore_available(false);
    });
    kept_records_gone();
    let summary = done.run.summary();
    let mut spare = done.spare;
    if summary.restored > 0
        && window::cells().len() > 1
        && let Some(k) = spare
        && window::with_shell(k, |s| s.terminal().map(TerminalWindow::untouched)).flatten()
            == Some(true)
    {
        window::with_shell(k, |s| {
            s.with_terminal(|_, h| h.close(None));
        });
        spare = None;
    }
    if let Some(text) = summary.text(crabitty_brand::BINARY_NAME) {
        let target = done
            .last
            .filter(|k| window::cell(*k).is_some())
            .or(spare.filter(|k| window::cell(*k).is_some()))
            .or_else(|| window::key_cell().map(|c| c.key));
        if let Some(k) = target {
            window::with_shell(k, |s| {
                s.with_terminal(|t, h| t.show_restore_summary(h, &text));
            });
        }
    }
    if done.then_offer {
        look_and_offer(false);
    }
}

// ------------------------------------------------------- the kept text

/// The first frame is on screen: the setting is applied for the first
/// time, which removes the files it does not keep, on the store's thread.
fn kept_started() {
    let (Some(dir), Some(config)) = (state_dir(), config()) else {
        return;
    };
    app::with_app(|a| {
        a.instance()
            .process_state()
            .kept_text()
            .set_on(config.restore.persist_scrollback, &dir);
    });
}

/// A reload: turned off, every file goes; turned on, every open window
/// reports its panes.
fn kept_config_reloaded(config: &Config) {
    let Some(dir) = state_dir() else { return };
    let on = config.restore.persist_scrollback;
    let was = app::with_app(|a| {
        let kept = a.instance().process_state().kept_text();
        let was = kept.is_on();
        kept.set_on(on, &dir);
        was
    })
    .unwrap_or(on);
    if on && !was {
        for c in window::cells() {
            window::with_shell(c.key, |s| {
                if let Some(t) = s.terminal() {
                    t.report_kept_text();
                }
            });
        }
    }
}

/// A restore of `orphans` begins: their windows' panes may show their
/// kept text, read ahead in `text`.
fn kept_restoring(orphans: &[Orphan], text: Option<Prefetch>) {
    let (Some(dir), Some(config)) = (state_dir(), config()) else {
        return;
    };
    let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
    app::with_app(|a| {
        a.instance().process_state().kept_text().restoring(
            config.restore.persist_scrollback,
            &dir,
            &docs,
            text,
        );
    });
}

/// Records were consumed or forgotten: the files no record names go.
fn kept_records_gone() {
    app::with_app(|a| a.instance().process_state().kept_text().sweep());
}
