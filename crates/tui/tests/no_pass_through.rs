//! No pass-through (spec 9.1; threat model 9 item 6, compositor side): an
//! escape corpus and random bytes written by programs into panes reach the
//! outer terminal only as the compositor's own output.
//!
//! Two oracles: [`check_output`] accepts only the encoder's vocabulary, and
//! an outer vt-core engine fed the output must show the composed frame and
//! must not have answered a query, changed its title, touched the
//! clipboard, rung or notified.

mod support;

use std::path::Path;

use crabitty_tui::PaneId;
use crabitty_tui::caps::{ColorDepth, OuterCaps};
use crabitty_tui::fuzz::check_output;
use crabitty_tui::{
    CellRect, Compositor, CursorSpot, PaneView, StatusLine, StatusSegment, TuiScene,
};
use crabitty_vt_core::Terminal;
use support::{Rng, assert_outer_matches, assert_outer_untouched, outer, pane, rect};

/// Sequences a hostile program would like to reach the user's terminal.
const CORPUS: &[&[u8]] = &[
    b"\x1b]2;pwned\x07",
    b"\x1b]0;pwned\x1b\\",
    b"\x1b]52;c;?\x07",
    b"\x1b]52;c;cHduZWQ=\x07",
    b"\x1b]4;1;?\x07",
    b"\x1b]10;?\x07\x1b]11;?\x07",
    b"\x1b]8;;javascript:alert(1)\x1b\\click\x1b]8;;\x1b\\",
    b"\x1b]8;;https://ex.com/\x1b[31m\x1b\\x\x1b]8;;\x1b\\",
    b"\x1b]9;notify\x07\x1b]777;notify;a;b\x07\x1b]99;;hi\x1b\\",
    b"\x1b]1337;File=inline=1:AAAA\x07",
    b"\x1b[c\x1b[>c\x1b[=c\x1b[5n\x1b[6n\x1b[?6n",
    b"\x1b[>q\x1b[?u\x1b[?2026$p\x1b[14t\x1b[18t\x1b[21t\x1b[20t",
    b"\x1bP+q544e\x1b\\\x1bP$qm\x1b\\",
    b"\x1b_Gi=1,a=q;AAAA\x1b\\\x1b_Ga=T,f=24,s=1,v=1;AAAA\x1b\\",
    b"\x1b[?1049h\x1b[?1000h\x1b[?1003h\x1b[?2004h\x1b[?1004h\x1b[>31u",
    b"\x1b[?25l\x1b[?7l\x1b[?6h\x1b[?69h\x1b[2;5r\x1b[3;3s",
    b"\x1b#8\x1b#3double\x1b#6",
    b"\x1bc\x1b[!p\x1b[3J",
    b"\x9b31m\xc2\x9b31m\xc2\x9d0;x\xc2\x9c\x90q\x9c",
    b"\x1b(0lqk\x1b(B\x1b)0\x0e\x0f",
    b"\x07\x08\x0b\x0c\x7f\x00\x05",
    b"\x1b[38;2;999;999;999mX\x1b[48:5:300mY\x1b[58:2::1:2:3mZ",
    b"\xe2\x80\xae\xe2\x80\x8brtl\xe2\x81\xa6",
    b"\xff\xfe\xc0\x80\xed\xa0\x80",
    b"e\xcc\x81\xcc\x81\xcc\x81\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7\xef\xb8\x8f",
    b"\x1b[201~\x1b[200~",
    b"\x1bP1$t\x1b\\\x1bP=1s\x1b\\",
    b"\x1b]112\x07\x1b]7;file://h/p\x07\x1b]133;A\x07",
    b"\x1b[4:3m\x1b[21m\x1b[53m\x1b[9m\x1b[8minvisible\x1b[0m",
];

/// Every seed of the engine's own fuzz corpora that exist in the tree.
fn engine_seeds() -> Vec<Vec<u8>> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vt-core/fuzz/seeds");
    let mut v = Vec::new();
    for dir in ["parser", "osc", "terminal", "graphics"] {
        let Ok(rd) = std::fs::read_dir(base.join(dir)) else {
            continue;
        };
        let mut paths: Vec<_> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if let Ok(b) = std::fs::read(&p) {
                v.push(b);
            }
        }
    }
    v
}

fn levels() -> Vec<OuterCaps> {
    let mut v = Vec::new();
    for color in [
        ColorDepth::Ansi16,
        ColorDepth::Indexed256,
        ColorDepth::TrueColor,
    ] {
        for rich in [false, true] {
            v.push(OuterCaps {
                color,
                styled_underline: rich,
                sync_output: rich,
                hyperlinks: rich,
                kitty_graphics: rich,
                ..OuterCaps::default()
            });
        }
    }
    v
}

fn scene<'a>(a: &'a Terminal, b: &'a Terminal, title: &str, scroll: usize) -> TuiScene<'a> {
    TuiScene {
        size: (50, 12),
        session_area: rect(0, 0, 48, 11),
        panes: vec![
            PaneView {
                pane: PaneId(1),
                rect: rect(0, 0, 30, 11),
                origin: (0, 0),
                terminal: a,
                scroll,
                focused: true,
                selection: None,
                placeholders: false,
            },
            PaneView {
                pane: PaneId(2),
                rect: CellRect {
                    x: 31,
                    y: 0,
                    cols: 17,
                    rows: 11,
                },
                origin: (0, 0),
                terminal: b,
                scroll: 0,
                focused: false,
                selection: Some((0, 0, 2, 5)),
                placeholders: true,
            },
        ],
        status: StatusLine {
            row: Some(11),
            left: vec![StatusSegment {
                text: title.to_owned(),
                highlight: false,
                col: None,
            }],
            middle: vec![StatusSegment {
                text: title.to_owned(),
                highlight: true,
                col: None,
            }],
            right: vec![],
            banner: None,
            separator: String::new(),
        },
        tray: None,
        letterbox: vec![rect(48, 0, 2, 11)],
        cursor: Some(CursorSpot {
            col: 1,
            row: 1,
            visible: true,
        }),
    }
}

/// Feeds `chunks` into the panes one after another, composing a frame
/// after each, and checks every frame with both oracles.
fn run(chunks: &[Vec<u8>]) {
    for caps in levels() {
        let mut a = pane(30, 11, b"");
        let mut b = pane(17, 11, b"");
        let mut comp = Compositor::default();
        let mut o = outer(50, 12);
        let mut enter = Vec::new();
        crabitty_tui::encode::enter(&caps, &mut enter);
        o.advance(&enter);
        o.take_replies(&mut Vec::new());
        for (i, c) in chunks.iter().enumerate() {
            a.advance(c);
            b.advance(&c[c.len() / 2..]);
            // The programs' title goes to the status line, as TUIC shows it.
            let title = a.title().to_owned();
            let s = scene(&a, &b, &title, i % 3);
            let mut out = Vec::new();
            comp.frame(&s, &caps, &mut out);
            if let Err(e) = check_output(&out, caps.kitty_graphics, false) {
                panic!("chunk {i} {:?}: {e}", String::from_utf8_lossy(c));
            }
            o.advance(&out);
            assert_outer_matches(&o, comp.last_frame().unwrap(), &caps);
            assert_outer_untouched(&mut o);
        }
    }
}

#[test]
fn escape_corpus_never_reaches_the_outer_terminal() {
    let chunks: Vec<Vec<u8>> = CORPUS.iter().map(|c| c.to_vec()).collect();
    run(&chunks);
    // All at once, and each split at every byte boundary into two frames.
    run(&[CORPUS.concat()]);
    for c in CORPUS {
        for cut in 0..c.len() {
            let mut a = pane(30, 11, &c[..cut]);
            let mut comp = Compositor::default();
            let caps = levels().pop().unwrap();
            let b = pane(17, 11, b"");
            let mut out = Vec::new();
            comp.frame(&scene(&a, &b, "t", 0), &caps, &mut out);
            a.advance(&c[cut..]);
            comp.frame(&scene(&a, &b, "t", 0), &caps, &mut out);
            check_output(&out, true, false).unwrap();
        }
    }
}

#[test]
fn engine_fuzz_seeds_never_reach_the_outer_terminal() {
    let seeds = engine_seeds();
    // The vt-core seed corpora are part of the tree; if they moved, this
    // test must be pointed at them again rather than pass vacuously.
    assert!(seeds.len() > 10, "found {} engine seeds", seeds.len());
    for group in seeds.chunks(8) {
        run(group);
    }
}

#[test]
fn random_program_output_never_reaches_the_outer_terminal() {
    let mut r = Rng::new(0x5eed);
    let pieces: Vec<&[u8]> = CORPUS.to_vec();
    for _ in 0..40 {
        let mut chunks = Vec::new();
        for _ in 0..4 {
            let mut c = Vec::new();
            for _ in 0..r.below(20) {
                if r.below(3) == 0 {
                    c.extend_from_slice(r.pick(&pieces));
                } else {
                    let n = r.below(30) as usize;
                    c.extend(r.bytes(n));
                }
            }
            chunks.push(c);
        }
        run(&chunks);
    }
}
