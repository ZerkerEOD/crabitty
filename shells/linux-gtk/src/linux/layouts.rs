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
//! Where a window goes (workspace, monitor) is asked of the desktop the
//! way a window brought back at start asks (`placement`), for a plain
//! window and for the window of a new session; the window of a session
//! that exists is left where it is. The answer says a window is on its
//! workspace or its monitor only when the desktop's adapter said so in
//! time ([`PLACE_WAIT`], [`PLACE_PATIENCE`]); everything else the file
//! names is reported as not applied.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::rc::{Rc, Weak};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};

use crabitty_config::Config;
use crabitty_core::Waker;
use crabitty_core::cache::CachedFace;
use crabitty_core::instance::layouts::{
    self as plan, Admitted, OpenWindow, Opened, Opening, Placed, Planned, WindowPlan,
};
use crabitty_core::instance::{Birth, StartupInfo, WindowRequest, window_birth};
use crabitty_core::session::SessionInfo;
use crabitty_core::window_restore::{NEXT_WINDOW_WAIT, Place};
use crabitty_ipc::{
    ApplyLayout, IncomingLayout, LayoutOutcome, LayoutReport, LayoutRequest, LayoutSaved,
    MAX_LAYOUT_WINDOWS, Replier, Response, SaveLayout,
};
use gtk4::glib;
use gtk4::prelude::*;

use super::app::App;
use super::placement;
use super::restore::set_state;
use super::window::Shell;

/// How long the list of sessions may take before the layout is given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);

/// How long the answer waits for the desktop's word about one window,
/// from when that window is on screen. The next window opens when the
/// word is there or this time is over.
const PLACE_WAIT: Duration = placement::LAYOUT_WAIT;

/// How long one apply waits for the desktop in all. With the wait for
/// each window to come on screen (at most 16 windows) and the wait for
/// the list of sessions, an apply stays inside the time the launch that
/// asked waits for its answer.
const PLACE_PATIENCE: Duration = Duration::from_secs(10);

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
    /// To a plugin that asked for one of the user's layouts.
    Plugin {
        /// The plugin.
        plugin: String,
        /// Its call.
        token: u64,
    },
    /// A project's layout file opened from its bar: what did not open is
    /// said over the window that showed the bar.
    Bar {
        /// That window.
        shell: Weak<Shell>,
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

/// The desktop's words an apply waits for: which of its windows the
/// desktop was asked to place and has not said anything about, and the
/// one the next window waits behind.
struct Asked<W> {
    /// The windows without a word yet: the number in the file's order,
    /// and the window.
    open: Vec<(usize, W)>,
    /// The window the apply waits for now, and since when.
    held: Option<(usize, Instant)>,
    /// How much longer this apply waits for the desktop in all.
    patience: Duration,
}

impl<W> Asked<W> {
    fn new() -> Self {
        Self {
            open: Vec::new(),
            held: None,
            patience: PLACE_PATIENCE,
        }
    }

    /// The desktop was asked to place window `index`.
    fn ask(&mut self, index: usize, window: W) {
        self.open.push((index, window));
    }

    /// Window `index` is on screen. How long the next window waits for
    /// the desktop's word about it: `None` when the word is there, when
    /// the desktop was not asked, and when the apply has waited long
    /// enough already.
    fn hold(&mut self, index: usize, now: Instant) -> Option<Duration> {
        if self.patience.is_zero() || !self.open.iter().any(|(i, _)| *i == index) {
            return None;
        }
        self.held = Some((index, now));
        Some(self.patience.min(PLACE_WAIT))
    }

    /// The wait is over. What it took is not waited again.
    fn release(&mut self, now: Instant) {
        if let Some((_, since)) = self.held.take() {
            self.patience = self
                .patience
                .saturating_sub(now.saturating_duration_since(since));
        }
    }

    /// The desktop's word about the window `is` knows: its number, and
    /// whether the apply waited for it (the wait is then over). `None`
    /// for a window the desktop was not asked about, or has spoken of.
    fn told(&mut self, is: impl Fn(&W) -> bool, now: Instant) -> Option<(usize, bool)> {
        let at = self.open.iter().position(|(_, w)| is(w))?;
        let (index, _) = self.open.swap_remove(at);
        let waited = self.held.is_some_and(|(held, _)| held == index);
        if waited {
            self.release(now);
        }
        Some((index, waited))
    }
}

/// An apply under way.
struct Running {
    answer: Answer,
    stage: Stage,
    /// What became of each window tried so far, in the file's order.
    opened: Vec<Opened>,
    /// The window the file gives the focus, shown once more at the end.
    focus: Option<Weak<Shell>>,
    /// What the desktop was asked and has not answered.
    asked: Asked<Weak<Shell>>,
    /// The desktop's adapter runs for this apply ([`placement::lend`]).
    lent: bool,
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
    // What the files say, not the look of the window's profile.
    spare(app)?.with_term(|t, _| {
        (
            t.take_startup_info(),
            t.file_config().clone(),
            t.cached_faces(),
        )
    })
}

/// The hidden window of a layout start has done its part. With no other
/// window the process ends, with the status that goes with `outcome`.
fn retire_spare(app: &Rc<App>, outcome: LayoutOutcome) {
    let Some(shell) = app.layouts.spare.borrow_mut().take() else {
        return;
    };
    let Some(shell) = shell.upgrade() else { return };
    if app.shells().iter().any(|s| !Rc::ptr_eq(s, &shell)) {
        let facts = shell.with_term(|t, _| {
            (
                t.take_startup_info(),
                t.file_config().clone(),
                t.cached_faces(),
            )
        });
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

/// A plugin asks for one of the user's layouts; the plugin host made the
/// path from a checked name. The file is admitted and opened as for
/// another launch, and the answer goes to the plugin.
pub(crate) fn request_of_plugin(app: &Rc<App>, plugin: String, token: u64, apply: ApplyLayout) {
    request(app, apply, Answer::Plugin { plugin, token });
}

/// A project's layout file whose bar said "Open", with the hash of the
/// bytes that were read (and shown, when it was not trusted). The file is
/// admitted and opened as for another launch; the window that showed the
/// bar stays as it is.
pub(crate) fn request_from_bar(app: &Rc<App>, apply: ApplyLayout, shell: Option<&Rc<Shell>>) {
    let shell = shell.map_or_else(Weak::new, Rc::downgrade);
    request(app, apply, Answer::Bar { shell });
}

/// The open windows as the text of a layout file that starts no program,
/// for a plugin that saves them. `None`: they cannot be written.
pub(crate) fn text_for_plugin(app: &Rc<App>) -> Option<String> {
    let request = SaveLayout {
        window: None,
        with_commands: false,
    };
    match saved(app, &request) {
        Response::LayoutSaved(LayoutSaved::Text(saved)) => Some(saved.text),
        _ => None,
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
    // Whichever way it was asked for, the file is not offered in a bar
    // any more in this process.
    super::project::opened_by_route(app, admitted.file());
    if !admitted.names_sessions() {
        return open_all(app, admitted, answer, &|_| false);
    }
    // Which of its sessions exist decides what its windows are: the
    // local daemon is asked on a thread of its own, and the answer
    // arrives with a wake ([`on_wake`]) or is given up.
    let Some(connector) = crabitty_core::instance::session_connector() else {
        let report = plan::sessions_unknown("sessions are not available here");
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
        asked: Asked::new(),
        lent: false,
    });
    let token = next_token(app);
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(SESSIONS_WAIT, move || {
        if let Some(app) = weak.upgrade()
            && app.layouts.step.get() == token
        {
            listed(&app, Err("the session daemon did not answer".to_owned()));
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
                Some(Err("the list of sessions could not be read".to_owned()))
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
            // The desktop's adapter runs while a layout whose windows
            // ask for a place is applied, where the settings allow one.
            let (_, monitors) = placement::here();
            let lent = planned
                .windows()
                .iter()
                .any(|w| w.place(&monitors) != Place::default());
            *app.layouts.run.borrow_mut() = Some(Running {
                answer,
                stage: Stage::Opening { planned, next: 0 },
                opened: Vec::new(),
                focus: None,
                asked: Asked::new(),
                lent,
            });
            if lent {
                placement::lend(app, true);
            }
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
    let opened = open_window(app, &window);
    match opened {
        Ok((shell, asked)) => {
            with_run(app, |r| {
                if asked {
                    r.asked.ask(r.opened.len(), Rc::downgrade(&shell));
                }
                // Nothing is said of its place until the desktop says it.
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
                glib::idle_add_local_once(move || next_after(&weak, token, true));
            });
            let weak = Rc::downgrade(app);
            glib::timeout_add_local_once(NEXT_WINDOW_WAIT, move || {
                next_after(&weak, token, false);
            });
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

/// Window `token` is on screen (`shown`), or its wait ran out. The next
/// window follows, once: at once, or, when the desktop was asked to place
/// this one and has not said what it did, after its word or a wait.
fn next_after(app: &Weak<App>, token: u64, shown: bool) {
    let Some(app) = app.upgrade() else { return };
    if app.layouts.step.get() != token {
        return;
    }
    // A window that did not come on screen is not waited for again.
    let wait = with_run(&app, |r| {
        let last = r.opened.len().checked_sub(1)?;
        if shown {
            r.asked.hold(last, Instant::now())
        } else {
            None
        }
    })
    .flatten();
    let token = next_token(&app);
    match wait {
        None => go_on(&Rc::downgrade(&app), token),
        Some(wait) => {
            let weak = Rc::downgrade(&app);
            glib::timeout_add_local_once(wait, move || go_on(&weak, token));
        }
    }
}

/// Goes on with the next window after the wait `token`, once.
fn go_on(app: &Weak<App>, token: u64) {
    if let Some(app) = app.upgrade()
        && app.layouts.step.get() == token
    {
        app.layouts.step.set(token + 1);
        with_run(&app, |r| r.asked.release(Instant::now()));
        advance(&app);
    }
}

/// What the desktop's adapter said about a window it was asked to place:
/// which of the places its file names the window has. Nothing (`said` is
/// the default) when the adapter said nothing. It is written into the
/// answer of the apply under way; after the answer is given, nobody hears
/// it.
pub(crate) fn placed(app: &Rc<App>, shell: &Rc<Shell>, said: Placed) {
    let waited = with_run(app, |r| {
        let ours = |w: &Weak<Shell>| std::ptr::eq(Rc::as_ptr(shell), w.as_ptr());
        let (index, waited) = r.asked.told(ours, Instant::now())?;
        if let Some(Opened::Yes(now)) = r.opened.get_mut(index) {
            *now = said;
        }
        Some(waited)
    })
    .flatten();
    if waited == Some(true) {
        // From a fresh turn of the main loop: this is called from inside
        // the adapter's own bookkeeping.
        let token = next_token(app);
        let weak = Rc::downgrade(app);
        glib::idle_add_local_once(move || go_on(&weak, token));
    }
}

/// Gives a window that is not yet shown its state, and asks the desktop
/// for the workspace and the monitor its file names. A monitor that is
/// not there is not asked for, and a full screen window then goes full
/// screen where the desktop puts it. `true`: the desktop's adapter will
/// say what it did ([`placed`]).
fn shape_and_place(app: &Rc<App>, shell: &Rc<Shell>, window: &WindowPlan) -> bool {
    let (_, monitors) = placement::here();
    let place = window.place(&monitors);
    set_state(shell, window.shape().state, place.monitor.as_deref());
    placement::want_of_layout(app, shell, place)
}

/// Opens one window of the file, not yet shown, and says whether the
/// desktop will say where it put it.
///
/// - A window the file names a session that exists for attaches to it.
/// - A window the file names a new session for becomes that session with
///   every tab and split at once.
/// - A plain window becomes a new session of the local service the same
///   way while new windows are kept running (`instance::window_birth`
///   with `Birth::Layout`); otherwise it is a plain window.
///
/// A plan that cannot be made a session's layout opens as before: a
/// window of a new session with its first pane, or a plain window.
fn open_window(app: &Rc<App>, window: &WindowPlan) -> Result<(Rc<Shell>, bool), String> {
    let auto = match window.opening() {
        Opening::Attach(_) => None,
        Opening::Create(_) => Some(false),
        Opening::Plain => {
            let config = app.config_in_force().unwrap_or_default();
            window_birth(&config, &Birth::Layout).map(|w| w.auto)
        }
    };
    if let Some(auto) = auto
        && let Some(session) = window.session_layout(&plan::folder_usable)
    {
        return open_layout(app, window, session, auto);
    }
    match window.session_request(&plan::folder_usable) {
        Some(request) => open_session(app, &request, window),
        None => open_plain(app, window),
    }
}

/// A window of a new session of the local service made from the whole
/// plan of `window`, not yet shown; `auto`: a session only because new
/// windows are kept running (it falls back to a window of one shell when
/// the session cannot be made).
fn open_layout(
    app: &Rc<App>,
    window: &WindowPlan,
    session: crabitty_core::session::LayoutSession,
    auto: bool,
) -> Result<(Rc<Shell>, bool), String> {
    let shell = app.build_blank(window.shape().grid(), window.tabs().len())?;
    shell.with_term(|t, host| t.open_layout_session(host, session, auto, None));
    let asked = shape_and_place(app, &shell, window);
    shell.mark_mapped_on_map();
    Ok((shell, asked))
}

/// A window with the tabs, splits, folders and programs of `window`, not
/// yet shown, and whether the desktop will say where it put it.
fn open_plain(app: &Rc<App>, window: &WindowPlan) -> Result<(Rc<Shell>, bool), String> {
    // The window starts nothing by itself: its panes come from the plan.
    let shell = app.build_blank(window.shape().grid(), window.tabs().len())?;
    if shell.with_term(|t, host| t.apply_layout(host, window)) != Some(true) {
        shell.discard();
        return Err("its tabs and panes cannot be built".to_owned());
    }
    let asked = shape_and_place(app, &shell, window);
    shell.mark_mapped_on_map();
    Ok((shell, asked))
}

/// A window of a session of the local daemon, not yet shown: the session
/// is attached, or made with what `request` carries of the file's first
/// pane. What only the attach can find out shows in that window. With it,
/// whether the desktop will say where it put the window; it is never
/// asked about the window of a session that exists.
fn open_session(
    app: &Rc<App>,
    request: &WindowRequest,
    window: &WindowPlan,
) -> Result<(Rc<Shell>, bool), String> {
    let shell = app.build_window(request, window.shape().grid())?;
    let asked = shape_and_place(app, &shell, window);
    shell.mark_mapped_on_map();
    Ok((shell, asked))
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
        lent,
        ..
    }) = taken
    else {
        return;
    };
    if lent {
        // The answer is made of what the desktop said until now.
        placement::lend(app, false);
    }
    let report = match &stage {
        Stage::Opening { planned, .. } => planned.report(&opened),
        Stage::Listing { .. } => plan::sessions_unknown("the list of sessions could not be read"),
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
        Answer::Plugin { plugin, token } => {
            super::plugin_windows::layout_applied(app, &plugin, token, &report);
        }
        Answer::Bar { shell } => {
            if report.outcome != LayoutOutcome::Done {
                super::project::apply_failed(app, shell.upgrade(), &report);
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_waits_of_an_apply_fit_the_time_its_answer_may_take() {
        // The numbers are in the user's documentation.
        assert_eq!(PLACE_WAIT, ms(2_500));
        assert_eq!(PLACE_PATIENCE, Duration::from_secs(10));
        let windows = u32::try_from(MAX_LAYOUT_WINDOWS).expect("a small number");
        let longest = SESSIONS_WAIT + NEXT_WINDOW_WAIT * windows + PLACE_PATIENCE;
        assert!(longest < crabitty_ipc::LAYOUT_REPLY_TIMEOUT, "{longest:?}");
    }

    #[test]
    fn a_window_the_desktop_was_not_asked_about_is_not_waited_for() {
        let start = Instant::now();
        let mut asked = Asked::<u32>::new();
        assert_eq!(asked.hold(0, start), None);
        asked.ask(1, 11);
        assert_eq!(asked.hold(0, start), None);
        assert_eq!(asked.hold(1, start), Some(PLACE_WAIT));
    }

    #[test]
    fn the_word_of_the_desktop_ends_the_wait_for_its_window() {
        let start = Instant::now();
        let mut asked = Asked::<u32>::new();
        asked.ask(0, 10);
        asked.ask(1, 11);
        assert_eq!(asked.hold(0, start), Some(PLACE_WAIT));
        // A word about another window: taken, and the wait goes on.
        assert_eq!(asked.told(|w| *w == 11, start + ms(100)), Some((1, false)));
        assert!(asked.held.is_some());
        // The word about the window that is waited for.
        assert_eq!(asked.told(|w| *w == 10, start + ms(300)), Some((0, true)));
        assert!(asked.held.is_none());
        assert_eq!(asked.patience, PLACE_PATIENCE - ms(300));
        // Each window is spoken of once, and a stranger never.
        assert_eq!(asked.told(|w| *w == 10, start + ms(400)), None);
        assert_eq!(asked.told(|w| *w == 99, start + ms(400)), None);
        // Its word was there before it came on screen: no wait.
        assert_eq!(asked.hold(1, start + ms(500)), None);
    }

    #[test]
    fn a_word_that_comes_after_the_wait_is_still_taken() {
        let start = Instant::now();
        let mut asked = Asked::<u32>::new();
        asked.ask(0, 10);
        assert_eq!(asked.hold(0, start), Some(PLACE_WAIT));
        asked.release(start + PLACE_WAIT);
        assert_eq!(asked.patience, PLACE_PATIENCE - PLACE_WAIT);
        // Releasing twice costs nothing more.
        asked.release(start + PLACE_WAIT * 2);
        assert_eq!(asked.patience, PLACE_PATIENCE - PLACE_WAIT);
        assert_eq!(
            asked.told(|w| *w == 10, start + PLACE_WAIT * 2),
            Some((0, false))
        );
    }

    #[test]
    fn an_apply_waits_for_the_desktop_ten_seconds_in_all() {
        let mut now = Instant::now();
        let mut asked = Asked::<u32>::new();
        let mut waited = Duration::ZERO;
        let mut index = 0;
        loop {
            asked.ask(index, 0);
            let Some(wait) = asked.hold(index, now) else {
                break;
            };
            assert!(wait <= PLACE_WAIT);
            now += wait;
            waited += wait;
            asked.release(now);
            index += 1;
        }
        assert_eq!(waited, PLACE_PATIENCE);
        assert_eq!(index, 4);
        // A clock that went back takes nothing, and gives nothing back.
        let mut asked = Asked::<u32>::new();
        asked.ask(0, 0);
        assert_eq!(asked.hold(0, now), Some(PLACE_WAIT));
        asked.release(now.checked_sub(ms(1)).unwrap_or(now));
        assert_eq!(asked.patience, PLACE_PATIENCE);
    }
}
