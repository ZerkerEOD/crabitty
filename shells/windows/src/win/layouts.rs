//! Layout files in the running process: the windows of a file another
//! launch (`layout apply`), this process's own start (`--layout-file`), a
//! plugin or a project's offer bar (`project`) asked to open, and the open
//! windows written as a file (`layout save`). It follows the GTK and macOS
//! shells' apply path.
//!
//! Whether a file may be opened (its path, its bytes, trust, every limit),
//! what its windows are and every sentence of the answer are the core's
//! (`crabitty_core::instance::layouts`). This module opens the windows of
//! an admitted file one at a time and gives the answer back.
//!
//! Where a window goes: its size and state as the file says; on the
//! monitor the file names (monitors are named after their device,
//! `DISPLAY1`, as `layout save` writes them) when that monitor is there. A
//! virtual desktop cannot be chosen by an application: a workspace the
//! file names is reported as not applied.
//!
//! A start that is to open a layout opens its own first window as every
//! start does; when the file opened a window and the first window is
//! untouched, it is closed again. The answer is printed on standard
//! output.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write as _;
use std::time::Duration;

use crabitty_core::instance::layouts::{
    self as plan, Admitted, OpenWindow, Opened, Opening, Placed, Planned, WindowPlan,
};
use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::launch::LayoutStart;
use crabitty_core::layout::WindowId;
use crabitty_core::window_registry::WindowState;
use crabitty_core::window_restore::NEXT_WINDOW_WAIT;
use crabitty_ipc::{
    ApplyLayout, IncomingLayout, LayoutOutcome, LayoutReport, LayoutRequest, MAX_LAYOUT_WINDOWS,
    Replier, Response, SaveLayout,
};

use super::app::App;
use super::{place, sys};

/// How long the list of sessions may take before the layout is given up.
const SESSIONS_WAIT: Duration = Duration::from_secs(10);
/// Layouts that may wait behind the one being applied.
const MAX_WAITING: usize = 2;

/// Where the answer of an apply goes.
enum Answer {
    /// To the launch that asked.
    Peer(Replier),
    /// This process's own start: printed; `spare` is its first window.
    Print { json: bool, spare: Option<WindowId> },
    /// A project's layout file opened from its bar: what did not open is
    /// said over the window that showed the bar.
    Bar { id: Option<WindowId> },
    /// To a plugin that asked for one of the user's layouts.
    Plugin { plugin: String, token: u64 },
}

/// How far an apply is.
enum Stage {
    Listing { admitted: Admitted, token: u64 },
    Opening { planned: Planned, next: usize },
}

struct Running {
    answer: Answer,
    stage: Stage,
    opened: Vec<Opened>,
    focus: Option<WindowId>,
    /// The next window waits for this one's first frame.
    waiting: Option<WindowId>,
}

#[derive(Default)]
struct State {
    run: Option<Running>,
    waiting: VecDeque<(ApplyLayout, Answer)>,
    token: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().map(|mut s| f(&mut s)))
}

fn next_token() -> u64 {
    with(|s| {
        s.token += 1;
        s.token
    })
    .unwrap_or(0)
}

/// A start with `--layout-file`: after the first frame, the file is
/// admitted and opened as for another launch; `spare` is the start's own
/// window.
pub(crate) fn start(app: &mut App, layout: &LayoutStart, spare: WindowId) {
    let apply = ApplyLayout {
        path: layout.path.clone(),
        file_hash: layout.file_hash,
        user: layout.user,
    };
    let json = layout.json;
    app.soon(move |app| {
        request(
            app,
            apply,
            Answer::Print {
                json,
                spare: Some(spare),
            },
        );
    });
}

/// A request of another launch about layouts.
pub(crate) fn serve(app: &mut App, incoming: IncomingLayout) {
    match incoming.request.clone() {
        LayoutRequest::Save(save) => {
            let answer = saved(app, &save);
            incoming.reply(answer);
        }
        LayoutRequest::Apply(apply) => request(app, apply, Answer::Peer(incoming.replier())),
    }
}

/// A plugin asks for one of the user's layouts; the plugin host made the
/// path from a checked name.
pub(crate) fn request_of_plugin(app: &mut App, plugin: String, token: u64, apply: ApplyLayout) {
    request(app, apply, Answer::Plugin { plugin, token });
}

/// A project's layout file the person opened from its bar (`project`),
/// trusted with the bytes it was read with; `id` showed the bar.
pub(crate) fn request_from_bar(app: &mut App, apply: ApplyLayout, id: Option<WindowId>) {
    request(app, apply, Answer::Bar { id });
}

/// The open windows as the text of a layout file that starts no program,
/// for a plugin that saves them. `None`: they cannot be written.
pub(crate) fn text_for_plugin(app: &App) -> Option<String> {
    let request = SaveLayout {
        window: None,
        with_commands: false,
    };
    match saved(app, &request) {
        Response::LayoutSaved(crabitty_ipc::LayoutSaved::Text(saved)) => Some(saved.text),
        _ => None,
    }
}

/// The open windows as a layout file.
fn saved(app: &App, request: &SaveLayout) -> Response {
    let windows: Vec<OpenWindow> = app
        .window_ids()
        .into_iter()
        .filter_map(|id| app.with_terminal(id, |t, _| t.open_window(request.with_commands)))
        .collect();
    match plan::saved(&windows, request) {
        Ok(saved) => Response::LayoutSaved(saved),
        Err(sentence) => Response::Failed(sentence),
    }
}

fn running() -> bool {
    STATE.with(|s| s.try_borrow().map_or(true, |s| s.run.is_some()))
}

/// An apply: now, or after the one under way.
fn request(app: &mut App, apply: ApplyLayout, answer: Answer) {
    if !running() {
        return begin(app, &apply, answer);
    }
    let full = with(|s| s.waiting.len() >= MAX_WAITING).unwrap_or(true);
    if full {
        give(app, answer, plan::busy());
    } else {
        with(|s| s.waiting.push_back((apply, answer)));
    }
}

/// Admits the file and starts on its windows.
fn begin(app: &mut App, apply: &ApplyLayout, answer: Answer) {
    let admitted = match app.instance().admit_layout(apply) {
        Ok(admitted) => admitted,
        Err(report) => return end(app, answer, report),
    };
    // Whichever way it was asked for, the file is not offered in a bar
    // any more in this process.
    super::project::opened_by_route(app, admitted.file());
    if !admitted.names_sessions() {
        return open_all(app, admitted, answer, &|_| false);
    }
    let Some(connector) = crabitty_core::instance::session_connector() else {
        return end(
            app,
            answer,
            plan::sessions_unknown("sessions are not available here"),
        );
    };
    let token = next_token();
    let mail = app.mailbox();
    let spawned = std::thread::Builder::new()
        .name("layout-sessions".to_owned())
        .spawn(move || {
            let list = connector.list_starting();
            mail.send(move |app| listed(app, token, list));
        });
    if let Err(e) = spawned {
        return end(app, answer, plan::sessions_unknown(&e.to_string()));
    }
    with(|s| {
        s.run = Some(Running {
            answer,
            stage: Stage::Listing { admitted, token },
            opened: Vec::new(),
            focus: None,
            waiting: None,
        });
    });
    app.after(SESSIONS_WAIT, move |app| {
        listed(
            app,
            token,
            Err("the background session service did not answer".to_owned()),
        );
    });
}

/// The list of sessions, or why there is none.
fn listed(
    app: &mut App,
    token: u64,
    list: Result<Vec<crabitty_core::session::SessionInfo>, String>,
) {
    let taken = with(|s| {
        let ours = matches!(
            s.run.as_ref().map(|r| &r.stage),
            Some(Stage::Listing { token: t, .. }) if *t == token
        );
        if ours { s.run.take() } else { None }
    })
    .flatten();
    let Some(Running {
        answer,
        stage: Stage::Listing { admitted, .. },
        ..
    }) = taken
    else {
        return;
    };
    match list {
        Ok(list) => open_all(app, admitted, answer, &|name| {
            list.iter().any(|s| s.name == name)
        }),
        Err(reason) => end(app, answer, plan::sessions_unknown(&reason)),
    }
}

/// Decides each window with the sessions that exist and opens the first.
fn open_all(app: &mut App, admitted: Admitted, answer: Answer, exists: &dyn Fn(&str) -> bool) {
    match admitted.planned(exists) {
        Err(report) => end(app, answer, report),
        Ok(planned) => {
            with(|s| {
                s.run = Some(Running {
                    answer,
                    stage: Stage::Opening { planned, next: 0 },
                    opened: Vec::new(),
                    focus: None,
                    waiting: None,
                });
            });
            advance(app);
        }
    }
}

/// Window `id` presented its first frame: an apply that waits for it goes
/// on.
pub(crate) fn window_shown(app: &mut App, id: WindowId) {
    let go = with(|s| {
        s.run
            .as_mut()
            .is_some_and(|r| r.waiting.take_if(|w| *w == id).is_some())
    })
    .unwrap_or(false);
    if go {
        app.soon(advance);
    }
}

/// The next window of the apply, or its end.
fn advance(app: &mut App) {
    let step = with(|s| {
        let r = s.run.as_mut()?;
        if r.waiting.is_some() {
            return None;
        }
        match &mut r.stage {
            Stage::Listing { .. } => None,
            Stage::Opening { planned, next } => match planned.windows().get(*next) {
                Some(window) if *next < MAX_LAYOUT_WINDOWS => {
                    *next += 1;
                    Some(Some(window.clone()))
                }
                _ => Some(None),
            },
        }
    })
    .flatten();
    let window = match step {
        None => return,
        Some(None) => return finish(app),
        Some(Some(window)) => window,
    };
    match open_window(app, &window) {
        Some((id, placed)) => {
            let token = next_token();
            with(|s| {
                if let Some(r) = s.run.as_mut() {
                    r.opened.push(Opened::Yes(placed));
                    if window.focus() {
                        r.focus = Some(id);
                    }
                    r.waiting = Some(id);
                }
            });
            // The next one when this one is on screen, or after a wait.
            app.after(NEXT_WINDOW_WAIT, move |app| {
                let late = with(|s| {
                    s.token == token && s.run.as_mut().is_some_and(|r| r.waiting.take().is_some())
                })
                .unwrap_or(false);
                if late {
                    advance(app);
                }
            });
        }
        None => {
            eprintln!(
                "{}: a window of the layout cannot be opened",
                crabitty_brand::BINARY_NAME
            );
            with(|s| {
                if let Some(r) = s.run.as_mut() {
                    r.opened.push(Opened::No);
                }
            });
            app.soon(advance);
        }
    }
}

/// Opens one window of the file and says where it went.
///
/// - A window the file names a session that exists for attaches to it.
/// - A window the file names a new session for becomes that session with
///   every tab and split at once.
/// - A plain window becomes a new session of the local service the same
///   way while new windows are kept running (`Birth::Layout`); otherwise
///   it is a plain window.
fn open_window(app: &mut App, window: &WindowPlan) -> Option<(WindowId, Placed)> {
    let shape = window.shape();
    let auto = match window.opening() {
        Opening::Attach(_) => None,
        Opening::Create(_) => Some(false),
        Opening::Plain => {
            let config = app.config_now().unwrap_or_default();
            window_birth(&config, &Birth::Layout).map(|w| w.auto)
        }
    };
    app.size_next(shape.grid(), window.tabs().len().max(1));
    let id = match auto.and_then(|auto| Some((window.session_layout(&plan::folder_usable)?, auto)))
    {
        Some((session, auto)) => app.open_filled(WindowRequest::default(), move |t, h| {
            t.open_layout_session(h, session, auto, None);
            true
        }),
        None => match window.session_request(&plan::folder_usable) {
            Some(request) => app.open_for_session(request, None),
            None => {
                let plan = window.clone();
                app.open_filled(WindowRequest::default(), move |t, h| {
                    t.apply_layout(h, &plan)
                })
            }
        },
    };
    let Some(id) = id else {
        app.forget_next();
        return None;
    };
    let (_, monitors) = place::here();
    let wanted = window.place(&monitors);
    let monitor = wanted
        .monitor
        .as_deref()
        .is_some_and(|m| place::put_on_monitor(app, id, m));
    match shape.state {
        WindowState::Normal => {}
        WindowState::Maximized => place::maximize(app, id),
        WindowState::Fullscreen => place::full_screen(app, id),
    }
    Some((
        id,
        Placed {
            workspace: false,
            monitor,
        },
    ))
}

/// Every window was handled: the answer says what opened.
fn finish(app: &mut App) {
    let Some(Running {
        answer,
        stage,
        opened,
        focus,
        ..
    }) = with(|s| s.run.take()).flatten()
    else {
        return;
    };
    let report = match &stage {
        Stage::Opening { planned, .. } => planned.report(&opened),
        Stage::Listing { .. } => plan::sessions_unknown("the list of sessions could not be read"),
    };
    if let Some(hwnd) = focus.and_then(|id| app.hwnd_of(id)) {
        sys::shell::foreground(hwnd);
    }
    end(app, answer, report);
}

/// Gives the answer of an apply and goes on with the next that waits.
fn end(app: &mut App, answer: Answer, report: LayoutReport) {
    give(app, answer, report);
    app.soon(|app| {
        if running() {
            return;
        }
        let next = with(|s| s.waiting.pop_front()).flatten();
        if let Some((apply, answer)) = next {
            begin(app, &apply, answer);
        }
    });
}

/// The answer: to the launch that asked, printed, or to the plugin.
fn give(app: &mut App, answer: Answer, report: LayoutReport) {
    let report = report.bounded();
    match answer {
        Answer::Peer(replier) => replier.reply(Response::LayoutApplied(report)),
        Answer::Bar { id } => {
            if report.outcome != LayoutOutcome::Done {
                super::project::apply_failed(app, id, &report);
            }
        }
        Answer::Plugin { plugin, token } => {
            super::plugin_windows::layout_applied(app, &plugin, token, &report);
        }
        Answer::Print { json, spare } => {
            let (out, err) = plan::report_output(&report, json);
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(out.as_bytes());
            let _ = stdout.flush();
            let _ = std::io::stderr().lock().write_all(err.as_bytes());
            // The start's own window goes when the file opened another and
            // nothing was done in it.
            if let Some(k) = spare
                && app.window_ids().len() > 1
                && app.with_terminal(k, |t, _| t.untouched()) == Some(true)
            {
                app.with_terminal(k, |_, h| h.close(None));
            }
        }
    }
}
