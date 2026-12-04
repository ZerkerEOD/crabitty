//! The calls about windows a plugin makes (plugin API 1.2), as this
//! shell does them.
//!
//! The plugin host checked the capability, the limits and every argument
//! before a call arrives here. This file opens a window, changes the
//! state of one, and hands the rest to what the shell already has: the
//! restore of the last run's windows, the user's layouts (admitted as
//! from the command line), and the desktop's adapter.
//!
//! An answer names a part of a place only when it was seen to hold: the
//! state and the size as the toolkit shows them a moment after the
//! window is on screen, the workspace, monitor, floating state and
//! position only when the desktop's adapter said the window has them.
//! The adapter is never started for a plugin; it is asked only while it
//! runs for the user's own windows.
//!
//! Nothing here closes or hides a window or gives one the focus, and a
//! window that is on screen is not moved between workspaces or monitors.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crabitty_core::instance::{Birth, WindowRequest, window_birth};
use crabitty_core::launch::SessionWindow;
use crabitty_core::layout::{PaneId, WindowId};
use crabitty_core::plugins::PaneAccess as _;
use crabitty_core::plugins::windows::{
    Parts, PlaceSupport, WindowAnswer, WindowCall, WindowError, WindowShown, WindowWant,
};
use crabitty_core::window_registry::{WindowState, WorkspaceRecord};
use crabitty_core::window_restore::Place;
use crabitty_ipc::{ApplyLayout, LayoutOutcome, LayoutReport};
use crabitty_placement::{Caps, Desktop, DesktopKind, Done, Part, SetWhen};
use gtk4::glib;
use gtk4::prelude::*;

use super::app::App;
use super::window::Shell;
use super::{layouts, placement, restore};

/// How long after a window was shown or changed the toolkit is asked
/// what the window looks like now.
const SETTLE: Duration = Duration::from_millis(400);

/// How long the answer of an opened window waits for the adapter's word.
/// The plugin host waits five seconds for the whole call.
const ADAPTER_WAIT: Duration = Duration::from_secs(3);

/// A window opened for a plugin whose answer is not given yet.
struct Opening {
    plugin: String,
    token: u64,
    shell: Weak<Shell>,
    want: WindowWant,
}

/// The process's part of the plugins' window calls (one per [`App`]).
#[derive(Default)]
pub(crate) struct State {
    opening: RefCell<Vec<Opening>>,
}

type Answer = Result<WindowAnswer, WindowError>;

fn reply(app: &App, plugin: &str, token: u64, answer: Answer) {
    // The state is cloned first: the bridge is not called while the
    // instance is borrowed.
    let process = app.instance.borrow().process_state().clone();
    process.with_plugin_bridge(|b| b.window_reply(plugin, token, answer));
}

/// A call of `plugin`, from inside a call of the core: the work is done
/// from a fresh turn of the main loop. `false`: the call was not taken
/// (the process is ending), and the core answers it.
pub(crate) fn call(shell: &Rc<Shell>, plugin: &str, token: u64, call: WindowCall) -> bool {
    let Some(app) = shell.app() else {
        return false;
    };
    let weak = Rc::downgrade(&app);
    let plugin = plugin.to_owned();
    glib::idle_add_local_once(move || {
        if let Some(app) = weak.upgrade() {
            serve(&app, plugin, token, call);
        }
    });
    true
}

fn serve(app: &Rc<App>, plugin: String, token: u64, call: WindowCall) {
    match call {
        WindowCall::Open {
            profile,
            argv,
            session,
            cwd,
            want,
        } => {
            let new = NewWindow {
                profile,
                argv,
                session,
                cwd,
                want,
            };
            open(app, plugin, token, new);
        }
        WindowCall::Place { window, want } => place(app, plugin, token, window, &want),
        WindowCall::Support => {
            let support = support(placement::told(app).as_ref());
            reply(app, &plugin, token, Ok(WindowAnswer::Support(support)));
        }
        WindowCall::RestorePending => {
            let count = restore::pending(app);
            reply(app, &plugin, token, Ok(WindowAnswer::Count(count)));
        }
        WindowCall::Restore => {
            let count = restore::requested_by_plugin(app);
            reply(app, &plugin, token, Ok(WindowAnswer::Count(count)));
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
            // Why not is the user's to read, not a plugin's.
            let answer = layouts::text_for_plugin(app)
                .map(WindowAnswer::LayoutText)
                .ok_or_else(|| {
                    WindowError::Other("the open windows cannot be saved as a layout".into())
                });
            reply(app, &plugin, token, answer);
        }
    }
}

// ------------------------------------------------------------ a new window

const fn state_of(shown: WindowShown) -> WindowState {
    match shown {
        WindowShown::Normal => WindowState::Normal,
        WindowShown::Maximized => WindowState::Maximized,
        WindowShown::Fullscreen => WindowState::Fullscreen,
    }
}

/// The number of the workspace named `name`: a whole number from 1,
/// written the one way a layout file writes it. Any other name is a
/// workspace's name.
fn workspace_number(name: &str) -> Option<i32> {
    let number: i32 = name.parse().ok()?;
    (number >= 1 && number.to_string() == name).then_some(number)
}

/// What the desktop's adapter is asked for a new window. A session's
/// window is left where the desktop puts it; a monitor that is not there
/// is not asked for; a position is asked only for a window that floats.
fn place_of(want: &WindowWant, session: bool, monitors: &[String]) -> Place {
    if session {
        return Place::default();
    }
    let floating = want.floating == Some(true);
    Place {
        workspace: want.workspace.clone().map(|name| WorkspaceRecord {
            number: workspace_number(&name),
            name,
        }),
        monitor: want.monitor.clone().filter(|m| monitors.contains(m)),
        floating,
        position: want.position.filter(|_| floating),
        pixel_size: None,
        maximized: false,
    }
}

/// A window a plugin asks for.
struct NewWindow {
    profile: Option<String>,
    argv: Vec<String>,
    session: Option<String>,
    cwd: Option<PathBuf>,
    want: WindowWant,
}

fn open(app: &Rc<App>, plugin: String, token: u64, new: NewWindow) {
    let NewWindow {
        profile,
        argv,
        session,
        cwd,
        want,
    } = new;
    let of_session = session.is_some();
    // A session of this computer's daemon that exists: never another host,
    // never tmux, never a new session. Without one, the window is decided
    // as every window a plugin asks for (`Birth::Plugin`): a new session
    // while new windows are kept running, unless it runs a command.
    let session = match session {
        Some(name) => Some(SessionWindow {
            session: Some(name),
            ..SessionWindow::default()
        }),
        None => app.config_in_force().and_then(|config| {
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
    // The shell's own sentence about a window that did not open can name
    // a profile, a folder or a session: a plugin hears only that it did
    // not open.
    let Ok(shell) = app.build_window(&request, want.size) else {
        let why = WindowError::Other("the window could not be opened".into());
        return reply(app, &plugin, token, Err(why));
    };
    let (_, monitors) = placement::here();
    let place = place_of(&want, of_session, &monitors);
    if let Some(shown) = want.state {
        restore::set_state(&shell, state_of(shown), place.monitor.as_deref());
    }
    let asked = placement::want_of_plugin(app, &shell, place);
    shell.mark_mapped_on_map();
    shell.present_with(None);
    app.plugin_windows.opening.borrow_mut().push(Opening {
        plugin,
        token,
        shell: Rc::downgrade(&shell),
        want,
    });
    let weak = Rc::downgrade(app);
    let wait = if asked { ADAPTER_WAIT } else { SETTLE };
    glib::timeout_add_local_once(wait, move || {
        if let Some(app) = weak.upgrade() {
            settle(&app, token, Parts(0));
        }
    });
}

/// The parts the adapter says a window has: a part it did not ask the
/// desktop for, or that failed, does not count. The size the adapter
/// sets is in pixels and is never the size in cells a plugin asks for.
fn confirmed(workspace: Part, monitor: Part, floating: Part, position: Part) -> Parts {
    let has = |part: Part| part == Part::Applied;
    Parts(0)
        .with(Parts::WORKSPACE, has(workspace))
        .with(Parts::MONITOR, has(monitor))
        .with(Parts::FLOATING, has(floating))
        .with(Parts::POSITION, has(position))
}

/// The desktop's adapter said what became of the place of a window a
/// plugin opened; `None`: it gave the window no place. The answer is
/// given from a fresh turn of the main loop, a moment later, when the
/// toolkit knows the window's state and size.
pub(crate) fn placed(app: &Rc<App>, shell: &Rc<Shell>, done: Option<&Done>) {
    let token = app
        .plugin_windows
        .opening
        .borrow()
        .iter()
        .find(|o| std::ptr::eq(Rc::as_ptr(shell), o.shell.as_ptr()))
        .map(|o| o.token);
    let Some(token) = token else { return };
    let said = done.map_or(Parts(0), |d| {
        confirmed(d.workspace, d.monitor, d.floating, d.position)
    });
    let weak = Rc::downgrade(app);
    glib::timeout_add_local_once(SETTLE, move || {
        if let Some(app) = weak.upgrade() {
            settle(&app, token, said);
        }
    });
}

/// How the toolkit shows the window now.
fn shown(shell: &Shell) -> WindowShown {
    if shell.window.is_fullscreen() {
        WindowShown::Fullscreen
    } else if shell.window.is_maximized() {
        WindowShown::Maximized
    } else {
        WindowShown::Normal
    }
}

/// The columns and rows of a window as plugins see them.
fn cells(app: &App, window: WindowId) -> Option<(u32, u32)> {
    let panes = app.instance.borrow().process_state().plugin_panes();
    panes
        .windows()
        .iter()
        .find(|w| w.id == window)
        .map(|w| (w.columns, w.rows))
}

/// Gives the answer of the opened window `token`, once: `said` is what
/// the adapter confirmed; the state and the size are looked at now.
fn settle(app: &Rc<App>, token: u64, said: Parts) {
    let opening = {
        let mut all = app.plugin_windows.opening.borrow_mut();
        let Some(at) = all.iter().position(|o| o.token == token) else {
            return;
        };
        all.swap_remove(at)
    };
    let found = opening.shell.upgrade().and_then(|shell| {
        let window = shell.window_id()?;
        let pane: PaneId =
            shell.with_term(|t, _| t.pane_ids().first().copied().unwrap_or(t.focused_pane()))?;
        Some((shell, window, pane))
    });
    let Some((shell, window, pane)) = found else {
        return reply(app, &opening.plugin, token, Err(WindowError::Gone));
    };
    let want = &opening.want;
    let size = want.size.map(|(c, r)| (u32::from(c), u32::from(r)));
    let placed = Parts(said.0 & want.asked().0)
        .with(Parts::STATE, want.state.is_some_and(|s| s == shown(&shell)))
        .with(Parts::SIZE, size.is_some() && size == cells(app, window));
    let answer = WindowAnswer::Opened {
        window,
        pane,
        placed,
    };
    reply(app, &opening.plugin, token, Ok(answer));
}

// ------------------------------------------------- a window on screen

/// Changes the state of a window that is on screen and answers whether
/// the toolkit shows it so a moment later. Nothing else of a place is
/// done for a window that is on screen.
fn place(app: &Rc<App>, plugin: String, token: u64, window: WindowId, want: &WindowWant) {
    let Some(shell) = app.shell_of(window) else {
        return reply(app, &plugin, token, Err(WindowError::Gone));
    };
    let Some(state) = want.state else {
        return reply(app, &plugin, token, Ok(WindowAnswer::Placed(Parts(0))));
    };
    let w = &shell.window;
    match state {
        WindowShown::Normal => {
            if w.is_fullscreen() {
                w.unfullscreen();
            }
            if w.is_maximized() {
                w.unmaximize();
            }
        }
        WindowShown::Maximized => {
            if w.is_fullscreen() {
                w.unfullscreen();
            }
            w.maximize();
        }
        WindowShown::Fullscreen => w.fullscreen(),
    }
    let weak = Rc::downgrade(app);
    let shell = Rc::downgrade(&shell);
    glib::timeout_add_local_once(SETTLE, move || {
        let Some(app) = weak.upgrade() else { return };
        let answer = match shell.upgrade() {
            Some(shell) => Ok(WindowAnswer::Placed(
                Parts(0).with(Parts::STATE, shown(&shell) == state),
            )),
            None => Err(WindowError::Gone),
        };
        reply(&app, &plugin, token, answer);
    });
}

// ------------------------------------------------------------ the desktop

/// The desktop's name for a plugin.
fn desktop_name(desktop: &Desktop) -> String {
    match desktop.kind {
        DesktopKind::Hyprland => "Hyprland".to_owned(),
        DesktopKind::Sway => "sway".to_owned(),
        DesktopKind::I3 => "i3".to_owned(),
        DesktopKind::X11 => "X11".to_owned(),
        DesktopKind::Kde => "KDE".to_owned(),
        DesktopKind::Gnome => "GNOME".to_owned(),
        DesktopKind::Other => desktop.name.clone().unwrap_or_default(),
    }
}

/// What a plugin can do with windows here. `told`: the desktop and what
/// its adapter can do, while the adapter runs.
fn support(told: Option<&(Desktop, Caps)>) -> PlaceSupport {
    // What the toolkit does by itself.
    let own = Parts(Parts::STATE | Parts::SIZE);
    let Some((desktop, caps)) = told else {
        return PlaceSupport {
            desktop: String::new(),
            read: own.with(Parts::MONITOR, true),
            before_show: own,
            after_show: Parts(Parts::STATE),
            note: "Here a new window gets its size and can open maximized or full screen. Its \
                   workspace, monitor and position are left to the desktop."
                .to_owned(),
        };
    };
    let sets = |cap: crabitty_placement::Cap| cap.set != SetWhen::No;
    PlaceSupport {
        desktop: desktop_name(desktop),
        read: own
            .with(Parts::MONITOR, true)
            .with(Parts::WORKSPACE, caps.workspace.read),
        before_show: own
            .with(Parts::WORKSPACE, sets(caps.workspace))
            .with(Parts::MONITOR, sets(caps.monitor))
            .with(Parts::FLOATING, sets(caps.floating))
            .with(Parts::POSITION, sets(caps.position)),
        after_show: Parts(Parts::STATE),
        note: "A window that is already on screen can only be made maximized, full screen or \
               normal. Its workspace, monitor and position are set when it opens."
            .to_owned(),
    }
}

// ------------------------------------------------------------- a layout

/// What a plugin hears of an applied layout: how many windows opened,
/// or that it did not open. The report's own sentences and the lines of
/// the file's errors are the user's (they can name sessions, programs
/// and folders): a plugin does not hear them.
fn layout_answer(report: &LayoutReport) -> Answer {
    match report.outcome {
        // Done: every window of the layout opened.
        LayoutOutcome::Done => Ok(WindowAnswer::Count(
            u32::try_from(report.windows.len()).unwrap_or(u32::MAX),
        )),
        LayoutOutcome::Errors => Err(WindowError::Invalid(
            "the layout file has errors".to_owned(),
        )),
        LayoutOutcome::Refused => Err(WindowError::Other("the layout was not opened".to_owned())),
        LayoutOutcome::Failed => Err(WindowError::Other(
            "a window of the layout could not be opened".to_owned(),
        )),
    }
}

/// The answer of a layout a plugin asked for.
pub(crate) fn layout_applied(app: &Rc<App>, plugin: &str, token: u64, report: &LayoutReport) {
    reply(app, plugin, token, layout_answer(report));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_ipc::LayoutWindowReport;

    #[test]
    fn a_part_is_confirmed_only_when_the_adapter_says_the_window_has_it() {
        let all = confirmed(Part::Applied, Part::Applied, Part::Applied, Part::Applied);
        assert_eq!(
            all,
            Parts(Parts::WORKSPACE | Parts::MONITOR | Parts::FLOATING | Parts::POSITION)
        );
        let some = confirmed(Part::Applied, Part::NotAsked, Part::Failed, Part::NotAsked);
        assert_eq!(some, Parts(Parts::WORKSPACE));
        let none = confirmed(Part::Failed, Part::Failed, Part::NotAsked, Part::NotAsked);
        assert_eq!(none, Parts(0));
    }

    #[test]
    fn a_new_window_is_asked_for_what_the_plugin_named_and_no_more() {
        let monitors = ["DP-1".to_owned()];
        let want = WindowWant {
            workspace: Some("3".to_owned()),
            monitor: Some("HDMI-A-1".to_owned()),
            position: Some((10, 20)),
            ..WindowWant::default()
        };
        let place = place_of(&want, false, &monitors);
        assert_eq!(
            place.workspace,
            Some(WorkspaceRecord {
                name: "3".to_owned(),
                number: Some(3),
            })
        );
        // A monitor that is not connected, and the position of a window
        // that does not float, are not asked for.
        assert_eq!(place.monitor, None);
        assert_eq!(place.position, None);
        assert!(!place.floating);
        let floats = WindowWant {
            workspace: Some("web".to_owned()),
            monitor: Some("DP-1".to_owned()),
            floating: Some(true),
            position: Some((10, 20)),
            ..WindowWant::default()
        };
        let place = place_of(&floats, false, &monitors);
        assert_eq!(place.workspace.as_ref().and_then(|w| w.number), None);
        assert_eq!(place.monitor.as_deref(), Some("DP-1"));
        assert!(place.floating);
        assert_eq!(place.position, Some((10, 20)));
        // Tiling is never asked for, and a session's window gets no place.
        let tiled = WindowWant {
            floating: Some(false),
            ..WindowWant::default()
        };
        assert_eq!(place_of(&tiled, false, &monitors), Place::default());
        assert_eq!(place_of(&floats, true, &monitors), Place::default());
        assert_eq!(workspace_number("03"), None);
        assert_eq!(workspace_number("0"), None);
        assert_eq!(workspace_number("-1"), None);
    }

    #[test]
    fn a_window_on_screen_can_only_change_its_state() {
        let without = support(None);
        assert_eq!(without.after_show, Parts(Parts::STATE));
        assert_eq!(without.before_show, Parts(Parts::STATE | Parts::SIZE));
        assert!(!without.read.has(Parts::WORKSPACE));
        assert!(without.desktop.is_empty());
        assert!(!without.note.is_empty());
        let desktop = Desktop {
            kind: DesktopKind::Hyprland,
            version: None,
            name: None,
            wayland: true,
            limit: None,
        };
        let with = support(Some(&(desktop, Caps::hyprland())));
        assert_eq!(with.desktop, "Hyprland");
        assert_eq!(with.after_show, Parts(Parts::STATE));
        assert_eq!(with.before_show, Parts(Parts::ALL));
        assert!(with.read.has(Parts::WORKSPACE) && with.read.has(Parts::MONITOR));
        // The toolkit alone moves no window to a workspace.
        let other = Desktop {
            kind: DesktopKind::Other,
            version: None,
            name: Some("Example".to_owned()),
            wayland: true,
            limit: None,
        };
        let plain = support(Some(&(other, Caps::toolkit())));
        assert_eq!(plain.desktop, "Example");
        assert_eq!(plain.before_show, Parts(Parts::STATE | Parts::SIZE));
    }

    #[test]
    fn a_plugin_hears_how_many_windows_of_a_layout_opened_or_why_none() {
        let done = LayoutReport {
            outcome: LayoutOutcome::Done,
            windows: vec![LayoutWindowReport::default(), LayoutWindowReport::default()],
            ..LayoutReport::default()
        };
        assert_eq!(layout_answer(&done), Ok(WindowAnswer::Count(2)));
        let failed = LayoutReport {
            outcome: LayoutOutcome::Failed,
            message: "The session work exists already.".to_owned(),
            windows: vec![LayoutWindowReport::default()],
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&failed),
            Err(WindowError::Other(
                "a window of the layout could not be opened".to_owned()
            ))
        );
        let refused = LayoutReport {
            outcome: LayoutOutcome::Refused,
            message: "Another layout is being opened.".to_owned(),
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&refused),
            Err(WindowError::Other("the layout was not opened".to_owned()))
        );
        let errors = LayoutReport {
            outcome: LayoutOutcome::Errors,
            details: vec!["line 3: a secret path".to_owned()],
            ..LayoutReport::default()
        };
        assert_eq!(
            layout_answer(&errors),
            Err(WindowError::Invalid(
                "the layout file has errors".to_owned()
            ))
        );
    }
}
