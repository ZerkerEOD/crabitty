//! GTK implementation. Module plan:
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: the start-up sequence of renderer spec section 12 |
//! | `startup.rs` | GTK start-up rules of ADR 0109 (renderer, Vulkan, identity, icon) |
//! | `bridge.rs` | the core's startup API: config, pane, fonts, `TerminalWindow` |
//! | `window.rs` | `GtkWindow`, `GtkGLArea` (`realize`, `render`, `unrealize`), controllers, title, `Host` impl, clipboard, OSC 52 prompt |
//! | `input.rs` | GDK key and pointer events to `InputEvent` |
//! | `keys.rs` | evdev to `PhysicalKey`, keysym to `NamedKey`, modifiers, repeat, scroll accumulation |
//! | `ime.rs` | `GtkIMMulticontext` pre-edit attributes |
//! | `waker.rs` | `Waker` on the default `MainContext` |
//! | `timing.rs` | startup stage times (smoke-test report) |
//! | `smoke.rs` | the window smoke-test driver (spec 13.5) |
//! | `sys.rs` | the only `unsafe`: GL loader, process environment |

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use gtk4::glib;
use gtk4::prelude::*;
use hermitty_core::{ExitAfter, LaunchOptions};

mod bridge;
mod ime;
mod input;
mod keys;
pub(crate) mod smoke;
pub(crate) mod startup;
mod sys;
mod timing;
mod waker;
mod window;

use bridge::Prepared;
use timing::Stages;
use window::{ExitWhen, Hooks, Outcome, Shell};

/// What to show and when to stop.
pub(crate) struct RunConfig {
    prepared: Prepared,
    exit_when: ExitWhen,
    hooks: Hooks,
    stages: Stages,
}

/// The start-up sequence (spec 12). Must be called on the main thread
/// before the process has started any other thread.
pub(crate) fn run(options: LaunchOptions) -> ExitCode {
    let mut stages = Stages::start();
    // Rule 1: before any thread exists.
    let injected: Vec<OsString> = startup::apply_env_rules();
    startup::set_identity();

    // The pane starts before GTK so the program's startup overlaps toolkit
    // initialisation. Its wakes are queued on the default main context
    // until the main loop runs.
    let waker = Arc::new(waker::GlibWaker::new());
    let prepared = bridge::prepare(&options, &injected, waker);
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
        stages,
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

/// Initialises GTK, builds and shows the window and runs the main loop
/// until it closes.
pub(crate) fn run_ui(config: RunConfig) -> Outcome {
    let RunConfig {
        prepared,
        exit_when,
        hooks,
        mut stages,
    } = config;
    if let Err(e) = startup::init_gtk() {
        let failure = format!("cannot initialise GTK: {e}");
        eprintln!("{}: {failure}", hermitty_brand::BINARY_NAME);
        return Outcome {
            failure: Some(failure),
            stages,
            ..Outcome::default()
        };
    }
    stages.toolkit_init = Some(Instant::now());
    hermitty_core::trace::mark("toolkit_init");

    let Some(display) = gtk4::gdk::Display::default() else {
        return Outcome {
            failure: Some("no display".into()),
            stages,
            ..Outcome::default()
        };
    };
    let (term, size) = match bridge::build(prepared, bridge::initial_scale(&display)) {
        Ok(t) => t,
        Err(e) => {
            let failure = format!("cannot load the font: {e}");
            eprintln!("{}: {failure}", hermitty_brand::BINARY_NAME);
            return Outcome {
                failure: Some(failure),
                stages,
                ..Outcome::default()
            };
        }
    };
    stages.fonts_ready = Some(Instant::now());

    let main_loop = glib::MainLoop::new(None, false);
    let shell = Shell::new(term, main_loop.clone(), size, exit_when, hooks, stages);
    shell.outcome.borrow_mut().stages.window_built = Some(Instant::now());
    shell.window.present();
    shell.outcome.borrow_mut().stages.window_presented = Some(Instant::now());
    main_loop.run();
    // Destroy the window while the GL context is still alive, so
    // `unrealize` can release the backend's objects.
    shell.window.destroy();
    while glib::MainContext::default().iteration(false) {}
    std::mem::take(&mut *shell.outcome.borrow_mut())
}
