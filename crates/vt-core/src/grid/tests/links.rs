//! Hyperlink interning, sweeping and limits.

use super::*;
use crate::grid::{Hyperlink, HyperlinkId, HyperlinkTable};

fn link(id: Option<&str>, uri: &str) -> Hyperlink {
    Hyperlink::new(id.map(String::from), uri.to_string())
}

#[test]
fn same_explicit_id_and_uri_share_a_link() {
    let mut t = HyperlinkTable::default();
    let a = t.intern(link(Some("x"), "http://a"), 16, &[], &[]).unwrap();
    let b = t.intern(link(Some("x"), "http://a"), 16, &[], &[]).unwrap();
    let c = t.intern(link(Some("x"), "http://b"), 16, &[], &[]).unwrap();
    let d = t.intern(link(None, "http://a"), 16, &[], &[]).unwrap();
    let e = t.intern(link(None, "http://a"), 16, &[], &[]).unwrap();
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_ne!(d, e, "no id: never shared");
    assert_eq!(t.len(), 4);
    assert_eq!(t.get(a).unwrap().uri(), "http://a");
    assert_eq!(t.get(a).unwrap().id(), Some("x"));
    assert!(t.get(HyperlinkId::new(99).unwrap()).is_none());
    assert!(t.memory_bytes() > 0);
}

#[test]
fn full_table_sweeps_unreferenced_then_rejects() {
    let mut t = HyperlinkTable::default();
    let mut g = grid(4, 2);
    let max = 4;
    let ids: Vec<_> = (0..4)
        .map(|i| {
            t.intern(link(None, &format!("http://{i}")), max, &[], &[])
                .unwrap()
        })
        .collect();
    // Two links are on screen, one is the pen's (a root), one is garbage.
    put(&mut g, 0, 0, "ab");
    g.set_hyperlink(0, 0..1, Some(ids[0]));
    g.set_hyperlink(0, 1..2, Some(ids[1]));
    let new = t
        .intern(link(None, "http://new"), max, &[&g], &[ids[2]])
        .unwrap();
    assert_eq!(new, ids[3], "the garbage id is recycled");
    assert!(t.get(ids[2]).is_some());
    // Now every link is live: rejected.
    assert!(
        t.intern(link(None, "http://x"), max, &[&g], &[ids[2], new])
            .is_none()
    );
    assert_eq!(t.len(), 4);
}

#[test]
fn links_in_scrollback_stay_live() {
    let mut t = HyperlinkTable::default();
    let mut g = grid(4, 1);
    let a = t.intern(link(Some("k"), "http://a"), 2, &[], &[]).unwrap();
    put(&mut g, 0, 0, "x");
    g.set_hyperlink(0, 0..1, Some(a));
    g.scroll_up(full(&g), 1, StyleId::DEFAULT);
    let _b = t.intern(link(None, "http://b"), 2, &[], &[]).unwrap();
    let c = t.intern(link(None, "http://c"), 2, &[&g], &[]);
    assert!(c.is_some(), "b was unreferenced and swept");
    assert!(t.get(a).is_some(), "a is in scrollback");
    // The explicit-id lookup still finds a.
    assert_eq!(
        t.intern(link(Some("k"), "http://a"), 2, &[&g], &[]),
        Some(a)
    );
}

#[test]
fn failed_sweep_backs_off() {
    let mut t = HyperlinkTable::default();
    let max = 32;
    let roots: Vec<_> = (0..max)
        .map(|i| {
            t.intern(link(None, &format!("u{i}")), max, &[], &[])
                .unwrap()
        })
        .collect();
    assert!(t.intern(link(None, "z"), max, &[], &roots).is_none());
    // During the back-off no sweep runs, even though nothing is referenced.
    assert!(t.intern(link(None, "z"), max, &[], &[]).is_none());
    assert_eq!(t.len(), max as usize);
    // After max/16 attempts a sweep runs again and frees everything.
    for _ in 0..2 {
        let _ = t.intern(link(None, "z"), max, &[], &[]);
    }
    assert!(t.intern(link(None, "z"), max, &[], &[]).is_some());
    assert!(t.len() <= 2);
}
