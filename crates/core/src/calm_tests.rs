//! The calm rules as pure functions: the hold, the slots, and the fault
//! they were made for (a pill that came and went every three seconds and
//! moved the session's label and the tabs with it).

use std::time::{Duration, Instant};

use crabitty_render::ChromeIcon;

use super::*;
use crate::chrome::{
    CaptionMode, ChromeModel, IconColor, PillIcon, StatusChrome, StatusWidth, StripLayout,
    TabChrome, metrics, pill_width, px,
};
use crate::layout::{Rect, TabId};
use crate::plugins::Tone;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

// ================================================================ the hold

#[test]
fn the_mark_stays_ten_seconds_after_the_last_program_then_leaves() {
    // Broken, the mark would leave with the program (and come back with
    // the next read), or stay for good, or leave with no wake asked for.
    let t0 = Instant::now();
    let mut h = ProgramsHold::new();
    assert_eq!(h.mark(t0), None);
    h.observe(t0, 1, false);
    assert_eq!(
        h.mark(t0),
        Some(HeldMark {
            count: 1,
            can_type: false,
            attached: 1
        })
    );
    let left = t0 + ms(200);
    h.observe(left, 0, false);
    // Held, nobody attached now.
    let held = h.mark(left + secs(9)).expect("held");
    assert_eq!((held.count, held.attached), (1, 0));
    // The window is woken the moment the hold ends, and the mark is gone
    // then.
    assert_eq!(h.next_change(left), Some(left + HOLD));
    assert_eq!(h.mark(left + HOLD - ms(1)).map(|m| m.count), Some(1));
    assert_eq!(h.mark(left + HOLD), None);
    assert_eq!(h.next_change(left + HOLD), None);
    // Told again later, the old states are forgotten.
    h.observe(left + secs(30), 0, false);
    assert_eq!(h, ProgramsHold::new());
}

#[test]
fn the_held_number_is_the_most_at_once_and_can_type_is_kept() {
    // Broken, the number would follow every program that comes and goes
    // (a pill that changes width), or "can type" would vanish while a
    // program that could type is still remembered.
    let t0 = Instant::now();
    let mut h = ProgramsHold::new();
    h.observe(t0, 1, false);
    h.observe(t0 + secs(1), 3, true);
    h.observe(t0 + secs(2), 1, false);
    let m = h.mark(t0 + secs(5)).unwrap();
    assert_eq!((m.count, m.can_type, m.attached), (3, true, 1));
    h.observe(t0 + secs(4), 0, false);
    let m = h.mark(t0 + secs(11)).unwrap();
    assert_eq!((m.count, m.can_type, m.attached), (3, true, 0));
    // Ten seconds after the three left, one is the most in the window.
    let m = h.mark(t0 + secs(12)).unwrap();
    assert_eq!((m.count, m.can_type), (1, false));
    // And ten seconds after the last one left, nothing.
    assert_eq!(h.mark(t0 + secs(14)), None);
    // A clear (the session ended) shows nothing at once.
    h.observe(t0 + secs(15), 2, false);
    h.clear();
    assert_eq!(h.mark(t0 + secs(15)), None);
}

#[test]
fn a_time_that_goes_back_counts_as_the_last_one() {
    // Broken, an observation stamped earlier than the last one would
    // reorder the states and the hold would end too early.
    let t0 = Instant::now();
    let mut h = ProgramsHold::new();
    h.observe(t0 + secs(5), 1, false);
    h.observe(t0, 0, false);
    assert_eq!(h.next_change(t0 + secs(5)), Some(t0 + secs(5) + HOLD));
}

// ================================================================ the slot

#[test]
fn a_slot_grows_at_once_and_shrinks_three_seconds_later() {
    // Broken, a pill would shrink and grow with every change of its
    // words, or never give its room back, or give it back with no wake.
    let t0 = Instant::now();
    let mut s = SlotMemory::new();
    let k = PillKey::Programs;
    assert!(!s.update(t0, [(k.clone(), 40)]));
    assert_eq!(s.width(&k), 40);
    assert!(!s.update(t0 + ms(10), [(k.clone(), 90)]));
    assert_eq!(s.width(&k), 90, "grows at once");
    assert_eq!(s.next_change(), None);
    assert!(!s.update(t0 + ms(20), [(k.clone(), 40)]));
    assert_eq!(s.width(&k), 90, "keeps its room");
    assert_eq!(s.next_change(), Some(t0 + ms(20) + SLOT_SHRINK));
    assert!(!s.update(t0 + ms(20) + SLOT_SHRINK - ms(1), [(k.clone(), 50)]));
    assert_eq!(s.width(&k), 90, "not before three seconds");
    assert!(s.update(t0 + ms(20) + SLOT_SHRINK, [(k.clone(), 50)]));
    assert_eq!(s.width(&k), 50, "the content's width now");
    assert_eq!(s.next_change(), None);
    // Wider again on the way: the clock starts over.
    s.update(t0 + secs(10), [(k.clone(), 30)]);
    s.update(t0 + secs(11), [(k.clone(), 60)]);
    assert_eq!(s.next_change(), None);
    assert_eq!(s.width(&k), 60);
    // A pill no longer shown is forgotten.
    assert!(s.update(t0 + secs(12), []));
    assert_eq!(s.width(&k), 0);
}

// ====================================================== in the strip's layout

/// Seven pixels a character.
fn measure(s: &str) -> u32 {
    s.chars().count() as u32 * 7
}

fn tab(id: u64) -> TabChrome {
    TabChrome {
        id: TabId(id),
        title: "sh".into(),
        bell: false,
        activity: false,
        progress: None,
        panes: 1,
        zoomed: false,
        view: false,
    }
}

/// The label of a connected session window in the icon form.
fn label() -> StatusChrome {
    StatusChrome {
        text: "work @ box".into(),
        tone: Tone::Accent,
        icon: Some(PillIcon::colored(ChromeIcon::Check, IconColor::Success)),
        priority: i16::MAX,
        clickable: true,
        width: StatusWidth::Chip { name: 4 },
        key: Some(PillKey::Label),
        ..StatusChrome::default()
    }
}

/// The programs mark in the icon form, for `count` programs.
fn mark(count: usize) -> StatusChrome {
    StatusChrome {
        text: count.to_string(),
        tone: Tone::Accent,
        icon: Some(PillIcon::plain(ChromeIcon::Plug)),
        priority: i16::MAX - 2,
        clickable: true,
        key: Some(PillKey::Programs),
        ..StatusChrome::default()
    }
}

fn strip(status: Vec<StatusChrome>) -> ChromeModel {
    ChromeModel {
        tabs: vec![tab(1), tab(2)],
        visible: true,
        caption: CaptionMode::System,
        focused: true,
        status,
        ..ChromeModel::default()
    }
}

/// The label's box and every tab's, as the strip lays them out with the
/// programs mark of `count` programs (none for `None`).
fn places(count: Option<usize>) -> (Rect, Vec<Rect>) {
    let mut status = vec![label()];
    status.extend(count.map(mark));
    let l = StripLayout::compute(&strip(status), 1000, 1.0, &measure);
    (l.status[0].1, l.tabs.iter().map(|(_, r, _)| *r).collect())
}

/// The owner's window on 2026-12-16: a program read the session for
/// about 0.2 s every 3 s.
#[test]
fn a_program_that_reads_every_three_seconds_moves_nothing() {
    // Broken (no hold), the mark appears for 0.2 s every 3 s, the label
    // and the tabs slide left and back each time: the second half of this
    // test shows that the layout without the hold does exactly that.
    let t0 = Instant::now();
    let mut hold = ProgramsHold::new();
    let mut with_hold = Vec::new();
    let mut without = Vec::new();
    for step in 0..300u64 {
        let t = t0 + ms(200 * step);
        let attached = step % 15 == 0;
        hold.observe(t, usize::from(attached), false);
        with_hold.push(places(hold.mark(t).map(|m| m.count)));
        without.push(places(attached.then_some(1)));
    }
    assert!(with_hold.iter().all(|p| *p == with_hold[0]), "steady");
    assert!(
        without.iter().any(|p| *p != without[0]),
        "without the hold the label and the tabs move"
    );
    // And the steady one is the one with the mark.
    assert_eq!(with_hold[0], places(Some(1)));
}

#[test]
fn a_remembered_room_gives_way_first_and_never_passes_a_limit() {
    // Broken, a pill's memory would hide another pill or narrow the label
    // on a short strip, or make a pill wider than its kind may be.
    let plugin = |text: &str, priority: i16| StatusChrome {
        text: text.into(),
        priority,
        clickable: true,
        right: true,
        key: Some(PillKey::Plugin {
            plugin: "p".into(),
            item: text.into(),
        }),
        ..StatusChrome::default()
    };
    let natural = |s: &StatusChrome| pill_width(s, 1.0, &measure);
    // Plenty of room: the memory is given, the text at the start.
    let mut a = plugin("ab", 1);
    a.min_width = natural(&a) + 30;
    let l = StripLayout::compute(&strip(vec![label(), a.clone()]), 1400, 1.0, &measure);
    let r = l.status.iter().find(|(i, _)| *i == 1).unwrap().1;
    assert_eq!(r[2], natural(&a) + 30);
    assert_eq!(l.status_labels[1], "ab");
    // Never past the kind's limit.
    a.min_width = 10_000;
    let l = StripLayout::compute(&strip(vec![label(), a.clone()]), 1400, 1.0, &measure);
    let r = l.status.iter().find(|(i, _)| *i == 1).unwrap().1;
    assert_eq!(r[2], px(metrics::STATUS_MAX_WIDTH, 1.0));
    // A short strip: two pills fit at their own width, the memory of the
    // first does not push the second out, and the label keeps its room.
    let b = plugin("cd", 0);
    let room_for_both = |w: u32| {
        let l = StripLayout::compute(
            &strip(vec![label(), b.clone(), a.clone()]),
            w,
            1.0,
            &measure,
        );
        l.status.len()
    };
    let mut width = 300;
    while room_for_both(width) < 3 {
        width += 1;
    }
    let l = StripLayout::compute(
        &strip(vec![label(), b.clone(), a.clone()]),
        width,
        1.0,
        &measure,
    );
    assert_eq!(l.status.len(), 3);
    let without = StripLayout::compute(
        &strip(vec![
            label(),
            b.clone(),
            StatusChrome {
                min_width: 0,
                ..a.clone()
            },
        ]),
        width,
        1.0,
        &measure,
    );
    assert_eq!(l.status, without.status, "the memory gave way");
    // A pill narrowed to fit gets no remembered room, and what is
    // remembered of it is its whole width, not the narrow one.
    let mut wide = plugin("a-plugin-with-a-long-text", 0);
    let whole = natural(&wide);
    for width in 300..900 {
        wide.min_width = whole + 40;
        let l = StripLayout::compute(
            &strip(vec![label(), wide.clone(), a.clone()]),
            width,
            1.0,
            &measure,
        );
        let bare: Vec<StatusChrome> = [label(), wide.clone(), a.clone()]
            .into_iter()
            .map(|s| StatusChrome { min_width: 0, ..s })
            .collect();
        let bare = StripLayout::compute(&strip(bare), width, 1.0, &measure);
        assert_eq!(l.status_labels, bare.status_labels, "{width}");
        for ((i, r), (_, b)) in l.status.iter().zip(&bare.status) {
            assert!(r[2] >= b[2], "{width}");
            if *i == 1 && b[2] < whole {
                assert_eq!(r[2], b[2], "{width}: narrowed, nothing added");
            }
        }
        let mut memory = SlotMemory::new();
        let key = wide.key.clone().unwrap();
        memory.update(Instant::now(), [(key.clone(), natural(&wide))]);
        assert_eq!(memory.width(&key), whole);
    }
    // The label narrowed to fit keeps no memory either.
    let mut long = label();
    long.text = "a-session-with-a-long-name @ box".into();
    long.width = StatusWidth::Chip { name: 26 };
    long.min_width = 10_000;
    let l = StripLayout::compute(&strip(vec![long.clone()]), 400, 1.0, &measure);
    long.min_width = 0;
    let bare = StripLayout::compute(&strip(vec![long]), 400, 1.0, &measure);
    assert_eq!(l.status, bare.status);
}

/// However fast programs come and go, the hold remembers a bounded number
/// of states and still shows a mark. Broken, a program that attached and
/// left thousands of times in ten seconds would make the window's memory
/// grow with it.
#[test]
fn the_hold_keeps_a_bounded_memory() {
    let t0 = Instant::now();
    let mut h = ProgramsHold::new();
    for i in 0..10_000u64 {
        h.observe(
            t0 + Duration::from_micros(500 * i),
            usize::from(i % 2 == 1),
            false,
        );
    }
    assert!(h.steps.len() <= MAX_STEPS, "{} states", h.steps.len());
    let now = t0 + Duration::from_secs(5);
    assert_eq!(h.mark(now).map(|m| m.count), Some(1));
}

/// A pill forgets its room when asked (the person renamed the window):
/// the shorter name gets its own width at once, and the other pills keep
/// theirs. Broken, a renamed window's label would stand wide for three
/// seconds with nothing in the spare room.
#[test]
fn a_forgotten_pill_keeps_no_room() {
    let t0 = Instant::now();
    let mut m = SlotMemory::new();
    let other = PillKey::Programs;
    m.update(t0, [(PillKey::Label, 200), (other.clone(), 60)]);
    m.update(t0 + ms(10), [(PillKey::Label, 90), (other.clone(), 40)]);
    assert_eq!((m.width(&PillKey::Label), m.width(&other)), (200, 60));
    m.forget(&PillKey::Label);
    assert_eq!(m.width(&PillKey::Label), 0);
    m.update(t0 + ms(20), [(PillKey::Label, 90), (other.clone(), 40)]);
    assert_eq!((m.width(&PillKey::Label), m.width(&other)), (90, 60));
}
