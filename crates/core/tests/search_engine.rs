//! Search over synthetic grids (`docs/specs/daily-driver.md` sections 5
//! and 21): plain and regular-expression queries, case rules, wide
//! characters and combining marks, soft-wrapped lines, new output,
//! eviction, epoch changes, the alternate screen, the match cap,
//! navigation and highlights. Every threaded result is also compared with
//! the single-pass reference [`find_all`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_config::model::SearchCase;
use crabitty_core::Waker;
use crabitty_core::search::{Match, Query, SearchError, Searcher, TextPoint, ViewRows, find_all};
use crabitty_render::{Highlight, HighlightKind, Span};
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::{Config, Limits, Size, Terminal};

struct NoWake;
impl Waker for NoWake {
    fn wake(&self) {}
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

fn q(text: &str) -> Query {
    Query {
        text: text.into(),
        case: SearchCase::Smart,
        regex: false,
    }
}

fn re(text: &str) -> Query {
    Query {
        regex: true,
        ..q(text)
    }
}

fn write(t: &Arc<Mutex<Terminal>>, s: &str) {
    t.lock().unwrap().advance(s.as_bytes());
}

fn settle(s: &mut Searcher) {
    let deadline = Instant::now() + Duration::from_secs(30);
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

fn start(t: &Arc<Mutex<Terminal>>, query: Query, max: u32) -> Searcher {
    let mut s = Searcher::start(Arc::clone(t), query, max, Arc::new(NoWake)).unwrap();
    settle(&mut s);
    s
}

/// Runs the threaded search and the reference, checks they agree, returns
/// the matches.
fn search(t: &Arc<Mutex<Terminal>>, query: Query) -> Vec<Match> {
    let s = start(t, query.clone(), 1_000_000);
    let reference = find_all(&t.lock().unwrap(), &query, 1_000_000).unwrap();
    assert_eq!(s.matches(), reference.as_slice(), "thread vs reference");
    assert!(s.status().complete);
    assert_eq!(s.status().found as usize, reference.len());
    reference
}

fn at(row: u64, col: u16) -> TextPoint {
    TextPoint {
        row: RowId(row),
        col,
    }
}

fn m(r0: u64, c0: u16, r1: u64, c1: u16) -> Match {
    Match {
        start: at(r0, c0),
        end: at(r1, c1),
    }
}

#[test]
fn plain_matches_in_scrollback_and_screen() {
    let t = term(20, 3, 100);
    write(&t, "an error here\r\nfine\r\nerror error\r\nlast error");
    // Rows: 0 "an error here", 1 "fine", 2 "error error", 3 "last error";
    // the screen holds rows 1 to 3.
    let got = search(&t, q("error"));
    assert_eq!(
        got,
        [m(0, 3, 0, 8), m(2, 0, 2, 5), m(2, 6, 2, 11), m(3, 5, 3, 10)]
    );
}

#[test]
fn case_rules() {
    let t = term(30, 4, 100);
    write(&t, "Error ERROR error\r\nΣίσυφος σΣς\r\nİi");
    let count = |query: Query| search(&t, query).len();
    // Smart: lower-case query ignores case, an upper-case letter makes it
    // exact.
    assert_eq!(count(q("error")), 3);
    assert_eq!(count(q("Error")), 1);
    assert_eq!(
        count(Query {
            case: SearchCase::Insensitive,
            ..q("Error")
        }),
        3
    );
    assert_eq!(
        count(Query {
            case: SearchCase::Sensitive,
            ..q("error")
        }),
        1
    );
    // Unicode simple lower-casing: Σ matches σ, not the final form ς.
    assert_eq!(count(q("σ")), 4, "Σ, σ in Σίσυφος and σ, Σ in σΣς");
    // İ lowers to i.
    assert_eq!(count(q("ii")), 1);
    // Regular expressions ignore case with the regex crate's folding.
    assert_eq!(count(re("err(or)?")), 3);
    assert_eq!(count(re("E[a-z]+")), 1);
}

#[test]
fn regex_rules() {
    let t = term(40, 4, 100);
    write(&t, "error: x\r\nterror errors\r\nwarn 42 err\r\n");
    let got = search(&t, re(r"\berror\b"));
    assert_eq!(got, [m(0, 0, 0, 5)]);
    // Anchors are per logical line.
    assert_eq!(search(&t, re("^warn")).len(), 1);
    assert_eq!(search(&t, re("err$")), [m(2, 8, 2, 11)]);
    assert_eq!(search(&t, re(r"\d+")), [m(2, 5, 2, 7)]);
    // Empty matches are skipped; `.*` matches each non-empty line once.
    assert!(search(&t, re("x*")).iter().all(|m| m.start != m.end));
    assert_eq!(search(&t, re(".*")).len(), 3);
    // Errors are reported, with one line of explanation.
    match Query::compile(&re("(unclosed")) {
        Err(SearchError::Regex(msg)) => {
            assert!(!msg.is_empty() && !msg.contains('\n'), "{msg:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn wide_characters_and_combining_marks() {
    let t = term(20, 3, 100);
    // a(0) 界(1-2) b(3) e+◌́(4) x(5) 😀(6-7)
    write(&t, "a界be\u{301}x😀!");
    assert_eq!(search(&t, q("界b")), [m(0, 1, 0, 4)]);
    assert_eq!(search(&t, q("界")), [m(0, 1, 0, 3)]);
    assert_eq!(search(&t, q("e\u{301}x")), [m(0, 4, 0, 6)]);
    // A match ending inside a cluster covers the whole cell.
    assert_eq!(search(&t, q("be")), [m(0, 3, 0, 5)]);
    assert_eq!(search(&t, q("😀!")), [m(0, 6, 0, 9)]);
}

#[test]
fn matches_cross_soft_wraps_but_not_hard_breaks() {
    let t = term(10, 4, 100);
    write(&t, "0123456789abcdef\r\n");
    assert_eq!(search(&t, q("89ab")), [m(0, 8, 1, 2)]);
    // A line that exactly fills a row and then breaks is not joined.
    write(&t, "xxxxxxxx89\r\nab");
    assert_eq!(search(&t, q("89ab")), [m(0, 8, 1, 2)]);
    // A wide character that does not fit leaves padding that is skipped.
    let t = term(5, 3, 100);
    write(&t, "abcd界z");
    assert_eq!(search(&t, q("d界")), [m(0, 3, 1, 2)]);
    assert_eq!(search(&t, q("d 界")), []);
}

#[test]
fn trailing_blanks_are_not_searched() {
    let t = term(10, 3, 100);
    write(&t, "ab   \r\nab  cd");
    assert_eq!(search(&t, q("ab ")).len(), 1, "inner blanks count");
    assert_eq!(search(&t, re("b +$")).len(), 0);
}

#[test]
fn long_wrapped_lines_use_windows() {
    // One logical line of 300 rows with a match every 7 rows, including
    // matches that straddle row and window boundaries.
    let t = term(10, 5, 1000);
    let mut line = String::new();
    for i in 0..300 {
        let mut row = format!("{i:<10}");
        if i % 7 == 0 {
            row.replace_range(7..10, "NEE");
        }
        if i % 7 == 1 {
            row.replace_range(0..3, "DLE");
        }
        line.push_str(&row);
    }
    write(&t, &line);
    write(&t, "\r\n");
    let got = search(&t, q("NEEDLE"));
    assert_eq!(got.len(), 43);
    for x in &got {
        assert_eq!(x.start.col, 7);
        assert_eq!(x.end.row.0, x.start.row.0 + 1);
        assert_eq!(x.end.col, 3);
    }
    // Same text, but the long line still runs into the active area while
    // searching: the scrollback part and the live part agree with the
    // reference too.
    let t = term(10, 5, 1000);
    write(&t, &line);
    let s = start(&t, q("NEEDLE"), 1_000_000);
    let reference = find_all(&t.lock().unwrap(), &q("NEEDLE"), 1_000_000).unwrap();
    assert_eq!(s.matches(), reference.as_slice());
}

#[test]
fn new_output_is_searched_incrementally() {
    let t = term(20, 5, 1000);
    for i in 0..50 {
        write(
            &t,
            &format!("line {i} {}\r\n", if i % 5 == 0 { "hit" } else { "" }),
        );
    }
    let mut s = start(&t, q("hit"), 1_000_000);
    assert_eq!(s.matches().len(), 10);
    for i in 50..120 {
        write(
            &t,
            &format!("line {i} {}\r\n", if i % 5 == 0 { "hit" } else { "" }),
        );
        if i % 9 == 0 {
            s.refresh();
            s.poll();
        }
    }
    // A partial line at the bottom is live: found now, updated later.
    write(&t, "partial hi");
    s.refresh();
    settle(&mut s);
    let reference = find_all(&t.lock().unwrap(), &q("hit"), 1_000_000).unwrap();
    assert_eq!(s.matches(), reference.as_slice());
    assert_eq!(s.matches().len(), 24);
    write(&t, "t");
    s.refresh();
    settle(&mut s);
    assert_eq!(s.matches().len(), 25);
    // Rewriting the screen replaces live matches.
    write(&t, "\x1b[2J\x1b[H");
    s.refresh();
    settle(&mut s);
    let reference = find_all(&t.lock().unwrap(), &q("hit"), 1_000_000).unwrap();
    assert_eq!(s.matches(), reference.as_slice());
}

#[test]
fn eviction_drops_matches_and_restarts_nothing() {
    let t = term(20, 4, 100);
    for i in 0..100 {
        write(&t, &format!("row {i} x\r\n"));
    }
    let mut s = start(&t, q("x"), 1_000_000);
    assert_eq!(s.matches().len(), 100);
    // Navigate to the oldest match, then evict it.
    s.step(true, true);
    s.step(true, true);
    let oldest_before = s.current().unwrap();
    assert_eq!(oldest_before, s.matches()[0]);
    for i in 100..160 {
        write(&t, &format!("row {i} x\r\n"));
    }
    s.refresh();
    settle(&mut s);
    let g = t.lock().unwrap();
    let oldest = g.grid().oldest_row_id();
    assert!(s.matches().iter().all(|m| m.start.row >= oldest));
    assert_eq!(
        s.matches(),
        find_all(&g, &q("x"), 1_000_000).unwrap().as_slice()
    );
    // The current match moved to the nearest survivor.
    assert_eq!(s.current(), Some(s.matches()[0]));
}

#[test]
fn eviction_while_the_first_scan_runs() {
    // Small scrollback, lots of rows, a writer racing the scan.
    let t = term(40, 10, 2000);
    for i in 0..2000 {
        write(&t, &format!("{i} needle\r\n"));
    }
    let mut s = Searcher::start(Arc::clone(&t), q("needle"), 1_000_000, Arc::new(NoWake)).unwrap();
    for i in 2000..6000 {
        write(&t, &format!("{i} needle\r\n"));
        if i % 100 == 0 {
            s.refresh();
            s.poll();
        }
    }
    s.refresh();
    settle(&mut s);
    let g = t.lock().unwrap();
    let reference = find_all(&g, &q("needle"), 1_000_000).unwrap();
    assert_eq!(s.matches(), reference.as_slice());
    assert_eq!(s.matches().len(), 2000 + 9);
    drop(g);
}

#[test]
fn resize_restarts() {
    let t = term(20, 4, 100);
    write(&t, "0123456789 needle 0123456789\r\nneedle\r\n");
    let mut s = start(&t, q("needle"), 1000);
    assert_eq!(s.matches().len(), 2);
    t.lock().unwrap().resize(Size::new(9, 4));
    s.refresh();
    settle(&mut s);
    let g = t.lock().unwrap();
    assert_eq!(
        s.matches(),
        find_all(&g, &q("needle"), 1000).unwrap().as_slice()
    );
    assert_eq!(s.matches().len(), 2);
    // Highlights for a stale epoch are not produced.
    let mut out = Vec::new();
    let mut view = ViewRows::of(&g, 0);
    view.epoch += 1;
    s.highlights(&view, &mut out);
    assert!(out.is_empty());
}

#[test]
fn alternate_screen_searches_the_screen_only() {
    let t = term(20, 4, 100);
    for _ in 0..10 {
        write(&t, "needle in history\r\n");
    }
    write(&t, "\x1b[?1049h\x1b[Hneedle on alt");
    let got = search(&t, q("needle"));
    assert_eq!(got.len(), 1);
    // Leaving the alternate screen restarts on the primary one.
    let mut s = start(&t, q("needle"), 1000);
    write(&t, "\x1b[?1049l");
    s.refresh();
    settle(&mut s);
    assert_eq!(s.matches().len(), 10);
}

#[test]
fn match_cap_keeps_the_newest() {
    let t = term(20, 4, 1000);
    for i in 0..500 {
        write(&t, &format!("{i} x\r\n"));
    }
    let s = start(&t, q("x"), 100);
    assert!(s.status().capped);
    assert!(s.status().complete);
    assert_eq!(s.matches().len(), 100);
    let reference = find_all(&t.lock().unwrap(), &q("x"), 100).unwrap();
    assert_eq!(s.matches(), reference.as_slice());
}

#[test]
fn navigation() {
    let t = term(20, 4, 100);
    write(&t, "a\r\nb a\r\nc a a");
    let mut s = start(&t, q("a"), 100);
    let all = s.matches().to_vec();
    assert_eq!(all.len(), 4);
    assert_eq!(s.current(), None);
    // With no current match either direction starts at the newest.
    assert_eq!(s.step(true, true), Some(all[3]));
    assert_eq!(s.current_index(), Some(4));
    // Newer wraps to the oldest; older goes back.
    assert_eq!(s.step(true, true), Some(all[0]));
    assert_eq!(s.step(false, true), Some(all[3]));
    assert_eq!(s.step(false, true), Some(all[2]));
    // Without wrap the ends stop.
    s.step(true, false);
    assert_eq!(s.step(true, false), None);
    assert_eq!(s.current(), Some(all[3]));
    let mut empty = start(&t, q("zzz"), 100);
    assert_eq!(empty.step(true, true), None);
}

#[test]
fn highlights_in_viewport_coordinates() {
    let t = term(10, 4, 100);
    write(&t, "aaaa\r\n0123456789abcdef\r\n\r\nx ab");
    // Rows: 0 aaaa, 1-2 wrapped line, 3 empty, 4 "x ab"; screen = rows 1..4.
    let mut s = start(&t, q("89ab"), 100);
    s.step(false, true);
    let mut s2 = start(&t, q("ab"), 100);
    let g = t.lock().unwrap();
    let view = ViewRows::of(&g, 0);
    assert_eq!(view.top, RowId(1));
    let mut out = Vec::new();
    s.highlights(&view, &mut out);
    let span = |row, start, end, kind| Highlight {
        span: Span { row, start, end },
        kind,
    };
    assert_eq!(
        out,
        [
            span(0, 8, 10, HighlightKind::SearchCurrent),
            span(1, 0, 2, HighlightKind::SearchCurrent),
        ]
    );
    out.clear();
    s2.step(true, true);
    s2.highlights(&view, &mut out);
    assert_eq!(
        out,
        [
            span(1, 0, 2, HighlightKind::SearchMatch),
            span(3, 2, 4, HighlightKind::SearchCurrent),
        ]
    );
    // Scrolled back by one row: the first row is row 0.
    out.clear();
    s2.highlights(&ViewRows::of(&g, 1), &mut out);
    assert_eq!(out[0].span.row, 2);
    // Scrolled past the oldest row clamps.
    assert_eq!(ViewRows::of(&g, 1000).top, RowId(0));
}

#[test]
fn bad_queries() {
    assert_eq!(q("").compile(), Err(SearchError::BadQuery));
    assert_eq!(q(&"x".repeat(1025)).compile(), Err(SearchError::BadQuery));
    assert!(q(&"x".repeat(1024)).compile().is_ok());
    // Regex metacharacters are literal in plain queries.
    let t = term(20, 3, 10);
    write(&t, "a.b axb (x)");
    assert_eq!(search(&t, q("a.b")).len(), 1);
    assert_eq!(search(&t, q("(x)")).len(), 1);
    assert!(Searcher::start(Arc::clone(&t), re("("), 10, Arc::new(NoWake)).is_err());
}

#[test]
fn dropping_the_searcher_stops_its_thread() {
    let t = term(80, 24, 100_000);
    let line = "lorem ipsum dolor sit amet ".repeat(3);
    let mut big = String::new();
    for _ in 0..20_000 {
        big.push_str(&line);
        big.push_str("\r\n");
    }
    write(&t, &big);
    for _ in 0..20 {
        let s = Searcher::start(Arc::clone(&t), q("amet"), 1_000_000, Arc::new(NoWake)).unwrap();
        drop(s);
    }
    // The terminal is still usable and the threads have let go of it.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&t) > 1 {
        assert!(
            Instant::now() < deadline,
            "search threads still hold the terminal"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn flood_with_wrapped_lines_during_the_scan() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Wide rows (small batches) holding lines of three rows each, so lines
    // straddle batch boundaries and are buffered across locks, while a
    // writer of short lines evicts rows under the backward scan.
    let t = term(4096, 4, 600);
    let long = format!("needle{}\r\n", "x".repeat(4096 * 2 + 100));
    for _ in 0..200 {
        write(&t, &long);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let t = Arc::clone(&t);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let line = if i.is_multiple_of(50) {
                    "short needle\r\n"
                } else {
                    "short\r\n"
                };
                write(&t, line);
                i += 1;
            }
        })
    };
    let mut s = Searcher::start(Arc::clone(&t), q("needle"), 1_000_000, Arc::new(NoWake)).unwrap();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(400) {
        s.refresh();
        s.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    s.refresh();
    settle(&mut s);
    let g = t.lock().unwrap();
    let reference = find_all(&g, &q("needle"), 1_000_000).unwrap();
    assert_eq!(s.matches().len(), reference.len());
    assert_eq!(s.matches(), reference.as_slice());
}
