//! Hostile input to search (`docs/specs/daily-driver.md` sections 2.3 and
//! 5): pathological and oversized patterns, and arbitrary bytes on the
//! screen, fuzz-style with a fixed seed so failures reproduce. Nothing may
//! panic, hang, or disagree with the single-pass reference.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hermitty_config::model::SearchCase;
use hermitty_core::Waker;
use hermitty_core::search::{Query, SearchError, Searcher, find_all};
use hermitty_vt_core::{Config, Limits, Size, Terminal};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
}

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
}

fn term(cols: u16, rows: u16, scrollback: u32) -> Arc<Mutex<Terminal>> {
    Arc::new(Mutex::new(Terminal::new(Config {
        size: Size::new(cols, rows),
        limits: Limits {
            scrollback_rows: scrollback,
            ..Limits::default()
        },
        ..Config::default()
    })))
}

fn settle(s: &mut Searcher) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        s.poll();
        if s.is_settled() {
            s.poll();
            return;
        }
        assert!(Instant::now() < deadline, "search did not settle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn query(text: &str, regex: bool, case: SearchCase) -> Query {
    Query {
        text: text.into(),
        case,
        regex,
    }
}

#[test]
fn pathological_patterns_are_bounded() {
    // A screen full of `a` with no `b`: the classic backtracking trap.
    let t = term(200, 50, 2000);
    let line = format!("{}\r\n", "a".repeat(199));
    for _ in 0..2000 {
        t.lock().unwrap().advance(line.as_bytes());
    }
    let traps = [
        "(a+)+b",
        "(a*)*b",
        "(a|aa)+b",
        "(?:a?){30}a{30}",
        "(.*a){20}",
        r"\w+\s+\w+$",
        r"(?i)\p{L}+b",
    ];
    for p in traps {
        let q = query(p, true, SearchCase::Smart);
        let t0 = Instant::now();
        match Searcher::start(Arc::clone(&t), q, 100_000, Arc::new(NoWake)) {
            Ok(mut s) => settle(&mut s),
            Err(SearchError::Regex(_)) => {}
            Err(e) => panic!("{p}: {e}"),
        }
        // Linear time: generous bound for debug builds on a loaded machine.
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "{p} took {:?}",
            t0.elapsed()
        );
    }
}

#[test]
fn oversized_patterns_are_refused() {
    for p in [
        "a{1000000}",
        "(a{1000}){1000}",
        r"(\w{100}){100}",
        &"(".repeat(1000),
        &format!("{}x", "(?:".repeat(300)),
    ] {
        let q = query(p, true, SearchCase::Smart);
        match q.compile() {
            Err(SearchError::Regex(msg)) => assert!(!msg.contains('\n')),
            Err(SearchError::BadQuery) => assert!(p.len() > 1024),
            other => panic!("{p:.40}: {other:?}"),
        }
    }
    // The longest allowed query compiles, plain or as an alternation.
    let alt = vec!["ab"; 341].join("|");
    assert!(alt.len() <= 1024);
    assert!(query(&alt, true, SearchCase::Smart).compile().is_ok());
    assert!(
        query(&"(".repeat(1024), false, SearchCase::Smart)
            .compile()
            .is_ok()
    );
}

/// Bytes a hostile program might print: text in several scripts, wide and
/// combining characters, cursor movement, erasing, scrolling regions,
/// alternate-screen switches, line wraps, invalid UTF-8.
fn hostile_chunk(rng: &mut Rng) -> Vec<u8> {
    const PIECES: &[&[u8]] = &[
        b"needle",
        b"NEEDLE",
        b"nee",
        b"dle",
        b"a",
        b"aaaa",
        b" ",
        b"\r\n",
        b"\n",
        b"\r",
        b"\t",
        b"\x08",
        "界".as_bytes(),
        "e\u{301}".as_bytes(),
        "\u{301}".as_bytes(),
        "😀".as_bytes(),
        "👩\u{200d}👩\u{200d}👧".as_bytes(),
        "Σσς".as_bytes(),
        "İ".as_bytes(),
        b"\xff\xfe",
        b"\xe7\x95",
        b"\x1b[2J",
        b"\x1b[H",
        b"\x1b[3;5H",
        b"\x1b[K",
        b"\x1b[1J",
        b"\x1b[2;4r",
        b"\x1b[r",
        b"\x1b[5S",
        b"\x1b[2T",
        b"\x1b[3L",
        b"\x1b[2M",
        b"\x1b[4@",
        b"\x1b[2P",
        b"\x1b[?7l",
        b"\x1b[?7h",
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        b"\x1b#8",
        b"\x1b[3J",
        b"\x1bc",
        b"\x1b]0;title\x07",
        b"\x1b[31;1m",
        b"\x1b[0m",
    ];
    let mut out = Vec::new();
    for _ in 0..rng.below(40) + 1 {
        if rng.below(10) == 0 {
            // Raw random bytes.
            for _ in 0..rng.below(16) {
                out.push(rng.next() as u8);
            }
        } else {
            out.extend_from_slice(rng.pick(PIECES));
        }
    }
    out
}

const QUERIES: &[(&str, bool)] = &[
    ("needle", false),
    ("NEEDLE", false),
    ("e", false),
    ("aa", false),
    ("a a", false),
    ("界", false),
    ("e\u{301}", false),
    ("σ", false),
    ("i", false),
    ("\u{fffd}", false),
    ("ne+dle", true),
    ("^a", true),
    ("a$", true),
    (r"\bneedle\b", true),
    ("a+", true),
    (".", true),
    ("(?i)NeEdLe", true),
    (r"\p{Han}", true),
    ("x*", true),
    ("a{2,3}", true),
];

#[test]
fn arbitrary_screen_content_agrees_with_the_reference() {
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    for round in 0..60 {
        let cols = *rng.pick(&[1u16, 2, 3, 5, 8, 13, 40, 80]);
        let rows = *rng.pick(&[1u16, 2, 4, 10, 24]);
        // Scrollback large enough that nothing is evicted, so threaded and
        // reference results must agree exactly (eviction has its own tests).
        let t = term(cols, rows, 100_000);
        let mut s = None;
        for step in 0..rng.below(30) + 5 {
            let chunk = hostile_chunk(&mut rng);
            t.lock().unwrap().advance(&chunk);
            if step % 7 == 3 && rng.below(4) == 0 {
                let c = *rng.pick(&[1u16, 3, 7, 20, 81]);
                let r = *rng.pick(&[1u16, 3, 9, 30]);
                t.lock().unwrap().resize(Size::new(c, r));
            }
            if step == 2 {
                let (text, regex) = *rng.pick(QUERIES);
                let case = *rng.pick(&[
                    SearchCase::Smart,
                    SearchCase::Sensitive,
                    SearchCase::Insensitive,
                ]);
                s = Some((
                    Searcher::start(
                        Arc::clone(&t),
                        query(text, regex, case),
                        1_000_000,
                        Arc::new(NoWake),
                    )
                    .unwrap(),
                    query(text, regex, case),
                ));
            }
            if let Some((s, _)) = &mut s {
                s.refresh();
                s.poll();
            }
        }
        // A long soft-wrapped run, so windows and the live boundary are
        // exercised at every width.
        let run: Vec<u8> = (0..rng.below(3000))
            .map(|_| *rng.pick(b"aaneedl e"))
            .collect();
        t.lock().unwrap().advance(&run);
        let Some((mut s, q)) = s else { continue };
        s.refresh();
        settle(&mut s);
        let g = t.lock().unwrap();
        let reference = find_all(&g, &q, 1_000_000).unwrap();
        assert_eq!(
            s.matches(),
            reference.as_slice(),
            "round {round}: {:?} on {}x{}",
            q.text,
            g.size().cols,
            g.size().rows
        );
        let grid = g.grid();
        let end = grid.active_row_id(grid.size().rows);
        for m in &reference {
            assert!(m.start < m.end, "round {round}: {m:?}");
            assert!(m.start.row >= grid.oldest_row_id() && m.end.row < end);
            assert!(m.start.col < grid.size().cols && m.end.col <= grid.size().cols);
        }
        // Every query against the same final screen, through the reference.
        for (text, regex) in QUERIES {
            for case in [
                SearchCase::Smart,
                SearchCase::Sensitive,
                SearchCase::Insensitive,
            ] {
                let _ = find_all(&g, &query(text, *regex, case), 1000).unwrap();
            }
        }
    }
}

#[test]
fn every_query_shape_on_random_bytes() {
    // Random queries (including control characters, lone combining marks
    // and invalid regex syntax) never panic.
    let mut rng = Rng(42);
    let t = term(17, 6, 500);
    for _ in 0..50 {
        let chunk = hostile_chunk(&mut rng);
        t.lock().unwrap().advance(&chunk);
    }
    let g = t.lock().unwrap();
    let alphabet: Vec<char> = "a(|)*+?[]{}^$\\.e\u{301}界\u{0}\u{7}\u{1b}σ-:,0123"
        .chars()
        .collect();
    for _ in 0..2000 {
        let len = rng.below(12) as usize + 1;
        let text: String = (0..len).map(|_| *rng.pick(&alphabet)).collect();
        for regex in [false, true] {
            let q = query(&text, regex, SearchCase::Smart);
            match find_all(&g, &q, 1000) {
                Ok(ms) => {
                    for m in ms {
                        assert!(m.start < m.end);
                    }
                }
                Err(SearchError::Regex(_)) => assert!(regex),
                Err(e) => panic!("{text:?}: {e}"),
            }
        }
    }
}
