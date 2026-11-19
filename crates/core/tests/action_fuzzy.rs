//! Table tests of the palette's fuzzy scorer and ranking
//! (`docs/specs/daily-driver.md` section 6.4). Every expected score is
//! worked out by hand from the rule: per matched character 16, +24 at a
//! word start, +12 directly after the previous match, −1 per skipped
//! character between matches (at most 8 per gap), +32 when the first match
//! is the candidate's first character.

use crabitty_config::ActionRef;
use crabitty_core::action::{
    ActionRegistry, Category, Entry, FUZZY_MAX_CANDIDATE, FUZZY_MAX_QUERY, fuzzy_score, rank,
    simple_lowercase,
};

#[test]
fn score_table() {
    let table: &[(&str, &str, Option<u32>)] = &[
        // Empty query matches everything with 0.
        ("", "New Tab", Some(0)),
        // n at 0: 16 + 24 + 32 = 72; t at 4 (after a space): 16 + 24, gap 3: −3.
        ("nt", "New Tab", Some(72 + 40 - 3)),
        // Consecutive: 72 + (16 + 12).
        ("ab", "ab", Some(100)),
        // Gap of 3 between a and b: 72 + 16 − 3.
        ("ab", "axxxb", Some(85)),
        // Gap of 12 is capped at 8: 72 + 16 − 8.
        ("ab", "axxxxxxxxxxxxb", Some(80)),
        // Lower-to-upper case change starts a word: B scores 40, gap 2.
        ("fb", "fooBar", Some(72 + 40 - 2)),
        // Each separator starts a word: `_`, `-`, `.`, `:`, `/`.
        ("ab", "a_b", Some(72 + 40 - 1)),
        ("ab", "a-b", Some(72 + 40 - 1)),
        ("ab", "a.b", Some(72 + 40 - 1)),
        ("ab", "a:b", Some(72 + 40 - 1)),
        ("ab", "a/b", Some(72 + 40 - 1)),
        // Not at the start: no +32, no word start: 16 + 28.
        ("bc", "abc", Some(16 + 28)),
        // The best alignment counts: t at the word start of "Tab" (40),
        // then a and b consecutive (28 each) = 96; the leftmost t (in
        // "Next") would give only 58.
        ("tab", "Next Tab", Some(96)),
        // Case-insensitive both ways.
        ("TAB", "next tab", Some(96)),
        // Not a subsequence.
        ("xyz", "New Tab", None),
        ("ba", "ab", None),
        ("abc", "ab", None),
        // Simple lower-case mapping: İ (U+0130) lowers to i.
        ("i", "İstanbul", Some(72)),
        // Non-ASCII letters.
        ("ü", "Über", Some(72)),
    ];
    for (q, c, want) in table {
        assert_eq!(fuzzy_score(q, c), *want, "fuzzy_score({q:?}, {c:?})");
    }
}

#[test]
fn simple_lowercase_rules() {
    assert_eq!(simple_lowercase('A'), 'a');
    assert_eq!(simple_lowercase('Σ'), 'σ');
    assert_eq!(simple_lowercase('\u{130}'), 'i');
    assert_eq!(simple_lowercase('ß'), 'ß');
    assert_eq!(simple_lowercase('1'), '1');
}

#[test]
fn hostile_inputs_are_bounded() {
    // Long queries never match; long candidates are cut, not rejected.
    let long_q = "a".repeat(FUZZY_MAX_QUERY + 1);
    assert_eq!(fuzzy_score(&long_q, &"a".repeat(10_000)), None);
    let long_c = format!("{}z", "a".repeat(FUZZY_MAX_CANDIDATE));
    assert!(fuzzy_score("a", &long_c).is_some());
    assert_eq!(fuzzy_score("z", &long_c), None, "beyond the cut");
    // A worst case for the dynamic programme finishes quickly.
    let q = "a".repeat(FUZZY_MAX_QUERY);
    let c = "a".repeat(FUZZY_MAX_CANDIDATE);
    let t = std::time::Instant::now();
    assert!(fuzzy_score(&q, &c).is_some());
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
    // Control characters and odd Unicode never panic.
    for c in ["\u{0}\u{7f}\u{1b}[31m", "\u{301}\u{301}", "👩‍👩‍👧", "\u{fffd}"] {
        let _ = fuzzy_score("a", c);
        let _ = fuzzy_score(c, c);
    }
}

fn entry(action: &str, title: &'static str) -> Entry {
    Entry::new(ActionRef::parse(action).unwrap(), title, Category::App)
}

#[test]
fn ranking_score_then_recent_then_title() {
    let entries = vec![
        entry("split_right", "Split Right"),
        entry("split_down", "Split Down"),
        entry("show_about", "About"),
    ];
    // Same score: title order.
    let r = rank(entries.clone(), "split", &[], 10);
    let titles: Vec<_> = r.iter().map(|e| e.title.as_ref()).collect();
    assert_eq!(titles, ["Split Down", "Split Right"]);
    // A recent action wins a tie.
    let recent = [ActionRef::parse("split_right").unwrap()];
    let r = rank(entries.clone(), "split", &recent, 10);
    assert_eq!(r[0].title, "Split Right");
    // Higher score beats recency: "sd" fits "Split Down" at two word starts.
    let r = rank(entries.clone(), "sd", &recent, 10);
    assert_eq!(r[0].title, "Split Down");
    // Empty query: everything, recent first, then by title.
    let r = rank(entries.clone(), "", &recent, 10);
    let titles: Vec<_> = r.iter().map(|e| e.title.as_ref()).collect();
    assert_eq!(titles, ["Split Right", "About", "Split Down"]);
    // Limit.
    assert_eq!(rank(entries, "", &[], 1).len(), 1);
}

#[test]
fn keywords_match_too() {
    let reg = ActionRegistry::new();
    // The id is a keyword of every built-in.
    let r = reg.search("split_right", &[], 3);
    assert_eq!(r[0].action.as_str(), "split_right");
    let r = reg.search("find", &[], 3);
    assert_eq!(r[0].action.as_str(), "search");
}
