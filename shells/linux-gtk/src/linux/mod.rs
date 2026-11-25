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
//! | `notify.rs` | desktop notifications over D-Bus (GIO), portal under Flatpak |
//! | `portal.rs` | the settings portal's colour scheme (light/dark) |
//! | `appearance.rs` | `window.style`, `window.opacity` and `window.blur` |
//! | `settings_ui.rs` | the settings window, generated from the core's settings model |
//! | `plugin_panel.rs` | plugin panels (text, list, form) from the core's `PanelModel` |
//! | `plugin_dialogs.rs` | the plugin file chooser and the install and first-use consent dialogs |
//! | `plugins_page.rs` | installed plugins on the settings window's Plugins page |
//! | `about.rs` | the About window |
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
mod ime;
mod input;
mod keys;
mod menu;
mod notify;
mod plugin_dialogs;
mod plugin_panel;
mod plugins_page;
mod portal;
mod settings_ui;
pub(crate) mod smoke;
pub(crate) mod startup;
mod sys;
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
    let prepared = bridge::prepare(&options, &injected, waker.clone());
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
    });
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
    let (term, size) = match bridge::build(prepared, &display) {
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
    shell.outcome.borrow_mut().stages.window_built = Some(Instant::now());
    shell.window.present();
    shell.outcome.borrow_mut().stages.window_presented = Some(Instant::now());
    main_loop.run();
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
