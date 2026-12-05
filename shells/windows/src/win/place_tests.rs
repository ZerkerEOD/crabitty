//! The Win32 calls behind plugins' window calls, layouts and the strip's
//! tooltip, on a real desktop (`sys::place`).
//! Each test prints what it saw (`OBSERVED:` lines) so the first run on a
//! Windows runner tells its story even where it passes, and skips with a
//! printed `SKIPPED:` line where the session has no desktop (no monitor,
//! no window, no tooltip control).
//!
//! What they do not cover: the process's own path (a plugin's call queued
//! by a window, looked at on a timer, answered through the plugin bridge)
//! needs the whole shell with a GPU window; it is not driven here.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

use super::sys::{self, WindowClass, WindowProc, place as sp};
use super::window::EX_STYLE;
use crate::plugin_place;

fn skip(what: &str, why: impl std::fmt::Display) {
    eprintln!("SKIPPED: {what}: {why} (no interactive desktop in this session?)");
}

/// A window that leaves every message to the default procedure.
#[derive(Default)]
struct Plain;

impl WindowProc for Plain {
    type Deferred = ();

    fn message(
        &mut self,
        _hwnd: HWND,
        _msg: u32,
        _wparam: WPARAM,
        _lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        None
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}

fn shown_window(name: &str) -> Option<(WindowClass<Plain>, sys::Window<Plain>)> {
    let class = match WindowClass::<Plain>::register(name) {
        Ok(c) => c,
        Err(e) => {
            skip(name, e);
            return None;
        }
    };
    match class.create("place probe", WS_OVERLAPPEDWINDOW, EX_STYLE, Plain) {
        Ok(w) => {
            sys::set_window_rect(w.hwnd, 0, 0, 800, 600, false);
            sys::show(w.hwnd);
            Some((class, w))
        }
        Err(e) => {
            skip(name, e);
            None
        }
    }
}

fn primary_work() -> Option<plugin_place::Frame> {
    let list = sp::monitors();
    list.iter()
        .find(|m| m.primary)
        .or(list.first())
        .map(|m| m.work)
}

// Broken: a monitor list that is empty on a desktop, a name a record
// refuses, a work area outside its monitor, or no primary monitor would
// fail (or print SKIPPED where there is no monitor at all).
#[test]
fn monitors_are_named_and_measured() {
    let list = sp::monitors();
    if list.is_empty() {
        skip("monitors_are_named_and_measured", "no monitor");
        return;
    }
    for m in &list {
        eprintln!(
            "OBSERVED: monitor {} full {:?} work {:?} dpi {} primary {}",
            m.name, m.full, m.work, m.dpi, m.primary
        );
        assert!(crabitty_core::window_registry::place_name_ok(&m.name));
        assert!(m.work[0] >= m.full[0] && m.work[1] >= m.full[1]);
        assert!(m.work[2] <= m.full[2] && m.work[3] <= m.full[3]);
        assert!(m.dpi >= 96);
    }
    assert_eq!(list.iter().filter(|m| m.primary).count(), 1);
}

// Broken: a window that does not land at the corner it was moved to, or
// that reports another monitor than the one holding its corner, would
// fail.
#[test]
fn a_window_moves_to_a_corner_and_reads_it_back() {
    let Some((_class, win)) = shown_window("PlaceTest.Move") else {
        return;
    };
    let Some(work) = primary_work() else {
        skip("a_window_moves_to_a_corner_and_reads_it_back", "no monitor");
        sys::destroy(win.hwnd);
        return;
    };
    let Some(before) = sp::window_rect(win.hwnd) else {
        skip("a_window_moves_to_a_corner_and_reads_it_back", "no frame");
        sys::destroy(win.hwnd);
        return;
    };
    let at = plugin_place::clamp_corner((work[0] + 40, work[1] + 60), (before[2], before[3]), work);
    sp::move_to(win.hwnd, at.0, at.1);
    let after = sp::window_rect(win.hwnd);
    eprintln!("OBSERVED: asked {at:?}, frame before {before:?}, after {after:?}");
    let after = after.expect("the frame after the move");
    assert_eq!((after[0], after[1]), at);
    assert_eq!((after[2], after[3]), (before[2], before[3]));
    let list = sp::monitors();
    let on = sp::monitor_of(win.hwnd, &list);
    eprintln!(
        "OBSERVED: the window is on {:?}",
        on.map(|i| list[i].name.clone())
    );
    assert!(on.is_some_and(|i| list[i].work == work || list[i].primary));
    sys::destroy(win.hwnd);
}

// Broken: maximising that is not seen as maximised, or restoring that
// leaves the window maximised, would fail.
#[test]
fn maximising_and_restoring_are_seen() {
    let Some((_class, win)) = shown_window("PlaceTest.Maximise") else {
        return;
    };
    sp::maximize(win.hwnd);
    let zoomed = sys::is_zoomed(win.hwnd);
    eprintln!(
        "OBSERVED: after maximising zoomed {zoomed}, frame {:?}",
        sp::window_rect(win.hwnd)
    );
    assert!(zoomed);
    sp::restore(win.hwnd);
    let zoomed = sys::is_zoomed(win.hwnd);
    eprintln!("OBSERVED: after restoring zoomed {zoomed}");
    assert!(!zoomed);
    assert!(!sp::is_iconic(win.hwnd));
    sys::destroy(win.hwnd);
}

// Broken: a tooltip control that cannot be made with the manifest's
// common controls, or that fails when its text changes and when it hides,
// would fail or panic (SKIPPED where the system refuses the control).
#[test]
fn the_strip_tooltip_shows_changes_and_hides() {
    let Some((_class, win)) = shown_window("PlaceTest.Tooltip") else {
        return;
    };
    let Some(mut tip) = sp::Tooltip::new(win.hwnd) else {
        skip(
            "the_strip_tooltip_shows_changes_and_hides",
            "the tooltip control was refused",
        );
        sys::destroy(win.hwnd);
        return;
    };
    let (x, y) = sp::cursor();
    tip.set(Some("A tab's full title"), x, y + 20);
    tip.set(Some("Another, longer title of a tab"), x + 5, y + 20);
    tip.set(None, 0, 0);
    tip.set(None, 0, 0);
    eprintln!("OBSERVED: tooltip shown, changed and hidden at ({x}, {y})");
    drop(tip);
    sys::destroy(win.hwnd);
}
