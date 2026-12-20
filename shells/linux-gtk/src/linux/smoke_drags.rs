//! Tabs between the ordinary windows of one process (`SMOKE_SCENARIO` =
//! `tab_drag`): "Move Tab to Window…" by its action; a tab dropped on
//! another window, released outside every window and cancelled, through
//! the handlers GTK calls during a drag (`tab_drag`); and on X11 one real
//! pointer drag with XTEST (`xdotool`) out of the window onto the empty
//! desktop, which GTK's own drag and drop carries.
//!
//! A hidden display has no pointer to drag with under Wayland (headless
//! cage has no input devices), so there the drag begins as the core asks
//! for it with a stand-in for GTK's drag ([`tab_drag::State::fake`]) and
//! the scenario calls what GTK would call: `over`, `dropped` and the drag's
//! `cancel`. The X11 run does the same, and the real drag besides.
//!
//! Every program keeps running: the shell of each moved tab answers a
//! command afterwards.

use std::rc::Rc;

use crabitty_config::ActionRef;
use crabitty_core::input::{Key, Modifiers, MouseButton, NamedKey};
use crabitty_core::layout::TabId;
use crabitty_core::{InputEvent, MouseInput, MouseInputKind};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::super::app::App;
use super::super::tab_drag;
use super::super::window::Shell;
use super::{Lines, Plan, grid, key_event, patient, say, sleep, tool, wait, x11_window};

pub(super) fn perform(shell: &Rc<Shell>, action: &str) -> String {
    let Ok(a) = ActionRef::parse(action) else {
        return format!("bad action {action}");
    };
    shell
        .with_term(|t, h| match t.perform(h, &a) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        })
        .unwrap_or_else(|| "busy".into())
}

pub(super) fn tabs(shell: &Rc<Shell>) -> usize {
    shell.with_term(|t, _| t.tabs().len()).unwrap_or(0)
}

fn active(shell: &Rc<Shell>) -> Option<TabId> {
    shell.with_term(|t, _| t.active_tab())
}

/// A shell's prompt on the visible rows of the window's focused pane.
fn prompt(shell: &Rc<Shell>) -> bool {
    grid(shell)
        .iter()
        .any(|r| r.ends_with('$') || r.ends_with('#'))
}

/// Types `text` and Enter into the window's focused pane (the core's own
/// key handling, the same on both displays).
fn typed(shell: &Rc<Shell>, text: &str) {
    for ch in text.chars() {
        key_event(shell, Key::Char(ch), Modifiers::NONE, &ch.to_string());
    }
    key_event(shell, Key::Named(NamedKey::Enter), Modifiers::NONE, "\r");
}

/// The window's focused pane runs a shell that answers: `echo` of a sum
/// shows its result.
async fn answers(shell: &Rc<Shell>, n: u32) -> bool {
    let _ = wait(patient(10), || prompt(shell)).await;
    typed(shell, &format!("echo alive{n}-$(({n}*2))"));
    let want = format!("alive{n}-{}", n * 2);
    wait(patient(10), || grid(shell).iter().any(|r| r.trim() == want)).await
}

/// The middle of the selected tab in the strip, physical pixels, and the
/// strip's height.
fn selected_tab(shell: &Rc<Shell>) -> Option<((f64, f64), f64)> {
    shell
        .with_term(|t, _| {
            let strip = t.strip_layout();
            let a = t.active_tab();
            let r = strip.tabs.iter().find(|(id, _, _)| *id == a)?.1;
            Some((
                (
                    f64::from(r[0]) + f64::from(r[2]) / 2.0,
                    f64::from(r[1]) + f64::from(r[3]) / 2.0,
                ),
                f64::from(strip.height()),
            ))
        })
        .flatten()
}

/// The left quarter of the first tab of `shell`'s strip, logical pixels
/// (where GTK's drop target reports a drag).
pub(super) fn first_tab_point(shell: &Rc<Shell>) -> Option<(f64, f64)> {
    let k = shell.scale_now().max(f64::MIN_POSITIVE);
    shell
        .with_term(|t, _| {
            let r = t.strip_layout().tabs.first()?.1;
            Some((
                (f64::from(r[0]) + f64::from(r[2]) / 4.0) / k,
                (f64::from(r[1]) + f64::from(r[3]) / 2.0) / k,
            ))
        })
        .flatten()
}

/// Presses the selected tab and moves the pointer well below the strip,
/// as the core hears it: the core then asks for the platform's drag.
pub(super) fn drag_out(shell: &Rc<Shell>) {
    let Some(((x, y), h)) = selected_tab(shell) else {
        return;
    };
    let ev = |kind, x, y| {
        InputEvent::Mouse(MouseInput {
            kind,
            x,
            y,
            mods: Modifiers::NONE,
            clicks: 1,
        })
    };
    shell.with_term(|t, host| {
        t.handle_input(host, ev(MouseInputKind::Press(MouseButton::Left), x, y));
        t.handle_input(host, ev(MouseInputKind::Motion, x, y + h * 3.0 + 20.0));
    });
}

/// What GTK would do for a drop of the drag under way on `target`'s first
/// tab: the drag passes over it, then is dropped there. Whether the
/// window said it takes it, where it would go, and whether the drop was
/// taken.
pub(super) fn drop_on_first_tab(app: &Rc<App>, target: &Rc<Shell>) -> (bool, Option<usize>, bool) {
    let Some((x, y)) = first_tab_point(target) else {
        return (false, None, false);
    };
    let k = target.scale_now();
    let over = tab_drag::over(&Rc::downgrade(target), x, y) == gdk::DragAction::MOVE;
    let index = target
        .with_term(|t, _| t.tab_drop_index(x * k, y * k))
        .flatten();
    let dropped = app
        .tab_drag
        .token_value()
        .is_some_and(|v| tab_drag::dropped(target, &v, x, y).is_some());
    (over, index, dropped)
}

/// Every window closes without a question (the run ends with the last).
fn close_all(app: &Rc<App>) {
    for s in app.shells() {
        s.with_term(|_, host| host.close(None));
    }
}

/// The windows other than `keep` close without a question.
fn close_others(app: &Rc<App>, keep: &Rc<Shell>) {
    for s in app.shells() {
        if !Rc::ptr_eq(&s, keep) {
            s.with_term(|_, host| host.close(None));
        }
    }
}

/// New tabs in `shell` until it has `n`, each at its prompt.
async fn tabs_up_to(shell: &Rc<Shell>, n: usize) -> bool {
    while tabs(shell) < n {
        let before = tabs(shell);
        perform(shell, "new_tab");
        if !wait(patient(10), || tabs(shell) > before).await {
            return false;
        }
    }
    wait(patient(10), || prompt(shell)).await
}

/// A real pointer drag with XTEST: the selected tab of `shell` pressed,
/// pulled down out of the strip, then onto the empty desktop (the bottom
/// right corner of the 1280 by 800 screen, outside the window) and let go.
async fn real_drag_out(shell: &Rc<Shell>, id: &str) -> bool {
    let Some(((x, y), h)) = selected_tab(shell) else {
        return false;
    };
    let k = shell.scale_now().max(f64::MIN_POSITIVE);
    let (x, y, h) = (x / k, y / k, h / k);
    let at = |x: f64, y: f64| (x.round().to_string(), y.round().to_string());
    let (px, py) = at(x, y);
    let mut ok = tool("xdotool", &["mousemove", "--window", id, &px, &py])
        .await
        .is_ok();
    sleep(100).await;
    ok &= tool("xdotool", &["mousedown", "1"]).await.is_ok();
    sleep(100).await;
    for step in [h * 0.5, h * 3.0 + 20.0, h * 4.0 + 40.0] {
        let (mx, my) = at(x, y + step);
        ok &= tool("xdotool", &["mousemove", "--window", id, &mx, &my])
            .await
            .is_ok();
        sleep(120).await;
    }
    for (sx, sy) in [("900", "700"), ("1270", "790")] {
        ok &= tool("xdotool", &["mousemove", sx, sy]).await.is_ok();
        sleep(150).await;
    }
    ok &= tool("xdotool", &["mouseup", "1"]).await.is_ok();
    sleep(200).await;
    ok
}

pub(crate) async fn scenario(a: Rc<Shell>, plan: Plan, lines: Lines) {
    let Some(app) = a.app() else {
        say(&lines, "no_app", "");
        return;
    };
    let ready = wait(patient(20), || prompt(&a)).await;
    let three = tabs_up_to(&a, 3).await;
    say(&lines, "tabs_ready", format!("{ready} {three}"));

    // ---- a real pointer drag out of the window (X11, XTEST)
    if plan.wayland {
        say(&lines, "real_drag", "skipped");
    } else {
        let id = x11_window(&a).await;
        let before = app.shells().len();
        let ran = match id.as_deref() {
            Some(id) => real_drag_out(&a, id).await,
            None => false,
        };
        let opened = wait(patient(10), || app.shells().len() == before + 1).await;
        let left = tabs(&a);
        let alive = match app.shells().into_iter().find(|s| !Rc::ptr_eq(s, &a)) {
            Some(c) => answers(&c, 9).await,
            None => false,
        };
        say(
            &lines,
            "real_drag",
            format!("ran={ran} new_window={opened} tabs={left} alive={alive}"),
        );
        close_others(&app, &a);
        let _ = wait(patient(10), || app.shells().len() == 1).await;
        let _ = tabs_up_to(&a, 3).await;
    }

    // ---- a second window
    perform(&a, "new_window");
    let second = wait(patient(20), || app.shells().len() == 2).await;
    let Some(b) = app.shells().into_iter().find(|s| !Rc::ptr_eq(s, &a)) else {
        say(&lines, "second_window", "none");
        say(&lines, "exiting", "");
        close_all(&app);
        return;
    };
    let b_ready = wait(patient(20), || prompt(&b)).await;
    say(&lines, "second_window", format!("{second} {b_ready}"));

    // ---- "Move Tab to Window…": with one other window it moves at once
    let (ta, tb) = (tabs(&a), tabs(&b));
    let ran = perform(&a, "move_tab_to_window");
    let moved = wait(patient(10), || tabs(&a) + 1 == ta && tabs(&b) == tb + 1).await;
    let alive = answers(&b, 1).await;
    say(
        &lines,
        "action_move",
        format!(
            "ran={ran} moved={moved} a={} b={} alive={alive}",
            tabs(&a),
            tabs(&b)
        ),
    );

    // ---- dropped on the other window's strip, before its first tab
    let _ = tabs_up_to(&a, 3).await;
    app.tab_drag.fake.set(true);
    let dragged = active(&a);
    let (ta, tb) = (tabs(&a), tabs(&b));
    drag_out(&a);
    let begun = a
        .events
        .borrow()
        .iter()
        .any(|e| e.starts_with("begin_tab_drag"));
    let (over, index, dropped) = drop_on_first_tab(&app, &b);
    let moved = wait(patient(10), || tabs(&a) + 1 == ta && tabs(&b) == tb + 1).await;
    let first = b.with_term(|t, _| t.tabs().first().copied()).flatten() == dragged;
    let alive = answers(&b, 2).await;
    say(
        &lines,
        "drop_onto",
        format!(
            "begun={begun} over={over} index={index:?} dropped={dropped} moved={moved} \
             first={first} alive={alive} a={} b={}",
            tabs(&a),
            tabs(&b)
        ),
    );

    // ---- what is not this process's drag is not taken
    let point = first_tab_point(&b).unwrap_or((10.0, 10.0));
    let idle = tab_drag::over(&Rc::downgrade(&b), point.0, point.1) == gdk::DragAction::empty();
    let foreign = glib::BoxedAnyObject::new(7_u32).to_value();
    let refused = tab_drag::dropped(&b, &foreign, point.0, point.1).is_none();
    say(
        &lines,
        "foreign_drop",
        format!("idle={idle} refused={refused}"),
    );

    // ---- released outside every window: a window of its own
    let _ = tabs_up_to(&a, 2).await;
    let (ta, windows) = (tabs(&a), app.shells().len());
    drag_out(&a);
    tab_drag::fake_cancel(&app, gdk::DragCancelReason::NoTarget);
    let opened = wait(patient(10), || {
        app.shells().len() == windows + 1 && tabs(&a) + 1 == ta
    })
    .await;
    let c = app
        .shells()
        .into_iter()
        .find(|s| !Rc::ptr_eq(s, &a) && !Rc::ptr_eq(s, &b));
    let alive = match &c {
        Some(c) => answers(c, 3).await,
        None => false,
    };
    say(
        &lines,
        "drop_outside",
        format!("opened={opened} a={} alive={alive}", tabs(&a)),
    );

    // ---- cancelled and Escape (a window of several tabs), and a
    // window's only tab released outside (the window the outside drop
    // just left with one)
    let windows = app.shells().len();
    let tb = tabs(&b);
    let kept = |w: &Rc<Shell>, n: usize| tabs(w) == n && app.shells().len() == windows;
    drag_out(&b);
    tab_drag::fake_cancel(&app, gdk::DragCancelReason::UserCancelled);
    sleep(400).await;
    let cancelled = kept(&b, tb);
    drag_out(&b);
    let escaped = tab_drag::escape(&b);
    tab_drag::fake_cancel(&app, gdk::DragCancelReason::NoTarget);
    sleep(400).await;
    let after_escape = kept(&b, tb);
    let only = tabs(&a);
    drag_out(&a);
    tab_drag::fake_cancel(&app, gdk::DragCancelReason::NoTarget);
    sleep(400).await;
    let only_tab = only == 1 && kept(&a, 1);
    say(
        &lines,
        "drag_cancelled",
        format!(
            "cancelled={cancelled} escape={escaped} after_escape={after_escape} \
             only_tab={only_tab}"
        ),
    );
    app.tab_drag.fake.set(false);

    say(&lines, "exiting", "");
    close_all(&app);
}
