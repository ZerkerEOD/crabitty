//! The calls about windows a plugin makes (plugin API 1.2), as this shell
//! does them.
//!
//! The plugin host checked the capability, the limits and every argument
//! before a call arrives here (`Host::plugin_window_call`, inside the
//! window's borrow): the work is done from a fresh turn of the main queue.
//! A window is opened as the GTK shell opens one for a plugin; restoring
//! the last run's windows and the user's layouts go to what this shell
//! already has (`restore`, `layouts`).
//!
//! What macOS allows and what an answer names are decided in
//! [`crate::plugin_place`]: size, screen, position and state, before and
//! after a window is on screen; never a Space. A call that changes a window
//! is looked at a moment later and then every [`TICK`](rule::TICK) until
//! the window shows what was asked or the deadline passed; the answer
//! names the parts the window shows then.
//!
//! Nothing here closes or hides a window or gives one the focus.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::launch::SessionWindow;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::PaneAccess as _;
use crabitty_core::plugins::windows::{
    WindowAnswer, WindowCall, WindowError, WindowShown, WindowWant,
};
use crabitty_ipc::{ApplyLayout, LayoutReport};
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::sel;
use objc2_foundation::{NSPoint, NSRect};

use super::window::{self, WinCell};
use super::{app, controls, layouts, place, plugins, restore, sys};
use crate::placement::{self, Frame};
use crate::plugin_place::{self as rule, Seen};

type Answer = Result<WindowAnswer, WindowError>;

/// The plugin name whose answers the end-to-end test reads instead of the
/// plugin host (only while a test drives the app).
pub(crate) const TEST_PLUGIN: &str = "test.window-calls";

/// A call that waits for its window to show what was asked.
struct Job {
    plugin: String,
    token: u64,
    /// The window's key.
    key: u64,
    /// What is done and judged.
    want: WindowWant,
    /// Answered as an opened window (else as a placement).
    opened: bool,
    /// The size is set here (a new window got its size when it was made).
    resize: bool,
    /// The frame is set once the window has left zoom or full screen.
    later: bool,
    /// The size was set once more after the window showed (a tab strip or
    /// a bar that came after the first size takes rows away).
    corrected: bool,
    /// The zoom a window kept through full screen was ended (a window that
    /// was zoomed before it entered full screen leaves it zoomed).
    unzoomed: bool,
    started: Instant,
}

thread_local! {
    static JOBS: RefCell<Vec<Job>> = const { RefCell::new(Vec::new()) };
    /// Answers to [`TEST_PLUGIN`], for the test.
    static KEPT: RefCell<Vec<(u64, Answer)>> = const { RefCell::new(Vec::new()) };
    static NEXT_TEST_TOKEN: Cell<u64> = const { Cell::new(1 << 60) };
    /// The windows the system said are in full screen (its word comes when
    /// the change is over; the style bit changes as it starts).
    static FULL: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// The system said window `key` entered (`on`) or left full screen.
pub(crate) fn full_screen_said(key: u64, on: bool) {
    FULL.with(|f| {
        let mut f = f.borrow_mut();
        f.retain(|k| *k != key);
        if on {
            f.push(key);
        }
    });
}

/// Window `c` is out of full screen, and done leaving it.
fn out_of_full_screen(c: &WinCell) -> bool {
    !sys::is_full_screen(&c.window) && !FULL.with(|f| f.borrow().contains(&c.key))
}

/// Gives `plugin` the answer of its call `token`.
fn reply(plugin: &str, token: u64, answer: Answer) {
    if plugin == TEST_PLUGIN && super::testing::active() {
        KEPT.with(|k| k.borrow_mut().push((token, answer)));
        return;
    }
    if let Some(process) = plugins::process() {
        process.with_plugin_bridge(|b| b.window_reply(plugin, token, answer));
    } else if app::installed() {
        // The process is busy for a moment: from the next turn.
        let plugin = plugin.to_owned();
        DispatchQueue::main().exec_async(move || reply(&plugin, token, answer));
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

/// A call of `plugin`, from inside a call of the core: the work is done
/// from a fresh turn of the main queue. `false`: the call was not taken
/// (the process is ending), and the core answers it.
pub(crate) fn call(plugin: &str, token: u64, call: WindowCall) -> bool {
    if !app::installed() {
        return false;
    }
    let plugin = plugin.to_owned();
    DispatchQueue::main().exec_async(move || serve(plugin, token, call));
    true
}

fn serve(plugin: String, token: u64, call: WindowCall) {
    match call {
        WindowCall::Open {
            profile,
            argv,
            session,
            cwd,
            want,
        } => open(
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
        WindowCall::Place { window, want } => match key_of(window) {
            Some(key) => begin(Job {
                plugin,
                token,
                key,
                want,
                opened: false,
                resize: true,
                later: false,
                corrected: false,
                unzoomed: false,
                started: Instant::now(),
            }),
            None => reply(&plugin, token, Err(WindowError::Gone)),
        },
        WindowCall::Support => {
            reply(&plugin, token, Ok(WindowAnswer::Support(rule::support())));
        }
        WindowCall::RestorePending => {
            reply(&plugin, token, Ok(WindowAnswer::Count(restore::pending())));
        }
        WindowCall::Restore => {
            let count = restore::requested_by_plugin();
            reply(&plugin, token, Ok(WindowAnswer::Count(count)));
        }
        WindowCall::ApplyLayout { path, file_hash } => {
            let apply = ApplyLayout {
                path,
                file_hash,
                user: true,
            };
            layouts::request_of_plugin(plugin, token, apply);
        }
        WindowCall::LayoutText => {
            let answer = layouts::text_for_plugin()
                .map(WindowAnswer::LayoutText)
                .ok_or_else(|| WindowError::Other(rule::NOT_SAVED.to_owned()));
            reply(&plugin, token, answer);
        }
    }
}

/// The answer of a layout a plugin asked for (`layouts`).
pub(crate) fn layout_applied(plugin: &str, token: u64, report: &LayoutReport) {
    reply(plugin, token, rule::layout_answer(report));
}

// ------------------------------------------------------------- windows

/// The key of the window with id `id`.
fn key_of(id: WindowId) -> Option<u64> {
    window::cells()
        .into_iter()
        .find(|c| {
            c.shell
                .try_borrow()
                .ok()
                .and_then(|s| s.terminal().map(|t| t.id()))
                == Some(id)
        })
        .map(|c| c.key)
}

/// Window `key`'s id and first pane.
fn ids_of(key: u64) -> Option<(WindowId, PaneId)> {
    let c = window::cell(key)?;
    let s = c.shell.try_borrow().ok()?;
    let t = s.terminal()?;
    let pane = t.pane_ids().first().copied().unwrap_or(t.focused_pane());
    Some((t.id(), pane))
}

/// The columns and rows of window `id` as plugins see them.
fn cells_of(id: WindowId) -> Option<(u32, u32)> {
    plugins::process()?
        .plugin_panes()
        .windows()
        .iter()
        .find(|w| w.id == id)
        .map(|w| (w.columns, w.rows))
}

fn frame_of(r: NSRect) -> Frame {
    [r.origin.x, r.origin.y, r.size.width, r.size.height]
}

/// What window `c` shows now.
fn seen(c: &WinCell) -> Seen {
    let cells = ids_of(c.key).and_then(|(id, _)| cells_of(id));
    Seen {
        state: rule::shown(sys::is_full_screen(&c.window), sys::is_zoomed(&c.window)),
        cells,
        screen: controls::screen_of(&c.window).map(|s| placement::connector(s.number)),
        corner: Some(placement::position(frame_of(controls::window_frame(
            &c.window,
        )))),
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

fn open(plugin: String, token: u64, new: NewWindow) {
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
    // (`Birth::Plugin`): a new session while new windows are kept running,
    // unless it runs a command.
    let session = match session {
        Some(name) => Some(SessionWindow {
            session: Some(name),
            ..SessionWindow::default()
        }),
        None => app::with_app(|a| a.config_now())
            .flatten()
            .and_then(|config| {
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
        place::size_next(Some(grid), 1);
    }
    let key = app::with_app(|a| a.new_plugin_window(request)).flatten();
    // A window that did not get as far as its size leaves none behind.
    place::forget_next();
    let Some(key) = key else {
        let why = WindowError::Other(rule::NOT_OPENED.to_owned());
        return reply(&plugin, token, Err(why));
    };
    begin(Job {
        plugin,
        token,
        key,
        want: rule::for_new_window(&want, named),
        opened: true,
        resize: false,
        later: false,
        corrected: false,
        unzoomed: false,
        started: Instant::now(),
    });
}

// ------------------------------------------------------- placing a window

/// Starts on `job`: the state first where leaving zoom or full screen moves
/// the window (its frame follows at a later look), else the frame and then
/// the state.
fn begin(mut job: Job) {
    let Some(c) = window::cell(job.key) else {
        return reply(&job.plugin, job.token, Err(WindowError::Gone));
    };
    let full = sys::is_full_screen(&c.window);
    let zoomed = sys::is_zoomed(&c.window);
    match job.want.state {
        Some(WindowShown::Normal | WindowShown::Maximized) if full => {
            sys::window_action(&c.window, sel!(toggleFullScreen:));
            job.later = true;
        }
        Some(WindowShown::Normal) if zoomed => {
            sys::window_action(&c.window, sel!(performZoom:));
            job.later = true;
            job.unzoomed = true;
        }
        state => {
            // A window in full screen has the system's frame.
            if !full {
                set_frame(&c, &job);
            }
            // A new frame ends a zoom.
            let zoomed = sys::is_zoomed(&c.window);
            match state {
                Some(WindowShown::Maximized) if !zoomed => {
                    sys::window_action(&c.window, sel!(performZoom:));
                }
                Some(WindowShown::Fullscreen) if !full => {
                    sys::window_action(&c.window, sel!(toggleFullScreen:));
                }
                _ => {}
            }
        }
    }
    let (plugin, token) = (job.plugin.clone(), job.token);
    JOBS.with(|j| j.borrow_mut().push(job));
    after(rule::SETTLE, move || look(plugin, token));
}

/// Looks at the window of the call `token` of `plugin` again: the frame
/// that waited for the window to leave zoom or full screen, then the
/// answer once it is due.
fn look(plugin: String, token: u64) {
    let job = JOBS.with(|j| {
        let mut all = j.borrow_mut();
        let at = all
            .iter()
            .position(|x| x.token == token && x.plugin == plugin)?;
        Some(all.swap_remove(at))
    });
    let Some(mut job) = job else { return };
    let Some(c) = window::cell(job.key) else {
        return reply(&job.plugin, job.token, Err(WindowError::Gone));
    };
    if job.later {
        let out = out_of_full_screen(&c);
        let zoomed = sys::is_zoomed(&c.window);
        let still_zoomed = job.want.state == Some(WindowShown::Normal) && zoomed;
        if out && still_zoomed && !job.unzoomed {
            // Out of full screen and zoomed as before it: the zoom is ended
            // once, and the frame follows at a later look.
            job.unzoomed = true;
            sys::window_action(&c.window, sel!(performZoom:));
        }
        let left = out && !still_zoomed;
        if left {
            job.later = false;
            set_frame(&c, &job);
            if job.want.state == Some(WindowShown::Maximized) && !sys::is_zoomed(&c.window) {
                sys::window_action(&c.window, sel!(performZoom:));
            }
        }
    }
    let mut now = seen(&c);
    let waited = job.started.elapsed();
    if let Some(grid) = job.want.size
        && !job.later
        && !job.corrected
        && now.state == WindowShown::Normal
        && now
            .cells
            .is_some_and(|n| n != (u32::from(grid.0), u32::from(grid.1)))
    {
        job.corrected = true;
        let screens = controls::screens();
        let screen = current_screen(&c, &screens).map(|i| frame_of(screens[i].visible));
        resize(&c, grid, screen);
        // A new content size keeps the top edge, which moves the corner a
        // position names.
        set_corner(&c, &job);
        now = seen(&c);
    }
    let due = waited >= rule::DEADLINE || (!job.later && rule::settled(&job.want, &now, waited));
    if !due {
        JOBS.with(|j| j.borrow_mut().push(job));
        return after(rule::TICK, move || look(plugin, token));
    }
    let placed = rule::placed(&job.want, &now);
    let answer = if job.opened {
        match ids_of(job.key) {
            Some((window, pane)) => Ok(WindowAnswer::Opened {
                window,
                pane,
                placed,
            }),
            None => Err(WindowError::Gone),
        }
    } else {
        Ok(WindowAnswer::Placed(placed))
    };
    reply(&job.plugin, job.token, answer);
}

/// Sets the size (in cells), the screen and the position `job` asks for
/// on window `c`, which is not in full screen.
fn set_frame(c: &WinCell, job: &Job) {
    let want = &job.want;
    let screens = controls::screens();
    let frames: Vec<Frame> = screens.iter().map(|s| frame_of(s.visible)).collect();
    let named = want.monitor.as_deref().and_then(|m| {
        screens
            .iter()
            .position(|s| placement::connector(s.number) == m)
    });
    if job.resize
        && let Some(grid) = want.size
    {
        resize(
            c,
            grid,
            named
                .or_else(|| current_screen(c, &screens))
                .map(|i| frames[i]),
        );
    }
    set_corner(c, job);
}

/// Sets the position `job` asks for on window `c` at the size it has now:
/// the corner asked for, clamped into its screen, or the middle of a screen
/// named without a position.
fn set_corner(c: &WinCell, job: &Job) {
    let want = &job.want;
    let screens = controls::screens();
    let frames: Vec<Frame> = screens.iter().map(|s| frame_of(s.visible)).collect();
    let named = want.monitor.as_deref().and_then(|m| {
        screens
            .iter()
            .position(|s| placement::connector(s.number) == m)
    });
    let now = controls::window_frame(&c.window);
    let size = (now.size.width, now.size.height);
    let corner = match (rule::position_of(want), named) {
        (Some(at), _) => {
            let at = (f64::from(at.0), f64::from(at.1));
            rule::screen_for(at, size, &frames, named)
                .map(|i| rule::clamp_corner(at, size, frames[i]))
        }
        // Another screen without a position: centred there. A window on
        // that screen already stays where it is.
        (None, Some(i)) => {
            (current_screen(c, &screens) != Some(i)).then(|| rule::centred(size, frames[i]))
        }
        (None, None) => None,
    };
    if let Some((x, y)) = corner {
        controls::set_window_origin(&c.window, NSPoint::new(x, y));
    }
}

/// The index in `screens` of the screen window `c` is on.
fn current_screen(c: &WinCell, screens: &[controls::Screen]) -> Option<usize> {
    let on = controls::screen_of(&c.window)?;
    screens.iter().position(|s| s.number == on.number)
}

/// Makes window `c`'s content hold `grid` cells, by whole cells from what
/// it holds now, never past `screen` (a visible frame).
fn resize(c: &WinCell, grid: (u16, u16), screen: Option<Frame>) {
    let Some((id, _)) = ids_of(c.key) else { return };
    let Some(cells) = cells_of(id) else { return };
    let cell = {
        let Ok(s) = c.shell.try_borrow() else { return };
        let Some(t) = s.terminal() else { return };
        let g = t.geometry();
        (u32::from(g.cell_width), u32::from(g.cell_height))
    };
    let scale = crate::geometry::scale(sys::backing_scale(&c.window));
    let (vw, vh) = sys::view_size(&c.view);
    let surface = crate::geometry::surface(vw, vh, scale);
    let (pw, ph) = rule::grid_pixels((surface.width, surface.height), cells, cell, grid);
    let content = (
        crate::geometry::points(f64::from(pw), scale),
        crate::geometry::points(f64::from(ph), scale),
    );
    let frame = controls::window_frame(&c.window);
    let edges = (
        (frame.size.width - vw).max(0.0),
        (frame.size.height - vh).max(0.0),
    );
    let (w, h) = screen.map_or(content, |s| rule::content_within(content, edges, s));
    sys::set_content_size(&c.window, w, h);
}

// ------------------------------------------------------------ the test

/// Hands `call` to window `key` as the core hands a plugin's call to the
/// shell, under [`TEST_PLUGIN`]; the call's token, `None` when the window
/// did not take it. Main thread.
pub(crate) fn test_call(key: u64, call: WindowCall) -> Option<u64> {
    let token = NEXT_TEST_TOKEN.with(|n| {
        let t = n.get();
        n.set(t + 1);
        t
    });
    window::with_shell(key, |s| {
        s.with_terminal(|_, h| h.plugin_window_call(TEST_PLUGIN, token, call))
    })
    .flatten()
    .filter(|taken| *taken)
    .map(|_| token)
}

/// The answer of the test's call `token`, once it was given. Main thread.
pub(crate) fn test_answer(token: u64) -> Option<Answer> {
    KEPT.with(|k| {
        let mut all = k.borrow_mut();
        let at = all.iter().position(|(t, _)| *t == token)?;
        Some(all.swap_remove(at).1)
    })
}
