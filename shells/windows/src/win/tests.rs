//! Tests that need Windows but no user interaction (spec section 13.6).
//! Each skips with a visible message, instead of failing, where the session
//! has no desktop (window creation, clipboard or composition refused).

use std::cell::RefCell;
use std::sync::Arc;

use crabitty_core::Waker;
use crabitty_render_wgpu::{GpuContext, GpuOptions};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{WM_APP, WM_DESTROY, WM_TIMER, WS_OVERLAPPEDWINDOW};

use super::sys::{self, WindowClass, WindowProc};
use super::window::{EX_STYLE, Gpu, WM_APP_WAKE, WinWaker};
use crate::clipboard;

const PING: u32 = WM_APP + 5;
const DONE: u32 = WM_APP + 6;
const DESTROY_LATER: u32 = WM_APP + 7;
const TIMEOUT_TIMER: usize = 99;

fn skip(what: &str, why: impl std::fmt::Display) {
    eprintln!("SKIPPED {what}: {why} (no interactive desktop in this session?)");
}

#[derive(Default)]
struct Probe {
    pings: u32,
    wakes: u32,
    destroyed: bool,
}

enum Op {
    Destroy,
}

impl WindowProc for Probe {
    type Deferred = Op;

    fn message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        _wparam: WPARAM,
        _lparam: LPARAM,
        deferred: &mut Vec<Op>,
    ) -> Option<LRESULT> {
        match msg {
            PING => {
                self.pings += 1;
                sys::post_quit(42);
                Some(LRESULT(0))
            }
            WM_APP_WAKE => {
                self.wakes += 1;
                Some(LRESULT(0))
            }
            DONE => {
                sys::post_quit(7);
                Some(LRESULT(0))
            }
            DESTROY_LATER => {
                deferred.push(Op::Destroy);
                Some(LRESULT(0))
            }
            WM_TIMER => {
                sys::kill_timer(hwnd, TIMEOUT_TIMER);
                sys::post_quit(-1);
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                self.destroyed = true;
                sys::post_quit(9);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn run_deferred(state: &RefCell<Self>, hwnd: HWND, op: Op) {
        match op {
            // Re-enters the window procedure (WM_DESTROY, WM_NCDESTROY)
            // while this frame still holds a reference to the state.
            Op::Destroy => sys::destroy(hwnd),
        }
        // The state is still alive here although the window is gone.
        let _ = state.try_borrow().map(|s| s.destroyed);
    }
}

fn window(name: &str) -> Option<(WindowClass<Probe>, sys::Window<Probe>)> {
    let class = match WindowClass::<Probe>::register(name) {
        Ok(c) => c,
        Err(e) => {
            skip(name, e);
            return None;
        }
    };
    match class.create("probe", WS_OVERLAPPEDWINDOW, EX_STYLE, Probe::default()) {
        Ok(w) => {
            sys::set_timer(w.hwnd, TIMEOUT_TIMER, 10_000);
            Some((class, w))
        }
        Err(e) => {
            skip(name, e);
            None
        }
    }
}

#[test]
fn class_registration_and_hidden_window_lifecycle() {
    let Some((class, win)) = window("ShellTest.Lifecycle") else {
        return;
    };
    assert!(sys::dpi_for_window(win.hwnd) >= 96);
    assert!(sys::post_message(sys::hwnd_raw(win.hwnd), DESTROY_LATER));
    assert_eq!(sys::message_loop(|_| false), 9);
    assert_eq!(win.with(|p, _| p.destroyed), Some(true));
    // The window is gone: posting to it fails.
    assert!(!sys::post_message(sys::hwnd_raw(win.hwnd), PING));
    drop(win);
    drop(class);
    // The class can be registered again after it was unregistered.
    assert!(WindowClass::<Probe>::register("ShellTest.Lifecycle").is_ok());
}

#[test]
fn posted_message_round_trip() {
    let Some((_class, win)) = window("ShellTest.RoundTrip") else {
        return;
    };
    assert!(sys::post_message(sys::hwnd_raw(win.hwnd), PING));
    assert_eq!(sys::message_loop(|_| false), 42);
    assert_eq!(win.with(|p, _| p.pings), Some(1));
    sys::destroy(win.hwnd);
}

#[test]
fn waker_coalesces_through_the_queue() {
    let Some((_class, win)) = window("ShellTest.Waker") else {
        return;
    };
    let waker = Arc::new(WinWaker::default());
    // A wake before the target exists is delivered once it does.
    waker.wake();
    waker.set_target(win.hwnd);
    let w2 = Arc::clone(&waker);
    std::thread::spawn(move || {
        for _ in 0..100 {
            w2.wake();
        }
    })
    .join()
    .unwrap();
    assert!(sys::post_message(sys::hwnd_raw(win.hwnd), DONE));
    assert_eq!(sys::message_loop(|_| false), 7);
    assert_eq!(win.with(|p, _| p.wakes), Some(1));
    sys::destroy(win.hwnd);
}

#[test]
fn clipboard_round_trip() {
    let Some((_class, win)) = window("ShellTest.Clipboard") else {
        return;
    };
    let text = "first line\nsecond 👍🏽 é\n";
    if !sys::clipboard_set(win.hwnd, &clipboard::to_clipboard(text)) {
        skip(
            "clipboard_round_trip",
            "OpenClipboard or SetClipboardData failed",
        );
        sys::destroy(win.hwnd);
        return;
    }
    let Some(back) = sys::clipboard_get(win.hwnd) else {
        skip("clipboard_round_trip", "GetClipboardData failed");
        sys::destroy(win.hwnd);
        return;
    };
    assert_eq!(clipboard::from_clipboard(&back), text);
    sys::destroy(win.hwnd);
}

#[test]
fn composition_swapchain_on_warp() {
    let Some((_class, win)) = window("ShellTest.Composition") else {
        return;
    };
    let ctx = match GpuContext::create(GpuOptions {
        low_power: true,
        force_fallback_adapter: true,
    }) {
        Ok(c) => c,
        Err(e) => {
            skip("composition_swapchain_on_warp", e);
            sys::destroy(win.hwnd);
            return;
        }
    };
    let info = ctx.adapter.get_info();
    eprintln!(
        "OBSERVED: composition test adapter {} ({:?}, {:?}; WARP requested)",
        info.name, info.backend, info.device_type
    );
    match Gpu::new(win.hwnd, ctx, 320, 200) {
        Ok(mut gpu) => {
            eprintln!("OBSERVED: DirectComposition swapchain created and committed");
            // A resize keeps the swapchain (ResizeBuffers, no new content).
            gpu.backend.resize(400, 300);
            // wgpu is not a direct dependency; compare the debug form.
            assert_eq!(
                format!("{:?}", gpu.backend.surface_alpha()),
                "Some(PreMultiplied)",
                "composition swapchain should be premultiplied"
            );
            drop(gpu);
        }
        Err(e) => skip("composition_swapchain_on_warp", e),
    }
    sys::destroy(win.hwnd);
}

#[test]
fn window_device_selection() {
    match Gpu::context() {
        Ok((ctx, warp)) => {
            let info = ctx.adapter.get_info();
            eprintln!(
                "OBSERVED: window device {} ({:?}, {:?}); software fallback used: {warp}",
                info.name, info.backend, info.device_type
            );
        }
        Err(e) => skip("window_device_selection", e),
    }
}

#[test]
fn performance_counter_runs() {
    let a = sys::qpc_ns();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = sys::qpc_ns();
    assert!(a > 0 && b > a, "QPC {a} then {b}");
    assert!(b - a >= 4_000_000, "QPC advanced only {} ns", b - a);
}

#[test]
fn translate_filter() {
    use windows::Win32::UI::WindowsAndMessaging::{MSG, WM_CHAR, WM_KEYDOWN};
    let m = |message, w: usize| MSG {
        message,
        wParam: WPARAM(w),
        ..MSG::default()
    };
    assert!(super::needs_translate(&m(WM_KEYDOWN, 0xE5)));
    assert!(super::needs_translate(&m(WM_KEYDOWN, 0xE7)));
    assert!(!super::needs_translate(&m(WM_KEYDOWN, 0x41)));
    assert!(!super::needs_translate(&m(WM_CHAR, 0xE5)));
}

/// Phase 3 observations (daily-driver spec 21, 22.3): the Windows build and
/// what this process gets for prompts, toasts and the backdrop. The test
/// binary has no manifest, so `TaskDialogIndirect` is expected to be
/// missing here (MessageBox fallback) while the release binary has it; the
/// smoke test's trace records the release value (`prompt`).
#[test]
fn phase3_observations() {
    let build = sys::shell::windows_build();
    println!("OBSERVED: Windows build {build:?}");
    println!(
        "OBSERVED: prompt without manifest: {:?}",
        sys::dialogs::prompt_kind()
    );
    println!(
        "OBSERVED: COM STA init {}, AUMID set {}",
        sys::shell::init_com(),
        sys::shell::set_app_id(crate::toast::aumid())
    );
    println!(
        "OBSERVED: AppsUseLightTheme {:?}",
        sys::shell::apps_use_light_theme()
    );
    // Creating the notifier needs no registration; showing would (not done
    // here: no toast is displayed by tests).
    match sys::toast::Toasts::new(crate::toast::aumid()) {
        Ok(_) => println!("OBSERVED: toast notifier created"),
        Err(e) => println!("OBSERVED: toast notifier unavailable: {e}"),
    }
    let choice =
        crate::appearance::backdrop_choice(crabitty_config::model::Backdrop::Auto, false, build);
    println!("OBSERVED: backdrop for auto: {choice:?}");
}

/// The drawn caption on a real window: `WM_NCCALCSIZE` keeps the side
/// frame, `WM_NCHITTEST` reaches the core mapping (here without a
/// terminal, so the client area is `HTCLIENT`).
#[test]
fn drawn_caption_frame() {
    let Some((_class, win)) = window("ShellTest.Caption") else {
        return;
    };
    let dpi = sys::dpi_for_window(win.hwnd);
    let frame = sys::nc::frame_thickness(dpi);
    let (w, h) = sys::window_size_for_client_drawn(400, 300, dpi);
    println!("OBSERVED: dpi {dpi}, frame {frame}, window for 400x300 client: {w}x{h}");
    assert!(w >= 400 && h >= 300);
    sys::destroy(win.hwnd);
}

/// Plugin panels and the consent dialog (plugins spec 6.6, 7.2): a list
/// panel's button reaches the sink with the panel id; a hostile model is
/// bounded; the consent dialog's accept button starts disabled.
#[test]
fn plugin_panel_and_consent_windows() {
    use std::rc::Rc;

    use crabitty_core::plugins::{PanelContent, PanelModel, PanelRow, Tone, UiEvent};

    use super::{plugin_dialogs, plugin_panel};

    sys::ui::init_controls();
    let class = match plugin_panel::register() {
        Ok(c) => c,
        Err(e) => return skip("plugin panel", e),
    };
    let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let e2 = events.clone();
    let sink: plugin_panel::Sink = Rc::new(move |p: &str, e: UiEvent| {
        e2.borrow_mut().push(format!("{p} {e:?}"));
    });
    let rows: Vec<PanelRow> = (0..20_000)
        .map(|i| PanelRow {
            id: format!("r{i}"),
            title: format!("\u{202e}row {i}"),
            detail: None,
            group: None,
            badges: Vec::new(),
            tone: Tone::Normal,
        })
        .collect();
    let model = PanelModel {
        plugin: "dev.example.p".into(),
        panel: "hosts".into(),
        title: "Hosts".into(),
        window: None,
        content: PanelContent::List {
            rows,
            row_actions: Vec::new(),
        },
        buttons: vec![("refresh".into(), "Refresh".into(), Tone::Normal)],
    };
    let who = crabitty_core::plugin_ui::attribution_parts(None, "dev.example.p");
    let Some(win) = plugin_panel::open(&class, &model, &who, sink) else {
        return skip("plugin panel", "window creation refused");
    };
    let lines = win.with(|p, _| p.list_texts()).unwrap_or_default();
    assert_eq!(lines.len(), crabitty_core::plugin_ui::limits::ROWS);
    assert_eq!(lines[0], "row 0");
    win.with(|p, _| {
        p.command(
            plugin_panel::ID_BUTTON,
            plugin_panel::BN_CLICKED,
            HWND::default(),
        )
    });
    assert_eq!(
        events.borrow().as_slice(),
        ["dev.example.p Button { panel: \"hosts\", button: \"refresh\" }"]
    );
    sys::destroy(win.hwnd);
    let cclass = match plugin_dialogs::register() {
        Ok(c) => c,
        Err(e) => return skip("consent", e),
    };
    let q = crabitty_plugin_ui::FirstUse::new(
        "P (plugin)",
        None,
        &crabitty_plugin_api::Capability::ClipboardRead,
    );
    let answered = Rc::new(RefCell::new(None));
    let a2 = answered.clone();
    let Some(c) = plugin_dialogs::open_first_use(
        &cclass,
        &q,
        Box::new(move |r| {
            *a2.borrow_mut() = Some(r.is_some());
        }),
    ) else {
        return skip("consent", "window creation refused");
    };
    let accept = c.with(|s, _| s.accept_hwnd).flatten();
    assert!(accept.is_some_and(|a| !sys::ui::enabled(a)), "armed later");
    sys::destroy(c.hwnd);
}
