//! The calls about windows a plugin makes (plugin API 1.2), as this shell
//! does them.
//!
//! The plugin host checked the capability, the limits and every argument
//! before a call arrives here (`Host::plugin_window_call`, inside the
//! window's borrow): the window queues it for the process, which does the
//! work from its own turn of the message loop. A window is opened as the
//! other shells open one for a plugin; the user's layouts go to what this
//! shell already has (`layouts`). Windows of an earlier run cannot be
//! brought back here yet, and the answer says so.
//!
//! What Windows allows and what an answer names are decided in
//! [`crate::plugin_place`]: size, monitor, position and state, before and
//! after a window is on screen; never a virtual desktop and never a snap
//! layout (a call that asks only for those is answered "not supported"
//! with the reason). A call that changes a window is looked at a moment
//! later and then every [`TICK`](rule::TICK) until the window shows what
//! was asked or the deadline passed; the answer names the parts the window
//! shows then.
//!
//! Nothing here closes or hides a window or gives one the focus.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::launch::SessionWindow;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::PaneAccess as _;
use crabitty_core::plugins::windows::{
    WindowAnswer, WindowCall, WindowError, WindowShown, WindowWant,
};
use crabitty_ipc::{ApplyLayout, LayoutReport};

use super::app::App;
use super::sys::{self, place as sp};
use super::{layouts, place};
use crate::plugin_place::{self as rule, Frame, Seen};

type Answer = Result<WindowAnswer, WindowError>;

/// A call that waits for its window to show what was asked.
struct Job {
    plugin: String,
    token: u64,
    window: WindowId,
    /// What is done and judged.
    want: WindowWant,
    /// Answered as an opened window (else as a placement).
    opened: bool,
    /// The size is set here (a new window got its size when it was made).
    resize: bool,
    /// The frame is set once the window has left maximised or full screen.
    later: bool,
    /// The size was set once more after the window showed.
    corrected: bool,
    /// A window that came out of full screen maximised was restored.
    unzoomed: bool,
    started: Instant,
}

thread_local! {
    static JOBS: RefCell<Vec<Job>> = const { RefCell::new(Vec::new()) };
}

/// Gives `plugin` the answer of its call `token`.
fn reply(app: &App, plugin: &str, token: u64, answer: Answer) {
    let process = app.instance().process_state().clone();
    process.with_plugin_bridge(|b| b.window_reply(plugin, token, answer));
}

/// A call of `plugin`, from the process's queue.
pub(crate) fn serve(app: &mut App, plugin: String, token: u64, call: WindowCall) {
    match call {
        WindowCall::Open {
            profile,
            argv,
            session,
            cwd,
            want,
        } => open(
            app,
            plugin,
            token,
            NewWindow {
                profile,
                argv,
                session,
                cwd,
                want,
            },
        ),
        WindowCall::Place { window, want } => {
            if !app.window_ids().contains(&window) {
                return reply(app, &plugin, token, Err(WindowError::Gone));
            }
            if let Some(why) = rule::refused(&want) {
                return reply(app, &plugin, token, Err(why));
            }
            begin(
                app,
                Job {
                    plugin,
                    token,
                    window,
                    want,
                    opened: false,
                    resize: true,
                    later: false,
                    corrected: false,
                    unzoomed: false,
                    started: Instant::now(),
                },
            );
        }
        WindowCall::Support => {
            reply(
                app,
                &plugin,
                token,
                Ok(WindowAnswer::Support(rule::support())),
            );
        }
        // No window of this process is recorded here (the core keeps no
        // record of windows on Windows yet), so none can come back.
        WindowCall::RestorePending => {
            reply(app, &plugin, token, Ok(WindowAnswer::Count(0)));
        }
        WindowCall::Restore => {
            let why = WindowError::Unsupported(rule::NO_RESTORE.to_owned());
            reply(app, &plugin, token, Err(why));
        }
        WindowCall::ApplyLayout { path, file_hash } => {
            let apply = ApplyLayout {
                path,
                file_hash,
                user: true,
            };
            layouts::request_of_plugin(app, plugin, token, apply);
        }
        WindowCall::LayoutText => {
            let answer = layouts::text_for_plugin(app)
                .map(WindowAnswer::LayoutText)
                .ok_or_else(|| WindowError::Other(rule::NOT_SAVED.to_owned()));
            reply(app, &plugin, token, answer);
        }
    }
}

/// The answer of a layout a plugin asked for (`layouts`).
pub(crate) fn layout_applied(app: &App, plugin: &str, token: u64, report: &LayoutReport) {
    reply(app, plugin, token, rule::layout_answer(report));
}

// ------------------------------------------------------------- windows

/// Window `id`'s first pane.
fn pane_of(app: &App, id: WindowId) -> Option<PaneId> {
    app.with_terminal(id, |t, _| {
        t.pane_ids().first().copied().unwrap_or(t.focused_pane())
    })
}

/// The columns and rows of window `id` as plugins see them.
fn cells_of(app: &App, id: WindowId) -> Option<(u32, u32)> {
    app.instance()
        .process_state()
        .plugin_panes()
        .windows()
        .iter()
        .find(|w| w.id == id)
        .map(|w| (w.columns, w.rows))
}

/// What window `id` shows now.
fn seen(app: &App, id: WindowId) -> Seen {
    let Some(hwnd) = app.hwnd_of(id) else {
        return Seen::default();
    };
    let list = sp::monitors();
    Seen {
        state: rule::shown(place::is_full_screen(app, id), sys::is_zoomed(hwnd)),
        cells: cells_of(app, id),
        screen: sp::monitor_of(hwnd, &list).map(|i| list[i].name.clone()),
        corner: sp::window_rect(hwnd).map(|r| (r[0], r[1])),
    }
}

// ------------------------------------------------------------ a new window

/// A window a plugin asks for.
struct NewWindow {
    profile: Option<String>,
    argv: Vec<String>,
    session: Option<String>,
    cwd: Option<PathBuf>,
    want: WindowWant,
}

fn open(app: &mut App, plugin: String, token: u64, new: NewWindow) {
    let NewWindow {
        profile,
        argv,
        session,
        cwd,
        want,
    } = new;
    let named = session.is_some();
    // A session of this computer's service that the plugin named: never
    // another host, never tmux, never a new session. Without one, the
    // window is decided as every window a plugin asks for
    // (`Birth::Plugin`).
    let session = match session {
        Some(name) => Some(SessionWindow {
            session: Some(name),
            ..SessionWindow::default()
        }),
        None => app.config_now().and_then(|config| {
            window_birth(
                &config,
                &Birth::Plugin {
                    profile: profile.as_deref(),
                    command: !argv.is_empty(),
                },
            )
        }),
    };
    let request = WindowRequest {
        profile,
        command: argv.into_iter().map(OsString::from).collect(),
        working_directory: cwd,
        session,
        ..WindowRequest::default()
    };
    if let Some(grid) = want.size {
        app.size_next(Some(grid), 1);
    }
    let id = app.new_plugin_window(request);
    // A window that did not get as far as its size leaves none behind.
    app.forget_next();
    let Some(id) = id else {
        let why = WindowError::Other(rule::NOT_OPENED.to_owned());
        return reply(app, &plugin, token, Err(why));
    };
    begin(
        app,
        Job {
            plugin,
            token,
            window: id,
            want: rule::for_new_window(&want, named),
            opened: true,
            resize: false,
            later: false,
            corrected: false,
            unzoomed: false,
            started: Instant::now(),
        },
    );
}

// ------------------------------------------------------- placing a window

/// Starts on `job`: the state first where leaving maximised or full screen
/// moves the window (its frame follows at a later look), else the frame
/// and then the state.
fn begin(app: &mut App, mut job: Job) {
    let Some(hwnd) = app.hwnd_of(job.window) else {
        return reply(app, &job.plugin, job.token, Err(WindowError::Gone));
    };
    let full = place::is_full_screen(app, job.window);
    let zoomed = sys::is_zoomed(hwnd);
    match job.want.state {
        Some(WindowShown::Normal | WindowShown::Maximized) if full => {
            place::toggle_full_screen(app, job.window);
            job.later = true;
        }
        Some(WindowShown::Normal) if zoomed => {
            sp::restore(hwnd);
            job.later = true;
            job.unzoomed = true;
        }
        state => {
            // A window in full screen covers its monitor.
            if !full {
                set_frame(app, &job);
            }
            match state {
                Some(WindowShown::Maximized) if !sys::is_zoomed(hwnd) => sp::maximize(hwnd),
                Some(WindowShown::Fullscreen) if !full => {
                    place::toggle_full_screen(app, job.window);
                }
                _ => {}
            }
        }
    }
    let (plugin, token) = (job.plugin.clone(), job.token);
    JOBS.with(|j| j.borrow_mut().push(job));
    app.after(rule::SETTLE, move |app| look(app, plugin, token));
}

/// Looks at the window of the call `token` of `plugin` again: the frame
/// that waited for the window to leave maximised or full screen, then the
/// answer once it is due.
fn look(app: &mut App, plugin: String, token: u64) {
    let job = JOBS.with(|j| {
        let mut all = j.borrow_mut();
        let at = all
            .iter()
            .position(|x| x.token == token && x.plugin == plugin)?;
        Some(all.swap_remove(at))
    });
    let Some(mut job) = job else { return };
    let Some(hwnd) = app.hwnd_of(job.window) else {
        return reply(app, &job.plugin, job.token, Err(WindowError::Gone));
    };
    if job.later {
        let out = !place::is_full_screen(app, job.window);
        let zoomed = sys::is_zoomed(hwnd);
        let still_zoomed = job.want.state == Some(WindowShown::Normal) && zoomed;
        if out && still_zoomed && !job.unzoomed {
            // Out of full screen and maximised as before it: restored once,
            // and the frame follows at a later look.
            job.unzoomed = true;
            sp::restore(hwnd);
        }
        if out && !still_zoomed {
            job.later = false;
            set_frame(app, &job);
            if job.want.state == Some(WindowShown::Maximized) && !sys::is_zoomed(hwnd) {
                sp::maximize(hwnd);
            }
        }
    }
    let mut now = seen(app, job.window);
    let waited = job.started.elapsed();
    if let Some(grid) = job.want.size
        && !job.later
        && !job.corrected
        && now.state == WindowShown::Normal
        && now
            .cells
            .is_some_and(|n| n != (u32::from(grid.0), u32::from(grid.1)))
    {
        // A tab strip or a bar that came after the first size takes rows
        // away: the size is set once more.
        job.corrected = true;
        let list = sp::monitors();
        let screen = sp::monitor_of(hwnd, &list).map(|i| list[i].work);
        resize(app, job.window, grid, screen);
        set_corner(app, &job);
        now = seen(app, job.window);
    }
    let due = waited >= rule::DEADLINE || (!job.later && rule::settled(&job.want, &now, waited));
    if !due {
        JOBS.with(|j| j.borrow_mut().push(job));
        return app.after(rule::TICK, move |app| look(app, plugin, token));
    }
    let placed = rule::placed(&job.want, &now);
    let answer = if job.opened {
        match pane_of(app, job.window) {
            Some(pane) => Ok(WindowAnswer::Opened {
                window: job.window,
                pane,
                placed,
            }),
            None => Err(WindowError::Gone),
        }
    } else {
        Ok(WindowAnswer::Placed(placed))
    };
    reply(app, &job.plugin, job.token, answer);
}

/// The index of the monitor `want` names, in `list`.
fn named(want: &WindowWant, list: &[sp::Monitor]) -> Option<usize> {
    let m = want.monitor.as_deref()?;
    list.iter().position(|s| s.name == m)
}

/// Sets the size (in cells), the monitor and the position `job` asks for
/// on its window, which is not in full screen.
fn set_frame(app: &App, job: &Job) {
    let Some(hwnd) = app.hwnd_of(job.window) else {
        return;
    };
    let list = sp::monitors();
    if job.resize
        && let Some(grid) = job.want.size
    {
        let screen = named(&job.want, &list)
            .or_else(|| sp::monitor_of(hwnd, &list))
            .map(|i| list[i].work);
        resize(app, job.window, grid, screen);
    }
    set_corner(app, job);
}

/// Sets the position `job` asks for at the size the window has now: the
/// corner asked for, clamped into its monitor's work area, or the middle
/// of a monitor named without a position.
fn set_corner(app: &App, job: &Job) {
    let Some(hwnd) = app.hwnd_of(job.window) else {
        return;
    };
    let list = sp::monitors();
    let frames: Vec<Frame> = list.iter().map(|m| m.work).collect();
    let named = named(&job.want, &list);
    let Some(now) = sp::window_rect(hwnd) else {
        return;
    };
    let size = (now[2], now[3]);
    let corner = match (rule::position_of(&job.want), named) {
        (Some(at), _) => rule::screen_for(at, size, &frames, named)
            .map(|i| rule::clamp_corner(at, size, frames[i])),
        // Another monitor without a position: centred there. A window on
        // that monitor already stays where it is.
        (None, Some(i)) => {
            (sp::monitor_of(hwnd, &list) != Some(i)).then(|| rule::centred(size, frames[i]))
        }
        (None, None) => None,
    };
    if let Some((x, y)) = corner
        && (x, y) != (now[0], now[1])
    {
        sp::move_to(hwnd, x, y);
    }
}

/// Makes window `id`'s client area hold `grid` cells, by whole cells from
/// what it holds now, never past `screen` (a work area).
fn resize(app: &App, id: WindowId, grid: (u16, u16), screen: Option<Frame>) {
    let Some(hwnd) = app.hwnd_of(id) else { return };
    let Some(cells) = cells_of(app, id) else {
        return;
    };
    let Some(cell) = app.with_terminal(id, |t, _| {
        let g = t.geometry();
        (u32::from(g.cell_width), u32::from(g.cell_height))
    }) else {
        return;
    };
    let client = sys::client_size(hwnd);
    let (cw, ch) = rule::grid_pixels(client, cells, cell, grid);
    let dpi = sys::dpi_for_window(hwnd);
    let (ww, wh) = sys::window_size_for_client_drawn(cw, ch, dpi);
    let (ww, wh) = screen.map_or((ww, wh), |s| rule::window_within((ww, wh), s));
    sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
}
