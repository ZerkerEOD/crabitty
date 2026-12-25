//! The window smoke-test driver (renderer spec sections 13.4 and 13.5),
//! run inside an isolated display by `tests/smoke.rs`.
//!
//! It starts the real terminal through the shell's own start-up path
//! (config file, pane, fonts, `TerminalWindow`, GtkGLArea), runs a
//! scenario against it, and prints `smoke <key> <value>` lines for the
//! test to check. Frames are read back through GTK's own renderer
//! (`GtkWidgetPaintable` rendered with the window's `GskRenderer`, so the
//! check covers GTK compositing the GLArea's output) and compared
//! structurally with the terminal's grid: every cell holding an ASCII
//! character must show ink, every empty cell must not (the cursor cell
//! and cells after wide or non-ASCII characters are not judged).
//!
//! Plan from the environment (set by the test, never by users):
//! - `SMOKE_KIND` = `x11` | `wayland`: which external tools drive the
//!   window (X11: `xdotool` types keys and drags with XTEST, resizes, and
//!   `xprop` reads `WM_CLASS`; Wayland: `wlr-randr` resizes the headless
//!   output, and input goes through `TerminalWindow::handle_input`).
//! - `SMOKE_SCENARIO` = `shell` | `app` | `spawn_fail` | `daily` | `notify`
//!   | `ipc` | `plugins` | `theme_chooser` | `restore` | `placement` |
//!   `settings` | `tab_drag` | `pointer_focus`.
//! - `SMOKE_APP` = `vim` | `htop` | `btop` (scenario `app`).
//! - `SMOKE_CONFIG`: the config file (the test writes it; hot reload
//!   rewrites it).
//! - `SMOKE_SHOTS`: a directory for PNG screenshots of the read-back.
//! - `SMOKE_FIXED_OUTPUTS=1`: the compositor cannot change its outputs
//!   (cage 0.1.x aborts), so scenarios skip their output-changing steps.
//! - `SMOKE_STEP`, `SMOKE_ANSWER`, `SMOKE_WORK`, `SMOKE_HYPR`: what one run
//!   of the scenarios `restore` and `placement` does (`smoke_restore.rs`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabitty_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton};
use crabitty_core::{InputEvent, KeyInput, LaunchOptions, MouseInput, MouseInputKind};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::timing::Stages;
use super::window::{ExitWhen, FrameInfo, Hooks, Shell};
use super::{RunConfig, bridge, run_ui, startup, waker};

/// The bundled plugins in the GUI's real plugin host.
#[path = "smoke_bundled.rs"]
mod bundled;
/// The Phase 3 scenarios (tabs, splits, chrome, menus, prompts, palette,
/// search, windows, settings, About, notifications, single instance).
#[path = "smoke_daily.rs"]
mod daily;
/// Tabs between windows: by the action, and by drag and drop.
#[path = "smoke_drags.rs"]
mod drags;
#[path = "fakebus.rs"]
pub(crate) mod fakebus;
/// Inline images in a split, zoomed, scrolled and resized.
#[path = "smoke_images.rs"]
mod images;
/// Parked panes and the tray (docs/specs/background-tasks.md).
#[path = "smoke_park.rs"]
mod park;
/// Focus that follows the pointer, and the first press in a pane that has
/// no focus.
#[path = "smoke_pointer.rs"]
mod pointer;
/// The Phase 4 end-to-end scenario with the real plugin host.
#[path = "smoke_plugin_e2e.rs"]
mod plugin_e2e;
/// The Phase 4 plugin UI scenario (panels, status, indicator, prompts,
/// consent, the Plugins page) against a fake bridge.
#[path = "smoke_plugins.rs"]
mod plugins;
/// A project's layout file offered in a bar, the dialog before an
/// untrusted file opens, and the answers.
#[path = "smoke_project.rs"]
mod project;
/// Windows that come back at the next start, and a pretend desktop that
/// puts them back where they were.
#[path = "smoke_restore.rs"]
mod restoring;
/// Windows that are sessions of the session daemon from
/// their first frame, with the GUI's own session connector.
#[path = "smoke_sessions.rs"]
mod sessions;
/// The settings window: what it changes reaches the terminal, what it
/// offers is this system's, and its rows say why a setting has no effect.
#[path = "smoke_settings.rs"]
mod settings;
/// The look of the settings window, plugin panels, dialogs, About and
/// menus: one style sheet, solid and glass.
#[path = "smoke_window_style.rs"]
mod style;
/// The theme chooser: opening, choosing, dark and light, the settings row.
#[path = "smoke_theme_chooser.rs"]
mod theme_chooser;
/// A plugin's view as a tab, through the real plugin host.
#[path = "smoke_views.rs"]
mod views;

#[derive(Clone, Debug, Default)]
pub(crate) struct Plan {
    pub(crate) wayland: bool,
    pub(crate) scenario: String,
    pub(crate) app: String,
    pub(crate) config: Option<PathBuf>,
    pub(crate) shots: Option<PathBuf>,
    pub(crate) scale: Option<f64>,
    /// `SMOKE_IPC=1`: bind the single-instance endpoint and serve it.
    pub(crate) ipc: bool,
    /// The launcher binary, for the IPC scenario.
    pub(crate) launcher: Option<PathBuf>,
    /// `SMOKE_RUNS`: how many second launches the IPC scenario times.
    pub(crate) runs: usize,
    /// `SMOKE_FIXED_OUTPUTS=1`: never change the compositor's outputs.
    pub(crate) fixed_outputs: bool,
}

impl Plan {
    fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok();
        Self {
            wayland: get("SMOKE_KIND").as_deref() == Some("wayland"),
            scenario: get("SMOKE_SCENARIO").unwrap_or_else(|| "shell".into()),
            app: get("SMOKE_APP").unwrap_or_default(),
            config: get("SMOKE_CONFIG").map(PathBuf::from),
            shots: get("SMOKE_SHOTS").map(PathBuf::from),
            scale: get("SMOKE_SCALE").and_then(|s| s.parse().ok()),
            ipc: get("SMOKE_IPC").as_deref() == Some("1"),
            launcher: get("SMOKE_LAUNCHER").map(PathBuf::from),
            runs: get("SMOKE_RUNS").and_then(|s| s.parse().ok()).unwrap_or(3),
            fixed_outputs: get("SMOKE_FIXED_OUTPUTS").as_deref() == Some("1"),
        }
    }

    fn command(&self) -> Vec<String> {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect();
        match (self.scenario.as_str(), self.app.as_str()) {
            ("spawn_fail", _) => v(&["/nonexistent/smoke-program", "--flag"]),
            ("app", "vim") => v(&["vim", "-u", "NONE", "-i", "NONE", "-N", "-n"]),
            ("app", "htop") => v(&["htop"]),
            ("app", "btop") => v(&["btop"]),
            // The configured shell (bash with shell integration).
            ("bundled", _) => Vec::new(),
            _ => v(&["sh"]),
        }
    }
}

pub(crate) type Lines = Rc<RefCell<Vec<String>>>;
pub(crate) type Frames = Rc<RefCell<Vec<FrameInfo>>>;

pub(crate) fn say(lines: &Lines, key: &str, value: impl std::fmt::Display) {
    let line = format!("smoke {key} {value}");
    println!("{line}");
    // The wall-clock time, to place toolkit log lines (which carry it)
    // between steps.
    if let Ok(t) = glib::DateTime::now_local().and_then(|d| d.format("%H:%M:%S.%f")) {
        eprintln!("smoke-at {key} {t}");
    }
    lines.borrow_mut().push(line);
}

pub(crate) fn run_tool(cmd: &str, args: &[&str]) -> Result<String, String> {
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

/// [`run_tool`] on a helper thread, so the main loop keeps running while
/// the tool waits for the window (xdotool's events, the title change).
pub(crate) async fn tool(cmd: &str, args: &[&str]) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let cmd = cmd.to_owned();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    std::thread::spawn(move || {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let _ = tx.send(run_tool(&cmd, &a));
    });
    loop {
        match rx.try_recv() {
            Ok(r) => return r,
            Err(std::sync::mpsc::TryRecvError::Empty) => sleep(10).await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err("tool thread ended".into());
            }
        }
    }
}

pub(crate) async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

/// A limit for a wait that should succeed: three times what this machine
/// needs, for a slow shared CI runner without a GPU (debug build, Mesa
/// llvmpipe; about ten times slower to the first frame than here). The
/// waits return as soon as their condition holds, so passing runs are not
/// slower. Waits that are expected to time out on one display (DECCOLM
/// under cage) keep their plain limits.
pub(crate) fn patient(secs: u64) -> Duration {
    Duration::from_secs(secs * 3)
}

/// Polls `cond` every 20 ms until it holds or `timeout` passes.
pub(crate) async fn wait(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        sleep(20).await;
    }
}

/// The visible rows of the terminal, trailing spaces removed.
pub(crate) fn grid(shell: &Rc<Shell>) -> Vec<String> {
    shell
        .with_term(|t, _| {
            let p = t.pane().lock();
            let rows = p.size().rows;
            (0..rows)
                .map(|r| {
                    p.grid()
                        .active_row(r)
                        .map(|x| x.text().trim_end().to_owned())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn grid_contains(shell: &Rc<Shell>, needle: &str) -> bool {
    grid(shell).iter().any(|r| r.contains(needle))
}

pub(crate) fn count_rows(shell: &Rc<Shell>, needle: &str) -> usize {
    grid(shell).iter().filter(|r| r.contains(needle)).count()
}

/// Waits until the grid stops changing for `quiet`.
pub(crate) async fn settle(shell: &Rc<Shell>, quiet: Duration, timeout: Duration) {
    let start = Instant::now();
    let mut last = grid(shell);
    let mut since = Instant::now();
    while start.elapsed() < timeout {
        sleep(50).await;
        let now = grid(shell);
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return;
        }
    }
}

/// One read-back: RGB pixels, row-major.
pub(crate) struct Readback {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) rgb: Vec<[u8; 3]>,
    pub(crate) texture: gdk::Texture,
}

pub(crate) fn readback(area: &gtk4::GLArea) -> Result<Readback, String> {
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
    let (w, h) = (texture.width() as usize, texture.height() as usize);
    let stride = w * 4;
    let mut data = vec![0u8; stride * h];
    texture.download(&mut data, stride);
    // CAIRO_FORMAT_ARGB32, native endian: B, G, R, A on little-endian.
    let rgb = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| [p[2], p[1], p[0]])
        .collect();
    Ok(Readback {
        width: w,
        height: h,
        rgb,
        texture,
    })
}

/// Distinct colours in a read-back.
pub(crate) fn colours(rb: &Readback) -> usize {
    rb.rgb
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
}

/// The most common colour.
pub(crate) fn dominant(rb: &Readback) -> [u8; 3] {
    let mut counts = std::collections::HashMap::new();
    for p in &rb.rgb {
        *counts.entry(*p).or_insert(0usize) += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map_or([0; 3], |(c, _)| c)
}

/// Compares the read-back with the grid cell by cell. Returns
/// `(judged cells, mismatches, description of the first few)`.
/// One visible pane's cells for [`structural`].
struct PaneCells {
    g: crabitty_core::render::GridGeometry,
    cells: Vec<Vec<String>>,
    cursor: (u16, u16),
}

pub(crate) fn structural(shell: &Rc<Shell>, rb: &Readback) -> (usize, usize, String) {
    let Some((panes, banner)) = shell.with_term(|t, _| {
        // The banner is drawn over row 0.
        let banner = t.banner().is_some();
        let mut panes = Vec::new();
        for (id, _) in t.layout().panes {
            let (Some(g), Some(pane)) = (t.pane_geometry(id), t.pane_by_id(id)) else {
                continue;
            };
            let p = pane.lock();
            let size = p.size();
            let mut cells = Vec::new();
            for r in 0..size.rows.min(g.grid.rows) {
                let mut row = Vec::new();
                if let Some(rr) = p.grid().active_row(r) {
                    for c in rr.cells().take(usize::from(g.grid.cols)) {
                        row.push(c.text());
                    }
                }
                cells.push(row);
            }
            let c = p.cursor();
            panes.push(PaneCells {
                g,
                cells,
                cursor: (c.col, c.row),
            });
        }
        (panes, banner)
    }) else {
        return (0, 0, "state busy".into());
    };
    let (mut judged, mut bad) = (0, 0);
    let mut notes = Vec::new();
    for pane in &panes {
        let (j, b) = structural_pane(pane, banner, rb, &mut notes);
        judged += j;
        bad += b;
    }
    (judged, bad, notes.join(" "))
}

fn structural_pane(
    pane: &PaneCells,
    banner: bool,
    rb: &Readback,
    notes: &mut Vec<String>,
) -> (usize, usize) {
    let PaneCells { g, cells, cursor } = pane;
    let (g, cursor) = (*g, *cursor);
    // The read-back is in logical pixels; the geometry in physical ones.
    let sx = rb.width as f64 / f64::from(g.surface.width.max(1));
    let sy = rb.height as f64 / f64::from(g.surface.height.max(1));
    let (mut judged, mut bad) = (0, 0);
    for (r, row) in cells.iter().enumerate().skip(usize::from(banner)) {
        let mut prev_plain = true;
        for (c, text) in row.iter().enumerate() {
            let expect = match text.as_str() {
                "" | " " if prev_plain => Some(false),
                t if t.len() == 1 && t.as_bytes()[0].is_ascii_graphic() => Some(true),
                _ => None,
            };
            prev_plain = text.is_empty() || text.is_ascii();
            if (c as u16, r as u16) == cursor {
                continue;
            }
            let Some(expect) = expect else { continue };
            let rect = g.cell_rect(c as u16, r as u16);
            let x0 = (f64::from(rect[0]) * sx).floor() as usize;
            let y0 = (f64::from(rect[1]) * sy).floor() as usize;
            let x1 = ((f64::from(rect[0] + rect[2]) * sx).ceil() as usize).min(rb.width);
            let y1 = ((f64::from(rect[1] + rect[3]) * sy).ceil() as usize).min(rb.height);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let mut counts = std::collections::HashMap::new();
            for y in y0..y1 {
                for x in x0..x1 {
                    *counts.entry(rb.rgb[y * rb.width + x]).or_insert(0usize) += 1;
                }
            }
            let bg = counts
                .iter()
                .max_by_key(|(_, n)| **n)
                .map_or([0; 3], |(c, _)| *c);
            let ink: usize = counts
                .iter()
                .filter(|(p, _)| p.iter().zip(bg).any(|(a, b)| a.abs_diff(b) > 40))
                .map(|(_, n)| n)
                .sum();
            let verdict = if ink >= 3 {
                Some(true)
            } else if ink == 0 {
                Some(false)
            } else {
                None
            };
            let Some(got) = verdict else { continue };
            judged += 1;
            if got != expect {
                bad += 1;
                if notes.len() < 6 {
                    notes.push(format!("({c},{r}) {text:?} ink={ink}"));
                }
            }
        }
    }
    (judged, bad)
}

/// Reads back, checks structure, saves a screenshot. A program that keeps
/// drawing (btop's graphs) can change the grid between the read-back and
/// the comparison, so up to eight read-backs are tried, 150 ms apart,
/// until one matches; the line says how many it took.
pub(crate) async fn check_frame(shell: &Rc<Shell>, plan: &Plan, lines: &Lines, name: &str) {
    let mut last = None;
    let mut error = None;
    for attempt in 1..=8 {
        match readback(&shell.area) {
            Ok(rb) => {
                let (judged, bad, notes) = structural(shell, &rb);
                let good = judged > 0 && bad * 100 <= judged;
                last = Some((rb, judged, bad, notes, attempt));
                if good {
                    break;
                }
            }
            // Transient: right after a layout change (parking a pane
            // reallocates the area) the area may not have drawn since, and
            // its paintable has no render node until the next frame. Under
            // a loaded host that frame can take longer than one attempt.
            Err(e) => error = Some(e),
        }
        sleep(150).await;
    }
    let Some((rb, judged, bad, notes, attempts)) = last else {
        if let Some(e) = error {
            say(lines, &format!("frame_{name}_error"), e);
        }
        return;
    };
    say(
        lines,
        &format!("frame_{name}"),
        format!(
            "size={}x{} colours={} judged={judged} mismatched={bad} attempts={attempts} {notes}",
            rb.width,
            rb.height,
            colours(&rb)
        ),
    );
    if let Some(dir) = &plan.shots {
        let path = dir.join(format!("{name}.png"));
        match rb.texture.save_to_png(&path) {
            Ok(()) => say(lines, &format!("shot_{name}"), path.display()),
            Err(e) => say(lines, &format!("shot_{name}_error"), e),
        }
    }
}

/// The X11 window id of our window (by a unique title).
pub(crate) async fn x11_window(shell: &Rc<Shell>) -> Option<String> {
    let title = format!("smoke-{}", std::process::id());
    shell.window.set_title(Some(&title));
    for _ in 0..150 {
        sleep(100).await;
        if let Ok(id) = tool("xdotool", &["search", "--name", &title]).await
            && let Some(id) = id.lines().next()
        {
            return Some(id.to_owned());
        }
    }
    None
}

/// Types `text` and Return: XTEST on X11 (the real GTK input path), the
/// core's input handling on Wayland (no input injection there).
pub(crate) async fn type_line(shell: &Rc<Shell>, plan: &Plan, text: &str) {
    if plan.wayland {
        for ch in text.chars() {
            key_event(shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
        }
        key_event(
            shell,
            Key::Named(crabitty_core::input::NamedKey::Enter),
            Modifiers::NONE,
            "\r",
        );
    } else {
        let _ = tool("xdotool", &["type", "--delay", "15", text]).await;
        let _ = tool("xdotool", &["key", "Return"]).await;
    }
    sleep(100).await;
}

pub(crate) fn key_event(shell: &Rc<Shell>, key: Key, mods: Modifiers, text: &str) {
    shell.with_term(|t, host| {
        for kind in [KeyEventKind::Press, KeyEventKind::Release] {
            t.handle_input(
                host,
                InputEvent::Key(KeyInput {
                    event: KeyEvent {
                        key,
                        mods,
                        kind,
                        shifted: None,
                        base_layout: None,
                        text: if kind == KeyEventKind::Press {
                            text.into()
                        } else {
                            String::new()
                        },
                    },
                    physical: None,
                }),
            );
        }
    });
}

/// Ctrl+Shift+`c` (copy and paste bindings).
pub(crate) async fn chord(shell: &Rc<Shell>, plan: &Plan, c: char) {
    if plan.wayland {
        key_event(
            shell,
            Key::Char(c),
            Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0),
            "",
        );
    } else {
        let _ = tool("xdotool", &["key", &format!("ctrl+shift+{c}")]).await;
    }
    sleep(150).await;
}

/// Drags a selection over row `row`, columns `from..=to`.
pub(crate) async fn drag(
    shell: &Rc<Shell>,
    plan: &Plan,
    x11: Option<&str>,
    row: u16,
    from: u16,
    to: u16,
) {
    let Some(g) = shell.with_term(|t, _| t.geometry()) else {
        return;
    };
    let k = g.surface.scale.0.max(0.01) as f64;
    let at = |col: u16, right: bool| {
        let r = g.cell_rect(col, row);
        let x = f64::from(r[0]) + if right { f64::from(r[2]) - 1.0 } else { 1.0 };
        let y = f64::from(r[1]) + f64::from(r[3]) / 2.0;
        (x, y)
    };
    let (a, b) = (at(from, false), at(to, true));
    match (plan.wayland, x11) {
        (false, Some(id)) => {
            let (ax, ay) = ((a.0 / k) as i32, (a.1 / k) as i32);
            let (bx, by) = ((b.0 / k) as i32, (b.1 / k) as i32);
            let mv = |x: i32, y: i32| {
                let (x, y) = (x.to_string(), y.to_string());
                async move {
                    let _ = tool("xdotool", &["mousemove", "--window", id, &x, &y]).await;
                }
            };
            mv(ax, ay).await;
            let _ = tool("xdotool", &["mousedown", "1"]).await;
            sleep(50).await;
            mv((ax + bx) / 2, by).await;
            sleep(50).await;
            mv(bx, by).await;
            sleep(50).await;
            let _ = tool("xdotool", &["mouseup", "1"]).await;
        }
        _ => {
            let ev = |kind, (x, y): (f64, f64)| {
                InputEvent::Mouse(MouseInput {
                    kind,
                    x,
                    y,
                    mods: Modifiers::NONE,
                    clicks: 1,
                })
            };
            shell.with_term(|t, host| {
                t.handle_input(host, ev(MouseInputKind::Press(MouseButton::Left), a));
                t.handle_input(host, ev(MouseInputKind::Motion, b));
                t.handle_input(host, ev(MouseInputKind::Release(MouseButton::Left), b));
            });
        }
    }
    sleep(150).await;
}

/// Reads a clipboard's text through GDK.
pub(crate) async fn clipboard_text(shell: &Rc<Shell>, primary: bool) -> Option<String> {
    let d = WidgetExt::display(&shell.window);
    let cb = if primary {
        d.primary_clipboard()
    } else {
        d.clipboard()
    };
    cb.read_text_future()
        .await
        .ok()
        .flatten()
        .map(|s| s.to_string())
}

/// Resizes from outside; waits for a frame with a different grid.
async fn resize(shell: &Rc<Shell>, plan: &Plan, frames: &Frames, x11: Option<&str>, lines: &Lines) {
    let before = frames.borrow().last().map(|f| f.grid);
    let r = if plan.wayland {
        tool(
            "wlr-randr",
            &["--output", "HEADLESS-1", "--custom-mode", "1000x640"],
        )
        .await
    } else if let Some(id) = x11 {
        tool("xdotool", &["windowsize", id, "900", "520"]).await
    } else {
        Err("no window id".into())
    };
    if let Err(e) = r {
        say(lines, "resize_error", e);
        return;
    }
    let ok = wait(patient(5), || {
        frames.borrow().last().map(|f| f.grid) != before
    })
    .await;
    // The PTY gets the size once it stayed for the window's debounce
    // (100 ms); a shell asked before then still reports the old one.
    sleep(400).await;
    let engine = shell
        .with_term(|t, _| {
            let s = t.pane().lock().size();
            (s.cols, s.rows)
        })
        .unwrap_or_default();
    match frames.borrow().last() {
        Some(f) if ok => say(
            lines,
            "resized",
            format!(
                "grid={}x{} engine={}x{} before={:?} logical={}x{}",
                f.grid.0, f.grid.1, engine.0, engine.1, before, f.logical.0, f.logical.1
            ),
        ),
        _ => say(lines, "resize_error", "no frame with a new grid in time"),
    }
}

/// Rewrites the config file (hot reload).
pub(crate) fn write_config(plan: &Plan, extra: &str) {
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("{BASE_CONFIG}{extra}"));
    }
}

/// The config the tests start with: no blinking (stable read-backs).
pub(crate) const BASE_CONFIG: &str =
    "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n";

async fn shell_scenario(shell: Rc<Shell>, plan: Plan, frames: Frames, lines: Lines) {
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    if let Some(id) = &x11 {
        match tool("xprop", &["-id", id, "WM_CLASS"]).await {
            Ok(c) => say(&lines, "wm_class", c),
            Err(e) => say(&lines, "wm_class_error", e),
        }
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    // Whatever the shell's prompt is, it ends in `$` (or `#` for root).
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    // Start-up rule 3: the icon is set once the first content is shown.
    let icon = wait(patient(3), || shell.window.icon_name().is_some()).await;
    say(
        &lines,
        "icon_name",
        format!(
            "{icon} {:?}",
            shell.window.icon_name().map(|s| s.to_string())
        ),
    );
    settle(&shell, Duration::from_millis(200), Duration::from_secs(3)).await;
    check_frame(&shell, &plan, &lines, "prompt").await;

    // Typed keys reach the shell, which evaluates them.
    type_line(&shell, &plan, "echo typed-$((6*7))").await;
    let typed = wait(patient(5), || grid_contains(&shell, "typed-42")).await;
    say(&lines, "typed", typed);

    // Title (OSC 2, then OSC 0).
    for (osc, want) in [(2, "title-two"), (0, "title-zero")] {
        type_line(&shell, &plan, &format!("printf '\\033]{osc};{want}\\007'")).await;
        let ok = wait(patient(5), || {
            shell.window.title().is_some_and(|t| t == want)
        })
        .await;
        say(&lines, &format!("title_osc{osc}"), ok);
    }
    if let Some(id) = &x11 {
        // Our unique title is gone now; keep the id we found.
        let _ = id;
    }

    // Colour and emoji.
    type_line(
        &shell,
        &plan,
        "clear; printf '\\033[1;31mred \\033[32mgreen \\033[34mblue \\033[43;30m on yellow \\033[m \\360\\237\\246\\200 \\342\\234\\223 caf\\303\\251\\n'",
    )
    .await;
    wait(patient(5), || grid_contains(&shell, "on yellow")).await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(3)).await;
    check_frame(&shell, &plan, &lines, "colour_emoji").await;

    // Selection, copy and paste round trip.
    type_line(&shell, &plan, "clear; echo clip-$((40+2))-board").await;
    wait(patient(5), || {
        grid(&shell).iter().any(|r| r == "clip-42-board")
    })
    .await;
    settle(&shell, Duration::from_millis(200), Duration::from_secs(2)).await;
    let row = grid(&shell)
        .iter()
        .position(|r| r == "clip-42-board")
        .unwrap_or(0) as u16;
    drag(&shell, &plan, x11.as_deref(), row, 0, 12).await;
    say(
        &lines,
        "primary",
        format!("{:?}", clipboard_text(&shell, true).await),
    );
    chord(&shell, &plan, 'c').await;
    say(
        &lines,
        "clipboard",
        format!("{:?}", clipboard_text(&shell, false).await),
    );
    // Paste after `echo pasted:` and run it.
    let before = count_rows(&shell, "pasted:clip-42-board");
    if plan.wayland {
        for ch in "echo pasted:".chars() {
            key_event(&shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
        }
    } else {
        let _ = tool("xdotool", &["type", "--delay", "15", "echo pasted:"]).await;
    }
    chord(&shell, &plan, 'v').await;
    type_line(&shell, &plan, "").await;
    let pasted = wait(patient(5), || {
        count_rows(&shell, "pasted:clip-42-board") > before
    })
    .await;
    say(&lines, "paste", pasted);

    // X11: one notch of the mouse wheel (XTEST button 4, through GTK's
    // scroll controller) scrolls the scrollback by `mouse.scroll_lines`.
    if let Some(id) = &x11 {
        type_line(&shell, &plan, "seq 1 100").await;
        wait(patient(5), || grid(&shell).iter().any(|r| r == "100")).await;
        settle(&shell, Duration::from_millis(200), Duration::from_secs(2)).await;
        let back = |shell: &Rc<Shell>| shell.with_term(|t, _| t.scroll_back()).unwrap_or(0);
        let before = back(&shell);
        if let Some(g) = shell.with_term(|t, _| t.geometry()) {
            let k = g.surface.scale.0.max(0.01) as f64;
            let r = g.cell_rect(5, 5);
            let x = ((f64::from(r[0]) + 1.0) / k) as i32;
            let y = ((f64::from(r[1]) + 1.0) / k) as i32;
            let (x, y) = (x.to_string(), y.to_string());
            let _ = tool("xdotool", &["mousemove", "--window", id, &x, &y]).await;
            let _ = tool("xdotool", &["click", "4"]).await;
        }
        wait(patient(3), || back(&shell) > before).await;
        sleep(200).await;
        say(&lines, "wheel_notch", back(&shell).saturating_sub(before));
        // And down again: the steps below read the bottom of the screen.
        let _ = tool("xdotool", &["click", "5"]).await;
        wait(patient(3), || back(&shell) == before).await;
    }

    // DECCOLM (mode 3, allowed by mode 40): the program asks for 132
    // columns. Where the window can resize (Xvfb has no window manager)
    // it does; where it cannot (cage keeps it maximised) the shell answers
    // with the current surface and the engine returns to the window's
    // grid. Either way engine and frame agree afterwards.
    let engine_size = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| {
                let s = t.pane().lock().size();
                (s.cols, s.rows)
            })
            .unwrap_or_default()
    };
    type_line(&shell, &plan, "printf '\\033[?40h\\033[?3h'").await;
    let wide = wait(Duration::from_secs(3), || {
        frames.borrow().last().is_some_and(|f| f.grid.0 == 132)
    })
    .await;
    sleep(800).await;
    say(
        &lines,
        "deccolm",
        format!(
            "grid132={wide} grid={:?} engine={:?}",
            frames.borrow().last().map(|f| f.grid),
            engine_size(&shell)
        ),
    );
    type_line(&shell, &plan, "printf '\\033[?3l'").await;
    let narrow = wait(Duration::from_secs(3), || {
        frames.borrow().last().is_some_and(|f| f.grid.0 == 80)
    })
    .await;
    sleep(800).await;
    say(
        &lines,
        "deccolm_reset",
        format!(
            "grid80={narrow} grid={:?} engine={:?}",
            frames.borrow().last().map(|f| f.grid),
            engine_size(&shell)
        ),
    );

    // Hot reload: a new background colour reaches the next frame.
    type_line(&shell, &plan, "clear").await;
    settle(&shell, Duration::from_millis(200), Duration::from_secs(2)).await;
    let bg_before = readback(&shell.area).map(|r| dominant(&r)).ok();
    let colours_now = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| format!("{:?}", t.config().colors))
            .unwrap_or_default()
    };
    let before_cfg = colours_now(&shell);
    // Idle shell, no blinking: the next frame is the reload's.
    let n = frames.borrow().len();
    write_config(&plan, "[colors]\nbackground = \"#203040\"\n");
    let t0 = Instant::now();
    let applied = wait(patient(5), || colours_now(&shell) != before_cfg)
        .await
        .then(|| t0.elapsed());
    let framed = wait(patient(2), || frames.borrow().len() > n)
        .await
        .then(|| t0.elapsed());
    let shown = readback(&shell.area).is_ok_and(|rb| {
        dominant(&rb)
            .iter()
            .zip([0x20u8, 0x30, 0x40])
            .all(|(a, b)| a.abs_diff(b) <= 2)
    });
    say(
        &lines,
        "reload_colour",
        format!(
            "shown={shown} before={bg_before:?} applied_ms={:?} frame_ms={:?}",
            applied.map(|d| d.as_millis()),
            framed.map(|d| d.as_millis())
        ),
    );
    // A font size change gives a different grid in the next frame.
    let grid_before = frames.borrow().last().map(|f| f.grid);
    write_config(
        &plan,
        "[colors]\nbackground = \"#203040\"\n[font]\nsize = 20.0\n",
    );
    let changed = wait(patient(5), || {
        frames.borrow().last().map(|f| f.grid) != grid_before
    })
    .await;
    say(
        &lines,
        "reload_font",
        format!(
            "{changed} {:?} -> {:?}",
            grid_before,
            frames.borrow().last().map(|f| f.grid)
        ),
    );

    // Resize from outside; the shell sees the new size.
    resize(&shell, &plan, &frames, x11.as_deref(), &lines).await;
    type_line(&shell, &plan, "clear; stty size").await;
    settle(&shell, Duration::from_millis(200), Duration::from_secs(3)).await;
    let engine = shell
        .with_term(|t, _| {
            let s = t.pane().lock().size();
            format!("{} {}", s.rows, s.cols)
        })
        .unwrap_or_default();
    say(
        &lines,
        "stty_size",
        format!("{} want={engine}", grid_contains(&shell, &engine)),
    );
    check_frame(&shell, &plan, &lines, "after_resize").await;

    // Wayland: a fractional output scale; the framebuffer follows GTK's
    // surface scale and the text is drawn at it.
    if plan.wayland
        && let Some(scale) = plan.scale
    {
        match tool(
            "wlr-randr",
            &["--output", "HEADLESS-1", "--scale", &format!("{scale}")],
        )
        .await
        {
            Ok(_) => {
                let ok = wait(patient(5), || {
                    frames
                        .borrow()
                        .last()
                        .is_some_and(|f| (f.surface_scale - 1.0).abs() > 1e-3)
                })
                .await;
                settle(&shell, Duration::from_millis(300), Duration::from_secs(3)).await;
                match frames.borrow().last() {
                    Some(f) if ok => say(
                        &lines,
                        "scaled",
                        format!(
                            "viewport={:?} logical={}x{} surface_scale={} grid={}x{}",
                            f.viewport,
                            f.logical.0,
                            f.logical.1,
                            f.surface_scale,
                            f.grid.0,
                            f.grid.1
                        ),
                    ),
                    _ => say(&lines, "scale_error", "no frame at a new scale in time"),
                }
                check_frame(&shell, &plan, &lines, "scaled").await;
            }
            Err(e) => say(&lines, "scale_error", e),
        }
    }

    // The program's exit closes the window (shell.on_exit = close).
    say(&lines, "exiting", "");
    type_line(&shell, &plan, "exit").await;
}

async fn app_scenario(shell: Rc<Shell>, plan: Plan, frames: Frames, lines: Lines) {
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    let marker: &[&str] = match plan.app.as_str() {
        "vim" => &["~"],
        "htop" => &["Mem", "Tasks"],
        _ => &["cpu", "mem"],
    };
    let started = wait(patient(15), || {
        let g = grid(&shell);
        marker.iter().all(|m| {
            g.iter()
                .any(|r| r.to_lowercase().contains(&m.to_lowercase()))
        })
    })
    .await;
    say(&lines, "app_started", started);
    settle(&shell, Duration::from_millis(400), Duration::from_secs(5)).await;
    let rows = grid(&shell);
    say(
        &lines,
        "app_rows",
        format!(
            "non_empty={} of {}",
            rows.iter().filter(|r| !r.trim().is_empty()).count(),
            rows.len()
        ),
    );
    if plan.app == "btop" {
        let corners = rows
            .iter()
            .any(|r| r.contains('\u{256d}') || r.contains('\u{250c}'));
        say(&lines, "app_box", corners);
    }
    if plan.app == "vim" {
        let tildes = rows.iter().skip(1).filter(|r| r.as_str() == "~").count();
        say(&lines, "app_tildes", tildes);
    }
    check_frame(&shell, &plan, &lines, &plan.app).await;
    resize(&shell, &plan, &frames, x11.as_deref(), &lines).await;
    settle(&shell, Duration::from_millis(400), Duration::from_secs(5)).await;
    let redrawn = marker.iter().all(|m| {
        grid(&shell)
            .iter()
            .any(|r| r.to_lowercase().contains(&m.to_lowercase()))
    });
    say(&lines, "app_redrawn", redrawn);
    check_frame(&shell, &plan, &lines, &format!("{}_resized", plan.app)).await;
    say(&lines, "exiting", "");
    match plan.app.as_str() {
        "vim" => {
            if plan.wayland {
                for ch in ":q!".chars() {
                    key_event(&shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
                }
                key_event(
                    &shell,
                    Key::Named(crabitty_core::input::NamedKey::Enter),
                    Modifiers::NONE,
                    "\r",
                );
            } else {
                let _ = tool("xdotool", &["key", "Escape"]).await;
                let _ = tool("xdotool", &["type", ":q!"]).await;
                let _ = tool("xdotool", &["key", "Return"]).await;
            }
        }
        _ => {
            if plan.wayland {
                key_event(&shell, Key::Char('q'), Modifiers::NONE, "q");
            } else {
                let _ = tool("xdotool", &["key", "q"]).await;
            }
        }
    }
}

async fn spawn_fail_scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    let shown = wait(patient(5), || grid_contains(&shell, "Cannot start")).await;
    say(&lines, "error_text", shown);
    say(&lines, "error_rows", format!("{:?}", grid(&shell)));
    let banner = shell
        .with_term(|t, _| t.banner().map(str::to_owned))
        .flatten();
    say(&lines, "banner", format!("{banner:?}"));
    sleep(100).await;
    check_frame(&shell, &plan, &lines, "spawn_fail").await;
    say(&lines, "exiting", "");
    match x11 {
        Some(id) => {
            let _ = tool("xdotool", &["windowfocus", "--sync", &id]).await;
            let _ = tool("xdotool", &["key", "q"]).await;
        }
        None => key_event(&shell, Key::Char('q'), Modifiers::NONE, "q"),
    }
}

/// Runs the smoke plan from the environment. Returns the report lines, or
/// an error for a fatal failure (no GL context, backend error).
pub(crate) fn run_from_env() -> Result<Vec<String>, String> {
    let plan = Plan::from_env();
    // The start-up trace, for the plugin marks' order (end-to-end test).
    if let Some(p) = std::env::var_os("SMOKE_TRACE") {
        crabitty_core::trace::init(crabitty_core::trace::TraceSink::File(p.into()));
    }
    if plan.scenario == "plugin_e2e" {
        plugin_e2e::install_host();
    }
    if plan.scenario == "bundled"
        || plan.scenario == "view_tab"
        || (plan.scenario == "sessions" && std::env::var_os("SMOKE_BUNDLED").is_some())
    {
        bundled::install_host();
    }
    startup::set_identity();
    let lines: Lines = Rc::new(RefCell::new(Vec::new()));
    let frames: Frames = Rc::new(RefCell::new(Vec::new()));
    let options = LaunchOptions {
        config: plan.config.clone(),
        command: plan.command().into_iter().map(Into::into).collect(),
        ..LaunchOptions::default()
    };
    let waker = Arc::new(waker::GlibWaker::new());
    let listener = if plan.ipc {
        match crabitty_ipc::Listener::bind() {
            Ok(l) => Some(l),
            Err(e) => {
                say(&lines, "ipc_bind_error", e);
                None
            }
        }
    } else {
        None
    };
    // The restore scenarios start as the product does: from the files in
    // the private folders, with the decision about last time's windows.
    let started = restoring::start(&plan, &waker)
        .or_else(|| project::start(&plan, &waker))
        .or_else(|| sessions::start(&plan, &waker))
        .or_else(|| settings::start(&plan, &waker));
    let (options, prepared, restore) = match started {
        Some(start) => start,
        None => {
            let prepared = bridge::prepare(&options, &[], waker.clone());
            (options, prepared, super::restore::Start::none())
        }
    };
    let (fr, fr2, l2) = (frames.clone(), frames.clone(), lines.clone());
    let started = RefCell::new(false);
    let plan2 = plan.clone();
    let hooks = Hooks {
        on_frame: Some(Box::new(move |_, f| {
            let mut v = fr.borrow_mut();
            if v.len() > 4096 {
                v.drain(..2048);
            }
            v.push(f.clone());
        })),
        on_presented: Some(Box::new(move |shell| {
            if started.replace(true) {
                return;
            }
            let (shell, plan, frames, lines) =
                (shell.clone(), plan2.clone(), fr2.clone(), l2.clone());
            // The toolkit the scenario ran against (CI images differ).
            say(
                &lines,
                "toolkit",
                format!(
                    "gtk {}.{}.{}",
                    gtk4::major_version(),
                    gtk4::minor_version(),
                    gtk4::micro_version()
                ),
            );
            if let Some(gl) = shell.outcome.borrow().gl.clone() {
                say(&lines, "gl", gl);
            }
            if let Some(f) = frames.borrow().first() {
                say(&lines, "first_frame", format!("{f:?}"));
            }
            let ctx = glib::MainContext::default();
            match plan.scenario.as_str() {
                "app" => ctx.spawn_local(app_scenario(shell, plan, frames, lines)),
                "spawn_fail" => ctx.spawn_local(spawn_fail_scenario(shell, plan, lines)),
                "daily" => ctx.spawn_local(daily::daily_scenario(shell, plan, frames, lines)),
                "tab_drag" => ctx.spawn_local(drags::scenario(shell, plan, lines)),
                "pointer_focus" => ctx.spawn_local(pointer::scenario(shell, plan, lines)),
                "notify" => ctx.spawn_local(daily::notify_scenario(shell, plan, lines)),
                "ipc" => ctx.spawn_local(daily::ipc_scenario(shell, plan, lines)),
                "plugins" => ctx.spawn_local(plugins::plugins_scenario(shell, plan, lines)),
                "park" => ctx.spawn_local(park::park_scenario(shell, plan, lines)),
                "plugin_e2e" => ctx.spawn_local(plugin_e2e::scenario(shell, plan, lines)),
                "bundled" => ctx.spawn_local(bundled::scenario(shell, plan, lines)),
                "view_tab" => ctx.spawn_local(views::scenario(shell, plan, lines)),
                "images" => ctx.spawn_local(images::scenario(shell, plan, lines)),
                "window_style" => ctx.spawn_local(style::scenario(shell, plan, lines)),
                "theme_chooser" => ctx.spawn_local(theme_chooser::scenario(shell, plan, lines)),
                "restore" | "placement" => ctx.spawn_local(restoring::scenario(shell, plan, lines)),
                "project" => ctx.spawn_local(project::scenario(shell, plan, lines)),
                "sessions" => ctx.spawn_local(sessions::scenario(shell, plan, lines)),
                "settings" => ctx.spawn_local(settings::scenario(shell, plan, frames, lines)),
                _ => ctx.spawn_local(shell_scenario(shell, plan, frames, lines)),
            };
        })),
        record: true,
    };
    let app_hooks = daily::app_hooks(&lines);
    let outcome = run_ui(RunConfig {
        prepared,
        exit_when: ExitWhen::Closed,
        hooks,
        app_hooks,
        stages: Stages::start(),
        options,
        injected: Vec::new(),
        waker,
        listener,
        restore,
    });
    say(
        &lines,
        "closed_by_exit",
        format!("{:?}", outcome.closed_by_exit),
    );
    for line in outcome.stages.summary().lines() {
        say(&lines, "timing", line);
    }
    let display = gdk::Display::default().map(|d| d.type_().name().to_owned());
    say(&lines, "display", display.unwrap_or_default());
    crabitty_core::trace::finish();
    match outcome.failure {
        Some(e) => Err(e),
        None => Ok(lines.take()),
    }
}
