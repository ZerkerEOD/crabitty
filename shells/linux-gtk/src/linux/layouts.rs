//! Layout files in the running process: the windows of a file that
//! another launch, or this process's own start, asked to open, and the
//! open windows written as a file.
//!
//! Whether a file may be opened (its path, its bytes, trust, every limit),
//! what its windows are and every sentence of the answer are the core's
//! (`crabitty_core::instance::layouts`). This module is the part that
//! needs the toolkit: it opens the windows of an admitted file one at a
//! time and gives the answer back, to the launch that asked or, for this
//! process's own start, on its standard output.
//!
//! This is not the path that brings the windows of an earlier run back
//! (`restore`): that one has no program to start. A program is started
//! here only as the plan of an admitted file gives it, as a list of
//! arguments.
//!
//! Where a window goes (workspace, monitor) is not decided here: the plan
//! carries both and the answer says they were not applied.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::cache::CachedFace;
use crabitty_core::instance::layouts::{
    self as plan, Admitted, OpenWindow, Opened, Placed, Planned, WindowPlan,
};
use crabitty_core::instance::{StartupInfo, WindowRequest};
use crabitty_core::session::SessionInfo;
use crabitty_core::window_registry::WindowState;
use crabitty_core::window_restore::NEXT_WINDOW_WAIT;
use crabitty_ipc::{
    ApplyLayout, IncomingLayout, LayoutOutcome, LayoutReport, LayoutRequest, MAX_LAYOUT_WINDOWS,
    Replier, Response, SaveLayout,
};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::app::App;
use super::bridge;
use super::timing::Stages;
use super::window::{ExitWhen, Hooks, Shell};

/// How long the list of sessions may take before the layout is given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);

/// Layouts that may wait behind the one being applied. The server lets
/// no more than this through at a time; the start's own comes on top.
const MAX_WAITING: usize = 2;

/// The exit status of a start that was to open a layout and opened no
/// window.
static START_EXIT: OnceLock<u8> = OnceLock::new();

/// What a process's services are started with: the facts of its first
/// window.
type FirstFacts = (Option<StartupInfo>, Config, [Option<CachedFace>; 4]);

/// Where the answer of an apply goes.
enum Answer {
    /// To the launch that asked.
    Peer(Replier),
    /// This process's own start: printed.
    Print {
        /// As one JSON object.
        json: bool,
    },
}

/// How far an apply is.
enum Stage {
    /// The file names a session: the sessions that exist are being
    /// listed.
    Listing {
        admitted: Admitted,
        sessions: mpsc::Receiver<Result<Vec<SessionInfo>, String>>,
    },
    /// The windows open, one at a time.
    Opening {
        planned: Planned,
        /// The window that opens next.
        next: usize,
    },
}

/// An apply under way.
struct Running {
    answer: Answer,
    stage: Stage,
    /// What became of each window tried so far, in the file's order.
    opened: Vec<Opened>,
    /// The window the file gives the focus, shown once more at the end.
    focus: Option<Weak<Shell>>,
}

/// What [`advance`] does next.
enum Step {
    Wait,
    Done,
    Open(Box<WindowPlan>),
}

/// The process's part of layouts (one per [`App`]).
#[derive(Default)]
pub(crate) struct State {
    run: RefCell<Option<Running>>,
    /// Applies that came while another was under way.
    waiting: RefCell<VecDeque<(ApplyLayout, Answer)>>,
    /// Counts the windows and the waits of the applies: a window that is
    /// mapped after its wait ran out does not start the next one twice.
    step: Cell<u64>,
    /// The first window of a start that opens a layout. It is never
    /// shown: it keeps the process alive until the file's windows are
    /// open and is taken down then.
    spare: RefCell<Option<Weak<Shell>>>,
    /// The facts of that window, kept when it went before the first
    /// frame of another.
    first: RefCell<Option<FirstFacts>>,
}

/// One line on standard error.
fn complain(what: &str, why: &dyn std::fmt::Display) {
    eprintln!("{}: {what}: {why}", crabitty_brand::BINARY_NAME);
}

/// Maximised or full screen, before the window is shown.
fn set_state(shell: &Shell, state: WindowState) {
    match state {
        WindowState::Normal => {}
        WindowState::Maximized => shell.window.maximize(),
        WindowState::Fullscreen => shell.window.fullscreen(),
    }
}

/// The window a layout start keeps and never shows, while it lives.
fn spare(app: &App) -> Option<Rc<Shell>> {
    app.layouts.spare.borrow().as_ref()?.upgrade()
}

/// Runs `f` on the apply under way.
fn with_run<R>(app: &App, f: impl FnOnce(&mut Running) -> R) -> Option<R> {
    app.layouts.run.try_borrow_mut().ok()?.as_mut().map(f)
}

/// Whether an apply is under way (or its state is in use right now).
fn running(app: &App) -> bool {
    app.layouts.run.try_borrow().map_or(true, |r| r.is_some())
}

/// A new token: whatever waited on an older one does nothing any more.
fn next_token(app: &App) -> u64 {
    let token = app.layouts.step.get() + 1;
    app.layouts.step.set(token);
    token
}

// ------------------------------------------------------------- the start

/// The first window of a start is built (not yet shown). `true`: the
/// start shows it, as every start does. `false`: the start is to open a
/// layout file; that window stays hidden and the file's windows open from
/// the main loop, after the file passed the same admission a request from
/// another launch gets.
pub(crate) fn started(app: &Rc<App>, shell: &Rc<Shell>) -> bool {
    let Some(start) = app.base.layout.as_deref().cloned() else {
        return true;
    };
    *app.layouts.spare.borrow_mut() = Some(Rc::downgrade(shell));
    let apply = ApplyLayout {
        path: start.path,
        file_hash: start.file_hash,
        user: start.user,
    };
    let json = start.json;
    let weak = Rc::downgrade(app);
    // From the main loop: a start that opens nothing ends the loop, and
    // the loop has to run for that.
    glib::idle_add_local_once(move || {
        if let Some(app) = weak.upgrade() {
            request(&app, apply, Answer::Print { json });
        }
    });
    false
}

/// The exit status of a start that was to open a layout and opened no
/// window; `None` for every other start.
pub(crate) fn start_exit() -> Option<u8> {
    START_EXIT.get().copied()
}

/// The facts the process's services start with when its first window is
/// the hidden one of a layout start: that window loaded the settings, and
/// the windows of the file only took them over.
pub(crate) fn first_facts(app: &App) -> Option<FirstFacts> {
    if let Some(kept) = app.layouts.first.borrow_mut().take() {
        return Some(kept);
    }
    spare(app)?.with_term(|t, _| (t.take_startup_info(), t.config().clone(), t.cached_faces()))
}

/// The hidden window of a layout start has done its part. With no other
/// window the process ends, with the status that goes with `outcome`.
fn retire_spare(app: &Rc<App>, outcome: LayoutOutcome) {
    let Some(shell) = app.layouts.spare.borrow_mut().take() else {
        return;
    };
    let Some(shell) = shell.upgrade() else { return };
    if app.shells().iter().any(|s| !Rc::ptr_eq(s, &shell)) {
        let facts =
            shell.with_term(|t, _| (t.take_startup_info(), t.config().clone(), t.cached_faces()));
        *app.layouts.first.borrow_mut() = facts.filter(|f| f.0.is_some());
    } else {
        let _ = START_EXIT.set(plan::exit_status(outcome));
    }
    shell.discard();
}

// ------------------------------------------------------------ a request

/// A request of another launch about layouts.
pub(crate) fn serve(app: &Rc<App>, incoming: IncomingLayout) {
    match incoming.request.clone() {
        LayoutRequest::Save(save) => {
            let answer = saved(app, &save);
            incoming.reply(answer);
        }
        LayoutRequest::Apply(apply) => request(app, apply, Answer::Peer(incoming.replier())),
    }
}

/// The open windows as a layout file.
fn saved(app: &Rc<App>, request: &SaveLayout) -> Response {
    let hidden = spare(app);
    let windows: Vec<OpenWindow> = app
        .shells()
        .iter()
        .filter(|s| !hidden.as_ref().is_some_and(|h| Rc::ptr_eq(h, s)))
        .filter_map(|s| s.with_term(|t, _| t.open_window(request.with_commands)))
        .collect();
    match plan::saved(&windows, request) {
        Ok(saved) => Response::LayoutSaved(saved),
        Err(sentence) => Response::Failed(sentence),
    }
}

/// An apply: now, or after the one under way.
fn request(app: &Rc<App>, apply: ApplyLayout, answer: Answer) {
    if !running(app) {
        return begin(app, &apply, answer);
    }
    let full = app.layouts.waiting.borrow().len() >= MAX_WAITING;
    if full {
        give(app, answer, plan::busy());
    } else {
        app.layouts.waiting.borrow_mut().push_back((apply, answer));
    }
}

/// Admits the file and starts on its windows. Nothing is opened, and no
/// program started, for a file that is not admitted.
fn begin(app: &Rc<App>, apply: &ApplyLayout, answer: Answer) {
    let admitted = app.instance.borrow().admit_layout(apply);
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(report) => return end(app, answer, report),
    };
    if !admitted.names_sessions() {
        return open_all(app, admitted, answer, &|_| false);
    }
    // Which of its sessions exist decides what its windows are: the
    // local daemon is asked on a thread of its own, and the answer
    // arrives with a wake ([`on_wake`]) or is given up.
    let Some(connector) = crabitty_core::instance::session_connector() else {
        let report = plan::sessions_unknown("Sessions are not available here.");
        return end(app, answer, report);
    };
    let (tx, rx) = mpsc::channel();
    let waker = app.waker.clone();
    let thread = std::thread::Builder::new()
        .name("layout-sessions".to_owned())
        .spawn(move || {
            let _ = tx.send(connector.list_starting());
            Waker::wake(&*waker);
        });
    if let Err(e) = thread {
        return end(app, answer, plan::sessions_unknown(&e.to_string()));
    }
    *app.layouts.run.borrow_mut() = Some(Running {
        answer,
        stage: Stage::Listing {
            admitted,
            sessions: rx,
        },
        opened: Vec::new(),
        focus: None,
    });
    let token = next_token(app);
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(SESSIONS_WAIT, move || {
        if let Some(app) = weak.upgrade()
            && app.layouts.step.get() == token
        {
            listed(&app, Err("The session service did not answer.".to_owned()));
        }
    });
}

/// A wake: the list of sessions may be there.
pub(crate) fn on_wake(app: &Rc<App>) {
    let got = with_run(app, |r| {
        let Stage::Listing { sessions, .. } = &r.stage else {
            return None;
        };
        match sessions.try_recv() {
            Ok(list) => Some(list),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("The list of sessions could not be read.".to_owned()))
            }
        }
    })
    .flatten();
    if let Some(list) = got {
        listed(app, list);
    }
}

/// The list of sessions, or why there is none.
fn listed(app: &Rc<App>, list: Result<Vec<SessionInfo>, String>) {
    let taken = {
        let Ok(mut slot) = app.layouts.run.try_borrow_mut() else {
            return;
        };
        if !matches!(slot.as_ref().map(|r| &r.stage), Some(Stage::Listing { .. })) {
            return;
        }
        slot.take()
    };
    let Some(Running {
        answer,
        stage: Stage::Listing { admitted, .. },
        ..
    }) = taken
    else {
        return;
    };
    // The wait for the list is over.
    next_token(app);
    match list {
        Ok(list) => open_all(app, admitted, answer, &|name| {
            list.iter().any(|s| s.name == name)
        }),
        Err(reason) => end(app, answer, plan::sessions_unknown(&reason)),
    }
}

/// Decides each window with the sessions that exist and opens the first.
fn open_all(app: &Rc<App>, admitted: Admitted, answer: Answer, exists: &dyn Fn(&str) -> bool) {
    match admitted.planned(exists) {
        Err(report) => end(app, answer, report),
        Ok(planned) => {
            *app.layouts.run.borrow_mut() = Some(Running {
                answer,
                stage: Stage::Opening { planned, next: 0 },
                opened: Vec::new(),
                focus: None,
            });
            advance(app);
        }
    }
}

// ----------------------------------------------------------- the windows

/// The next window of the apply, or its end.
fn advance(app: &Rc<App>) {
    let step = with_run(app, |r| match &mut r.stage {
        Stage::Listing { .. } => Step::Wait,
        Stage::Opening { planned, next } => {
            // The limit of the file, asked again where the windows open.
            match planned.windows().get(*next) {
                Some(window) if *next < MAX_LAYOUT_WINDOWS => {
                    *next += 1;
                    Step::Open(Box::new(window.clone()))
                }
                _ => Step::Done,
            }
        }
    });
    let window = match step {
        None | Some(Step::Wait) => return,
        Some(Step::Done) => return finish(app),
        Some(Step::Open(window)) => window,
    };
    let opened = match window.session_request(&plan::folder_usable) {
        Some(request) => open_session(app, &request, &window),
        None => open_plain(app, &window),
    };
    match opened {
        Ok(shell) => {
            with_run(app, |r| {
                r.opened.push(Opened::Yes(Placed::default()));
                if window.focus() {
                    r.focus = Some(Rc::downgrade(&shell));
                }
            });
            // The next one when this one is on screen, or after a wait.
            let token = next_token(app);
            let weak = Rc::downgrade(app);
            shell.window.connect_map(move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || next_after(&weak, token));
            });
            let weak = Rc::downgrade(app);
            glib::timeout_add_local_once(NEXT_WINDOW_WAIT, move || next_after(&weak, token));
            shell.present_with(None);
        }
        Err(e) => {
            complain("a window of the layout cannot be opened", &e);
            with_run(app, |r| r.opened.push(Opened::No));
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
        && app.layouts.step.get() == token
    {
        app.layouts.step.set(token + 1);
        advance(&app);
    }
}

/// A window with the tabs, splits, folders and programs of `window`, not
/// yet shown.
fn open_plain(app: &Rc<App>, window: &WindowPlan) -> Result<Rc<Shell>, String> {
    let startup = app
        .instance
        .borrow()
        .startup_for(&WindowRequest::default())?;
    let display = gdk::Display::default().ok_or("no display")?;
    let shape = window.shape();
    let waker: Arc<dyn Waker> = app.waker.clone();
    // The window starts nothing by itself: its panes come from the plan.
    let prepared = bridge::prepare_blank(startup, waker);
    let (term, size) = bridge::build_sized(prepared, &display, shape.grid(), window.tabs().len())
        .map_err(|e| e.to_string())?;
    let shell = app.add_window(
        term,
        size,
        ExitWhen::Closed,
        Hooks::default(),
        Stages::default(),
    );
    if shell.with_term(|t, host| t.apply_layout(host, window)) != Some(true) {
        shell.discard();
        return Err("its tabs and panes cannot be built".to_owned());
    }
    set_state(&shell, shape.state);
    shell.mark_mapped_on_map();
    Ok(shell)
}

/// A window of a session of the local daemon, not yet shown: the session
/// is attached, or made with what `request` carries of the file's first
/// pane. What only the attach can find out shows in that window.
fn open_session(
    app: &Rc<App>,
    request: &WindowRequest,
    window: &WindowPlan,
) -> Result<Rc<Shell>, String> {
    let shape = window.shape();
    let shell = app.build_window(request, shape.grid())?;
    set_state(&shell, shape.state);
    shell.mark_mapped_on_map();
    Ok(shell)
}

/// Every window was handled: the answer says what opened.
fn finish(app: &Rc<App>) {
    let taken = match app.layouts.run.try_borrow_mut() {
        Ok(mut slot) => slot.take(),
        Err(_) => return,
    };
    let Some(Running {
        answer,
        stage,
        opened,
        focus,
    }) = taken
    else {
        return;
    };
    let report = match &stage {
        Stage::Opening { planned, .. } => planned.report(&opened),
        Stage::Listing { .. } => plan::sessions_unknown("The list of sessions could not be read."),
    };
    if let Some(shell) = focus.and_then(|w| w.upgrade()) {
        shell.present_with(None);
    }
    end(app, answer, report);
}

// ------------------------------------------------------------ the answer

/// Gives the answer of an apply and goes on with the next that waits.
fn end(app: &Rc<App>, answer: Answer, report: LayoutReport) {
    give(app, answer, report);
    if app.layouts.waiting.borrow().is_empty() {
        return;
    }
    let weak = Rc::downgrade(app);
    glib::idle_add_local_once(move || {
        let Some(app) = weak.upgrade() else { return };
        if running(&app) {
            return;
        }
        let next = app.layouts.waiting.borrow_mut().pop_front();
        if let Some((apply, answer)) = next {
            begin(&app, &apply, answer);
        }
    });
}

/// The answer, to the launch that asked or printed.
fn give(app: &Rc<App>, answer: Answer, report: LayoutReport) {
    let report = report.bounded();
    match answer {
        Answer::Peer(replier) => replier.reply(Response::LayoutApplied(report)),
        Answer::Print { json } => {
            let (out, err) = plan::report_output(&report, json);
            // Nobody may be reading: that is no reason to stop.
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(out.as_bytes());
            let _ = stdout.flush();
            let _ = std::io::stderr().lock().write_all(err.as_bytes());
            retire_spare(app, report.outcome);
        }
    }
}
