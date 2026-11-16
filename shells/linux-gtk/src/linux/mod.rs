//! GTK implementation. Module plan (work package L owns every file here):
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: the start-up sequence of renderer spec section 12 |
//! | `startup.rs` | GTK start-up rules of ADR 0109 (renderer, Vulkan, identity, icon) |
//! | `bridge.rs` | the seam to the core's startup API (config, pane, `TerminalWindow`) |
//! | `window.rs` | `GtkWindow`, `GtkGLArea` (`realize`, `render`, `resize`, `unrealize`), controllers, title, `Host` impl, clipboard, OSC 52 prompt |
//! | `content.rs` | what the window draws: `TerminalWindow` or the placeholder |
//! | `input.rs` | GDK key and pointer events to `InputEvent` |
//! | `keys.rs` | evdev to `PhysicalKey`, keysym to `NamedKey`, modifiers, repeat, scroll accumulation |
//! | `ime.rs` | `GtkIMMulticontext` pre-edit attributes |
//! | `waker.rs` | `Waker` on the default `MainContext` |
//! | `timing.rs` | startup stage times |
//! | `smoke.rs` | the window smoke-test driver (spec 13.5) |
//! | `sys.rs` | the only `unsafe`: GL loader, process environment |

use std::cell::RefCell;
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gtk4::glib;
use gtk4::prelude::*;
use hermitty_core::{ExitAfter, LaunchOptions};

mod bridge;
mod content;
mod ime;
mod input;
mod keys;
pub(crate) mod smoke;
mod startup;
mod sys;
mod timing;
mod waker;
mod window;

use content::{Content, INITIAL_LOGICAL_SIZE, InputLog, Placeholder};
use timing::Stages;
use window::{ExitWhen, Hooks, Outcome, Shell};

/// What to show and when to stop.
pub(crate) struct RunConfig {
    content: Box<dyn Content>,
    initial_size: (i32, i32),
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

    // The pane starts before GTK so the shell's startup overlaps toolkit
    // initialisation. Its wakes are queued on the default main context
    // until the main loop runs.
    let waker = Arc::new(waker::GlibWaker::new());
    let pending = bridge::spawn(&options, &injected, waker);
    stages.pty_spawned = Some(Instant::now());

    let (content, initial_size, pane_error) = match pending {
        Ok(p) => {
            let size = bridge::initial_size(&p);
            (bridge::content(p), size, None)
        }
        Err(e) => {
            eprintln!("{}: {e}", hermitty_brand::BINARY_NAME);
            let log: InputLog = Rc::new(RefCell::new(Vec::new()));
            let placeholder: Box<dyn Content> = Box::new(Placeholder::new(true, log));
            (placeholder, INITIAL_LOGICAL_SIZE, Some(e))
        }
    };
    let exit_when = match (options.exit_after, &pane_error) {
        (None, _) => ExitWhen::Closed,
        // Without a pane there will never be content: stop after the
        // first frame, and report failure below.
        (Some(_), Some(_)) | (Some(ExitAfter::FirstFrame), None) => ExitWhen::FirstFrame,
        (Some(ExitAfter::FirstContent), None) => ExitWhen::FirstContent,
    };
    let outcome = run_ui(RunConfig {
        content,
        initial_size,
        exit_when,
        hooks: Hooks::default(),
        stages,
    });
    if options.startup_trace.is_some() {
        hermitty_core::trace::finish();
        // Interim, until the core's trace writer records the marks: the
        // shell's own stage times on standard error.
        eprint!("{}", outcome.stages.summary());
    }
    if outcome.failure.is_some() || pane_error.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Initialises GTK, shows the window and runs the main loop until it
/// closes.
pub(crate) fn run_ui(config: RunConfig) -> Outcome {
    let RunConfig {
        content,
        initial_size,
        exit_when,
        hooks,
        mut stages,
    } = config;
    if let Err(e) = startup::init_gtk() {
        return Outcome {
            failure: Some(format!("cannot initialise GTK: {e}")),
            stages,
            gl: None,
        };
    }
    stages.toolkit_init = Some(Instant::now());
    hermitty_core::trace::mark("toolkit_init");

    let main_loop = glib::MainLoop::new(None, false);
    let shell = Shell::new(
        content,
        main_loop.clone(),
        initial_size,
        exit_when,
        hooks,
        stages,
    );
    shell.outcome.borrow_mut().stages.window_built = Some(Instant::now());
    shell.window.present();
    shell.outcome.borrow_mut().stages.window_presented = Some(Instant::now());
    main_loop.run();
    // Destroy the window while the GL context is still alive, so
    // `unrealize` can release the backend's objects.
    shell.window.destroy();
    while glib::MainContext::default().iteration(false) {}
    let outcome = std::mem::take(&mut *shell.outcome.borrow_mut());
    outcome
}
