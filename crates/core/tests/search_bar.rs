//! The search bar: keys, debounce, toggles, count text and overlay items
//! (`docs/specs/daily-driver.md` section 5.1).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::model::{Search, SearchCase};
use crabitty_core::Waker;
use crabitty_core::palette::{OverlayMetrics, OverlayStyle};
use crabitty_core::search::{SEARCH_DEBOUNCE, SearchBar, SearchBarOutcome};
use crabitty_render::{ChromeIcon, ChromeItem};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};
use crabitty_vt_core::{Config, Size, Terminal};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

fn ev(key: Key, mods: Modifiers, text: &str) -> KeyEvent {
    KeyEvent {
        key,
        mods,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: text.into(),
    }
}

fn typed(c: char) -> KeyEvent {
    ev(Key::Char(c), Modifiers::NONE, &c.to_string())
}

fn named(k: NamedKey, mods: Modifiers) -> KeyEvent {
    ev(Key::Named(k), mods, "")
}

fn setup() -> (Arc<Mutex<Terminal>>, Arc<dyn Waker>) {
    let t = Arc::new(Mutex::new(Terminal::new(Config {
        size: Size::new(30, 5),
        ..Config::default()
    })));
    t.lock()
        .unwrap()
        .advance(b"one error\r\ntwo Error\r\nthree ERROR\r\n");
    (t, Arc::new(NoWake))
}

fn settle(bar: &mut SearchBar) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        bar.poll();
        if bar.searcher().is_none_or(|s| s.is_settled()) {
            bar.poll();
            return;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn typing_debounces_then_searches() {
    let (t, w) = setup();
    let mut bar = SearchBar::new(&Search::default());
    let t0 = Instant::now();
    assert_eq!(bar.deadline(), None);
    for c in "error".chars() {
        assert_eq!(bar.key(&typed(c), t0), SearchBarOutcome::Open);
    }
    assert_eq!(bar.query, "error");
    assert_eq!(bar.deadline(), Some(t0 + SEARCH_DEBOUNCE));
    // Before the deadline nothing starts.
    assert!(!bar.tick(t0 + Duration::from_millis(10), &t, &w));
    assert!(bar.searcher().is_none());
    assert!(bar.tick(t0 + SEARCH_DEBOUNCE, &t, &w));
    assert_eq!(bar.deadline(), None);
    settle(&mut bar);
    assert_eq!(bar.searcher().unwrap().matches().len(), 3, "smart case");
    assert_eq!(bar.count_text(), "3 matches");
    // Next and previous.
    assert_eq!(
        bar.key(&named(NamedKey::Enter, Modifiers::NONE), t0),
        SearchBarOutcome::Next
    );
    assert!(bar.step(true).is_some());
    assert_eq!(bar.count_text(), "3 of 3");
    assert_eq!(
        bar.key(&named(NamedKey::Enter, Modifiers::SHIFT), t0),
        SearchBarOutcome::Previous
    );
    assert_eq!(
        bar.key(&named(NamedKey::F(3), Modifiers::NONE), t0),
        SearchBarOutcome::Next
    );
    assert_eq!(
        bar.key(&named(NamedKey::F(3), Modifiers::SHIFT), t0),
        SearchBarOutcome::Previous
    );
    bar.step(false);
    assert_eq!(bar.count_text(), "2 of 3");
    assert_eq!(
        bar.key(&named(NamedKey::Escape, Modifiers::NONE), t0),
        SearchBarOutcome::Closed
    );
}

#[test]
fn toggles_restart_without_debounce() {
    let (t, w) = setup();
    let mut bar = SearchBar::new(&Search::default());
    let t0 = Instant::now() + Duration::from_secs(1);
    bar.insert_text("error", t0);
    bar.tick(t0 + SEARCH_DEBOUNCE, &t, &w);
    settle(&mut bar);
    assert_eq!(bar.searcher().unwrap().matches().len(), 3);
    // Alt+C: smart -> sensitive.
    bar.key(&ev(Key::Char('c'), Modifiers::ALT, "c"), t0);
    assert_eq!(bar.case, SearchCase::Sensitive);
    assert_eq!(bar.query, "error", "Alt+C does not type");
    assert!(bar.tick(t0, &t, &w), "no debounce for toggles");
    settle(&mut bar);
    assert_eq!(bar.searcher().unwrap().matches().len(), 1);
    // Alt+R: regex.
    bar.key(&ev(Key::Char('r'), Modifiers::ALT, "r"), t0);
    assert!(bar.regex);
    bar.key(&named(NamedKey::Backspace, Modifiers::NONE), t0);
    bar.insert_text("(", t0);
    bar.tick(t0 + SEARCH_DEBOUNCE, &t, &w);
    assert!(bar.searcher().is_none());
    assert!(
        bar.error()
            .is_some_and(|e| e.contains("regular expression"))
    );
    // Emptying the query stops searching and clears the count.
    for _ in 0..10 {
        bar.key(&named(NamedKey::Backspace, Modifiers::NONE), t0);
    }
    bar.tick(t0 + SEARCH_DEBOUNCE, &t, &w);
    assert!(bar.searcher().is_none());
    assert_eq!(bar.error(), None);
    assert_eq!(bar.count_text(), "");
}

#[test]
fn count_texts() {
    let (t, w) = setup();
    let mut bar = SearchBar::new(&Search {
        max_matches: 2,
        ..Search::default()
    });
    bar.insert_text("error", Instant::now());
    bar.restart(&t, &w);
    settle(&mut bar);
    assert_eq!(bar.count_text(), "2+ matches");
    bar.query = "zzz".into();
    bar.restart(&t, &w);
    settle(&mut bar);
    assert_eq!(bar.count_text(), "No matches");
}

#[test]
fn overlay_items() {
    let (t, w) = setup();
    let mut bar = SearchBar::new(&Search::default());
    bar.insert_text("err", Instant::now());
    bar.restart(&t, &w);
    settle(&mut bar);
    let m = OverlayMetrics {
        cell_width: 8.0,
        cell_height: 16.0,
        scale: 1.0,
    };
    let style = OverlayStyle::derive([0xdd; 3], [0x22; 3], [0x30, 0x90, 0xf0]);
    let pane = [400.0, 50.0, 600.0, 400.0];
    let items = bar.overlay(pane, &m, &style, None);
    let texts: Vec<_> = items
        .iter()
        .filter_map(|i| match i {
            ChromeItem::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"err".to_owned()), "{texts:?}");
    assert!(texts.contains(&"3 matches".to_owned()));
    assert!(texts.contains(&".*".to_owned()));
    assert!(items.iter().any(|i| matches!(
        i,
        ChromeItem::Icon {
            icon: ChromeIcon::Close,
            ..
        }
    )));
    // Everything stays inside the pane.
    for i in &items {
        let r = match i {
            ChromeItem::Rect { rect, .. } | ChromeItem::Icon { rect, .. } => *rect,
            ChromeItem::Text(t) => t.rect,
        };
        assert!(
            r[0] >= pane[0] - 0.5 && r[0] + r[2] <= pane[0] + pane[2] + 0.5,
            "{i:?}"
        );
        assert!(r[1] >= pane[1]);
    }
    // On a glass window: the same bar with a light line under its top
    // border, inside the pane, and opaque text.
    let glass = OverlayStyle::glass([0xdd; 3], [0x22; 3], [0x30, 0x90, 0xf0]);
    let on_glass = bar.overlay(pane, &m, &glass, None);
    assert_eq!(on_glass.len(), items.len() + 1);
    let edges: Vec<[f32; 4]> = on_glass
        .iter()
        .filter_map(|i| match i {
            ChromeItem::Rect { rect, color, .. } if Some(*color) == glass.edge => Some(*rect),
            _ => None,
        })
        .collect();
    assert_eq!(edges.len(), 1);
    let ChromeItem::Rect { rect: panel, .. } = on_glass[0] else {
        panic!("first item is the panel");
    };
    assert_eq!(
        edges[0],
        [panel[0] + 1.0, panel[1] + 1.0, panel[2] - 2.0, 1.0]
    );
    for i in &on_glass {
        match i {
            ChromeItem::Text(t) => assert_eq!(t.color[3], 255, "{}", t.text),
            ChromeItem::Icon { color, .. } => assert_eq!(color[3], 255),
            ChromeItem::Rect { .. } => {}
        }
    }
    // A narrow pane (24 columns): the short count, never a cut-off one
    // ("3 match…" was shown).
    let narrow = bar.overlay([0.0, 0.0, 24.0 * 8.0, 400.0], &m, &style, None);
    let texts: Vec<_> = narrow
        .iter()
        .filter_map(|i| match i {
            ChromeItem::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"3".to_owned()), "{texts:?}");
    bar.step(true);
    assert_eq!(bar.count_text_short(), "3/3");
    // Tiny panes do not panic.
    let _ = bar.overlay([0.0, 0.0, 3.0, 3.0], &m, &style, Some("x"));
}

#[test]
fn hostile_typing() {
    let mut bar = SearchBar::new(&Search::default());
    let now = Instant::now();
    bar.insert_text(&"\u{1b}[31m".repeat(400), now);
    assert!(!bar.query.contains('\u{1b}'));
    assert!(bar.query.len() <= crabitty_core::search::MAX_QUERY_BYTES);
    let mut rel = typed('x');
    rel.kind = KeyEventKind::Release;
    let before = bar.query.clone();
    bar.key(&rel, now);
    bar.key(&ev(Key::Char('x'), Modifiers::CTRL, "\u{18}"), now);
    assert_eq!(bar.query, before);
}
