//! The AppKit layer.
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run_with_instance`: the start-up order of renderer spec 12, the first window, the event loop |
//! | `app.rs` | the process: windows, `Instance`, the single-instance server, the menu bar's commands, About, quitting |
//! | `window.rs` | a terminal window: `Host`, drawing, input, pasteboard, questions, closing |
//! | `view.rs` | the classes defined in the Objective-C runtime: the view (text input client), the window and application delegates |
//! | `menu.rs` | the menu bar and context menus |
//! | `sys.rs` | the AppKit, Foundation and CoreGraphics messages not part of a defined class |
//! | `testing.rs` | what the end-to-end test of the app drives (never called by the app) |
//! | `scripted.rs` | the answers a test sets for alerts and menus, and what they showed (nothing set in the app) |
//! | `controls.rs` | the controls of the windows that are not terminals, and their one action target |
//! | `look.rs` | glass and see-through terminal windows |
//! | `meta.rs` | "Option as Meta" |
//! | `settings.rs` | the settings window |
//! | `themes.rs` | the theme chooser |
//! | `help.rs` | the help window: the key sheet and the short pages |
//! | `offer.rs` | the bar that offers something over a terminal |
//! | `place.rs` | a window's size and place: restored windows, the record |
//! | `layouts.rs` | layout files: apply and save |
//! | `project.rs` | a project's layout file, offered in a bar |
//! | `plugin_windows.rs` | the plugins' calls about windows: opening, placing, restoring, layouts |
//! | `tab_drag.rs` | a tab dragged between windows: the dragging session, the views' drops, how it ended |
//!
//! `unsafe` is allowed in this module tree only: every Objective-C message
//! is `unsafe` to send, and each block says which declaration it follows.
//! Platform-independent logic lives in the crate root modules so it is
//! unit-tested on Linux.

#![allow(unsafe_code)]

use std::process::ExitCode;

use crabitty_core::{LaunchOptions, Startup, trace};
use crabitty_render_wgpu::{GpuContext, GpuOptions};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

mod app;
mod controls;
mod form;
mod help;
mod layouts;
mod look;
mod menu;
mod meta;
mod notice;
pub(crate) mod notify;
mod offer;
pub(crate) mod pages;
pub(crate) mod pages_testing;
mod place;
mod plugin_dialogs;
mod plugin_panel;
mod plugin_windows;
pub(crate) mod plugins;
pub(crate) mod plugins_page;
mod project;
mod restore;
pub(crate) mod scripted;
mod settings;
mod sys;
mod tab_drag;
pub(crate) mod testing;
pub(crate) mod testing_plugin_windows;
pub(crate) mod testing_windows;
mod themes;
mod view;
mod window;

/// Reports a start-up failure on standard error.
fn fail(what: &str, err: impl std::fmt::Display) -> ExitCode {
    eprintln!("{}: {what}: {err}", crabitty_brand::BINARY_NAME);
    trace::finish();
    ExitCode::FAILURE
}

/// [`fail`] once the application exists: also an alert, which a person who
/// started the app from the Finder sees (not with `--exit-after`).
fn fail_shown(options: &LaunchOptions, what: &str, err: impl std::fmt::Display) -> ExitCode {
    let why = err.to_string();
    if options.exit_after.is_none() {
        notice::startup_failure(what, &why);
    }
    fail(what, why)
}

/// The device: the default adapter, else the system's software one.
fn gpu_context() -> Result<GpuContext, String> {
    match GpuContext::create(GpuOptions::default()) {
        Ok(c) => Ok(c),
        Err(first) => GpuContext::create(GpuOptions {
            low_power: true,
            force_fallback_adapter: true,
        })
        .map_err(|second| format!("{first}; software adapter: {second}")),
    }
}

pub(crate) fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        return fail("cannot start", "the window app must run on the main thread");
    };
    // The device in parallel with everything else (ADR 0102).
    let gpu = std::thread::Builder::new()
        .name("gpu-init".into())
        .spawn(|| {
            let r = gpu_context();
            trace::mark("gpu_context_ready");
            r
        });
    // The configuration, then the first pane, before any window exists
    // (spec 12). A window that is a session spawns nothing here.
    let key = app::next_key();
    let waker = window::MacWaker::new(key);
    let startup = Startup::load(&options);
    // Restore: what this start does with the windows of earlier runs is
    // decided now, done after the first frame. A start that restores
    // without a question may make its own window the first record's: it
    // then starts nothing here and is filled before its first frame.
    let first = restore::decide(&options, &startup.config);
    let session = match first {
        Some(_) => None,
        None => crabitty_core::instance::launch_session(&options, &startup.config),
    };
    let pane = app::first_pane(
        &startup,
        &options,
        session.is_some() || first.is_some(),
        &waker,
    );
    if let Some(record) = &first {
        restore::first_size(record, &startup.config);
    }
    let offered = first.is_none()
        && project::ordinary_start(&options)
        && session.as_ref().is_none_or(project::offered_for);

    let application = sys::application(mtm);
    let delegate = view::AppDelegate::new(mtm);
    let delegate: Retained<AnyObject> = Retained::into_super(Retained::into_super(delegate));
    app::set_delegate(delegate.clone());
    let keymap = crabitty_core::keybind::Keymap::build(&startup.config.keybinds).0;
    let bar = menu::menu_bar(
        mtm,
        &crate::menu::main_menu(&keymap),
        &delegate,
        &application,
    );
    sys::launch(&application, &delegate, &bar);
    trace::mark("toolkit_init");

    let ctx = match gpu
        .map_err(|e| e.to_string())
        .and_then(|t| t.join().map_err(|_| "the GPU thread panicked".to_owned())?)
    {
        Ok(c) => {
            let info = c.adapter.get_info();
            trace::set_info(
                "gpu_renderer",
                format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type),
            );
            c
        }
        Err(e) => return fail_shown(&options, "no usable GPU", e),
    };
    // `--exit-after` runs are single-shot automation: no server.
    let listener = listener.filter(|_| options.exit_after.is_none());
    app::install(app::App::new(listener, options.exit_after));
    let opened = app::with_app(|a| {
        app::open_window(
            mtm,
            a,
            key,
            startup,
            app::Content::Pane(pane, session),
            ctx,
            waker,
            options.exit_after,
        )
    })
    .flatten();
    if opened.is_none() {
        let why = notice::last().unwrap_or_else(|| "see above".to_owned());
        return fail_shown(&options, "cannot open the window", why);
    }
    restore::started(key, first.as_ref());
    if offered && !restore::claims_start() {
        project::mark(key);
    }
    if let Some(layout) = options.layout.as_deref() {
        layouts::start(layout, key);
    }
    sys::run(&application);
    if let Some(mut a) = app::uninstall() {
        a.shutdown();
    }
    trace::finish();
    ExitCode::SUCCESS
}
