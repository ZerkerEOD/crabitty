//! The split-point property (spec 8 "Parser tail"; spec 13 item 5): for a
//! split offset `k`, `feed(a[..k]) -> save -> restore -> feed(a[k..])` ends
//! in the same saved state and digest as feeding all of `a` to one terminal.
//!
//! Run on every stream of the conformance corpus (read by path) and on
//! generated streams. Streams up to 4 KiB are split at every offset; longer
//! ones at every offset within 8 bytes of an ESC, BEL or UTF-8 lead byte
//! and every 13th offset otherwise.

use std::path::{Path, PathBuf};

use crabitty_vt_core::snapshot::{SaveOptions, SavedState};
use crabitty_vt_core::{Config, Size, Terminal};

fn save(t: &Terminal) -> SavedState {
    t.save_state(&SaveOptions::default())
}

fn config(size: Size) -> Config {
    let mut c = Config {
        size,
        ..Config::default()
    };
    c.limits.scrollback_rows = 200;
    c.reports.rectangle_checksum = true;
    c
}

/// Split offsets to test for `stream`.
fn offsets(stream: &[u8]) -> Vec<usize> {
    if stream.len() <= 4096 {
        return (0..=stream.len()).collect();
    }
    let interesting: Vec<usize> = stream
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(**b, 0x1b | 0x07) || **b >= 0xc0)
        .map(|(i, _)| i)
        .collect();
    (0..=stream.len())
        .filter(|k| k % 13 == 0 || interesting.iter().any(|&i| k.abs_diff(i) <= 8))
        .collect()
}

/// Checks the property at every offset; `what` names the stream.
fn check_stream(what: &str, cfg: &Config, stream: &[u8]) {
    let mut whole = Terminal::new(cfg.clone());
    whole.advance(stream);
    let want = save(&whole);
    let want_digest = whole.digest();
    for k in offsets(stream) {
        let mut head = Terminal::new(cfg.clone());
        head.advance(&stream[..k]);
        let snap = save(&head);
        let mut r = Terminal::restore_state(&snap, cfg.clone())
            .unwrap_or_else(|e| panic!("{what} @{k}: restore failed: {e}"));
        assert_eq!(save(&r), snap, "{what} @{k}: restore(save(t)) != t");
        assert_eq!(
            r.digest(),
            head.digest(),
            "{what} @{k}: digest after restore"
        );
        r.advance(&stream[k..]);
        assert_eq!(r.digest(), want_digest, "{what} @{k}: digest differs");
        let got = save(&r);
        if got != want {
            panic!(
                "{what} @{k}: state differs (tail {:?})\n{}",
                String::from_utf8_lossy(&snap.parser_tail),
                first_difference(&want, &got)
            );
        }
    }
}

/// Names the first differing field group, to make failures readable.
fn first_difference(a: &SavedState, b: &SavedState) -> String {
    let fa = format!("{a:#?}");
    let fb = format!("{b:#?}");
    for (i, (x, y)) in fa.lines().zip(fb.lines()).enumerate() {
        if x != y {
            return format!("line {i}: want {x}\n          got  {y}");
        }
    }
    "lengths differ".into()
}

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../vt-conformance/corpus")
}

fn streams(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            streams(&p, out);
        } else if p.file_name().is_some_and(|n| n == "stream.bin") {
            out.push(p);
        }
    }
}

/// `cols` and `rows` from the case's `case.toml` (80x24 if absent).
fn case_size(stream: &Path) -> Size {
    let text = stream
        .parent()
        .map(|d| d.join("case.toml"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let get = |key: &str, default: u16| {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(default)
    };
    Size::new(get("cols", 80), get("rows", 24))
}

#[test]
fn corpus_split_points() {
    let mut paths = Vec::new();
    streams(&corpus_root(), &mut paths);
    assert!(
        paths.len() >= 60,
        "corpus not found: {} streams",
        paths.len()
    );
    for p in &paths {
        let stream = std::fs::read(p).expect("readable stream");
        let what = p
            .strip_prefix(corpus_root())
            .unwrap_or(p)
            .display()
            .to_string();
        check_stream(&what, &config(case_size(p)), &stream);
    }
}

/// xorshift64*, fixed seed: deterministic generated streams.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Pieces a generated stream is built from: text in several scripts, and
/// sequences touching every saved field.
const PIECES: &[&str] = &[
    "hello ",
    "wrap-around-text-that-is-long ",
    "\r\n",
    "\n",
    "\t",
    "\x08",
    "\u{4e2d}\u{6587}",
    "e\u{301}",
    "\u{1F468}\u{200D}\u{1F469}",
    "\u{1F1E9}\u{1F1EA}",
    "\u{2764}\u{FE0F}",
    "\x1b[31m",
    "\x1b[1;4:3;48;2;1;2;3m",
    "\x1b[m",
    "\x1b[44m\x1b[K",
    "\x1b[2J",
    "\x1b[3J",
    "\x1b[H",
    "\x1b[5;3H",
    "\x1b[2;5r",
    "\x1b[r",
    "\x1b[?69h\x1b[3;9s",
    "\x1b[?69l",
    "\x1b[?6h",
    "\x1b[?6l",
    "\x1b[?7l",
    "\x1b[?7h",
    "\x1b[4h",
    "\x1b[4l",
    "\x1b7",
    "\x1b8",
    "\x1b[s",
    "\x1b[u",
    "\x1b[?1049h",
    "\x1b[?1049l",
    "\x1b[?47h",
    "\x1b[?47l",
    "\x1b[?1047h",
    "\x1b[?1047l",
    "\x1b(0lqk\x1b(B",
    "\x1b)A\x0e#\x0f",
    "\x1b*0\x1bNq",
    "\x1b[3g",
    "\x1bH",
    "\x1b[5 q",
    "\x1b[?1000h",
    "\x1b[?1003h",
    "\x1b[?1000l",
    "\x1b[?1006h",
    "\x1b[?1005h",
    "\x1b[?1005l",
    "\x1b[>1u",
    "\x1b[>3u",
    "\x1b[<u",
    "\x1b[=5;2u",
    "\x1b[>4;2m",
    "\x1b]0;title\x07",
    "\x1b[22t",
    "\x1b[23t",
    "\x1b]4;1;rgb:12/34/56\x1b\\",
    "\x1b]104\x07",
    "\x1b]10;#abcdef\x07",
    "\x1b]7;file://h/tmp\x07",
    "\x1b]8;id=a;https://e.com/\x1b\\",
    "\x1b]8;;http://x.org/\x07",
    "\x1b]8;;\x1b\\",
    "\x1b]133;A\x07",
    "\x1b]133;D;1\x07",
    "\x1b#6",
    "\x1b#8",
    "\x1b[3b",
    "\x1b[2@",
    "\x1b[3P",
    "\x1b[2L",
    "\x1b[1M",
    "\x1b[2S",
    "\x1b[1T",
    "\x1b[1\"q",
    "\x1b[0\"q",
    "\x1bV",
    "\x1bW",
    "\x1b[?2J",
    "\x1b[2*x",
    "\x1b[1;1;3;5;1$r",
    "\x1b[62\"p",
    "\x1b[65\"p",
    "\x1b[?7s",
    "\x1b[?7r",
    "\x1b[?2l\x1bY%%v\x1bA\x1b<",
    "\x1bP$q\"p\x1b\\",
    "\x1b[?40h\x1b[?3h",
    "\x1b[?3l",
    "\x1b[!p",
    "\x1bc",
];

#[test]
fn generated_split_points() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for case in 0..24 {
        let mut s = Vec::new();
        for _ in 0..60 {
            s.extend_from_slice(PIECES[rng.below(PIECES.len())].as_bytes());
        }
        let size = Size::new(10 + (case % 5) as u16 * 7, 4 + (case % 3) as u16 * 3);
        check_stream(&format!("generated #{case}"), &config(size), &s);
    }
}
