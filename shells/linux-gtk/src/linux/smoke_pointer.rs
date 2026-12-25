//! Focus that follows the pointer, and the first press in a pane that has
//! no focus (`SMOKE_SCENARIO` = `pointer_focus`), in a window split into a
//! left and a right pane with known text in each:
//!
//! 1. two pointer moves into the left pane: it takes the focus;
//! 2. the key of `focus_pane:right` (bound by the test's config file): the
//!    right pane has the focus;
//! 3. a motion event at the very same place: the right pane keeps it;
//! 4. a move of two pixels: the right pane keeps it;
//! 5. a move of 40 pixels inside the left pane: the left pane takes it;
//! 6. with `splits.focus_follows_mouse` switched off (the config file
//!    rewritten), one press over the right pane's text, a move and a
//!    release: the right pane has the focus and its text is selected.
//!
//! X11 drives the window with `xdotool` (XTEST, GTK's own event path); a
//! motion at an unchanged place cannot be made there (the server sends
//! none), so step 3 goes through the shell's motion handler with the place
//! GTK last reported. Under Wayland (headless cage has no pointer) every
//! motion goes through that handler twice, as a compositor may repeat a
//! motion at one place, and presses through `Shell::input`.
//!
//! Each step prints `smoke pointer_step<N> focused=<left|right>` (step 6
//! adds the selection); the test's checks read one line per step.

use std::rc::Rc;
use std::time::Duration;

use crabitty_core::input::{Key, Modifiers, MouseButton};
use crabitty_core::layout::PaneId;
use crabitty_core::{InputEvent, MouseInput, MouseInputKind};
use gtk4::prelude::*;

use super::super::window::Shell;
use super::daily::{area_origin, ctrl_shift, keys};
use super::{Lines, Plan, grid, patient, say, settle, sleep, tool, type_line, wait, x11_window};

/// The text the left and the right pane show (what `echo` prints, not
/// what is typed: the typed line holds the sum, not its result).
const LEFT_TEXT: &str = "pf-left-31";
const RIGHT_TEXT: &str = "pf-right-42";

/// The two panes of the split.
#[derive(Clone, Copy)]
struct Panes {
    left: PaneId,
    right: PaneId,
}

impl Panes {
    fn name(self, p: Option<PaneId>) -> String {
        match p {
            Some(p) if p == self.left => "left".into(),
            Some(p) if p == self.right => "right".into(),
            other => format!("{other:?}"),
        }
    }
}

fn focused(shell: &Rc<Shell>) -> Option<PaneId> {
    shell.with_term(|t, _| t.focused_pane())
}

/// The rows of pane `id`, trailing spaces removed.
fn pane_rows(shell: &Rc<Shell>, id: PaneId) -> Vec<String> {
    shell
        .with_term(|t, _| {
            let Some(p) = t.pane_by_id(id) else {
                return Vec::new();
            };
            let p = p.lock();
            (0..p.size().rows)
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

/// A pane's rectangle in logical pixels of the area.
fn rect_logical(shell: &Rc<Shell>, id: PaneId) -> Option<[f64; 4]> {
    let k = shell.pointer_scale().max(0.01);
    let r = shell.with_term(|t, _| t.layout().rect_of(id)).flatten()?;
    Some(r.map(|v| f64::from(v) / k))
}

/// Moves the pointer to (`x`, `y`), logical pixels of the area: XTEST on
/// X11, the shell's motion handler (twice, at one place) under Wayland.
async fn move_to(shell: &Rc<Shell>, plan: &Plan, x11: Option<&str>, (x, y): (f64, f64)) {
    match (plan.wayland, x11) {
        (false, Some(id)) => {
            let o = area_origin(shell);
            let (wx, wy) = (
                (o.0 + x).round().to_string(),
                (o.1 + y).round().to_string(),
            );
            let _ = tool("xdotool", &["mousemove", "--window", id, &wx, &wy]).await;
        }
        _ => {
            shell.pointer_moved(x, y, Modifiers::NONE);
            shell.pointer_moved(x, y, Modifiers::NONE);
        }
    }
    sleep(150).await;
}

/// A left-button event at (`x`, `y`), logical pixels, through the core's
/// input (Wayland).
fn button(shell: &Rc<Shell>, press: bool, (x, y): (f64, f64)) {
    let k = shell.pointer_scale();
    let kind = if press {
        MouseInputKind::Press(MouseButton::Left)
    } else {
        MouseInputKind::Release(MouseButton::Left)
    };
    shell.input(InputEvent::Mouse(MouseInput {
        kind,
        x: x * k,
        y: y * k,
        mods: Modifiers::NONE,
        clicks: 1,
    }));
}

/// Says step `n` with the pane that has the focus once `want` has it or
/// the wait is over (`want` = `None`: after a pause, for a step where
/// nothing is to change).
async fn step(shell: &Rc<Shell>, lines: &Lines, panes: Panes, n: u8, want: Option<PaneId>) {
    match want {
        Some(p) => {
            let _ = wait(patient(2), || focused(shell) == Some(p)).await;
        }
        None => sleep(400).await,
    }
    say(
        lines,
        &format!("pointer_step{n}"),
        format!("focused={}", panes.name(focused(shell))),
    );
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let x11 = if plan.wayland {
        None
    } else {
        x11_window(&shell).await
    };
    if let Some(id) = &x11 {
        let _ = tool("xdotool", &["windowfocus", "--sync", id]).await;
    }
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "prompt", prompt);
    let follows = shell
        .with_term(|t, _| t.config().splits.focus_follows_mouse)
        .unwrap_or(false);
    say(&lines, "pointer_config", format!("follows={follows}"));
    say(&lines, "window_active", shell.window.is_active());

    // ---- a left and a right pane, each with its known text
    type_line(&shell, &plan, "clear; echo pf-left-$((30+1))").await;
    let left_text = wait(patient(5), || {
        grid(&shell).iter().any(|r| r == LEFT_TEXT)
    })
    .await;
    keys(&shell, &plan, "ctrl+shift+d", Key::Char('d'), ctrl_shift()).await;
    let split = wait(patient(5), || {
        shell
            .with_term(|t, _| t.layout().panes.len() == 2)
            .unwrap_or(false)
    })
    .await;
    let _ = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    type_line(&shell, &plan, "clear; echo pf-right-$((40+2))").await;
    let right_text = wait(patient(5), || {
        grid(&shell).iter().any(|r| r == RIGHT_TEXT)
    })
    .await;
    settle(&shell, Duration::from_millis(200), Duration::from_secs(3)).await;
    let mut laid: Vec<(PaneId, [u32; 4])> = shell
        .with_term(|t, _| t.layout().panes)
        .unwrap_or_default();
    laid.sort_by_key(|(_, r)| r[0]);
    let (Some(&(left, _)), Some(&(right, _))) = (laid.first(), laid.get(1)) else {
        say(&lines, "pointer_error", format!("no split: {laid:?}"));
        say(&lines, "exiting", "");
        shell.window.close();
        return;
    };
    let panes = Panes { left, right };
    say(
        &lines,
        "pointer_ready",
        format!(
            "split={split} left_text={left_text} right_text={right_text} focused={}",
            panes.name(focused(&shell))
        ),
    );
    let (Some(l), Some(r)) = (rect_logical(&shell, left), rect_logical(&shell, right)) else {
        say(&lines, "pointer_error", "no pane rectangles");
        say(&lines, "exiting", "");
        shell.window.close();
        return;
    };
    // Every place used below is inside the left pane.
    let p1 = (l[0] + l[2] * 0.2, l[1] + l[3] * 0.5);
    let p2 = (p1.0 + 30.0, p1.1);
    let p4 = (p2.0 + 2.0, p2.1 + 2.0);
    let p5 = (p2.0 + 40.0, p2.1);
    let inside = |p: (f64, f64)| {
        p.0 > l[0] && p.0 < l[0] + l[2] && p.1 > l[1] && p.1 < l[1] + l[3]
    };
    say(
        &lines,
        "pointer_places",
        format!(
            "inside={} left={l:?} right={r:?}",
            [p1, p2, p4, p5].into_iter().all(inside)
        ),
    );

    // 1. Two moves into the left pane.
    move_to(&shell, &plan, x11.as_deref(), p1).await;
    move_to(&shell, &plan, x11.as_deref(), p2).await;
    step(&shell, &lines, panes, 1, Some(left)).await;

    // 2. The key of `focus_pane:right`.
    keys(&shell, &plan, "ctrl+shift+l", Key::Char('l'), ctrl_shift()).await;
    step(&shell, &lines, panes, 2, Some(right)).await;

    // 3. A motion event at the very same place.
    shell.pointer_again();
    step(&shell, &lines, panes, 3, None).await;

    // 4. A move of two pixels across and two down.
    move_to(&shell, &plan, x11.as_deref(), p4).await;
    step(&shell, &lines, panes, 4, None).await;

    // 5. A move of 40 pixels inside the left pane.
    move_to(&shell, &plan, x11.as_deref(), p5).await;
    step(&shell, &lines, panes, 5, Some(left)).await;

    // 6. The setting off; one press over the right pane's text, a move,
    // the release.
    let off = plan
        .config
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.replace("focus_follows_mouse = true", "focus_follows_mouse = false"));
    if let (Some(p), Some(text)) = (&plan.config, off) {
        let _ = std::fs::write(p, text);
    }
    let reloaded = wait(patient(5), || {
        shell
            .with_term(|t, _| !t.config().splits.focus_follows_mouse)
            .unwrap_or(false)
    })
    .await;
    say(&lines, "pointer_off", reloaded);
    let row = pane_rows(&shell, right)
        .iter()
        .position(|t| t == RIGHT_TEXT)
        .and_then(|i| u16::try_from(i).ok());
    let k = shell.pointer_scale().max(0.01);
    let cells = row.and_then(|row| {
        shell
            .with_term(|t, _| {
                let g = t.pane_geometry(right)?;
                let last = u16::try_from(RIGHT_TEXT.len() - 1).ok()?;
                Some((g.cell_rect(0, row), g.cell_rect(last, row)))
            })
            .flatten()
    });
    let Some((a, b)) = cells else {
        say(
            &lines,
            "pointer_step6",
            format!("no text in the right pane: {:?}", pane_rows(&shell, right)),
        );
        say(&lines, "exiting", "");
        shell.window.close();
        return;
    };
    let from = (
        (f64::from(a[0]) + 1.0) / k,
        (f64::from(a[1]) + f64::from(a[3]) / 2.0) / k,
    );
    let to = (
        (f64::from(b[0] + b[2]) - 1.0) / k,
        (f64::from(b[1]) + f64::from(b[3]) / 2.0) / k,
    );
    let mid = ((from.0 + to.0) / 2.0, from.1);
    match (plan.wayland, x11.as_deref()) {
        (false, Some(_)) => {
            move_to(&shell, &plan, x11.as_deref(), from).await;
            let _ = tool("xdotool", &["mousedown", "1"]).await;
            sleep(80).await;
            move_to(&shell, &plan, x11.as_deref(), mid).await;
            move_to(&shell, &plan, x11.as_deref(), to).await;
            let _ = tool("xdotool", &["mouseup", "1"]).await;
        }
        _ => {
            move_to(&shell, &plan, None, from).await;
            button(&shell, true, from);
            move_to(&shell, &plan, None, mid).await;
            move_to(&shell, &plan, None, to).await;
            button(&shell, false, to);
        }
    }
    let selected = |shell: &Rc<Shell>| {
        shell
            .with_term(|t, _| t.selection_text())
            .flatten()
    };
    let _ = wait(patient(2), || {
        focused(&shell) == Some(right) && selected(&shell).as_deref() == Some(RIGHT_TEXT)
    })
    .await;
    say(
        &lines,
        "pointer_step6",
        format!(
            "focused={} selection={:?}",
            panes.name(focused(&shell)),
            selected(&shell)
        ),
    );

    say(&lines, "exiting", "");
    sleep(200).await;
    shell.window.close();
}
