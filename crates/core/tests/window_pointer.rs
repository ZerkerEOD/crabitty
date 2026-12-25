//! The pointer and the focus of split panes in a plain window
//! (`docs/specs/daily-driver.md` section 3.2): the press that focuses a
//! pane acts there at once, and focus follows the pointer only when the
//! pointer really moved, nothing is held, the window has the keyboard and
//! nothing else has it, and, after a focus change that did not come from
//! the pointer, it has travelled away from where it rested.
//!
//! Every test sets `splits.focus_follows_mouse` itself: none relies on its
//! default. Two panes side by side at 80 × 24: the first pane's cells
//! start at (2, 2), the second's at (403, 2); a cell is 10 × 16 pixels.

mod support;

use std::sync::{Arc, Mutex};

use crabitty_config::ActionRef;
use crabitty_config::model::LinkModifier;
use crabitty_core::action::ActionError;
use crabitty_core::layout::PaneId;
use crabitty_core::selection::SelectionMode;
use crabitty_core::{
    ClipboardKind, ImeEvent, InputEvent, MouseInput, MouseInputKind, PointerShape, ProgramPointer,
};
use crabitty_vt_core::input::{Modifiers, MouseButton};
use support::{Harness, Spawned, config, record_spawns};

const NONE: Modifiers = Modifiers::NONE;

/// The first pane's cell `(col, row)`, `dx` pixels into it.
fn first_at(col: u16, row: u16, dx: f64) -> (f64, f64) {
    (
        2.0 + f64::from(col) * 10.0 + dx,
        2.0 + f64::from(row) * 16.0 + 8.0,
    )
}

/// The second pane's cell `(col, row)`, `dx` pixels into it.
fn second_at(col: u16, row: u16, dx: f64) -> (f64, f64) {
    (
        403.0 + f64::from(col) * 10.0 + dx,
        2.0 + f64::from(row) * 16.0 + 8.0,
    )
}

fn act(h: &mut Harness, action: &str) -> Result<(), ActionError> {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a)
}

fn event(h: &mut Harness, kind: MouseInputKind, (x, y): (f64, f64), clicks: u8, mods: Modifiers) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods,
        clicks,
    }));
}

fn motion(h: &mut Harness, at: (f64, f64)) {
    event(h, MouseInputKind::Motion, at, 0, NONE);
}

fn press(h: &mut Harness, b: MouseButton, at: (f64, f64), clicks: u8, mods: Modifiers) {
    event(h, MouseInputKind::Press(b), at, clicks, mods);
}

fn release(h: &mut Harness, b: MouseButton, at: (f64, f64), mods: Modifiers) {
    event(h, MouseInputKind::Release(b), at, 1, mods);
}

fn click(h: &mut Harness, b: MouseButton, at: (f64, f64), clicks: u8, mods: Modifiers) {
    press(h, b, at, clicks, mods);
    release(h, b, at, mods);
}

/// Two panes side by side, the second focused; `left side` shows in the
/// first and `right side` in the second.
struct Two {
    h: Harness,
    spawned: Arc<Mutex<Vec<Spawned>>>,
    first: PaneId,
    second: PaneId,
}

impl Two {
    fn new(follow: bool) -> Self {
        Self::with(follow, |_| {})
    }

    fn with(follow: bool, change: impl FnOnce(&mut crabitty_config::Config)) -> Self {
        let mut c = config();
        c.splits.focus_follows_mouse = follow;
        change(&mut c);
        let mut h = Harness::with_config(80, 24, c);
        let spawned = record_spawns(&mut h.window, h.waker.clone());
        let first = h.window.focused_pane();
        h.output(b"left side");
        act(&mut h, "split_right").unwrap();
        let second = h.window.focused_pane();
        assert_ne!(first, second);
        spawned.lock().unwrap()[0].input.feed(b"right side");
        h.wake();
        h.render();
        h.written();
        Self {
            h,
            spawned,
            first,
            second,
        }
    }

    /// Output of the second pane's program.
    fn feed_second(&mut self, bytes: &[u8]) {
        self.spawned.lock().unwrap()[0].input.feed(bytes);
        self.h.wake();
    }

    /// What the first pane's program was sent.
    fn first_got(&self) -> Vec<u8> {
        self.h.written()
    }

    /// What the second pane's program was sent.
    fn second_got(&self) -> Vec<u8> {
        self.spawned.lock().unwrap()[0].sink.take()
    }

    fn focused(&self) -> PaneId {
        self.h.window.focused_pane()
    }

    fn selected(&self, pane: PaneId) -> Option<String> {
        let _ = self.h.window.pane_selection(pane)?;
        self.h.window.selection_text()
    }
}

/// Broken, one press and drag in a pane without the focus would only focus
/// it (the old rule: a second drag was needed), or the text would not reach
/// the selection clipboard and, with `copy_on_select`, the clipboard.
#[test]
fn a_drag_in_an_unfocused_pane_selects_at_once() {
    let mut t = Two::with(false, |c| c.clipboard.copy_on_select = true);
    press(&mut t.h, MouseButton::Left, first_at(0, 0, 1.0), 1, NONE);
    assert_eq!(t.focused(), t.first, "the press focuses the pane");
    motion(&mut t.h, first_at(3, 0, 9.0));
    release(&mut t.h, MouseButton::Left, first_at(3, 0, 9.0), NONE);
    assert_eq!(t.selected(t.first).as_deref(), Some("left"));
    assert!(
        t.h.host
            .clipboard
            .contains(&(ClipboardKind::Primary, "left".to_owned()))
    );
    assert!(
        t.h.host
            .clipboard
            .contains(&(ClipboardKind::Clipboard, "left".to_owned()))
    );
    assert!(t.first_got().is_empty() && t.second_got().is_empty());
}

/// Broken, a double or triple click, or an Alt drag, in a pane without the
/// focus would select nothing there.
#[test]
fn a_double_click_selects_a_word_and_an_alt_drag_a_block_in_an_unfocused_pane() {
    let mut t = Two::new(false);
    click(&mut t.h, MouseButton::Left, first_at(1, 0, 2.0), 2, NONE);
    assert_eq!(t.focused(), t.first);
    assert_eq!(t.selected(t.first).as_deref(), Some("left"));

    let mut t = Two::new(false);
    press(
        &mut t.h,
        MouseButton::Left,
        first_at(0, 0, 1.0),
        1,
        Modifiers::ALT,
    );
    motion(&mut t.h, first_at(3, 1, 9.0));
    release(&mut t.h, MouseButton::Left, first_at(3, 1, 9.0), NONE);
    assert_eq!(t.focused(), t.first);
    let s = t.h.window.pane_selection(t.first).expect("a selection");
    assert_eq!(s.mode, SelectionMode::Block);
}

/// Broken, Shift+click in a pane without the focus would start a new
/// selection (or none) instead of extending that pane's own; a plain click
/// there would leave its old selection standing.
#[test]
fn shift_click_extends_and_a_plain_click_clears_the_unfocused_panes_selection() {
    let mut t = Two::new(false);
    click(&mut t.h, MouseButton::Left, first_at(1, 0, 2.0), 2, NONE);
    assert_eq!(t.selected(t.first).as_deref(), Some("left"));
    act(&mut t.h, "focus_pane:right").unwrap();
    assert_eq!(t.focused(), t.second);
    click(
        &mut t.h,
        MouseButton::Left,
        first_at(7, 0, 2.0),
        1,
        Modifiers::SHIFT,
    );
    assert_eq!(t.focused(), t.first);
    assert_eq!(t.selected(t.first).as_deref(), Some("left side"));
    act(&mut t.h, "focus_pane:right").unwrap();
    click(&mut t.h, MouseButton::Left, first_at(2, 0, 2.0), 1, NONE);
    assert_eq!(t.focused(), t.first);
    assert!(t.h.window.pane_selection(t.first).is_none());
}

/// Broken, a middle-click in a pane without the focus would paste nothing,
/// or paste into the pane that had the focus. Windows has no selection
/// clipboard: a middle-click does nothing there, in any pane.
#[test]
fn a_middle_click_pastes_into_the_unfocused_pane_it_lands_in() {
    let mut t = Two::new(false);
    click(&mut t.h, MouseButton::Middle, first_at(2, 2, 2.0), 1, NONE);
    assert_eq!(t.focused(), t.first);
    let read = t.h.host.reads.last().copied();
    if cfg!(windows) {
        assert!(read.is_none(), "no paste on a middle-click");
        return;
    }
    let (kind, token) = read.expect("the selection clipboard is read");
    assert_eq!(kind, ClipboardKind::Primary);
    t.h.window.clipboard_text(token, Some("pasted".into()));
    assert_eq!(t.first_got(), b"pasted");
    assert!(t.second_got().is_empty());
}

/// Broken, a link in a pane without the focus would need a click to focus
/// the pane before the click that opens it.
#[test]
fn a_link_click_with_the_modifier_opens_it_in_an_unfocused_pane() {
    let mut t = Two::with(false, |c| c.links.modifier = LinkModifier::Ctrl);
    t.h.output(b"\r\n\x1b]8;;https://example.org/doc\x1b\\DOCS\x1b]8;;\x1b\\");
    let at = first_at(1, 1, 2.0);
    event(&mut t.h, MouseInputKind::Motion, at, 0, Modifiers::CTRL);
    press(&mut t.h, MouseButton::Left, at, 1, Modifiers::CTRL);
    release(&mut t.h, MouseButton::Left, at, Modifiers::CTRL);
    assert_eq!(t.focused(), t.first);
    assert_eq!(t.h.host.opened, ["https://example.org/doc"]);
}

/// Broken, the press that focuses a pane would dismiss the banner instead
/// of acting where it landed.
#[test]
fn a_focusing_press_acts_and_leaves_the_banner() {
    let mut t = Two::new(false);
    t.h.window.show_warning(&mut t.h.host, "A note.".into());
    click(&mut t.h, MouseButton::Left, first_at(1, 0, 2.0), 2, NONE);
    assert_eq!(t.focused(), t.first);
    assert_eq!(t.selected(t.first).as_deref(), Some("left"));
    assert_eq!(t.h.window.banner(), Some("A note."));
}

/// Broken, the pointer over a pane without the focus would keep the other
/// pane's pointer shape, or its motion would be reported to a program
/// (either pane's) that asked for every motion.
#[test]
fn motion_over_an_unfocused_pane_sets_its_pointer_and_reports_nothing() {
    let mut t = Two::new(false);
    t.h.output(b"\x1b[?1003h\x1b[?1006h\x1b]22;wait\x1b\\");
    t.feed_second(b"\x1b[?1003h\x1b[?1006h");
    motion(&mut t.h, first_at(4, 4, 2.0));
    motion(&mut t.h, first_at(8, 4, 2.0));
    assert_eq!(t.focused(), t.second);
    assert_eq!(
        t.h.host.pointers.last(),
        Some(&PointerShape::Program(ProgramPointer::Wait))
    );
    assert!(t.first_got().is_empty());
    assert!(t.second_got().is_empty());
    // Over the focused pane, its motion is reported as before.
    motion(&mut t.h, second_at(4, 4, 2.0));
    assert!(!t.second_got().is_empty());
    assert_eq!(t.h.host.pointers.last(), Some(&PointerShape::Default));
}

/// Broken, a program's drag that ends over another pane would never get
/// its release (the program then thinks the button is still down), or
/// the other pane would take the focus during the drag.
#[test]
fn a_programs_drag_released_over_another_pane_gets_its_release() {
    for follow in [false, true] {
        let mut t = Two::new(follow);
        t.feed_second(b"\x1b[?1002h\x1b[?1006h");
        motion(&mut t.h, second_at(1, 0, 2.0));
        press(&mut t.h, MouseButton::Left, second_at(1, 0, 2.0), 1, NONE);
        for x in [50.0, 60.0, 80.0] {
            motion(&mut t.h, (x, 40.0));
        }
        release(&mut t.h, MouseButton::Left, (80.0, 40.0), NONE);
        assert_eq!(t.focused(), t.second, "follow {follow}");
        let got = String::from_utf8(t.second_got()).unwrap();
        assert!(got.starts_with("\x1b[<0;2;1M"), "{got:?}");
        assert!(got.contains("\x1b[<32;"), "the drag: {got:?}");
        assert!(got.ends_with('m'), "the release: {got:?}");
        assert_eq!(got.matches('m').count(), 1, "{got:?}");
        assert!(t.first_got().is_empty());
    }
}

/// Broken, a focus change by key would be undone by the next pointer event
/// of a pointer that did not move, or that only trembled.
#[test]
fn a_focus_change_by_key_is_not_undone_by_a_still_pointer() {
    let mut t = Two::new(true);
    motion(&mut t.h, first_at(4, 2, 1.0));
    motion(&mut t.h, first_at(4, 2, 2.0));
    assert_eq!(t.focused(), t.first);
    act(&mut t.h, "focus_pane:right").unwrap();
    assert_eq!(t.focused(), t.second);
    motion(&mut t.h, first_at(4, 2, 2.0));
    assert_eq!(t.focused(), t.second, "the same place");
    motion(&mut t.h, first_at(4, 2, 5.0));
    assert_eq!(t.focused(), t.second, "3 pixels");
    motion(&mut t.h, first_at(6, 2, 2.0));
    assert_eq!(t.focused(), t.first, "20 pixels");
}

/// Broken, a new split, a closed pane or another tab would hand the focus
/// back to the pane under a still pointer at its next event.
#[test]
fn a_split_a_closed_pane_and_a_tab_switch_are_not_undone_by_a_still_pointer() {
    let still = |t: &mut Two, at: (f64, f64), want: PaneId| {
        let now = t.focused();
        assert_ne!(now, want);
        motion(&mut t.h, at);
        assert_eq!(t.focused(), now, "the same place");
        motion(&mut t.h, (at.0 + 3.0, at.1));
        assert_eq!(t.focused(), now, "3 pixels");
        motion(&mut t.h, (at.0 + 20.0, at.1));
        assert_eq!(t.focused(), want, "20 pixels");
    };
    // A new split below the pane under the pointer.
    let mut t = Two::new(true);
    let at = first_at(4, 2, 1.0);
    motion(&mut t.h, at);
    motion(&mut t.h, (at.0 + 1.0, at.1));
    assert_eq!(t.focused(), t.first);
    act(&mut t.h, "split_down").unwrap();
    t.h.render();
    assert_eq!(t.h.window.layout().pane_at(at.0 + 1.0, at.1), Some(t.first));
    let first = t.first;
    still(&mut t, (at.0 + 1.0, at.1), first);

    // The pane under the pointer closes: the pane that takes its place is
    // not the one that gets the focus.
    let mut t = Two::new(true);
    act(&mut t.h, "split_down").unwrap();
    let below = t.focused();
    motion(&mut t.h, at);
    motion(&mut t.h, (at.0 + 1.0, at.1));
    assert_eq!(t.focused(), t.first);
    act(&mut t.h, "close_pane").unwrap();
    t.h.render();
    assert_eq!(t.focused(), below);
    assert_eq!(
        t.h.window.layout().pane_at(at.0 + 1.0, at.1),
        Some(t.second)
    );
    let second = t.second;
    still(&mut t, (at.0 + 1.0, at.1), second);

    // Another tab, split, under the pointer.
    let mut t = Two::new(true);
    motion(&mut t.h, at);
    motion(&mut t.h, (at.0 + 1.0, at.1));
    assert_eq!(t.focused(), t.first);
    act(&mut t.h, "new_tab").unwrap();
    let other = t.focused();
    act(&mut t.h, "split_right").unwrap();
    t.h.render();
    // The pointer has not moved; the other tab's first pane is under it.
    let rest = (at.0 + 1.0, at.1);
    assert_eq!(t.h.window.layout().pane_at(rest.0, rest.1), Some(other));
    still(&mut t, rest, other);
}

/// One guard: what it is, and what puts it in place.
type Guard = (&'static str, fn(&mut Two));

/// Broken, the pointer would take the focus during a press, a selection or
/// a divider drag, while another window has the keyboard, while the
/// command list or a search bar has it, or while text is being composed.
#[test]
fn no_pointer_focus_while_something_else_has_the_pointer_or_the_keyboard() {
    let cases: [Guard; 7] = [
        ("a button held", |t| {
            press(&mut t.h, MouseButton::Middle, second_at(2, 2, 1.0), 1, NONE);
        }),
        ("a selection", |t| {
            press(&mut t.h, MouseButton::Left, second_at(2, 2, 1.0), 1, NONE);
        }),
        ("a divider drag", |t| {
            press(&mut t.h, MouseButton::Left, (401.0, 100.0), 1, NONE);
        }),
        ("no keyboard", |t| t.h.send(InputEvent::Focus(false))),
        ("the command list", |t| {
            act(&mut t.h, "open_palette").unwrap();
            assert!(t.h.window.palette_open());
        }),
        ("a search bar", |t| {
            act(&mut t.h, "search").unwrap();
            assert!(t.h.window.search_bar(t.second).is_some());
        }),
        ("composing", |t| {
            t.h.send(InputEvent::Ime(ImeEvent::Preedit {
                text: "ka".into(),
                caret: None,
                highlight: None,
            }));
        }),
    ];
    for (what, setup) in cases {
        let mut t = Two::new(true);
        motion(&mut t.h, second_at(2, 2, 1.0));
        setup(&mut t);
        for x in [60.0, 70.0, 80.0, 90.0] {
            motion(&mut t.h, (x, 40.0));
        }
        assert_eq!(t.focused(), t.second, "{what}");
    }
}

/// Broken, the first event after the pointer came back in would take the
/// focus for the pane it lands on, without a move.
#[test]
fn after_the_pointer_left_its_first_motion_only_places_it() {
    let mut t = Two::new(true);
    motion(&mut t.h, second_at(2, 2, 1.0));
    motion(&mut t.h, second_at(2, 2, 2.0));
    event(&mut t.h, MouseInputKind::Leave, (0.0, 0.0), 0, NONE);
    motion(&mut t.h, first_at(3, 3, 1.0));
    assert_eq!(t.focused(), t.second);
    motion(&mut t.h, first_at(3, 3, 2.0));
    assert_eq!(t.focused(), t.first);
}

/// Broken, a program that asked for focus reports would hear of a focus
/// change the pointer made several times, or not at all.
#[test]
fn focus_reports_come_once_per_change() {
    let mut t = Two::new(true);
    t.h.output(b"\x1b[?1004h");
    t.feed_second(b"\x1b[?1004h");
    motion(&mut t.h, first_at(3, 3, 1.0));
    for dx in [2.0, 3.0, 5.0, 7.0] {
        motion(&mut t.h, first_at(3, 3, dx));
    }
    assert_eq!(t.focused(), t.first);
    assert_eq!(t.first_got(), b"\x1b[I");
    assert_eq!(t.second_got(), b"\x1b[O");
    for dx in [1.0, 2.0, 4.0] {
        motion(&mut t.h, second_at(3, 3, dx));
    }
    assert_eq!(t.focused(), t.second);
    assert_eq!(t.first_got(), b"\x1b[O");
    assert_eq!(t.second_got(), b"\x1b[I");
}

/// Broken, a release lost while another window had the keyboard (or the
/// pointer was outside) would keep a button "held" and stop focus
/// following the pointer until the window was closed.
#[test]
fn a_lost_release_does_not_stop_pointer_focus_for_ever() {
    // The keyboard went to another window during a press for a program.
    let mut t = Two::new(true);
    t.feed_second(b"\x1b[?1000h\x1b[?1006h");
    motion(&mut t.h, second_at(2, 2, 1.0));
    press(&mut t.h, MouseButton::Left, second_at(2, 2, 1.0), 1, NONE);
    t.h.send(InputEvent::Focus(false));
    t.h.send(InputEvent::Focus(true));
    motion(&mut t.h, first_at(3, 3, 1.0));
    motion(&mut t.h, first_at(3, 3, 2.0));
    assert_eq!(t.focused(), t.first);

    // The pointer left during a press, and its release never came.
    let mut t = Two::new(true);
    t.feed_second(b"\x1b[?1000h\x1b[?1006h");
    motion(&mut t.h, second_at(2, 2, 1.0));
    press(&mut t.h, MouseButton::Left, second_at(2, 2, 1.0), 1, NONE);
    event(&mut t.h, MouseInputKind::Leave, (0.0, 0.0), 0, NONE);
    motion(&mut t.h, first_at(3, 3, 1.0));
    motion(&mut t.h, first_at(3, 3, 2.0));
    assert_eq!(t.focused(), t.first);
    // The next press in the pane it went to is that pane's.
    t.second_got();
    t.h.output(b"\x1b[?1000h\x1b[?1006h");
    click(&mut t.h, MouseButton::Left, first_at(3, 3, 2.0), 1, NONE);
    assert_eq!(t.first_got(), b"\x1b[<0;4;4M\x1b[<0;4;4m");
    assert!(t.second_got().is_empty());
}
