//! Inline-image smoke scenario (inline-images spec section 11): a
//! generated image is shown in a split pane by `cat` of a file holding its
//! Kitty graphics escape (`SMOKE_IMAGE`, written by the test), then the
//! pane is zoomed and unzoomed, focus moves away and back, the image
//! scrolls into scrollback and back into view, and the pane is resized.
//! After each step the read-back is searched for the image's colour inside
//! the pane's rectangle; every step prints a `smoke image_<step>` line
//! with the pixel count and their bounding box.

use std::rc::Rc;

use crabitty_config::ActionRef;
use gtk4::prelude::*;

use super::super::window::Shell;
use super::{Lines, Plan, Readback, grid, patient, readback, say, settle, sleep, type_line, wait};

/// The test image's colour (straight sRGB, opaque).
pub(crate) const IMAGE_RGB: [u8; 3] = [17, 233, 211];

/// Pixels close to the image colour inside `rect` (physical pixels), and
/// their bounding box.
fn find(rb: &Readback, rect: [u32; 4]) -> (usize, [usize; 4]) {
    let [x0, y0, w, h] = rect.map(|v| v as usize);
    let mut n = 0;
    let mut bb = [usize::MAX, usize::MAX, 0, 0];
    for y in y0..(y0 + h).min(rb.height) {
        for x in x0..(x0 + w).min(rb.width) {
            let p = rb.rgb[y * rb.width + x];
            let close = p.iter().zip(IMAGE_RGB).all(|(a, b)| a.abs_diff(b) <= 12);
            if close {
                n += 1;
                bb = [bb[0].min(x), bb[1].min(y), bb[2].max(x), bb[3].max(y)];
            }
        }
    }
    (n, bb)
}

/// The focused pane's rectangle, or the whole area.
fn focused_rect(shell: &Rc<Shell>) -> [u32; 4] {
    shell
        .with_term(|t, _| {
            let l = t.layout();
            let f = t.focused_pane();
            l.panes
                .iter()
                .find(|(id, _)| *id == f)
                .map(|(_, r)| *r)
                .or_else(|| l.panes.first().map(|(_, r)| *r))
        })
        .flatten()
        .unwrap_or([0, 0, u32::MAX, u32::MAX])
}

fn act(shell: &Rc<Shell>, id: &str) {
    shell.menu_chosen(ActionRef::parse(id).expect("action id"));
}

/// Reads back until the image count satisfies `want` (or the time is up)
/// and reports the step.
async fn step(
    shell: &Rc<Shell>,
    plan: &Plan,
    lines: &Lines,
    name: &str,
    rect: [u32; 4],
    want: impl Fn(usize) -> bool,
) {
    let mut last = (0, [0; 4]);
    let mut ok = false;
    for _ in 0..40 {
        if let Ok(rb) = readback(&shell.area) {
            last = find(&rb, rect);
            if want(last.0) {
                ok = true;
                if let Some(dir) = &plan.shots {
                    let _ = rb
                        .texture
                        .save_to_png(dir.join(format!("image_{name}.png")));
                }
                break;
            }
        }
        sleep(150).await;
    }
    let (n, bb) = last;
    say(
        lines,
        &format!("image_{name}"),
        format!(
            "ok={ok} pixels={n} box={},{},{},{} pane={},{},{},{}",
            bb[0], bb[1], bb[2], bb[3], rect[0], rect[1], rect[2], rect[3]
        ),
    );
}

pub(crate) async fn scenario(shell: Rc<Shell>, plan: Plan, lines: Lines) {
    let image = std::env::var("SMOKE_IMAGE").unwrap_or_default();
    let (iw, ih): (usize, usize) = std::env::var("SMOKE_IMAGE_SIZE")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((0, 0));
    let full = iw * ih;
    let prompt = wait(patient(10), || {
        grid(&shell)
            .iter()
            .any(|r| r.ends_with('$') || r.ends_with('#'))
    })
    .await;
    say(&lines, "image_prompt", prompt);

    // ---- in a split
    act(&shell, "split_right");
    let split = wait(patient(5), || {
        shell
            .with_term(|t, _| t.layout().panes.len() == 2)
            .unwrap_or(false)
    })
    .await;
    say(&lines, "image_split_panes", split);
    settle(&shell, std::time::Duration::from_millis(300), patient(5)).await;
    type_line(
        &shell,
        &plan,
        &format!("clear; cat '{image}'; echo; echo image-done"),
    )
    .await;
    wait(patient(10), || {
        grid(&shell).iter().any(|r| r.contains("image-done"))
    })
    .await;
    let right = focused_rect(&shell);
    step(&shell, &plan, &lines, "split", right, |n| {
        n * 10 >= full * 9
    })
    .await;

    // ---- zoom and back
    act(&shell, "toggle_zoom");
    sleep(300).await;
    let zoomed = focused_rect(&shell);
    step(&shell, &plan, &lines, "zoomed", zoomed, |n| {
        n * 10 >= full * 9
    })
    .await;
    act(&shell, "toggle_zoom");
    sleep(300).await;

    // ---- focus elsewhere: the image stays
    act(&shell, "next_pane");
    sleep(300).await;
    step(&shell, &plan, &lines, "unfocused", right, |n| {
        n * 10 >= full * 9
    })
    .await;
    act(&shell, "next_pane");
    sleep(300).await;

    // ---- into scrollback and back
    type_line(&shell, &plan, "seq 1 120").await;
    wait(patient(10), || {
        grid(&shell).iter().any(|r| r.trim() == "120")
    })
    .await;
    step(&shell, &plan, &lines, "scrolled_out", right, |n| n == 0).await;
    act(&shell, "scroll_to_top");
    step(&shell, &plan, &lines, "scrollback", right, |n| {
        n * 10 >= full * 9
    })
    .await;
    act(&shell, "scroll_to_bottom");
    sleep(200).await;

    // ---- resize the pane (the grid reflows; the image keeps its line)
    for _ in 0..6 {
        act(&shell, "resize_pane:left");
        sleep(60).await;
    }
    settle(&shell, std::time::Duration::from_millis(300), patient(5)).await;
    let wider = focused_rect(&shell);
    say(
        &lines,
        "image_resize_widths",
        format!("{} {}", right[2], wider[2]),
    );
    act(&shell, "scroll_to_top");
    step(&shell, &plan, &lines, "resized", wider, |n| {
        n * 10 >= full * 9
    })
    .await;
    act(&shell, "scroll_to_bottom");
    say(&lines, "image_expected_pixels", full);
    say(&lines, "exiting", "");
    sleep(200).await;
    shell.window.close();
}
