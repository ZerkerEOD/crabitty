//! Shell prompts through a window drag, replayed from captured byte
//! streams (spec section 6, rule 8 "live prompt").
//!
//! Each case in `tests/data/resize/<case>/` is what a real shell wrote on a
//! PTY while `crates/pty/tests/shell_resize.rs` dragged the window, one
//! file per step in the order the engine saw it: `NNN.start.bin` and
//! `NNN.command.bin` at the first size, then `NNN.resize-<cols>x<rows>.bin`,
//! the output read after that size was applied. Replaying resizes and bytes
//! in that order gives the exact engine input of the live run. User names,
//! host names and paths in the captures were replaced by placeholders of
//! the same display width.

use std::path::{Path, PathBuf};

use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::{Config, Size, Terminal};

fn case_dir(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/resize")
        .join(case)
}

/// One replay step: an optional resize, then the bytes read after it.
struct Step {
    resize: Option<Size>,
    bytes: Vec<u8>,
}

fn steps(case: &str) -> Vec<Step> {
    let dir = case_dir(case);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".bin"))
        .collect();
    names.sort();
    names
        .iter()
        .map(|n| {
            let step = n.split('.').nth(1).unwrap_or_default();
            let resize = step.strip_prefix("resize-").map(|s| {
                let (c, r) = s.split_once('x').unwrap();
                Size::new(c.parse().unwrap(), r.parse().unwrap())
            });
            Step {
                resize,
                bytes: std::fs::read(dir.join(n)).unwrap(),
            }
        })
        .collect()
}

/// Replays `case` from a `cols`x`rows` start; `after` sees the terminal
/// after every step.
fn replay(case: &str, cols: u16, rows: u16, mut after: impl FnMut(&Terminal, &Step)) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    for s in steps(case) {
        if let Some(size) = s.resize {
            t.resize(size);
        }
        t.advance(&s.bytes);
        let mut sink = Vec::new();
        t.take_replies(&mut sink);
        after(&t, &s);
    }
    t
}

/// Every row's text, scrollback first.
fn lines(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    let mut v = Vec::new();
    for i in 0..g.history_len() {
        v.push(g.history_row(i).unwrap().text().trim_end().to_owned());
    }
    for r in 0..g.size().rows {
        v.push(g.active_row(r).unwrap().text().trim_end().to_owned());
    }
    v
}

fn dump(t: &Terminal) -> String {
    let g = t.grid();
    let mut s = String::new();
    for r in 0..g.size().rows {
        let row = g.active_row(r).unwrap();
        let marks: Vec<String> = row
            .row()
            .prompt_marks()
            .iter()
            .map(|m| format!("{:?}@{}", m.kind, m.col))
            .collect();
        s.push_str(&format!(
            "{r:3}{}|{}  {}\n",
            if row.wrapped() { '+' } else { ' ' },
            row.text().trim_end(),
            marks.join(" ")
        ));
    }
    let c = t.cursor();
    s.push_str(&format!("cursor {},{} size {:?}\n", c.row, c.col, g.size()));
    s
}

fn count(t: &Terminal, glyph: char) -> usize {
    lines(t).iter().map(|l| l.matches(glyph).count()).sum()
}

/// Rows below the last command's output (`last_output`) that are blank and
/// soft-wrapped into the next: the remains of a prompt line the shell
/// redrew elsewhere. (Older prompts above the output reflow like any text.)
fn orphans(t: &Terminal, last_output: &str) -> usize {
    let g = t.grid();
    let rows: Vec<_> = (0..g.size().rows)
        .map(|r| g.active_row(r).unwrap())
        .collect();
    let from = rows
        .iter()
        .rposition(|r| r.text().trim_end() == last_output)
        .map_or(0, |p| p + 1);
    rows[from..]
        .iter()
        .filter(|row| row.wrapped() && row.text().trim().is_empty())
        .count()
}

/// Rows from the last command's output to the prompt line: the drag must
/// not add any.
fn gap_after(t: &Terminal, last_output: &str, prompt: char) -> Option<usize> {
    let l = lines(t);
    let out = l.iter().rposition(|x| x == last_output)?;
    let p = l.iter().rposition(|x| x.contains(prompt))?;
    p.checked_sub(out)
}

const ELLIPSIS: char = '\u{2026}';

/// The fish prompt's second line starts with this (starship `cmd_duration`).
const PROMPT: char = '\u{25c4}';

/// Final state of a case: stray ellipses, orphaned rows below the output,
/// rows from the output to the prompt line.
fn outcome(case: &str) -> (usize, usize, Option<usize>, String) {
    let t = replay(case, 100, 30, |_, _| {});
    (
        count(&t, ELLIPSIS),
        orphans(&t, "line-3"),
        gap_after(&t, "line-3", PROMPT),
        dump(&t),
    )
}

/// Asserts the clean end state: the output, the prompt's blank first line,
/// the prompt's second line, and nothing else.
fn assert_clean(case: &str) {
    let (ellipses, orphans, gap, d) = outcome(case);
    assert_eq!(ellipses, 0, "{case}: stray ellipsis:\n{d}");
    assert_eq!(orphans, 0, "{case}: orphaned prompt rows:\n{d}");
    assert_eq!(gap, Some(2), "{case}: rows between output and prompt:\n{d}");
}

#[test]
fn fish_single_shrink_then_single_grow() {
    // 100 -> 60 columns, then 60 -> 100, each redraw awaited.
    assert_clean("fish-single-shrink-grow");
}

#[test]
fn fish_multi_step_drag_settled() {
    // 100 -> 44 -> 100 columns in 7 steps each, each redraw awaited.
    assert_clean("fish-settled-drag");
}

#[test]
fn fish_gui_drag() {
    // 100 -> 44 -> 100 columns, one size per 16 ms frame for the engine,
    // the PTY told once per drag (the window's debounce).
    assert_clean("fish-gui-drag");
}

#[test]
fn fish_every_frame_drag_leaves_no_ellipsis() {
    // The PTY told every frame (no debounce): fish draws prompts for widths
    // already gone and truncates them with an ellipsis. With the live
    // prompt cut instead of rewrapped, every such line is redrawn over.
    let (ellipses, _, _, d) = outcome("fish-every-frame");
    assert_eq!(ellipses, 0, "stray ellipsis:\n{d}");
}

#[test]
fn fish_drag_never_leaves_rows_mid_way() {
    // After every step of the paced drags, nothing but the prompt below
    // the output.
    for case in [
        "fish-single-shrink-grow",
        "fish-settled-drag",
        "fish-gui-drag",
    ] {
        let mut worst = (0usize, String::new());
        replay(case, 100, 30, |t, s| {
            if s.resize.is_none() {
                return;
            }
            let o = orphans(t, "line-3");
            if o > worst.0 {
                worst = (o, dump(t));
            }
        });
        assert_eq!(
            worst.0, 0,
            "{case}: orphaned rows during the drag:\n{}",
            worst.1
        );
    }
}

#[test]
fn fish_marks_prompt_and_input() {
    // The captures hold the marks rule 8 depends on.
    let t = replay("fish-settled-drag", 100, 30, |_, _| {});
    let g = t.grid();
    let kinds: Vec<PromptKind> = (0..g.size().rows)
        .flat_map(|r| g.active_row(r).unwrap().row().prompt_marks().to_vec())
        .map(|m| m.kind)
        .collect();
    assert!(kinds.contains(&PromptKind::PromptStart));
    assert!(kinds.contains(&PromptKind::CommandStart));
}

#[test]
fn command_output_survives_the_drag() {
    // Ordinary output reflows as before: it is above the live prompt.
    for case in [
        "fish-single-shrink-grow",
        "fish-settled-drag",
        "fish-gui-drag",
        "fish-every-frame",
    ] {
        let t = replay(case, 100, 30, |_, _| {});
        let l = lines(&t);
        for want in ["line-1", "line-2", "line-3"] {
            assert!(
                l.iter().any(|x| x == want),
                "{case}: {want} lost:\n{}",
                dump(&t)
            );
        }
    }
}

// ------------------------------------------- rule 8, synthetic streams

fn term(cols: u16, rows: u16, bytes: &str) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    });
    t.advance(bytes.as_bytes());
    t
}

fn active(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    (0..g.size().rows)
        .map(|r| g.active_row(r).unwrap().text().trim_end().to_owned())
        .collect()
}

/// `out` then a two-line prompt whose first line fills 20 columns; the
/// cursor after `> ` on the second line. `a`, `b` are the marks.
fn prompt(a: &str, b: &str) -> String {
    format!("out\r\n{a}{}\r\n> {b}", "=".repeat(20))
}

const A: &str = "\x1b]133;A\x1b\\";
const B: &str = "\x1b]133;B\x1b\\";
const C: &str = "\x1b]133;C\x1b\\";
const D: &str = "\x1b]133;D;0\x1b\\";

#[test]
fn live_prompt_is_cut_not_rewrapped() {
    let mut t = term(20, 6, &prompt(A, B));
    t.resize(Size::new(12, 6));
    // The prompt keeps its two rows and the cursor its row: the shell's
    // `CUU 1` reaches the first prompt line.
    assert_eq!(active(&t)[..3], ["out", "============", ">"]);
    assert_eq!((t.cursor().row, t.cursor().col), (2, 2));
    assert!(!t.grid().active_row(1).unwrap().wrapped());
    // The shell's redraw then replaces it exactly.
    t.advance(format!("\r\x1b[A\x1b[K{A}{}\r\n> {B}\x1b[J", "=".repeat(12)).as_bytes());
    assert_eq!(active(&t)[..3], ["out", "============", ">"]);
    t.resize(Size::new(20, 6));
    assert_eq!(active(&t)[..3], ["out", "============", ">"]);
    assert_eq!((t.cursor().row, t.cursor().col), (2, 2));
}

#[test]
fn output_above_the_live_prompt_still_reflows() {
    let long = "x".repeat(18);
    let mut t = term(20, 6, &format!("{long}\r\n{A}$ {B}"));
    t.resize(Size::new(10, 6));
    assert_eq!(active(&t)[..3], ["xxxxxxxxxx", "xxxxxxxx", "$"]);
    assert!(t.grid().active_row(0).unwrap().wrapped());
    t.resize(Size::new(20, 6));
    assert_eq!(active(&t)[..2], [long.as_str(), "$"]);
}

#[test]
fn without_input_mark_the_prompt_reflows() {
    // A shell that sends only `A` (no `B` anywhere): output and prompt
    // cannot be told apart, so the line rewraps (rules 1 to 7).
    let mut t = term(20, 6, &prompt(A, ""));
    t.resize(Size::new(12, 6));
    assert_eq!(active(&t)[..4], ["out", "============", "========", ">"]);
}

#[test]
fn a_running_command_reflows() {
    // `C` after the prompt: what follows is the command's output.
    let s = format!("{A}$ {B}cmd\r\n{C}{}", "y".repeat(18));
    let mut t = term(20, 6, &s);
    t.resize(Size::new(10, 6));
    assert_eq!(active(&t)[..3], ["$ cmd", "yyyyyyyyyy", "yyyyyyyy"]);
}

#[test]
fn a_finished_command_on_the_prompt_row_does_not_end_the_next_prompt() {
    // C and D of a command without output arrive on the row where the
    // next prompt starts, before its A.
    let s = format!("{A}$ {B}true\r\n{C}{D}{A}{}\r\n> {B}", "=".repeat(20));
    let mut t = term(20, 6, &s);
    t.resize(Size::new(12, 6));
    assert_eq!(active(&t)[..3], ["$ true", "============", ">"]);
}

#[test]
fn mid_redraw_prompt_is_live_when_the_shell_marks_input() {
    // A `B` from an earlier prompt shows the shell marks input; the
    // current prompt has its `A` but not yet its `B` (drawing).
    let s = format!("{A}$ {B}ls\r\n{C}out\r\n{D}{A}{}", "=".repeat(20));
    let mut t = term(20, 6, &s);
    t.resize(Size::new(12, 6));
    let a = active(&t);
    assert_eq!(a[2], "============", "{a:?}");
    assert_eq!(a[3], "", "{a:?}");
}

#[test]
fn stale_marks_below_the_cursor_do_not_matter() {
    // Old rows with C and D marks below, then the cursor moves up and a
    // prompt is drawn over erased rows (as after `clear`).
    let s = format!(
        "\r\n\r\n\r\n{C}old\r\n{D}\x1b[H\x1b[J{A}{}\r\n> {B}",
        "=".repeat(20)
    );
    let mut t = term(20, 6, &s);
    t.resize(Size::new(12, 6));
    assert_eq!(active(&t)[..2], ["============", ">"]);
}

#[test]
fn saved_cursor_in_the_live_prompt_keeps_its_row() {
    let mut t = term(20, 6, &format!("{}\x1b7", prompt(A, B)));
    t.resize(Size::new(12, 6));
    t.advance(b"\x1b[H\x1b8");
    assert_eq!((t.cursor().row, t.cursor().col), (2, 2));
}

/// A fastfetch box as the owner's configuration prints it (no logo, no
/// cursor addressing: plain lines; values coloured with 256-colour indices
/// 16, 17 and 18). Two rows; user and host replaced.
const FASTFETCH: &str = "\x1b[m\x1b[1m\x1b[37m\u{2502} \x1b[38;5;16m\u{f473}\x1b[37m  kernel\x1b[m\x1b[m  \x1b[m\x1b[38;5;16m      7.3.4-zen2-1-zen\x1b[37m \u{2502}\x1b[m\r\n\x1b[m\x1b[1m\x1b[37m\u{2502} \x1b[38;5;17m\u{efc5}\x1b[37m  mem   \x1b[m\x1b[m  \x1b[m\x1b[38;5;17m 32.10 GiB / 92.12 GiB\x1b[37m \u{2502}\x1b[m\r\n";

#[test]
fn fastfetch_box_survives_a_drag_and_its_values_are_cube_colours() {
    use crabitty_vt_core::Color;
    let mut t = term(100, 8, FASTFETCH);
    let before = active(&t);
    for cols in [60, 30, 20, 45, 100] {
        t.resize(Size::new(cols, 8));
    }
    assert_eq!(active(&t), before, "reflow keeps the box");
    // The kernel value is drawn in palette index 16 (black in the xterm
    // cube), the mem value in 17 (#00005f): not reflow damage.
    let g = t.grid();
    let row = g.active_row(0).unwrap();
    let v = row.cells().find(|c| c.text() == "7").unwrap();
    assert_eq!(v.style().fg, Color::Palette(16));
    let row = g.active_row(1).unwrap();
    let v = row.cells().find(|c| c.text() == "3").unwrap();
    assert_eq!(v.style().fg, Color::Palette(17));
    assert_eq!(
        t.palette_color(16),
        crabitty_vt_core::grid::Rgb::new(0, 0, 0)
    );
    assert_eq!(
        t.palette_color(17),
        crabitty_vt_core::grid::Rgb::new(0, 0, 0x5f)
    );
}
