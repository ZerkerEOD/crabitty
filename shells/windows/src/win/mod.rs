//! Win32 implementation.
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run_with_instance`: GPU worker thread, start-up order of renderer spec 12, the first window, message loop |
//! | `app.rs` | the process: windows, `Instance`, IPC server, toasts, settings and About windows (message-only window) |
//! | `window.rs` | a terminal window: `WndProc` dispatch, `Host` impl, drawn caption, rendering, input, IME, clipboard, close, tabs handed between windows |
//! | `drag.rs` | a tab dragged between windows: the drag's state and the picture that follows the pointer |
//! | `settings.rs` | the settings window (daily-driver spec 12) |
//! | `about.rs` | the About dialog (spec 17) |
//! | `help.rs` | the help window: the key sheet and the short pages |
//! | `plugin_windows.rs` | plugins' calls about windows (plugin API 1.2) |
//! | `layouts.rs` | layout files: `layout apply`, `layout save`, `--layout-file` |
//! | `place.rs` | a window's monitor, size, position and state |
//! | `restore.rs` | the record of the windows, the restore question, bringing windows back |
//! | `project.rs` | a project's layout file offered in a bar |
//! | `offer.rs` | the bar that offers something over a terminal window |
//! | `startup.rs` | the core's start-up calls and the small adapters to core input and GPU reset |
//! | `sys.rs`, `sys/` | the only `unsafe`: every Win32, COM and WinRT call goes through it |
//!
//! Platform-independent logic lives in the crate root modules so it is
//! unit-tested on Linux.

use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use crabitty_core::{LaunchOptions, Startup, Waker, trace};
use crabitty_render_wgpu::GpuContext;
use crabitty_text::FontSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    MSG, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::geometry;
use crate::keys::vk;

mod about;
pub(crate) mod app;
/// The GUI's session connector (remote-sessions spec 3.1, 7.2, 10), the
/// same source as `crates/gui`'s: the launcher links this crate, so it
/// cannot depend on the GUI crate. Its test helpers go unused here.
#[allow(dead_code)]
#[path = "../../../../crates/gui/src/connector.rs"]
mod connector;
mod drag;
/// The GUI's local event bus (remote-sessions spec 12.3), the same source
/// as `crates/gui`'s (see `connector`). Some of its public items are used
/// only by the GUI crate's tests.
#[allow(dead_code, unused_imports)]
#[path = "../../../../crates/gui/src/events/mod.rs"]
mod events;
/// The window's side of turning a window into a session, the same source
/// as `crates/gui`'s (see `connector`): on Windows a pane travels as a
/// claim on the pane host that keeps it. Its test helpers go unused here.
#[allow(dead_code)]
#[path = "../../../../crates/gui/src/handover.rs"]
mod handover;
mod help;
mod layouts;
/// The Phase 6 pages' executor (supporter-services spec 15), the same
/// source as `crates/gui`'s (see `connector`); its known-daemons reader
/// is used only by the GUI crate so far.
#[allow(dead_code)]
#[path = "../../../../crates/gui/src/manage.rs"]
mod manage;
mod offer;
mod pages;
mod place;
mod plugin_dialogs;
mod plugin_panel;
mod plugin_windows;
mod plugins;
mod project;
mod restore;
mod settings;
mod startup;
pub(crate) mod sys;
pub(crate) mod window;

#[cfg(test)]
mod dialog_tests;
#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod tests;

use app::{App, AppLink};
use window::{Gpu, Shell, WinWaker};

/// Channel secrets (remote-sessions spec 14.1, 18.3) from the platform
/// keychain (Credential Manager) under `<APP_ID>.notify-channels`, where
/// `notify secret set` stores them; read on a delivery worker, never on
/// the UI thread.
struct KeychainSecrets;

impl events::SecretLookup for KeychainSecrets {
    fn get(&self, service: &str, name: &str) -> Result<Option<String>, String> {
        crabitty_keychain::platform()
            .get(service, name)
            .map_err(|e| e.to_string())
    }
}

/// The window class name, from the brand crate (ADR 0119).
fn class_name() -> String {
    format!("{}.Terminal", crabitty_brand::APP_ID)
}

/// Which messages go through `TranslateMessage`: keys the IME owns
/// (`VK_PROCESSKEY`), `VK_PACKET` characters, and every key for a child
/// control (the fields of the settings, help and plugin windows, which
/// type only from the `WM_CHAR` it makes). A terminal window's keys are
/// translated by the shell with `ToUnicodeEx` (spec 9.1), so dead-key
/// state is consumed exactly once.
pub(crate) fn needs_translate(msg: &MSG) -> bool {
    matches!(
        msg.message,
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
    ) && (matches!((msg.wParam.0 & 0xFFFF) as u16, vk::PROCESSKEY | vk::PACKET)
        || sys::is_child(msg.hwnd))
}

/// Reports a start-up failure. A release build has no console (GUI
/// subsystem), so an interactive start also gets a message box; with
/// `--exit-after` (automation, CI) the box is skipped so nothing waits for
/// a click, and the text goes to standard error only.
fn fail(options: &LaunchOptions, what: &str, err: impl std::fmt::Display) -> ExitCode {
    let text = format!("{what}: {err}");
    eprintln!("{}: {text}", crabitty_brand::BINARY_NAME);
    if options.exit_after.is_none() {
        sys::error_box(crabitty_brand::PRODUCT_NAME, &text);
    }
    trace::finish();
    ExitCode::FAILURE
}

/// Records which adapter the window uses in the trace header (spec 12,
/// `gpu_renderer`), so CI and the owner's runs show whether WARP was used.
fn note_adapter(ctx: &GpuContext, warp: bool) {
    let info = ctx.adapter.get_info();
    trace::set_info(
        "gpu_renderer",
        format!(
            "{} ({:?}, {:?}{})",
            info.name,
            info.backend,
            info.device_type,
            if warp { ", software fallback" } else { "" }
        ),
    );
}

/// The client size for the configured grid at `scale`, plus the strip:
/// the drawn caption (spec 4.2: 36 logical px), or with decorations off
/// the strip when `tabs.show = "always"`.
pub(crate) fn client_for_grid(
    startup: &Startup,
    fonts: &FontSystem,
    scale: crabitty_core::Scale,
) -> (u32, u32) {
    startup.surface_size_for(fonts, scale, caption_mode(startup))
}

/// The caption a window of `startup` gets: drawn unless
/// `window.decorations = "none"`.
pub(crate) fn caption_mode(startup: &Startup) -> crabitty_core::chrome::CaptionMode {
    if startup.config.window.decorations == crabitty_config::model::Decorations::Auto {
        crabitty_core::chrome::CaptionMode::Drawn
    } else {
        crabitty_core::chrome::CaptionMode::System
    }
}

pub(crate) fn run_with_instance(
    options: LaunchOptions,
    listener: Option<crabitty_ipc::Listener>,
) -> ExitCode {
    // The trace clock on Windows is QPC; the core cannot read it (no
    // `unsafe`), so the anchor pair is supplied here, first thing.
    trace::set_clock_anchor(Instant::now(), sys::qpc_ns());
    sys::enable_per_monitor_dpi();
    // GPU device creation in parallel with everything else (ADR 0102).
    let gpu = thread::Builder::new().name("gpu-init".into()).spawn(|| {
        let r = Gpu::context();
        trace::mark("gpu_context_ready");
        r
    });
    // Before any window (Microsoft Learn,
    // "SetCurrentProcessExplicitAppUserModelID"): toasts and the taskbar
    // use the brand's app id (spec 11.4). COM for the shell calls.
    sys::shell::init_com();
    sys::shell::set_app_id(crate::toast::aumid());
    // The plugin host's factory; used only after the first frame.
    plugins::install();
    // Session windows (remote-sessions spec 3.1, 10): the connector over
    // `session-client`; it connects to nothing until a window asks.
    connector::install(&options);
    // Turning a window into a session: like the connector, this connects
    // to nothing until a window asks.
    handover::install(&options);
    // The Phase 6 pages (supporter-services spec 15): installing the
    // opener connects to nothing; a page connects when it opens.
    pages::install(&options);
    // The local event bus (remote-sessions spec 12.3): local panes' events
    // with `[notify]`'s rules, channels and outbox, and the connector's
    // `transport.*` events. Installing it starts nothing; it loads at its
    // first event.
    let events = events::install(Some(Arc::new(KeychainSecrets)));
    connector::set_transport_events(Some(events));
    let build = sys::shell::windows_build();
    trace::set_info("windows_build", format!("{build:?}"));
    let waker = Arc::new(WinWaker::default());
    // Config, then the pane (spawned before any window exists). What this
    // start does with the windows of earlier runs is decided now and done
    // after the first frame; a start that restores without a question may
    // make its own window the first record's: it then starts nothing here
    // and is filled before its first frame.
    let startup = Startup::load(&options);
    let first = restore::decide(&options, &startup.config);
    let (pane, session) = startup::spawn_first(
        &startup,
        &options,
        first.is_some(),
        Arc::clone(&waker) as Arc<dyn Waker>,
    );
    let offered = first.is_none()
        && project::ordinary_start(&options)
        && session.as_ref().is_none_or(project::offered_for);

    let class = match sys::WindowClass::<Shell>::register(&class_name()) {
        Ok(c) => Rc::new(c),
        Err(e) => return fail(&options, "cannot register the window class", e),
    };
    let app_class =
        match sys::WindowClass::<App>::register(&format!("{}.Process", crabitty_brand::APP_ID)) {
            Ok(c) => c,
            Err(e) => return fail(&options, "cannot register the window class", e),
        };
    let link = Rc::new(AppLink::default());
    let app = match app_class.create_message_only(App::new(
        Rc::clone(&link),
        Rc::clone(&class),
        // `--exit-after` runs are single-shot automation: no server.
        listener.filter(|_| options.exit_after.is_none()),
        build,
    )) {
        Ok(a) => a,
        Err(e) => return fail(&options, "cannot create the process window", e),
    };
    let app_hwnd = app.hwnd;
    app.with(|a, _| a.set_hwnd(app_hwnd));
    trace::mark("toolkit_init");
    let shell = Shell::new(
        Arc::clone(&waker),
        options.exit_after,
        Rc::clone(&link),
        build,
    );
    let win = match class.create(
        crabitty_brand::PRODUCT_NAME,
        window::STYLE,
        window::EX_STYLE,
        shell,
    ) {
        Ok(w) => w,
        Err(e) => return fail(&options, "cannot create the window", e),
    };
    let hwnd = win.hwnd;
    waker.set_target(hwnd);

    // Size the window for the configured grid at this monitor's scale.
    let dpi = sys::dpi_for_window(hwnd);
    let scale = geometry::scale_for_dpi(dpi);
    let fonts = match startup.load_fonts(scale) {
        Ok(f) => f,
        Err(e) => {
            sys::destroy(hwnd);
            return fail(&options, "cannot load the font", e);
        }
    };
    let next = first
        .as_ref()
        .map(|record| restore::first_size(record, &startup.config));
    let (cw, ch) = place::client_size(&startup, &fonts, scale, next);
    let (ww, wh) = sys::window_size_for_client_drawn(cw, ch, dpi);
    sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
    trace::mark("window_realized");

    // The real client size (the system may have clamped the window to the
    // work area); the core resizes the grid to it.
    let (w, h) = sys::client_size(hwnd);
    let mut terminal = startup::create_window(startup, pane, fonts, geometry::surface(w, h, dpi));
    let ctx = match gpu
        .map_err(|e| e.to_string())
        .and_then(|t| t.join().map_err(|_| "GPU thread panicked".to_owned())?)
    {
        Ok((c, warp)) => {
            note_adapter(&c, warp);
            c
        }
        Err(e) => {
            sys::destroy(hwnd);
            return fail(&options, "no usable GPU", e);
        }
    };
    let gpu = match Gpu::new(hwnd, ctx, w.max(1), h.max(1)) {
        Ok(g) => g,
        Err(e) => {
            sys::destroy(hwnd);
            return fail(&options, "cannot create the window surface", e);
        }
    };
    let Some(id) = app.with(|a, _| a.attach(&mut terminal)) else {
        sys::destroy(hwnd);
        return fail(&options, "cannot register the window", "busy");
    };
    win.with(|s, d| s.attach(hwnd, terminal, gpu, d));
    if let Some(request) = &session {
        win.with(|s, d| s.open_session(hwnd, d, request));
    }
    app.with(|a, _| a.adopt(id, win.clone()));
    // A restore that began before the window takes it over, filling it
    // with the first record's window when there is one.
    app.with(|a, _| restore::started(a, id, first.as_ref()));
    if offered && !restore::claims_start() {
        project::mark(id);
    }
    // A start with `--layout-file` opens the file's windows after the
    // first frame.
    if let Some(layout) = options.layout.as_deref() {
        app.with(|a, _| layouts::start(a, layout, id));
    }
    sys::show(hwnd);
    let code = sys::message_loop_filtered(help::take_key, needs_translate);
    drop(win);
    sys::destroy(app_hwnd);
    drop(app);
    drop(app_class);
    drop(class);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
