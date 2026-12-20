//! GTK implementation. Module plan:
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: the start-up sequence of renderer spec section 12 |
//! | `startup.rs` | GTK start-up rules of ADR 0109 (renderer, Vulkan, identity, icon) |
//! | `bridge.rs` | the core's startup API: config, pane, fonts, `TerminalWindow` |
//! | `app.rs` | the process: windows, `Instance`, reload fan-out, single-instance server, notifications |
//! | `window.rs` | `GtkWindow`, `GtkGLArea` (`realize`, `render`, `unrealize`), controllers, title, `Host` impl, clipboard, prompts, menus |
//! | `chrome.rs` | drawn caption decision (daily-driver spec 4.6), edge and state mappings |
//! | `menu.rs` | `GtkPopoverMenu` models from the core's `MenuItem`s |
//! | `tab_drag.rs` | a tab dragged between windows: GTK's drag and drop of a value only this process has |
//! | `notify.rs` | desktop notifications over D-Bus (GIO), portal under Flatpak |
//! | `placement.rs` | where a window is on the desktop: its monitor, and the desktop's adapter on a thread of its own |
//! | `portal.rs` | the settings portal's colour scheme (light/dark) |
//! | `appearance.rs` | `window.style`, `window.opacity` and `window.blur` |
//! | `settings_ui.rs` | the settings window, generated from the core's settings model |
//! | `plugin_panel.rs` | plugin panels (text, list, form) from the core's `PanelModel` |
//! | `plugin_dialogs.rs` | the plugin file chooser and the install and first-use consent dialogs |
//! | `plugins_page.rs` | installed plugins on the settings window's Plugins page |
//! | `about.rs` | the About window |
//! | `help.rs` | the help window: the key sheet and the short pages |
//! | `close_dialog.rs` | the question before a window closes: Detach, Close, Cancel and a tick box |
//! | `window_style.rs` | one style sheet for the settings window, plugin panels, dialogs, About and menus: theme colours, solid or glass |
//! | `theme_chooser.rs` | the theme chooser window: the list, the sample, dark and light |
//! | `input.rs` | GDK key and pointer events to `InputEvent` |
//! | `keys.rs` | evdev to `PhysicalKey`, keysym to `NamedKey`, modifiers, repeat, scroll accumulation |
//! | `ime.rs` | `GtkIMMulticontext` pre-edit attributes |
//! | `waker.rs` | `Waker` on the default `MainContext` |
//! | `timing.rs` | startup stage times (smoke-test report) |
//! | `smoke.rs` | the window smoke-test driver (spec 13.5) |
//! | `sys.rs` | the only `unsafe`: GL loader, process environment, one GDK Wayland query |

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use crabitty_core::{ExitAfter, LaunchOptions};
use gtk4::glib;
use gtk4::prelude::*;

mod about;
pub(crate) mod app;
mod appearance;
mod bridge;
mod chrome;
mod close_dialog;
mod help;
mod ime;
mod input;
mod kept_text;
mod keys;
mod layouts;
mod menu;
mod notify;
mod offer_bar;
mod placement;
mod plugin_dialogs;
mod plugin_panel;
mod plugin_windows;
mod plugins_page;
mod portal;
mod project;
mod restore;
mod settings_ui;
pub(crate) mod smoke;
pub(crate) mod startup;
mod sys;
mod tab_drag;
mod theme_chooser;
mod timing;
mod waker;
mod window;
pub(crate) mod window_style;

use app::{App, AppHooks};
use bridge::Prepared;
use timing::Stages;
use window::{ExitWhen, Hooks, Outcome};

/// What to show and when to stop.
pub(crate) struct RunConfig {
    prepared: Prepared,
    exit_when: ExitWhen,
    hooks: Hooks,
    app_hooks: AppHooks,
    stages: Stages,
    /// The launch's options: new windows of this process use its config
    /// file and `-o` overrides.
    options: LaunchOptions,
    injected: Vec<OsString>,
    waker: Arc<waker::GlibWaker>,
    /// The single-instance endpoint, bound before the toolkit started;
    /// served after the first frame.
    listener: Option<crabitty_ipc::Listener>,
    /// What this start does about the windows of an earlier run.
    restore: restore::Start,
}

/// The start-up sequence (spec 12). Must be called on the main thread
/// before the process has started any other thread (the listener's
/// accept thread starts only after the first frame).
pub(crate) fn run(options: LaunchOptions, listener: Option<crabitty_ipc::Listener>) -> ExitCode {
    let mut stages = Stages::start();
    // Rule 1: before any thread exists.
    let injected: Vec<OsString> = startup::apply_env_rules();
    startup::set_identity();

    // The pane starts before GTK so the program's startup overlaps toolkit
    // initialisation. Its wakes are queued on the default main context
    // until the main loop runs.
    let waker = Arc::new(waker::GlibWaker::new());
    let startup = crabitty_core::Startup::load(&options);
    // A start that brings the windows of the last run back without a
    // question reads their records here, before any program is started;
    // every other start leaves them alone until its first frame.
    let restore = restore::Start::decide(&options, &startup.config);
    let prepared = if restore.first.is_some() || options.layout.is_some() {
        // The first window is one of those windows, or the start opens
        // a layout file and keeps it hidden: it starts nothing by itself.
        bridge::prepare_blank(startup, waker.clone())
    } else {
        bridge::prepare_from(startup, &options, &injected, waker.clone())
    };
    stages.pty_spawned = Some(Instant::now());
    let spawn_failed = prepared.spawn_error.is_some();

    let exit_when = match options.exit_after {
        None => ExitWhen::Closed,
        Some(ExitAfter::FirstFrame) => ExitWhen::FirstFrame,
        Some(ExitAfter::FirstContent) => ExitWhen::FirstContent,
    };
    let outcome = run_ui(RunConfig {
        prepared,
        exit_when,
        hooks: Hooks::default(),
        app_hooks: AppHooks::default(),
        stages,
        options,
        injected,
        waker,
        listener,
        restore,
    });
    if let Some(status) = layouts::start_exit() {
        // The start was to open a layout and no window of it opened.
        return ExitCode::from(status);
    }
    if outcome.failure.is_some()
        || spawn_failed
        || (exit_when != ExitWhen::Closed && !outcome.reached)
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Initialises GTK, builds and shows the first window and runs the main
/// loop until the last window closes. Returns the first window's outcome.
pub(crate) fn run_ui(config: RunConfig) -> Outcome {
    let RunConfig {
        prepared,
        exit_when,
        hooks,
        app_hooks,
        mut stages,
        options,
        injected,
        waker,
        listener,
        mut restore,
    } = config;
    if let Err(e) = startup::init_gtk() {
        let failure = format!("cannot initialise GTK: {e}");
        eprintln!("{}: {failure}", crabitty_brand::BINARY_NAME);
        return Outcome {
            failure: Some(failure),
            stages,
            ..Outcome::default()
        };
    }
    stages.toolkit_init = Some(Instant::now());
    crabitty_core::trace::mark("toolkit_init");

    let Some(display) = gtk4::gdk::Display::default() else {
        return Outcome {
            failure: Some("no display".into()),
            stages,
            ..Outcome::default()
        };
    };
    let session = prepared.session.clone();
    // A first window that comes back opens with its recorded size.
    let first = restore.first.take();
    let (grid, tabs) = first.as_ref().map_or((None, 1), |record| {
        restore::first_size(record, &prepared.startup.config)
    });
    let (term, size) = match bridge::build_sized(prepared, &display, grid, tabs) {
        Ok(t) => t,
        Err(e) => {
            let failure = format!("cannot load the font: {e}");
            eprintln!("{}: {failure}", crabitty_brand::BINARY_NAME);
            return Outcome {
                failure: Some(failure),
                stages,
                ..Outcome::default()
            };
        }
    };
    stages.fonts_ready = Some(Instant::now());

    let main_loop = glib::MainLoop::new(None, false);
    let app = App::new(main_loop.clone(), waker, injected, options, listener);
    *app.hooks.borrow_mut() = app_hooks;
    let shell = app.add_window(term, size, exit_when, hooks, stages);
    if let Some(request) = &session {
        // A session window (`--session`, a persistent profile): bound
        // through the connector; it returns at once (remote-sessions 10).
        shell.with_term(|t, host| t.open_session_window(host, request));
    }
    // Its tabs, and maximised or full screen, before it is shown.
    let shown = restore::started(&app, restore, &shell, first.as_ref());
    shell.outcome.borrow_mut().stages.window_built = Some(Instant::now());
    // A start that opens a layout file shows that file's windows.
    if layouts::started(&app, &shell) {
        shown.as_ref().unwrap_or(&shell).window.present();
    }
    // The first window of an ordinary start, when no restore claims it,
    // may be offered a project's layout file after its first frame; so may
    // a window that is a session only because new windows are kept running.
    if shown.is_none()
        && first.is_none()
        && session.as_ref().is_none_or(project::offered_for)
        && project::ordinary_start(&app.base)
        && !app.restore.claims_start()
    {
        project::mark(&app, &shell);
    }
    shell.outcome.borrow_mut().stages.window_presented = Some(Instant::now());
    main_loop.run();
    restore::stop(&app);
    project::stop(&app);
    // Destroy the windows while their GL contexts are still alive, so
    // `unrealize` can release the backends' objects.
    for s in app.shells() {
        s.window.destroy();
    }
    shell.window.destroy();
    app.shutdown();
    while glib::MainContext::default().iteration(false) {}
    std::mem::take(&mut *shell.outcome.borrow_mut())
}

/// The clipboard's text, read from any thread through the main loop (a
/// plugin's `clipboard.read` runs on its worker, after the host's
/// first-use prompt). `Err` when there is no display or nothing answers
/// within `timeout`; an empty or non-text clipboard is `Ok("")`.
pub(crate) fn clipboard_read_blocking(timeout: std::time::Duration) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    glib::MainContext::default().invoke(move || {
        let Some(display) = gtk4::gdk::Display::default() else {
            let _ = tx.send(Err("no display".into()));
            return;
        };
        display
            .clipboard()
            .read_text_async(None::<&gtk4::gio::Cancellable>, move |r| {
                let _ = tx.send(
                    r.map(|t| t.map(|s| s.to_string()).unwrap_or_default())
                        .map_err(|e| e.to_string()),
                );
            });
    });
    rx.recv_timeout(timeout)
        .map_err(|_| "the clipboard did not answer".to_owned())?
}
