//! The windows of an earlier run: this process's record of its windows,
//! the question about the records of earlier runs, and bringing their
//! windows back (window-restore spec 3).
//!
//! What a start does, which windows come back, in which order, the limits
//! and every sentence are the core's (`crabitty_core::window_restore`);
//! this module opens the windows one at a time, asks the question in an
//! alert, and turns the record on. Compared with the GTK shell it is
//! smaller, and says so:
//!
//! - every restore runs after the first frame, next to the window the
//!   start opened (that window is closed at the end when a restored window
//!   took its place and nothing was done in it); a start that restores "in
//!   place" is not built differently;
//! - windows come back with the configured size, maximised (zoomed) or in
//!   full screen as their record says, not at their recorded place;
//! - no kept text (the core keeps none on macOS);
//! - a reload that changes the restore keys takes effect at the next start.
//!
//! While new windows are kept running, a plain record comes back as a new
//! session with every tab and split (`Birth::Restore`); a window that was a
//! session by default and whose session lives attaches to it again
//! (`Birth::RestoreOwn`); a session window attaches to its session.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_config::edit::Edit;
use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::launch::SessionWindow;
use crabitty_core::window_registry::store::Orphan;
use crabitty_core::window_registry::{InstanceId, Recorder, Recording, WindowRecord, WindowState};
use crabitty_core::window_restore::{
    self as plan, AtStart, Note, Policy, Question, Reading, Run, Step,
};
use crabitty_core::{LaunchOptions, TerminalWindow};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;

use super::app;
use super::{sys, window};
use crate::dialog::{AlertSpec, FIRST_BUTTON};

/// How long the list of sessions may take before the session windows are
/// given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);

/// What a start does once its first frame is on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum After {
    #[default]
    Record,
    Forget,
    Look,
    Run,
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
}

struct State {
    on: bool,
    policy: Policy,
    after: After,
    run: Option<Running>,
    token: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            on: false,
            policy: Policy::OFF,
            after: After::Record,
            run: None,
            token: 0,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static ASKING: Cell<bool> = const { Cell::new(false) };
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

/// Decides for a start with `options` under `config`, before any window.
/// Reads nothing.
pub(crate) fn decide(options: &LaunchOptions, config: &Config) {
    let on = Recorder::may_record(options);
    let policy = Policy::of(&config.restore);
    let after = if !on {
        After::Record
    } else {
        match plan::at_start(options, policy) {
            AtStart::Nothing => After::Record,
            AtStart::Forget => After::Forget,
            AtStart::Offer => After::Look,
            AtStart::Restore { .. } => After::Run,
        }
    };
    with(|s| {
        s.on = on;
        s.policy = policy;
        s.after = after;
    });
}

/// The first frame is on screen: the start's part, from a fresh turn of
/// the main queue (never inside the process's own borrow).
pub(crate) fn after_first_frame() {
    DispatchQueue::main().exec_async(|| {
        let (on, after) = with(|s| (s.on, s.after));
        if !on {
            return;
        }
        match after {
            After::Record => record_on(),
            After::Forget => forget(),
            After::Look => {
                // Before this process has a record of its own.
                look_and_offer();
                record_on();
            }
            After::Run => {
                let spare = window::cells().first().map(|c| c.key);
                if !begin(spare, Reading::Everything) {
                    record_on();
                }
            }
        }
    });
}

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
}

fn forget() {
    let Some(dir) = state_dir() else { return };
    if let Err(e) = plan::forget(&dir) {
        complain("the windows from last time cannot be deleted", &e);
    }
}

fn max_windows() -> u32 {
    app::with_app(|a| a.config_now().map(|c| c.restore.max_windows))
        .flatten()
        .unwrap_or_else(|| Config::default().restore.max_windows)
}

/// The question, as an alert: what it offers, and its three answers.
pub(crate) fn offer_alert(question: &Question, policy: Policy) -> AlertSpec {
    let mut informative = plan::OFFER_BODY.to_owned();
    if question.failed_before {
        informative.push(' ');
        informative.push_str(plan::OFFER_FAILED);
    }
    AlertSpec {
        message: question.title(),
        informative,
        buttons: vec![
            plan::OFFER_RESTORE.to_owned(),
            plan::OFFER_LATER.to_owned(),
            question.never_label(policy).to_owned(),
        ],
        destructive: Some(2),
        tick: None,
        field: None,
    }
}

/// Reads the records and, when they hold a window whose key is not off,
/// asks about them.
fn look_and_offer() {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || !policy.records() || running || ASKING.with(Cell::get) {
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
    if !found.question.any() {
        return;
    }
    app::with_app(|a| a.instance().process_state().set_restore_available(true));
    let question = found.question;
    let asked = found.asked;
    // The alert runs its own loop: on a fresh turn, outside every borrow.
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        ASKING.with(|a| a.set(true));
        let answer = sys::run_alert(mtm, &offer_alert(&question, policy));
        ASKING.with(|a| a.set(false));
        match answer.response - FIRST_BUTTON {
            0 => {
                let spare = window::key_cell().map(|c| c.key);
                begin(spare, Reading::Asked);
            }
            2 => never(&question, &asked),
            _ => {}
        }
    });
}

/// The question's third answer: the "ask" keys it covers are turned off in
/// the configuration file, and the records it asked about are deleted.
fn never(question: &Question, asked: &[InstanceId]) {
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
        with(|s| s.policy = policy);
        if !policy.records() {
            record_off();
            forget();
        }
    }
    app::with_app(|a| a.instance().process_state().set_restore_available(false));
    if let Some(dir) = state_dir()
        && let Err(e) = plan::discard(&dir, asked)
    {
        complain("the windows from last time cannot be deleted", &e);
    }
}

/// The "Restore Windows" action (`Host::restore_windows`), from a fresh
/// turn of the main queue (the action runs inside its window's borrow).
pub(crate) fn requested() {
    DispatchQueue::main().exec_async(|| {
        begin(None, Reading::Asked);
    });
}

/// Reads the records for `reading` and starts opening their windows.
/// `false`: nothing to bring back, or a restore is under way.
fn begin(spare: Option<u64>, reading: Reading) -> bool {
    let (on, policy, running) = with(|s| (s.on, s.policy, s.run.is_some()));
    if !on || running {
        return false;
    }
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
    let resurrect = app::with_app(|a| a.config_now().map(|c| c.sessiond.resurrect))
        .flatten()
        .unwrap_or_default();
    with(|s| {
        s.run = Some(Running {
            run: Run::new(windows, resurrect),
            orphans,
            last: None,
            spare,
            listing: None,
            waiting: None,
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

/// Zoomed or in full screen as the record says.
fn set_state(key: u64, record: &WindowRecord) {
    let placement = app::with_app(|a| a.config_now().map(|c| c.restore.placement))
        .flatten()
        .unwrap_or_default();
    let state = plan::shape(record, placement).state;
    let Some(c) = window::cell(key) else { return };
    match state {
        WindowState::Normal => {}
        WindowState::Maximized => sys::window_action(&c.window, objc2::sel!(performZoom:)),
        WindowState::Fullscreen => sys::window_action(&c.window, objc2::sel!(toggleFullScreen:)),
    }
}

/// A window with the tabs, splits and folders of `record`: a new session
/// made from the record while new windows are kept running, else a plain
/// window.
fn open_plain(record: &WindowRecord) -> Option<u64> {
    let record2 = record.clone();
    let key = app::with_app(|a| {
        a.open_filled(
            WindowRequest::default(),
            move |t: &mut TerminalWindow, host| {
                let birth = window_birth(t.config(), &Birth::Restore { kept_text: false });
                match birth.and_then(|w| Some((t.layout_session_of(&record2)?, w.auto))) {
                    Some((session, auto)) => {
                        t.open_layout_session(host, session, auto, Some(&record2));
                        true
                    }
                    None => t.restore_plain(host, &record2),
                }
            },
        )
    })
    .flatten()?;
    set_state(key, record);
    Some(key)
}

/// A window attached to session `name` of the local service.
fn open_session(
    name: String,
    read_only: bool,
    independent: bool,
    record: &WindowRecord,
) -> Option<u64> {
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
    set_state(key, record);
    Some(key)
}

/// A window attached again to the living session it had as its own.
fn open_own(name: &str, record: &WindowRecord) -> Option<u64> {
    let config = app::with_app(|a| a.config_now()).flatten()?;
    let request = WindowRequest {
        session: window_birth(&config, &Birth::RestoreOwn { session: name }),
        ..WindowRequest::default()
    };
    let key = app::with_app(|a| a.open_for_session(request, Some(record.clone()))).flatten()?;
    set_state(key, record);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_restores_by_default_and_names_its_third_answer() {
        let q = Question::default();
        let a = offer_alert(&q, Policy::OFF);
        assert_eq!(a.buttons[0], plan::OFFER_RESTORE);
        assert_eq!(a.buttons[1], plan::OFFER_LATER);
        assert_eq!(a.destructive, Some(2));
    }
}
