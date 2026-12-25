//! Phase 3 smoke scenarios (daily-driver spec 21): tabs and splits by
//! chord and by clicking the drawn strip, a divider drag, frames compared
//! with every visible pane's grid, the caption buttons, native menus,
//! close confirmation, palette and search with real key events (X11), a
//! theme switch, a second window and a tab moved into a new window, the
//! settings window writing the config file, About, desktop notifications
//! against a private session bus, and the single-instance server.
//!
//! X11 drives the window with `xdotool` (XTEST: the real GTK input
//! path); Wayland under headless cage has no input devices, so input goes
//! through `Shell::input` (the same `InputEvent`s GTK's controllers
//! produce).

use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crabitty_config::ActionRef;
use crabitty_core::chrome::{CaptionButton, CaptionMode, ChromeHit};
use crabitty_core::input::{Key, Modifiers, MouseButton, NamedKey};
use crabitty_core::{InputEvent, MouseInput, MouseInputKind};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::super::app::AppHooks;
use super::super::window::Shell;
use super::{
    Frames, Lines, Plan, check_frame, dominant, grid, grid_contains, key_event, patient, readback,
    say, settle, sleep, tool, type_line, wait, x11_window,
};

/// Process-level hooks: report mapped windows, notifications and the
/// system appearance as `smoke` lines.
pub(crate) fn app_hooks(lines: &Lines) -> AppHooks {
    let (l1, l2, l3) = (lines.clone(), lines.clone(), lines.clone());
    AppHooks {
        on_window_mapped: Some(Box::new(move |_, us| say(&l1, "window_mapped_us", us))),
        on_notification: Some(Box::new(move |n| {
            say(
                &l2,
                "notification_policy",
                format!("{:?} {:?}", n.title, n.body),
            );
        })),
        on_prefers_dark: Some(Box::new(move |d| {
            say(&l3, "prefers_dark", format!("{d:?}"))
        })),
    }
}

// ------------------------------------------------------------------ input

/// Where the area's (0, 0) is in the X window, in logical pixels (CSD
/// shadow and titlebar around it).
pub(super) fn area_origin(shell: &Shell) -> (f64, f64) {
    let (sx, sy) = shell
        .window
        .native()
        .map_or((0.0, 0.0), |n| n.surface_transform());
    let p = shell
        .area
        .compute_point(&shell.window, &gtk4::graphene::Point::new(0.0, 0.0))
        .map_or((0.0, 0.0), |p| (f64::from(p.x()), f64::from(p.y())));
    (sx + p.0, sy + p.1)
}

/// A press and release (or a double click) at a surface point (physical
/// pixels).
async fn click(
    shell: &Rc<Shell>,
    plan: &Plan,
    x11: Option<&str>,
    at: (f64, f64),
    button: u8,
    clicks: u8,
) {
    let k = shell
        .with_term(|t, _| f64::from(t.geometry().surface.scale.0))
        .unwrap_or(1.0)
        .max(0.01);
    match (plan.wayland, x11) {
        (false, Some(id)) => {
            let o = area_origin(shell);
            let x = (o.0 + at.0 / k).round().to_string();
            let y = (o.1 + at.1 / k).round().to_string();
            let _ = tool("xdotool", &["mousemove", "--window", id, &x, &y]).await;
            sleep(60).await;
            let mut args = vec!["click"];
            let reps = clicks.to_string();
            if clicks > 1 {
                args.extend(["--repeat", &reps, "--delay", "80"]);
            }
            let b = button.to_string();
            args.push(&b);
            let _ = tool("xdotool", &args).await;
        }
        _ => {
            let b = match button {
                2 => MouseButton::Middle,
                3 => MouseButton::Right,
                _ => MouseButton::Left,
            };
            for n in 1..=clicks {
                for kind in [MouseInputKind::Press(b), MouseInputKind::Release(b)] {
                    shell.input(InputEvent::Mouse(MouseInput {
                        kind,
                        x: at.0,
                        y: at.1,
                        mods: Modifiers::NONE,
                        clicks: n,
                    }));
                }
            }
        }
    }
    sleep(200).await;
}

/// A chord: `xdotool key <x>` on X11, the core key on Wayland.
pub(super) async fn keys(shell: &Rc<Shell>, plan: &Plan, x: &str, key: Key, mods: Modifiers) {
    if plan.wayland {
        key_event(shell, key, mods, "");
    } else {
        let _ = tool("xdotool", &["key", "--clearmodifiers", x]).await;
    }
    sleep(200).await;
}

pub(super) fn ctrl_shift() -> Modifiers {
    Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0)
}

/// Typed text without Return.
pub(super) async fn type_text(shell: &Rc<Shell>, plan: &Plan, text: &str) {
    if plan.wayland {
        for ch in text.chars() {
            key_event(shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
        }
    } else {
        let _ = tool("xdotool", &["type", "--delay", "20", text]).await;
    }
    sleep(150).await;
}

pub(super) async fn enter(shell: &Rc<Shell>, plan: &Plan) {
    keys(
        shell,
        plan,
        "Return",
        Key::Named(NamedKey::Enter),
        Modifiers::NONE,
    )
    .await;
}

pub(super) async fn escape(shell: &Rc<Shell>, plan: &Plan) {
    keys(
        shell,
        plan,
        "Escape",
        Key::Named(NamedKey::Escape),
        Modifiers::NONE,
    )
    .await;
}

fn center(r: [u32; 4]) -> (f64, f64) {
    (
        f64::from(r[0]) + f64::from(r[2]) / 2.0,
        f64::from(r[1]) + f64::from(r[3]) / 2.0,
    )
}

fn tabs(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.tabs().len()).unwrap_or(0)
}

pub(super) fn panes(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.layout().panes.len()).unwrap_or(0)
}

fn active(shell: &Rc<Shell>) -> usize {
    shell
        .with_term(|t, _| {
            let a = t.active_tab();
            t.tabs().iter().position(|x| *x == a).unwrap_or(usize::MAX)
        })
        .unwrap_or(usize::MAX)
}

pub(super) fn events(shell: &Rc<Shell>) -> Vec<String> {
    shell.events.borrow().clone()
}

pub(super) fn has_event(shell: &Rc<Shell>, prefix: &str) -> bool {
    shell.events.borrow().iter().any(|e| e.starts_with(prefix))
}

pub(super) fn clear_events(shell: &Rc<Shell>) {
    shell.events.borrow_mut().clear();
}

/// Saves a PNG of any widget as GTK renders it (the settings and About
/// windows).
fn shot_widget(widget: &impl IsA<gtk4::Widget>, plan: &Plan, lines: &Lines, name: &str) {
    let Some(dir) = &plan.shots else { return };
    let w = widget.as_ref();
    let paintable = gtk4::WidgetPaintable::new(Some(w));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(w.width()), f64::from(w.height()));
    let Some(node) = snapshot.to_node() else {
        say(lines, &format!("shot_{name}_error"), "no render node");
        return;
    };
    let Some(renderer) = w.native().and_then(|n| n.renderer()) else {
        say(lines, &format!("shot_{name}_error"), "no renderer");
        return;
    };
    let texture = renderer.render_texture(&node, None);
    let path = dir.join(format!("{name}.png"));
    match texture.save_to_png(&path) {
        Ok(()) => say(lines, &format!("shot_{name}"), path.display()),
        Err(e) => say(lines, &format!("shot_{name}_error"), e),
    }
}

/// The smallest alpha of the GL area as GTK renders it (255: opaque).
fn area_alpha(shell: &Rc<Shell>) -> Option<u8> {
    let area = &shell.area;
    let paintable = gtk4::WidgetPaintable::new(Some(area));
    let snapshot = gtk4::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(area.width()), f64::from(area.height()));
    let node = snapshot.to_node()?;
    let renderer = area.native().and_then(|n| n.renderer())?;
    let texture = renderer.render_texture(&node, None);
    let (w, h) = (texture.width() as usize, texture.height() as usize);
    let mut data = vec![0u8; w * h * 4];
    texture.download(&mut data, w * 4);
    data.as_chunks::<4>().0.iter().map(|p| p[3]).min()
}

/// The toplevels that are not terminal windows (dialogs).
pub(super) fn dialogs(shell: &Rc<Shell>) -> Vec<gtk4::Window> {
    let ours: Vec<gtk4::Window> = shell
        .app()
        .map(|a| a.shells().iter().map(|s| s.window.clone()).collect())
        .unwrap_or_default();
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Window>().ok())
        .filter(|w| w.is_visible() && !ours.contains(w))
        .collect()
}

fn find_button(w: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    if let Some(b) = w.downcast_ref::<gtk4::Button>()
        && b.label().is_some_and(|l| l == label)
    {
        return Some(b.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(b) = find_button(&ch, label) {
            return Some(b);
        }
        c = ch.next_sibling();
    }
    None
}

pub(super) fn labels(w: &gtk4::Widget, out: &mut Vec<String>) {
    if let Some(l) = w.downcast_ref::<gtk4::Label>() {
        out.push(l.text().to_string());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        labels(&ch, out);
        c = ch.next_sibling();
    }
}

/// Answers the open confirmation dialog with the button labelled `label`.
pub(super) async fn answer_dialog(shell: &Rc<Shell>, label: &str) -> bool {
    let found = wait(patient(3), || !dialogs(shell).is_empty()).await;
    if !found {
        return false;
    }
    for d in dialogs(shell) {
        if let Some(b) = find_button(d.upcast_ref(), label) {
            b.emit_clicked();
            sleep(300).await;
            return true;
        }
    }
    false
}

fn menu_visible(shell: &Rc<Shell>) -> bool {
    shell
        .popover
        .borrow()
        .as_ref()
        .is_some_and(|p| p.is_visible())
}

/// Activates entry `index` of the open popover menu.
async fn choose_menu_item(shell: &Rc<Shell>, index: usize) -> bool {
    let pop = shell.popover.borrow().clone();
    let Some(pop) = pop else { return false };
    let ok = WidgetExt::activate_action(&pop, &format!("menu.item-{index}"), None).is_ok();
    pop.popdown();
    sleep(300).await;
    ok
}

/// Closes a window as the user would (the core may ask first).
fn close_window(shell: &Rc<Shell>) {
    shell.window.close();
}

// --------------------------------------------------------------- scenarios

/// The config the daily scenario starts with: a comment the settings
/// window must keep.
const DAILY_CONFIG: &str = "# smoke: this comment survives the settings window\n[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false # inline comment\n\n[splits]\ninactive_dim = 0.35\n";

pub(crate) async fn daily_scenario(shell: Rc<Shell>, plan: Plan, frames: Frames, lines: Lines) {
    let _ = &frames;
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, DAILY_CONFIG);
    }
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    let focus = |id: Option<String>| async move {
        if let Some(id) = id {
            let _ = tool("xdotool", &["windowfocus", "--sync", &id]).await;
        }
    };
    focus(x11.clone()).await;
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    say(
        &lines,
        "caption_mode",
        format!("{:?}", shell.caption_mode()),
    );
    // Nothing of the toolkit's own takes room over the terminal's area (a
    // theme's minimum height for a titlebar once put a blank strip there).
    say(&lines, "toolkit_strip", shell.toolkit_strip());
    let ctrl = Modifiers::CTRL;

    // ---- tabs by chord
    keys(&shell, &plan, "ctrl+shift+t", Key::Char('t'), ctrl_shift()).await;
    let two = wait(patient(5), || tabs(&shell) == 2).await;
    keys(&shell, &plan, "ctrl+shift+t", Key::Char('t'), ctrl_shift()).await;
    let three = wait(patient(5), || tabs(&shell) == 3).await;
    say(
        &lines,
        "tabs_by_chord",
        format!("{two} {three} active={}", active(&shell)),
    );
    keys(&shell, &plan, "ctrl+Tab", Key::Named(NamedKey::Tab), ctrl).await;
    let wrapped = wait(patient(2), || active(&shell) == 0).await;
    keys(
        &shell,
        &plan,
        "ctrl+Page_Down",
        Key::Named(NamedKey::PageDown),
        ctrl,
    )
    .await;
    let next = wait(patient(2), || active(&shell) == 1).await;
    say(&lines, "tab_switch_chord", format!("{wrapped} {next}"));

    // ---- tab by clicking the strip
    let strip = shell.with_term(|t, _| t.strip_layout()).unwrap_or_default();
    say(
        &lines,
        "strip",
        format!("tabs={} height={}", strip.tabs.len(), strip.strip[3]),
    );
    if let Some((_, r, _)) = strip.tabs.get(2) {
        click(&shell, &plan, x11.as_deref(), center(*r), 1, 1).await;
    }
    let clicked = wait(patient(2), || active(&shell) == 2).await;
    say(&lines, "tab_click", clicked);
    // One tab sets a title (OSC 2); the other two show their program.
    type_line(
        &shell,
        &plan,
        "clear; printf '\\033]2;osc-title\\007'; echo tab-three-$((1+2))",
    )
    .await;
    wait(patient(5), || grid_contains(&shell, "tab-three-3")).await;
    wait(patient(3), || {
        shell
            .with_term(|t, _| t.chrome_model().tabs.iter().any(|t| t.title == "osc-title"))
            .unwrap_or(false)
    })
    .await;
    settle(&shell, Duration::from_millis(200), Duration::from_secs(3)).await;
    let titles = shell
        .with_term(|t, _| {
            t.chrome_model()
                .tabs
                .iter()
                .map(|t| t.title.clone())
                .collect::<Vec<_>>()
                .join("|")
        })
        .unwrap_or_default();
    say(&lines, "tab_titles", titles);
    check_frame(&shell, &plan, &lines, "tab_strip").await;
    check_frame(&shell, &plan, &lines, "tabs_inactive").await;

    // ---- split and divider drag
    keys(&shell, &plan, "ctrl+shift+d", Key::Char('d'), ctrl_shift()).await;
    let split = wait(patient(5), || panes(&shell) == 2).await;
    type_line(&shell, &plan, "clear; echo right-pane-ok").await;
    wait(patient(5), || grid_contains(&shell, "right-pane-ok")).await;
    let before = shell
        .with_term(|t, _| t.layout())
        .map(|l| l.panes.iter().map(|(_, r)| r[2]).collect::<Vec<_>>())
        .unwrap_or_default();
    let divider = shell
        .with_term(|t, _| t.layout().dividers.first().map(|(_, r)| *r))
        .flatten();
    if let Some(d) = divider {
        let from = center(d);
        let to = (from.0 + 120.0, from.1);
        match (plan.wayland, x11.as_deref()) {
            (false, Some(id)) => {
                let o = area_origin(&shell);
                let k = shell
                    .with_term(|t, _| f64::from(t.geometry().surface.scale.0))
                    .unwrap_or(1.0);
                let p = |v: (f64, f64)| {
                    (
                        (o.0 + v.0 / k).round().to_string(),
                        (o.1 + v.1 / k).round().to_string(),
                    )
                };
                let (a, b) = (p(from), p(to));
                let mid = p(((from.0 + to.0) / 2.0, from.1));
                let _ = tool("xdotool", &["mousemove", "--window", id, &a.0, &a.1]).await;
                let _ = tool("xdotool", &["mousedown", "1"]).await;
                sleep(80).await;
                let _ = tool("xdotool", &["mousemove", "--window", id, &mid.0, &mid.1]).await;
                sleep(80).await;
                let _ = tool("xdotool", &["mousemove", "--window", id, &b.0, &b.1]).await;
                sleep(80).await;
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
                shell.input(ev(MouseInputKind::Motion, from));
                shell.input(ev(MouseInputKind::Press(MouseButton::Left), from));
                shell.input(ev(MouseInputKind::Motion, to));
                shell.input(ev(MouseInputKind::Release(MouseButton::Left), to));
            }
        }
        sleep(300).await;
    }
    let after = shell
        .with_term(|t, _| t.layout())
        .map(|l| l.panes.iter().map(|(_, r)| r[2]).collect::<Vec<_>>())
        .unwrap_or_default();
    say(
        &lines,
        "split",
        format!(
            "{split} divider={} widths {before:?} -> {after:?}",
            divider.is_some()
        ),
    );
    settle(&shell, Duration::from_millis(300), Duration::from_secs(3)).await;
    check_frame(&shell, &plan, &lines, "split").await;

    // ---- context menu: right click in the pane, run "Select All"
    clear_events(&shell);
    let pane_point = shell
        .with_term(|t, _| t.layout().rect_of(t.focused_pane()).map(center))
        .flatten()
        .unwrap_or((100.0, 100.0));
    say(&lines, "step", "context_click");
    click(&shell, &plan, x11.as_deref(), pane_point, 3, 1).await;
    let menu_open = wait(patient(2), || menu_visible(&shell)).await;
    let shown = events(&shell)
        .into_iter()
        .find(|e| e.starts_with("show_menu"))
        .unwrap_or_default();
    say(&lines, "step", "context_choose");
    // Copy | Paste | Select All | ...
    let ran = choose_menu_item(&shell, 2).await;
    say(&lines, "step", "context_chosen");
    let selected = wait(patient(2), || {
        shell
            .with_term(|t, _| t.selection().is_some())
            .unwrap_or(false)
    })
    .await;
    say(
        &lines,
        "context_menu",
        format!("open={menu_open} ran={ran} selected={selected} {shown}"),
    );

    // ---- tab menu: right click on a tab, run "Duplicate Tab"
    clear_events(&shell);
    let n_tabs = tabs(&shell);
    let strip = shell.with_term(|t, _| t.strip_layout()).unwrap_or_default();
    if let Some((_, r, _)) = strip.tabs.first() {
        click(&shell, &plan, x11.as_deref(), center(*r), 3, 1).await;
    }
    let tab_menu = wait(patient(2), || menu_visible(&shell)).await;
    // Rename | Duplicate | Move to New Window | Close | Close Others
    let ran = choose_menu_item(&shell, 1).await;
    let duplicated = wait(patient(5), || tabs(&shell) == n_tabs + 1).await;
    say(
        &lines,
        "tab_menu",
        format!(
            "open={tab_menu} ran={ran} duplicated={duplicated} {:?}",
            events(&shell)
        ),
    );

    // ---- close confirmation while `sleep` runs
    type_line(&shell, &plan, "clear; sleep 60").await;
    // The program runs once the shell has echoed and started it.
    wait(patient(5), || grid_contains(&shell, "sleep 60")).await;
    sleep(800).await;
    let panes_before = shell.with_term(|t, _| t.pane_ids().len()).unwrap_or(0);
    clear_events(&shell);
    keys(&shell, &plan, "ctrl+shift+w", Key::Char('w'), ctrl_shift()).await;
    // A pane with a program running asks Detach or Close.
    let asked = wait(patient(3), || has_event(&shell, "ask_close")).await;
    let cancelled = answer_dialog(&shell, "Cancel").await;
    let kept = shell.with_term(|t, _| t.pane_ids().len()).unwrap_or(0) == panes_before;
    focus(x11.clone()).await;
    keys(&shell, &plan, "ctrl+shift+w", Key::Char('w'), ctrl_shift()).await;
    let asked_again = wait(patient(3), || {
        events(&shell)
            .iter()
            .filter(|e| e.starts_with("ask_close"))
            .count()
            >= 2
    })
    .await;
    let closed = answer_dialog(&shell, "Close").await;
    let gone = wait(patient(5), || {
        shell.with_term(|t, _| t.pane_ids().len()).unwrap_or(0) + 1 == panes_before
    })
    .await;
    say(
        &lines,
        "confirm_close",
        format!(
            "asked={asked} cancel={cancelled} kept={kept} asked_again={asked_again} close={closed} gone={gone}"
        ),
    );
    focus(x11.clone()).await;

    // ---- palette with real keys: run "Split Down"
    let panes_now = panes(&shell);
    // Which visible panes still hold the context menu's "Select All"
    // selection (drawn in `colors.selection_background` under the
    // palette).
    let selected = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| {
                t.layout()
                    .panes
                    .iter()
                    .filter(|(id, _)| t.pane_selection(*id).is_some())
                    .count()
            })
            .unwrap_or(0)
    };
    say(&lines, "palette_selection", selected(&shell));
    let open_palette = |shell: Rc<Shell>, plan: Plan| async move {
        keys(&shell, &plan, "ctrl+shift+p", Key::Char('p'), ctrl_shift()).await;
        let open = wait(patient(2), || {
            shell.with_term(|t, _| t.palette_open()).unwrap_or(false)
        })
        .await;
        type_text(&shell, &plan, "split down").await;
        sleep(200).await;
        open
    };
    let open = open_palette(shell.clone(), plan.clone()).await;
    check_frame(&shell, &plan, &lines, "palette").await;
    // A click in the focused pane clears the selection; the same palette
    // over the split then covers nothing but its own box.
    escape(&shell, &plan).await;
    let point = shell
        .with_term(|t, _| t.layout().rect_of(t.focused_pane()).map(center))
        .flatten()
        .unwrap_or((100.0, 100.0));
    click(&shell, &plan, x11.as_deref(), point, 1, 1).await;
    let cleared = wait(patient(2), || selected(&shell) == 0).await;
    say(&lines, "selection_cleared", cleared);
    let open = open_palette(shell.clone(), plan.clone()).await && open;
    check_frame(&shell, &plan, &lines, "palette_over_split").await;
    enter(&shell, &plan).await;
    let ran = wait(patient(5), || panes(&shell) == panes_now + 1).await;
    say(&lines, "palette", format!("open={open} ran={ran}"));

    // ---- search with real keys
    type_line(
        &shell,
        &plan,
        "clear; for i in 1 2 3 4 5; do echo needle-$i haystack; done",
    )
    .await;
    wait(patient(5), || grid_contains(&shell, "needle-5")).await;
    keys(&shell, &plan, "ctrl+shift+f", Key::Char('f'), ctrl_shift()).await;
    type_text(&shell, &plan, "needle").await;
    let count = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| {
                t.search_bar(t.focused_pane())
                    .map(|b| b.count_text())
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    };
    let found = wait(patient(5), || {
        let c = count(&shell);
        c.contains("of") || c.contains("match")
    })
    .await;
    sleep(300).await;
    check_frame(&shell, &plan, &lines, "search").await;
    say(&lines, "search", format!("{found} {:?}", count(&shell)));
    escape(&shell, &plan).await;

    // ---- theme switch from the palette
    let bg = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| format!("{:?}", t.config().colors.background))
            .unwrap_or_default()
    };
    let bg_before = bg(&shell);
    let themes_listed = wait(patient(5), || {
        shell
            .with_term(|t, _| t.process_state().themes().is_some())
            .unwrap_or(false)
    })
    .await;
    keys(&shell, &plan, "ctrl+shift+p", Key::Char('p'), ctrl_shift()).await;
    type_text(&shell, &plan, "theme tidepool").await;
    enter(&shell, &plan).await;
    let switched = wait(patient(5), || bg(&shell) != bg_before).await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
    let shown = readback(&shell.area).map(|r| dominant(&r)).ok();
    say(
        &lines,
        "theme_switch",
        format!(
            "listed={themes_listed} switched={switched} {bg_before} -> {} dominant={shown:?}",
            bg(&shell)
        ),
    );
    if escape_if_palette(&shell, &plan).await {
        say(&lines, "theme_palette_left_open", true);
    }

    // ---- a second window in this process (Ctrl+Shift+N)
    let app = shell.app().expect("app");
    keys(&shell, &plan, "ctrl+shift+n", Key::Char('n'), ctrl_shift()).await;
    let second = wait(patient(10), || app.shells().len() == 2).await;
    let other = app.shells().into_iter().find(|s| !Rc::ptr_eq(s, &shell));
    let other_prompt = match &other {
        // The new window runs the user's shell (any prompt).
        Some(o) => wait(patient(10), || grid(o).iter().any(|r| !r.trim().is_empty())).await,
        None => false,
    };
    say(
        &lines,
        "second_window",
        format!(
            "{second} prompt={other_prompt} pid_windows={}",
            app.shells().len()
        ),
    );
    if let Some(o) = other {
        close_window(&o);
        let back = wait(patient(5), || app.shells().len() == 1).await;
        say(&lines, "second_window_closed", back);
    }
    focus(x11.clone()).await;

    // ---- move a tab to a new window (tab menu)
    let n_tabs = tabs(&shell);
    let strip = shell.with_term(|t, _| t.strip_layout()).unwrap_or_default();
    if let Some((_, r, _)) = strip.tabs.first() {
        click(&shell, &plan, x11.as_deref(), center(*r), 3, 1).await;
    }
    wait(patient(2), || menu_visible(&shell)).await;
    let ran = choose_menu_item(&shell, 2).await;
    let moved = wait(patient(10), || app.shells().len() == 2).await;
    say(
        &lines,
        "tab_moved",
        format!(
            "ran={ran} new_window={moved} tabs {n_tabs} -> {}",
            tabs(&shell)
        ),
    );
    if let Some(o) = app.shells().into_iter().find(|s| !Rc::ptr_eq(s, &shell)) {
        let ok = wait(patient(5), || panes(&o) >= 1).await;
        say(
            &lines,
            "tab_moved_window",
            format!("panes={} {ok}", panes(&o)),
        );
        close_window(&o);
        wait(patient(5), || app.shells().len() == 1).await;
    }
    focus(x11.clone()).await;

    // ---- settings window: a toggle and a number write the file
    keys(&shell, &plan, "ctrl+comma", Key::Char(','), ctrl).await;
    let opened = wait(patient(5), || app.settings.borrow().is_some()).await;
    say(&lines, "settings_open", opened);
    if opened {
        sleep(500).await;
        let win = app.settings.borrow().as_ref().map(|s| s.window.clone());
        if let Some(w) = &win {
            wait(patient(3), || w.is_mapped()).await;
            sleep(300).await;
            shot_widget(w, &plan, &lines, "settings");
        }
        let settings_ui = |f: &dyn Fn(&super::super::settings_ui::Settings) -> String| {
            app.settings.borrow().as_ref().map(f).unwrap_or_default()
        };
        // The palette chose the theme for this session: labelled so, and
        // the picker is enabled.
        let theme_row = settings_ui(&|s| {
            s.select_page("appearance");
            let mut text = Vec::new();
            if let Some(r) = s.row("theme") {
                labels(&r, &mut text);
            }
            let sensitive = s.control("theme").is_some_and(|c| c.is_sensitive());
            format!("sensitive={sensitive} {}", text.join("|"))
        });
        say(&lines, "settings_theme_row", &theme_row);
        // Rows without an editor: the reason and a working button.
        let read_only = |page: &str, key: &str| {
            settings_ui(&|s| {
                s.select_page(page);
                let reason = s
                    .row(key)
                    .and_then(|r| super::super::settings_ui::find_named(&r, "read_only_reason"))
                    .is_some();
                let button = s
                    .control(key)
                    .and_then(|c| super::super::settings_ui::find_named(&c, "open_config"))
                    .and_then(|b| b.downcast::<gtk4::Button>().ok());
                match button {
                    Some(b) => {
                        let sensitive = b.is_sensitive();
                        b.emit_clicked();
                        format!("button=true sensitive={sensitive} reason={reason}")
                    }
                    None => format!("button=false reason={reason}"),
                }
            })
        };
        clear_events(&shell);
        let env = read_only("shell", "shell.env");
        let opened = wait(patient(2), || has_event(&shell, "open_file")).await;
        say(
            &lines,
            "settings_read_only",
            format!("env: {env} opened={opened}"),
        );
        // The key list: "Add a key" on Copy records the next key pressed,
        // which is written to [keybinds] at once. The key is handed to the
        // recorder as GDK's event becomes it: a test display gives a key
        // only to the window that has the focus.
        let config_text = || {
            plan.config
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default()
        };
        let record = settings_ui(&|s| {
            s.select_page("keybinds");
            let button = s
                .row("keybinds")
                .and_then(|r| super::super::settings_ui::find_named(&r, "keys:copy"))
                .and_then(|r| super::super::settings_ui::find_named(&r, "key-record"))
                .and_then(|b| b.downcast::<gtk4::Button>().ok());
            match button {
                Some(b) => {
                    b.emit_clicked();
                    "clicked".into()
                }
                None => "no-button".into(),
            }
        });
        let recording = wait(patient(3), || {
            app.settings
                .borrow()
                .as_ref()
                .is_some_and(|s| s.recording())
        })
        .await;
        let chord = crabitty_core::input::KeyEvent {
            key: Key::Named(NamedKey::F(9)),
            mods: Modifiers(Modifiers::CTRL.0 | Modifiers::ALT.0 | Modifiers::SHIFT.0),
            kind: crabitty_core::input::KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        };
        if let Some(s) = app.settings.borrow().as_ref() {
            s.recorded_key(&chord);
        }
        let saved = wait(patient(5), || {
            let t = config_text();
            t.contains("ctrl+alt+shift+f9") && t.contains("\"copy\"")
        })
        .await;
        let stopped = app
            .settings
            .borrow()
            .as_ref()
            .is_some_and(|s| !s.recording());
        say(
            &lines,
            "settings_key_recorded",
            format!("{record} recording={recording} saved={saved} stopped={stopped}"),
        );
        // The status bar's left list: "Remove" on its first item, then
        // "Add" with "cpu" chosen; each writes [status_bar] at once.
        let ordered_button = |name: &'static str| {
            settings_ui(&|s| {
                s.select_page("status_bar");
                let b = s
                    .row("status_bar.left")
                    .and_then(|r| super::super::settings_ui::find_named(&r, name))
                    .and_then(|b| b.downcast::<gtk4::Button>().ok());
                match b {
                    Some(b) => {
                        b.emit_clicked();
                        "clicked".into()
                    }
                    None => "no-button".into(),
                }
            })
        };
        let removed = ordered_button("item-remove");
        let removed_saved = wait(patient(5), || config_text().contains("left = [\"host\"]")).await;
        // The rows are built again after the reload: the choice is made
        // in the new ones.
        sleep(500).await;
        let chosen = settings_ui(&|s| {
            s.select_page("status_bar");
            let pick = s
                .row("status_bar.left")
                .and_then(|r| super::super::settings_ui::find_named(&r, "item-add-choice"))
                .and_then(|d| d.downcast::<gtk4::DropDown>().ok());
            let Some(pick) = pick else {
                return "no-choice".into();
            };
            let list = pick.model().and_downcast::<gtk4::StringList>();
            let at = list
                .and_then(|l| (0..l.n_items()).find(|i| l.string(*i).as_deref() == Some("cpu")));
            match at {
                Some(i) => {
                    pick.set_selected(i);
                    "chosen".into()
                }
                None => "no-cpu".into(),
            }
        });
        let added = ordered_button("item-add");
        let added_saved = wait(patient(5), || {
            config_text().contains("left = [\"host\", \"cpu\"]")
        })
        .await;
        say(
            &lines,
            "settings_ordered",
            format!("{removed} saved={removed_saved} {chosen} {added} saved={added_saved}"),
        );
        // The row's button opens the theme chooser, which saves the theme
        // to the file and drops the session's.
        let chooser = settings_ui(&|s| {
            s.select_page("appearance");
            let button = s
                .control("theme")
                .and_then(|c| super::super::settings_ui::find_named(&c, "choose_theme"))
                .and_then(|b| b.downcast::<gtk4::Button>().ok());
            match button {
                Some(b) => {
                    b.emit_clicked();
                    "button".into()
                }
                None => "no-button".into(),
            }
        });
        let picked = if chooser == "button" {
            use super::super::theme_chooser::Press;
            wait(patient(5), || app.theme_chooser.borrow().is_some()).await;
            let ready = wait(patient(10), || {
                app.theme_chooser
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.loaded())
            })
            .await;
            let chosen = app.theme_chooser.borrow().as_ref().is_some_and(|c| {
                let found = c.select("abyssal");
                if found {
                    c.press(Press::Single);
                }
                found
            });
            match (ready, chosen) {
                (true, true) => "picked".to_owned(),
                (false, _) => "no-list".to_owned(),
                (_, false) => "no-abyssal".to_owned(),
            }
        } else {
            chooser
        };
        let saved = wait(patient(5), || {
            plan.config
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .is_some_and(|t| t.contains("abyssal"))
        })
        .await;
        let session_cleared = shell
            .with_term(|t, _| t.process_state().config().theme().is_none())
            .unwrap_or(false);
        let applied = wait(patient(5), || {
            shell
                .with_term(|t, _| format!("{:?}", t.config().theme).contains("abyssal"))
                .unwrap_or(false)
        })
        .await;
        say(
            &lines,
            "settings_theme",
            format!("{picked} saved={saved} session_cleared={session_cleared} applied={applied}"),
        );
        let chooser = app
            .theme_chooser
            .borrow()
            .as_ref()
            .map(|c| c.window.clone());
        if let Some(w) = chooser {
            w.close();
            wait(patient(3), || app.theme_chooser.borrow().is_none()).await;
        }
        // A toggle: cursor.blink.
        let toggled = settings_control(&app, "cursor", "cursor.blink", |c| {
            c.downcast_ref::<gtk4::Switch>()
                .map(|s| s.set_active(true))
                .is_some()
        });
        let blink = wait(patient(5), || {
            shell
                .with_term(|t, _| t.config().cursor.blink)
                .unwrap_or(false)
        })
        .await;
        // A number: font.size.
        let numbered = settings_control(&app, "text", "font.size", |c| {
            c.downcast_ref::<gtk4::SpinButton>()
                .map(|s| s.set_value(15.0))
                .is_some()
        });
        let sized = wait(patient(5), || {
            shell
                .with_term(|t, _| (t.config().font.size - 15.0).abs() < 0.01)
                .unwrap_or(false)
        })
        .await;
        let text = plan
            .config
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let status = app
            .settings
            .borrow()
            .as_ref()
            .map(|s| s.status())
            .unwrap_or_default();
        say(
            &lines,
            "settings_write",
            format!(
                "toggle={toggled} reloaded_blink={blink} number={numbered} reloaded_size={sized} comment_kept={} inline_kept={} status={status:?}",
                text.contains("# smoke: this comment survives the settings window"),
                text.contains("# inline comment"),
            ),
        );
        say(&lines, "settings_file", format!("{text:?}"));
        if let Some(w) = win {
            shot_widget(&w, &plan, &lines, "settings_after");
            w.close();
        }
    }
    // Back to a blinking-free cursor for stable frames.
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, DAILY_CONFIG);
    }

    // ---- transparency with hot reload (spec 16)
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("{DAILY_CONFIG}\n[window]\nopacity = 0.5\n"));
    }
    let translucent = wait(patient(5), || {
        shell.window.has_css_class("translucent-background")
    })
    .await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
    let alpha = area_alpha(&shell);
    check_frame(&shell, &plan, &lines, "translucent").await;
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, DAILY_CONFIG);
    }
    let opaque = wait(patient(5), || {
        !shell.window.has_css_class("translucent-background")
    })
    .await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
    say(
        &lines,
        "translucency",
        format!(
            "on={translucent} min_alpha={alpha:?} off={opaque} alpha_after={:?}",
            area_alpha(&shell)
        ),
    );

    // ---- glass with hot reload: translucent at full opacity, and back
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, format!("{DAILY_CONFIG}\n[window]\nstyle = \"glass\"\n"));
    }
    let glass_now = |shell: &Rc<Shell>| shell.with_term(|t, _| t.glass()) == Some(true);
    let glass_on = wait(patient(5), || {
        shell.window.has_css_class("translucent-background") && glass_now(&shell)
    })
    .await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
    let glass_alpha = area_alpha(&shell);
    // Glass asks for blur only where a compositor can give it; no test
    // display can, and GTK would draw the blur itself in every frame.
    let blur_asked = shell.window.has_css_class("blurred-background");
    if let Some(p) = &plan.config {
        let _ = std::fs::write(p, DAILY_CONFIG);
    }
    let glass_off = wait(patient(5), || {
        !shell.window.has_css_class("translucent-background") && !glass_now(&shell)
    })
    .await;
    settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
    say(
        &lines,
        "glass",
        format!(
            "on={glass_on} min_alpha={glass_alpha:?} off={glass_off} alpha_after={:?} \
             blur_asked={blur_asked}",
            area_alpha(&shell)
        ),
    );

    // ---- About
    shell.menu_chosen(ActionRef::parse("show_about").expect("action id"));
    let about = wait(patient(5), || app.about.borrow().is_some()).await;
    let mut text = Vec::new();
    let about_window = app.about.borrow().clone();
    if let Some(w) = about_window {
        wait(patient(3), || w.is_mapped()).await;
        sleep(300).await;
        labels(w.upcast_ref(), &mut text);
        shot_widget(&w, &plan, &lines, "about");
        let pictures = has_picture(w.upcast_ref());
        say(
            &lines,
            "about_picture",
            format!(
                "{pictures} built_with_asset={}",
                super::super::about::has_avatar()
            ),
        );
        w.close();
    }
    say(&lines, "about", format!("{about} {text:?}"));

    // ---- Help: one window, opened again at a page, the key sheet filtered
    {
        use super::super::help;
        shell.menu_chosen(ActionRef::parse("open_help").expect("action id"));
        let opened = wait(patient(5), || help::facts().is_some_and(|f| f.2 == 1)).await;
        let first = help::facts();
        help::set_filter("help");
        let filtered = help::facts().map(|f| f.1);
        shell.menu_chosen(ActionRef::parse("open_help:closing").expect("action id"));
        let again = wait(patient(5), || {
            help::facts().is_some_and(|f| f.0 == "closing")
        })
        .await;
        let second = help::facts();
        help::close();
        let gone = wait(patient(5), || help::facts().is_none()).await;
        say(
            &lines,
            "help",
            format!(
                "opened={opened} part={} lines={} filtered={} again={again} part={} windows={} \
                 closed={gone}",
                first.as_ref().map_or("-", |f| f.0.as_str()),
                first.as_ref().is_some_and(|f| f.1 > 10),
                filtered.is_some_and(|n| n >= 1 && first.as_ref().is_some_and(|f| n < f.1)),
                second.as_ref().map_or("-", |f| f.0.as_str()),
                second.as_ref().map_or(0, |f| f.2),
            ),
        );
    }

    // ---- drawn caption: buttons and a drag
    if shell.caption_mode() == CaptionMode::Drawn {
        settle(&shell, Duration::from_millis(300), Duration::from_secs(2)).await;
        check_frame(&shell, &plan, &lines, "caption").await;
        if plan.wayland && plan.fixed_outputs {
            say(
                &lines,
                "caption_125",
                "skipped: the compositor cannot change its outputs",
            );
        } else if plan.wayland {
            let scale_of = |shell: &Rc<Shell>| {
                shell
                    .with_term(|t, _| t.geometry().surface.scale.0)
                    .unwrap_or(1.0)
            };
            let output = ["--output", "HEADLESS-1", "--scale"];
            let scaled_up = tool("wlr-randr", &[output[0], output[1], output[2], "1.25"]).await;
            if scaled_up.is_ok() {
                let scaled = wait(patient(5), || (scale_of(&shell) - 1.25).abs() < 0.01).await;
                settle(&shell, Duration::from_millis(300), Duration::from_secs(3)).await;
                // Only a surface really at 1.25 is worth a screenshot (a
                // compositor without fractional scaling shrinks the
                // logical size instead).
                say(&lines, "caption_125", scaled);
                if scaled {
                    check_frame(&shell, &plan, &lines, "caption_125").await;
                }
                let _ = tool("wlr-randr", &[output[0], output[1], output[2], "1"]).await;
                wait(patient(5), || (scale_of(&shell) - 1.0).abs() < 0.01).await;
                settle(&shell, Duration::from_millis(300), Duration::from_secs(3)).await;
            }
        }
        let strip = shell.with_term(|t, _| t.strip_layout()).unwrap_or_default();
        let button = |b: CaptionButton| {
            strip
                .buttons
                .iter()
                .find(|(x, _)| *x == b)
                .map(|(_, r)| center(*r))
        };
        clear_events(&shell);
        if let Some(p) = button(CaptionButton::Maximize) {
            click(&shell, &plan, x11.as_deref(), p, 1, 1).await;
        }
        let max = wait(patient(2), || has_event(&shell, "toggle_maximize")).await;
        if let Some(p) = button(CaptionButton::Minimize) {
            click(&shell, &plan, x11.as_deref(), p, 1, 1).await;
        }
        let min = wait(patient(2), || has_event(&shell, "minimize")).await;
        // A point of the drag area: right of the profile menu, left of
        // the buttons, below the resize band.
        let drag_at = {
            let left = f64::from(strip.profile_menu[0] + strip.profile_menu[2]) + 20.0;
            let y = f64::from(strip.strip[1] + strip.strip[3] / 2);
            (left, y)
        };
        let hit = shell.with_term(|t, _| t.chrome_hit(drag_at.0, drag_at.1));
        if plan.wayland {
            click(&shell, &plan, x11.as_deref(), drag_at, 1, 1).await;
        } else if let Some(id) = x11.as_deref() {
            // A press without a release: the compositor (here GDK's own
            // emulation without a window manager) takes the move over.
            let o = area_origin(&shell);
            let k = shell
                .with_term(|t, _| f64::from(t.geometry().surface.scale.0))
                .unwrap_or(1.0);
            let x = (o.0 + drag_at.0 / k).round().to_string();
            let y = (o.1 + drag_at.1 / k).round().to_string();
            let _ = tool("xdotool", &["mousemove", "--window", id, &x, &y]).await;
            let _ = tool("xdotool", &["mousedown", "1"]).await;
            sleep(150).await;
            let _ = tool("xdotool", &["mousemove_relative", "--", "30", "10"]).await;
            sleep(150).await;
            let _ = tool("xdotool", &["mouseup", "1"]).await;
            sleep(200).await;
        }
        let moved = wait(patient(2), || has_event(&shell, "begin_move")).await;
        click(&shell, &plan, x11.as_deref(), drag_at, 3, 1).await;
        let menu = wait(patient(2), || has_event(&shell, "show_window_menu")).await;
        say(
            &lines,
            "caption",
            format!(
                "maximize={max} minimize={min} drag_hit={hit:?} begin_move={moved} window_menu={menu} {:?}",
                events(&shell)
            ),
        );
        // Unminimise for the rest.
        shell.window.present();
        sleep(300).await;
        focus(x11.clone()).await;
        // The close button closes the window (nothing runs: no question).
        clear_events(&shell);
        type_line(&shell, &plan, "clear").await;
        say(&lines, "exiting", "");
        let strip = shell.with_term(|t, _| t.strip_layout()).unwrap_or_default();
        let close = strip
            .buttons
            .iter()
            .find(|(b, _)| *b == CaptionButton::Close)
            .map(|(_, r)| center(*r));
        // Every pane of the window still runs a shell only; close it
        // through the drawn button.
        if let Some(p) = close {
            let hit = shell.with_term(|t, _| t.chrome_hit(p.0, p.1));
            say(&lines, "close_hit", format!("{hit:?}"));
            click(&shell, &plan, x11.as_deref(), p, 1, 1).await;
            // A running program would ask; nothing runs, so it closes.
            if wait(Duration::from_secs(2), || !dialogs(&shell).is_empty()).await {
                answer_dialog(&shell, "Close").await;
            }
        }
        return;
    }
    say(&lines, "exiting", "");
    // No caption to click: the window menu's close, as the user would.
    shell.window.close();
    if wait(Duration::from_secs(2), || !dialogs(&shell).is_empty()).await {
        answer_dialog(&shell, "Close").await;
    }
}

fn has_picture(w: &gtk4::Widget) -> bool {
    if w.is::<gtk4::Picture>() {
        return true;
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if has_picture(&ch) {
            return true;
        }
        c = ch.next_sibling();
    }
    false
}

/// Closes the palette if a step left it open.
async fn escape_if_palette(shell: &Rc<Shell>, plan: &Plan) -> bool {
    let open = shell.with_term(|t, _| t.palette_open()).unwrap_or(false);
    if open {
        escape(shell, plan).await;
    }
    open
}

/// Runs `f` on the control of `key` on settings page `page`.
fn settings_control(
    app: &Rc<super::super::app::App>,
    page: &str,
    key: &str,
    f: impl FnOnce(&gtk4::Widget) -> bool,
) -> bool {
    let s = app.settings.borrow();
    let Some(s) = s.as_ref() else { return false };
    s.select_page(page);
    match s.control(key) {
        Some(c) => f(&c),
        None => false,
    }
}

// ----------------------------------------------------------- notifications

/// Desktop notifications against the session bus the test provides (a
/// private `dbus-daemon` with the fake service of `fakebus`, or none at
/// all for the quiet-failure case).
pub(crate) async fn notify_scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    if let Some(p) = &plan.config {
        let _ = std::fs::write(
            p,
            "[sessiond]\ndefault_persistent = false\n\n[cursor]\nblink = false\n[notifications]\nwhen = \"always\"\n",
        );
    }
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    // Let the watcher pick the config up.
    let applied = wait(patient(5), || {
        shell
            .with_term(|t, _| {
                t.config().notifications.when == crabitty_config::model::NotifyWhen::Always
            })
            .unwrap_or(false)
    })
    .await;
    say(&lines, "notify_config", applied);
    let first_pane = shell.with_term(|t, _| t.focused_pane());
    // Tab 1 notifies a second from now, while tab 2 is selected.
    type_line(
        &shell,
        &plan,
        "clear; sleep 1.5; printf '\\033]777;notify;Build <done>;a&b <i>x</i>\\007'",
    )
    .await;
    keys(&shell, &plan, "ctrl+shift+t", Key::Char('t'), ctrl_shift()).await;
    wait(patient(5), || tabs(&shell) == 2).await;
    let policy = wait(patient(8), || has_event(&shell, "notification")).await;
    say(&lines, "notified", policy);
    // The fake service clicks it; the pane of tab 1 gets focus. Without
    // a server nothing clicks.
    let limit = if std::env::var_os("SMOKE_NO_SERVER").is_some() {
        Duration::from_millis(500)
    } else {
        patient(8)
    };
    let focused = wait(limit, || {
        let pane = shell.with_term(|t, _| t.focused_pane());
        pane.is_some() && pane == first_pane && active(&shell) == 0
    })
    .await;
    say(&lines, "notification_click_focused", focused);
    // Replacement: a second notification that replaces the first.
    if let Some(app) = shell.app() {
        let (w, tab, pane) = shell
            .with_term(|t, _| (t.id(), t.active_tab(), t.focused_pane()))
            .expect("state");
        let first = crabitty_core::notify::DesktopNotification {
            id: crabitty_core::notify::NotificationId(9001),
            title: "Command finished".into(),
            body: "in smoke".into(),
            source: (w, tab, pane),
            replaces: None,
            urgency: None,
        };
        app.show_notification(&first);
        sleep(500).await;
        let second = crabitty_core::notify::DesktopNotification {
            id: crabitty_core::notify::NotificationId(9002),
            replaces: Some(first.id),
            title: "Command failed (exit 1)".into(),
            ..first.clone()
        };
        app.show_notification(&second);
        sleep(800).await;
    }
    // The terminal still works afterwards (also with no service at all).
    type_line(&shell, &plan, "clear; echo after-$((2+3))").await;
    let alive = wait(patient(5), || grid_contains(&shell, "after-5")).await;
    say(&lines, "alive_after_notify", alive);
    say(&lines, "exiting", "");
    shell_quit(&shell);
}

/// Ends the process: every window closes without questions.
fn shell_quit(shell: &Rc<Shell>) {
    if let Some(app) = shell.app() {
        for s in app.shells() {
            s.with_term(|t, host| {
                for id in t.pane_ids() {
                    if let Some(p) = t.pane_by_id(id) {
                        p.terminate();
                    }
                }
                host.close(None);
            });
        }
    }
}

// --------------------------------------------------------- single instance

/// The single-instance server: second launches through the real launcher
/// open windows (and a tab) in this process; each launch is timed from
/// spawn to the launcher's exit (the `Done` reply) and to
/// `window_mapped` in this process.
pub(crate) async fn ipc_scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    let Some(app) = shell.app() else { return };
    let Some(launcher) = plan.launcher.clone().filter(|p| p.is_file()) else {
        say(&lines, "ipc_skipped", "no launcher binary");
        say(&lines, "exiting", "");
        shell_quit(&shell);
        return;
    };
    // Wait for the server (it starts after the first frame).
    sleep(300).await;
    let mapped: Rc<std::cell::RefCell<Vec<i64>>> = Rc::default();
    {
        let m = mapped.clone();
        let l = lines.clone();
        app.hooks.borrow_mut().on_window_mapped = Some(Box::new(move |_, us| {
            say(&l, "window_mapped_us", us);
            m.borrow_mut().push(us);
        }));
    }
    let pid = std::process::id();
    let mut done_ms = Vec::new();
    let mut mapped_ms = Vec::new();
    for i in 0..plan.runs {
        let before = mapped.borrow().len();
        let t0 = glib::monotonic_time();
        let (code, t_done) = run_launcher(&launcher, &["-e", "sh", "-c", "sleep 60"]).await;
        let ok = wait(patient(5), || mapped.borrow().len() > before).await;
        let t_map = mapped.borrow().last().copied().unwrap_or(t0);
        done_ms.push((t_done - t0) as f64 / 1000.0);
        if ok {
            mapped_ms.push((t_map - t0) as f64 / 1000.0);
        }
        say(
            &lines,
            "ipc_open",
            format!(
                "run={i} code={code:?} done_ms={:.2} mapped={ok} mapped_ms={:.2} windows={}",
                (t_done - t0) as f64 / 1000.0,
                (t_map - t0) as f64 / 1000.0,
                app.shells().len()
            ),
        );
        // Keep at most one extra window around.
        if i + 1 < plan.runs {
            for s in app.shells().into_iter().filter(|s| !Rc::ptr_eq(s, &shell)) {
                s.with_term(|t, host| {
                    for id in t.pane_ids() {
                        if let Some(p) = t.pane_by_id(id) {
                            p.terminate();
                        }
                    }
                    host.close(None);
                });
            }
            wait(patient(5), || app.shells().len() == 1).await;
        }
    }
    let stats = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        let med = v.get(v.len() / 2).copied().unwrap_or(f64::NAN);
        let p95 = v
            .get(((v.len() as f64) * 0.95).ceil() as usize - 1)
            .copied()
            .unwrap_or(f64::NAN);
        format!("n={} median={med:.2} p95={p95:.2}", v.len())
    };
    say(&lines, "ipc_done_stats", stats(&mut done_ms));
    say(&lines, "ipc_mapped_stats", stats(&mut mapped_ms));
    say(
        &lines,
        "ipc_windows_in_pid",
        format!("pid={pid} windows={}", app.shells().len()),
    );
    // `--tab` opens a tab in the most recent window instead.
    let target = app.most_recent();
    let tabs_before = target.as_ref().map_or(0, tabs);
    let (code, _) = run_launcher(&launcher, &["--tab", "-e", "sh"]).await;
    let tabbed = match &target {
        Some(s) => wait(patient(5), || tabs(s) == tabs_before + 1).await,
        None => false,
    };
    say(&lines, "ipc_tab", format!("code={code:?} tab={tabbed}"));
    // An unknown profile is refused.
    let (code, _) = run_launcher(&launcher, &["--profile", "no-such-profile", "-e", "true"]).await;
    say(&lines, "ipc_unknown_profile", format!("code={code:?}"));
    say(&lines, "exiting", "");
    shell_quit(&shell);
}

/// Runs the launcher on a helper thread; returns its exit code and the
/// GLib monotonic time (µs) when it exited.
async fn run_launcher(launcher: &Path, args: &[&str]) -> (Option<i32>, i64) {
    let (tx, rx) = std::sync::mpsc::channel();
    let launcher = launcher.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    std::thread::spawn(move || {
        let status = std::process::Command::new(&launcher)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .status();
        let t = glib::monotonic_time();
        let _ = tx.send((status.ok().and_then(|s| s.code()), t));
    });
    let start = Instant::now();
    loop {
        if let Ok(r) = rx.try_recv() {
            return r;
        }
        if start.elapsed() > Duration::from_secs(30) {
            return (None, glib::monotonic_time());
        }
        // Short polls: the launch takes milliseconds.
        glib::timeout_future(Duration::from_millis(1)).await;
    }
}

#[allow(dead_code)]
fn unused(_: gdk::Rectangle, _: ChromeHit) {}
