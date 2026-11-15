//! UAX #29 extended grapheme clusters: the complete official
//! `GraphemeBreakTest.txt` for Unicode 18.0.0 (committed under `tests/data/`
//! with its notice), driven both through `graphemes` and one code point at a
//! time through `GraphemeState`, plus explicit cases for the rules a terminal
//! depends on.

use hermitty_vt_core::unicode::{GraphemeState, UNICODE_VERSION, graphemes};

const TEST_FILE: &str = include_str!("data/GraphemeBreakTest.txt");

/// One test line: the code points and, for each position after the first,
/// whether there is a boundary before it.
struct Case {
    line: usize,
    chars: Vec<char>,
    breaks: Vec<bool>,
}

fn parse_cases() -> Vec<Case> {
    let mut out = Vec::new();
    for (n, raw) in TEST_FILE.lines().enumerate() {
        let data = raw.split('#').next().unwrap_or("").trim();
        if data.is_empty() {
            continue;
        }
        let mut chars = Vec::new();
        let mut breaks = Vec::new();
        let mut pending: Option<bool> = None;
        for tok in data.split_whitespace() {
            match tok {
                "÷" => pending = Some(true),
                "×" => pending = Some(false),
                hex => {
                    let cp = u32::from_str_radix(hex, 16).expect("hex code point");
                    let c = char::from_u32(cp).expect("test file has no surrogates");
                    if !chars.is_empty() {
                        breaks.push(pending.expect("operator before code point"));
                    }
                    chars.push(c);
                }
            }
        }
        assert!(!chars.is_empty(), "line {}: no code points", n + 1);
        out.push(Case {
            line: n + 1,
            chars,
            breaks,
        });
    }
    out
}

#[test]
fn test_file_is_for_the_pinned_version() {
    let (a, b, c) = UNICODE_VERSION;
    let header = format!("# GraphemeBreakTest-{a}.{b}.{c}.txt");
    assert!(
        TEST_FILE.starts_with(&header),
        "tests/data/GraphemeBreakTest.txt does not start with {header:?}"
    );
    assert!(
        TEST_FILE.contains("Unicode®, Inc."),
        "notice header missing"
    );
}

#[test]
fn official_grapheme_break_test_passes_completely() {
    let cases = parse_cases();
    let mut failures = Vec::new();
    for case in &cases {
        let s: String = case.chars.iter().collect();
        // Expected clusters from the break marks.
        let mut expected: Vec<String> = vec![case.chars[0].to_string()];
        for (c, &brk) in case.chars[1..].iter().zip(&case.breaks) {
            if brk {
                expected.push(String::new());
            }
            expected.last_mut().expect("non-empty").push(*c);
        }
        let got: Vec<String> = graphemes(&s).map(str::to_owned).collect();

        // The same decisions, one code point at a time, as the executor uses it.
        let mut state = GraphemeState::START;
        let first_joins = state.continues(case.chars[0]);
        let incremental: Vec<bool> = case.chars[1..]
            .iter()
            .map(|&c| !state.continues(c))
            .collect();

        if got != expected || first_joins || incremental != case.breaks {
            failures.push(format!(
                "line {}: {:04X?}\n  expected {:?}\n  got      {:?} (first joins: {first_joins})",
                case.line,
                case.chars.iter().map(|&c| c as u32).collect::<Vec<_>>(),
                case.breaks,
                incremental
            ));
        }
    }
    let total = cases.len();
    println!(
        "GraphemeBreakTest {}.{}.{}: {} of {total} cases pass",
        UNICODE_VERSION.0,
        UNICODE_VERSION.1,
        UNICODE_VERSION.2,
        total - failures.len()
    );
    assert!(total > 700, "suspiciously few cases: {total}");
    assert!(
        failures.is_empty(),
        "{} of {total} cases fail:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn clusters(s: &str) -> Vec<&str> {
    graphemes(s).collect()
}

#[test]
fn start_state_never_joins() {
    for c in [
        'a',
        '\u{0301}',
        '\u{200D}',
        '\u{FE0F}',
        '\u{0903}',
        '\u{1F3FB}',
        '\n',
    ] {
        let mut s = GraphemeState::START;
        assert!(
            !s.continues(c),
            "U+{:04X} joined the start of text",
            c as u32
        );
    }
    assert_eq!(GraphemeState::default(), GraphemeState::START);
}

#[test]
fn state_is_small_and_copy() {
    assert!(std::mem::size_of::<GraphemeState>() <= 4);
    let a = GraphemeState::START;
    let b = a;
    assert_eq!(a, b);
}

#[test]
fn crlf_and_controls_gb3_to_gb5() {
    assert_eq!(clusters("\r\n"), ["\r\n"]);
    assert_eq!(clusters("\n\r"), ["\n", "\r"]);
    assert_eq!(
        clusters("a\u{0301}\u{0007}\u{0301}"),
        ["a\u{0301}", "\u{0007}", "\u{0301}"]
    );
}

#[test]
fn hangul_gb6_to_gb8() {
    // L V T conjoining jamo form one syllable; precomposed LV + T too.
    assert_eq!(
        clusters("\u{1100}\u{1161}\u{11A8}"),
        ["\u{1100}\u{1161}\u{11A8}"]
    );
    assert_eq!(clusters("\u{AC00}\u{11A8}"), ["\u{AC00}\u{11A8}"]);
    assert_eq!(clusters("\u{AC01}\u{1161}"), ["\u{AC01}", "\u{1161}"]);
}

#[test]
fn extend_spacing_mark_prepend_gb9_to_gb9b() {
    assert_eq!(clusters("e\u{0301}\u{0302}x"), ["e\u{0301}\u{0302}", "x"]);
    // DEVANAGARI KA + VOWEL SIGN AA (SpacingMark).
    assert_eq!(clusters("\u{0915}\u{093E}"), ["\u{0915}\u{093E}"]);
    // ARABIC NUMBER SIGN (Prepend) + digit.
    assert_eq!(clusters("\u{0600}1"), ["\u{0600}1"]);
}

#[test]
fn indic_conjuncts_gb9c() {
    // KA + VIRAMA + SSA: one conjunct.
    assert_eq!(
        clusters("\u{0915}\u{094D}\u{0937}"),
        ["\u{0915}\u{094D}\u{0937}"]
    );
    // KA + VIRAMA + ZWJ + SSA (explicit half form): ZWJ is InCB Extend.
    assert_eq!(
        clusters("\u{0915}\u{094D}\u{200D}\u{0937}"),
        ["\u{0915}\u{094D}\u{200D}\u{0937}"]
    );
    // KA + NUKTA + VIRAMA + TA + VIRAMA + YA: a three-consonant conjunct.
    let s = "\u{0915}\u{093C}\u{094D}\u{0924}\u{094D}\u{092F}";
    assert_eq!(clusters(s), [s]);
    // A Latin letter after a virama is not a conjunct.
    assert_eq!(clusters("\u{0915}\u{094D}a"), ["\u{0915}\u{094D}", "a"]);
}

#[test]
fn emoji_sequences_gb11() {
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    assert_eq!(clusters(family), [family]);
    let thumbs = "\u{1F44D}\u{1F3FD}";
    assert_eq!(clusters(thumbs), [thumbs]);
    let rainbow_flag = "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}";
    assert_eq!(clusters(rainbow_flag), [rainbow_flag]);
    // ZWJ after a non-pictograph does not glue the next pictograph.
    assert_eq!(clusters("a\u{200D}\u{1F600}"), ["a\u{200D}", "\u{1F600}"]);
    // Two ZWJs in a row break the chain.
    assert_eq!(
        clusters("\u{1F600}\u{200D}\u{200D}\u{1F600}"),
        ["\u{1F600}\u{200D}\u{200D}", "\u{1F600}"]
    );
}

#[test]
fn regional_indicators_gb12_gb13() {
    let us = "\u{1F1FA}\u{1F1F8}";
    let fr = "\u{1F1EB}\u{1F1F7}";
    assert_eq!(clusters(&format!("{us}{fr}")), [us, fr]);
    assert_eq!(
        clusters(&format!("{us}{fr}\u{1F1E6}")),
        [us, fr, "\u{1F1E6}"]
    );
    assert_eq!(clusters(&format!("a{us}")), ["a", us]);
}

#[test]
fn long_runs_do_not_overflow_state() {
    // 1000 regional indicators pair up, never more than two per cluster.
    let s: String = std::iter::repeat_n('\u{1F1E6}', 1000).collect();
    let c = clusters(&s);
    assert_eq!(c.len(), 500);
    assert!(c.iter().all(|x| x.chars().count() == 2));
    // 100 000 combining marks stay one cluster (the executor caps storage).
    let s: String = std::iter::once('a')
        .chain(std::iter::repeat_n('\u{0301}', 100_000))
        .collect();
    assert_eq!(clusters(&s).len(), 1);
}

#[test]
fn every_char_from_every_state_is_handled() {
    // No panic for any char after a representative set of states.
    let prefixes = [
        "",
        "a",
        "\r",
        "\u{1100}",
        "\u{AC00}",
        "\u{AC01}",
        "\u{1F1E6}",
        "\u{0915}\u{094D}",
        "\u{1F600}\u{200D}",
        "\u{0600}",
        "\u{0301}",
    ];
    for p in prefixes {
        let mut base = GraphemeState::START;
        for c in p.chars() {
            let _ = base.continues(c);
        }
        for cp in 0..=0x10_FFFFu32 {
            if let Some(c) = char::from_u32(cp) {
                let mut s = base;
                let _ = s.continues(c);
            }
        }
    }
}

#[test]
fn graphemes_handles_empty_and_reassembles() {
    assert_eq!(graphemes("").count(), 0);
    let s = "a\u{0301}\u{1F1FA}\u{1F1F8}\r\n\u{0915}\u{094D}\u{0937}x";
    assert_eq!(graphemes(s).collect::<String>(), s);
}
