//! Win32 implementation.
//!
//! | Module | Owns |
//! |---|---|
//! | `mod.rs` | `run`: GPU worker thread, start-up order of spec section 12, message loop |
//! | `window.rs` | `WndProc` dispatch, `Host` impl, rendering, input, IME, clipboard, DWM colours, close |
//! | `startup.rs` | the seam to the core's start-up work |
//! | `sys.rs` | the only `unsafe`: every Win32 and COM call goes through it |
//!
//! Platform-independent logic (key, mouse, IME, DPI, clipboard and wake
//! handling) lives in the crate root modules so it is unit-tested on Linux.

use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use hermitty_core::{LaunchOptions, Waker, trace};
use hermitty_render_wgpu::{GpuContext, GpuOptions};
use windows::Win32::UI::WindowsAndMessaging::{
    MSG, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::geometry;
use crate::keys::vk;

mod startup;
pub(crate) mod sys;
pub(crate) mod window;

#[cfg(test)]
mod tests;

use window::{Gpu, Shell, WinWaker};

/// The window class name, from the brand crate (ADR 0119).
fn class_name() -> String {
    format!("{}.Terminal", hermitty_brand::APP_ID)
}

/// Which messages go through `TranslateMessage`: only keys the IME owns
/// (`VK_PROCESSKEY`) and `VK_PACKET` characters. Everything else is
/// translated by the shell with `ToUnicodeEx` (spec 9.1), so dead-key state
/// is consumed exactly once.
pub(crate) fn needs_translate(msg: &MSG) -> bool {
    matches!(
        msg.message,
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
    ) && matches!((msg.wParam.0 & 0xFFFF) as u16, vk::PROCESSKEY | vk::PACKET)
}

fn fail(what: &str, err: impl std::fmt::Display) -> ExitCode {
    let text = format!("{what}: {err}");
    eprintln!("{}: {text}", hermitty_brand::BINARY_NAME);
    // A release build has no console (GUI subsystem); say it in a box too.
    sys::error_box(hermitty_brand::PRODUCT_NAME, &text);
    ExitCode::FAILURE
}

pub(crate) fn run(options: LaunchOptions) -> ExitCode {
    sys::enable_per_monitor_dpi();
    // GPU device creation in parallel with everything else (ADR 0102).
    let gpu = thread::Builder::new().name("gpu-init".into()).spawn(|| {
        let r = GpuContext::create(GpuOptions::default());
        trace::mark("gpu_context_ready");
        r
    });
    let waker = Arc::new(WinWaker::default());
    let mut startup = startup::Startup::begin(&options, Arc::clone(&waker) as Arc<dyn Waker>);

    let class = match sys::WindowClass::<Shell>::register(&class_name()) {
        Ok(c) => c,
        Err(e) => return fail("cannot register the window class", e),
    };
    trace::mark("toolkit_init");
    let shell = Shell::new(Arc::clone(&waker), options.exit_after);
    let win = match class.create(
        hermitty_brand::PRODUCT_NAME,
        window::STYLE,
        window::EX_STYLE,
        shell,
    ) {
        Ok(w) => w,
        Err(e) => return fail("cannot create the window", e),
    };
    let hwnd = win.hwnd;
    waker.set_target(hwnd);

    // Size the window for the configured grid at this monitor's scale.
    let dpi = sys::dpi_for_window(hwnd);
    let size = startup.initial_surface_size(geometry::scale_for_dpi(dpi));
    let (cw, ch) = match size {
        Ok(s) => s,
        Err(e) => {
            sys::destroy(hwnd);
            return fail("cannot start", e);
        }
    };
    let (ww, wh) = sys::window_size_for_client(cw, ch, window::STYLE, window::EX_STYLE, dpi);
    sys::set_window_rect(hwnd, 0, 0, ww, wh, false);
    trace::mark("window_realized");

    let (w, h) = sys::client_size(hwnd);
    let terminal = match startup.into_window(geometry::surface(w, h, dpi)) {
        Ok(t) => t,
        Err(e) => {
            sys::destroy(hwnd);
            return fail("cannot start", e);
        }
    };
    let ctx = match gpu.map_err(|e| e.to_string()).and_then(|t| {
        t.join()
            .map_err(|_| "GPU thread panicked".to_owned())?
            .map_err(|e| e.to_string())
    }) {
        Ok(c) => c,
        Err(e) => {
            sys::destroy(hwnd);
            return fail("no usable GPU", e);
        }
    };
    let gpu = match Gpu::new(hwnd, ctx, w.max(1), h.max(1)) {
        Ok(g) => g,
        Err(e) => {
            sys::destroy(hwnd);
            return fail("cannot create the window surface", e);
        }
    };
    win.with(|s, _| s.attach(hwnd, terminal, gpu));
    sys::show(hwnd);
    let code = sys::message_loop(needs_translate);
    drop(win);
    drop(class);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
