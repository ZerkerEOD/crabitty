//! The window smoke-test driver (renderer spec section 13.5), run inside
//! an isolated display by `tests/smoke.rs`.
//!
//! It opens the real window with the placeholder content (the core cannot
//! produce frames yet), waits for the first presented frame, reads the
//! window back through GTK's own renderer (`GtkWidgetPaintable` rendered
//! with the window's `GskRenderer`, so the check covers GTK compositing the
//! GLArea's output, not just our framebuffer), resizes the window from
//! outside (X11: `xdotool windowsize`; cage: `wlr-randr --custom-mode`),
//! optionally changes the output scale (cage: `wlr-randr --scale`), types
//! keys on X11 (`xdotool key`), checks `WM_CLASS` on X11 (`xprop`), and
//! closes the window. It prints `smoke <key> <value>` lines.
//!
//! Plan from the environment (set by the test, never by users):
//! `SMOKE_KIND` = `x11` | `wayland` | `inspect` (first frame and read-back
//! only, no external tools: for a manual check on a real session),
//! `SMOKE_SCALE` = output scale to apply
//! on Wayland, `SMOKE_INPUT` = `1` to inject keys on X11.

use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gdk, glib};
use hermitty_core::{ClipboardKind, ClipboardToken, InputEvent};

use super::content::{
    ClipboardLog, INITIAL_LOGICAL_SIZE, InputLog, PLACEHOLDER_COLOURS, Placeholder,
};
use super::timing::Stages;
use super::window::{ExitWhen, FrameInfo, Hooks, Shell};
use super::{RunConfig, run_ui, startup};

#[derive(Clone, Debug, Default)]
struct Plan {
    /// Only report the first frame and read-back, then close: no external
    /// tools, safe on a real session (manual fractional-scale check).
    inspect: bool,
    wayland: bool,
    scale: Option<f64>,
    input: bool,
}

impl Plan {
    fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok();
        let kind = get("SMOKE_KIND");
        Self {
            inspect: kind.as_deref() == Some("inspect"),
            wayland: kind.as_deref() == Some("wayland"),
            scale: get("SMOKE_SCALE").and_then(|s| s.parse().ok()),
            input: get("SMOKE_INPUT").as_deref() == Some("1"),
        }
    }
}

type Lines = Rc<RefCell<Vec<String>>>;

fn say(lines: &Lines, key: &str, value: impl std::fmt::Display) {
    let line = format!("smoke {key} {value}");
    println!("{line}");
    lines.borrow_mut().push(line);
}

fn run_tool(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd} {args:?}: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Reads the window's GLArea back through GTK. Returns the texture size,
/// the number of distinct colours and which placeholder colours appear.
/// Read-back result: texture size, distinct colours, placeholder colours
/// found (background, block, strip).
type Readback = ((i32, i32), usize, [bool; 3]);

fn readback(area: &gtk4::GLArea) -> Result<Readback, String> {
    let paintable = gtk4::WidgetPaintable::new(Some(area));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(area.width()), f64::from(area.height()));
    let node = snapshot
        .to_node()
        .ok_or("the area produced no render node")?;
    let renderer = area
        .native()
        .and_then(|n| n.renderer())
        .ok_or("no GSK renderer")?;
    let texture = renderer.render_texture(&node, None);
    let (w, h) = (texture.width(), texture.height());
    let stride = w as usize * 4;
    let mut data = vec![0u8; stride * h as usize];
    texture.download(&mut data, stride);
    // CAIRO_FORMAT_ARGB32, native endian: B, G, R, A on little-endian.
    let mut colours = std::collections::HashSet::new();
    let mut found = [false; 3];
    for px in data.as_chunks::<4>().0 {
        let rgb = [px[2], px[1], px[0]];
        colours.insert(rgb);
        for (i, c) in PLACEHOLDER_COLOURS.iter().enumerate() {
            if rgb.iter().zip(c).all(|(a, b)| a.abs_diff(*b) <= 2) {
                found[i] = true;
            }
        }
    }
    Ok(((w, h), colours.len(), found))
}

async fn wait_for(
    frames: &Rc<RefCell<Vec<FrameInfo>>>,
    timeout: Duration,
    pred: impl Fn(&FrameInfo) -> bool,
) -> Option<FrameInfo> {
    let start = Instant::now();
    loop {
        if let Some(f) = frames.borrow().iter().rev().find(|f| pred(f)) {
            return Some(f.clone());
        }
        if start.elapsed() > timeout {
            return None;
        }
        glib::timeout_future(Duration::from_millis(20)).await;
    }
}

fn describe(f: &FrameInfo) -> String {
    format!(
        "viewport={:?} logical={}x{} scale_factor={} surface_scale={} resize={:?} own_fbo={}",
        f.viewport,
        f.logical.0,
        f.logical.1,
        f.scale_factor,
        f.surface_scale,
        f.resize,
        f.own_framebuffer
    )
}

fn summarise_keys(log: &InputLog) -> String {
    let mut parts = Vec::new();
    for ev in log.borrow().iter() {
        match ev {
            InputEvent::Key(k) => parts.push(format!(
                "{:?}/{:?}/{:?}/mods={}/text={:?}/shifted={:?}",
                k.event.kind,
                k.event.key,
                k.physical,
                k.event.mods.0,
                k.event.text,
                k.event.shifted
            )),
            InputEvent::Ime(i) => parts.push(format!("ime:{i:?}")),
            _ => {}
        }
    }
    parts.join(" ; ")
}

async fn script(
    shell: Rc<Shell>,
    plan: Plan,
    frames: Rc<RefCell<Vec<FrameInfo>>>,
    log: InputLog,
    clips: ClipboardLog,
    lines: Lines,
) {
    let title = format!("smoke-{}", std::process::id());
    shell.window.set_title(Some(&title));
    if let Some(gl) = shell.outcome.borrow().gl.clone() {
        say(&lines, "gl", gl);
    }
    if let Some(f) = frames.borrow().first() {
        say(&lines, "first_frame", describe(f));
    }
    // Let the compositor show it, then read back.
    glib::timeout_future(Duration::from_millis(100)).await;
    match readback(&shell.area) {
        Ok((size, n, found)) => {
            say(&lines, "readback_size", format!("{}x{}", size.0, size.1));
            say(&lines, "readback_colours", n);
            say(&lines, "readback_found", format!("{found:?}"));
        }
        Err(e) => say(&lines, "readback_error", e),
    }

    if plan.inspect {
        say(&lines, "closing", "");
        shell.window.close();
        return;
    }

    let mut x11_id = None;
    if !plan.wayland {
        match run_tool("xdotool", &["search", "--name", &title]) {
            Ok(id) => {
                let id = id.lines().next().unwrap_or_default().to_owned();
                match run_tool("xprop", &["-id", &id, "WM_CLASS"]) {
                    Ok(c) => say(&lines, "wm_class", c),
                    Err(e) => say(&lines, "wm_class_error", e),
                }
                x11_id = Some(id);
            }
            Err(e) => say(&lines, "xdotool_error", e),
        }
    }

    if plan.input
        && let Some(id) = &x11_id
    {
        let _ = run_tool("xdotool", &["windowfocus", "--sync", id]);
        glib::timeout_future(Duration::from_millis(100)).await;
        log.borrow_mut().clear();
        let keys = [
            "a",
            "shift+a",
            "ctrl+c",
            "Tab",
            "shift+Tab",
            "F5",
            "KP_Enter",
            "Escape",
        ];
        // XTEST input to the focused window (`--window` would use
        // XSendEvent, which GTK ignores as synthetic).
        let mut args = vec!["key", "--delay", "20"];
        args.extend(keys);
        if let Err(e) = run_tool("xdotool", &args) {
            say(&lines, "xdotool_key_error", e);
        }
        glib::timeout_future(Duration::from_millis(400)).await;
        say(&lines, "keys", summarise_keys(&log));
    }

    // Clipboard and primary selection through the Host, answered to the
    // content (GDK serves a clipboard this process owns locally, so this
    // covers our side, not the display server's selection transfer).
    for (i, kind) in [ClipboardKind::Clipboard, ClipboardKind::Primary]
        .into_iter()
        .enumerate()
    {
        let text = format!("smoke {kind:?} \u{e9}");
        shell.with_host(|h| {
            h.set_clipboard(kind, text.clone());
            h.read_clipboard(kind, ClipboardToken(i as u64));
        });
    }
    glib::timeout_future(Duration::from_millis(300)).await;
    say(&lines, "clipboard", format!("{:?}", clips.borrow()));

    // Resize from outside.
    let before = frames.borrow().last().map(|f| f.logical);
    let resized = if plan.wayland {
        run_tool(
            "wlr-randr",
            &["--output", "HEADLESS-1", "--custom-mode", "1000x640"],
        )
    } else if let Some(id) = &x11_id {
        run_tool("xdotool", &["windowsize", id, "900", "520"])
    } else {
        Err("no window id".into())
    };
    match resized {
        Ok(_) => {
            let after = wait_for(&frames, Duration::from_secs(5), |f| {
                Some(f.logical) != before
            })
            .await;
            match after {
                Some(f) => say(&lines, "resized", describe(&f)),
                None => say(&lines, "resize_error", "no frame at a new size within 5 s"),
            }
        }
        Err(e) => say(&lines, "resize_error", e),
    }

    if plan.wayland
        && let Some(scale) = plan.scale
    {
        let s = format!("{scale}");
        match run_tool("wlr-randr", &["--output", "HEADLESS-1", "--scale", &s]) {
            Ok(_) => {
                // Any scale change: a compositor without
                // wp_fractional_scale_v1 makes GTK round up to an integer.
                let f = wait_for(&frames, Duration::from_secs(5), |f| {
                    (f.surface_scale - 1.0).abs() > 1e-3
                })
                .await;
                match f {
                    Some(f) => {
                        say(&lines, "scaled", describe(&f));
                        say(
                            &lines,
                            "fractional",
                            format!(
                                "output scale {scale}: GTK surface scale {} (widget scale factor {}); framebuffer {}x{} for logical {}x{} = {:.4} x logical; exact fractional size would be {:.2}x{:.2}",
                                f.surface_scale,
                                f.scale_factor,
                                f.viewport[2],
                                f.viewport[3],
                                f.logical.0,
                                f.logical.1,
                                f64::from(f.viewport[2]) / f64::from(f.logical.0),
                                f64::from(f.logical.0) * scale,
                                f64::from(f.logical.1) * scale,
                            ),
                        );
                    }
                    None => {
                        let last = frames.borrow().last().map(describe).unwrap_or_default();
                        say(
                            &lines,
                            "scale_error",
                            format!("no frame at a new scale within 5 s; last: {last}"),
                        );
                    }
                }
            }
            Err(e) => say(&lines, "scale_error", e),
        }
    }

    match readback(&shell.area) {
        Ok((size, n, found)) => say(
            &lines,
            "readback_after",
            format!("{}x{} colours={n} found={found:?}", size.0, size.1),
        ),
        Err(e) => say(&lines, "readback_after_error", e),
    }
    say(&lines, "closing", "");
    shell.window.close();
}

/// Runs the smoke plan from the environment. Returns the report lines, or
/// an error for a fatal failure (no GL context, backend error).
pub(crate) fn run_from_env() -> Result<Vec<String>, String> {
    let plan = Plan::from_env();
    startup::set_identity();
    let lines: Lines = Rc::new(RefCell::new(Vec::new()));
    let log: InputLog = Rc::new(RefCell::new(Vec::new()));
    let clips = ClipboardLog::default();
    let frames: Rc<RefCell<Vec<FrameInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let fr = frames.clone();
    let (l2, log2, fr2, c2) = (lines.clone(), log.clone(), frames.clone(), clips.clone());
    let started = RefCell::new(false);
    let hooks = Hooks {
        on_frame: Some(Box::new(move |_, f| fr.borrow_mut().push(f.clone()))),
        on_presented: Some(Box::new(move |shell| {
            if started.replace(true) {
                return;
            }
            glib::MainContext::default().spawn_local(script(
                shell.clone(),
                plan.clone(),
                fr2.clone(),
                log2.clone(),
                c2.clone(),
                l2.clone(),
            ));
        })),
    };
    let outcome = run_ui(RunConfig {
        content: Box::new(Placeholder::new(false, log).with_clipboard_log(clips)),
        initial_size: INITIAL_LOGICAL_SIZE,
        exit_when: ExitWhen::Closed,
        hooks,
        stages: Stages::start(),
    });
    for line in outcome.stages.summary().lines() {
        say(&lines, "timing", line);
    }
    let display = gdk::Display::default().map(|d| d.type_().name().to_owned());
    say(&lines, "display", display.unwrap_or_default());
    match outcome.failure {
        Some(e) => Err(e),
        None => Ok(lines.take()),
    }
}
