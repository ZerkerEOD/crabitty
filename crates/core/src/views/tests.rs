//! Tests of the view model, the clamps, the replay, the page window and
//! the navigation.

use crabitty_vt_core::grid::{PromptKind, RowId};
use crabitty_vt_core::{Color, Config, Size, Style, Terminal, Underline};

use super::nav::{SEARCH_DEBOUNCE, Status, ViewEffect, ViewKey, ViewNav};
use super::page::{EDGE_ROWS, PageWindow, Rebuild};
use super::replay::{
    self, FULL_SCREEN_NOTE, ReplayLimits, count_rows, only_text_and_sgr, only_text_sgr_and_marks,
    replay_block, replay_details, replay_hits, replay_output,
};
use super::*;
use crate::shown_time::{ShownZone, Zone};

const NOV_27_1405_UTC_MS: u64 = 1_795_788_300_000;

fn utc() -> ShownZone {
    ShownZone::of(Zone::utc())
}

fn display(cols: u16, rows: u16) -> Terminal {
    Terminal::new(Config {
        size: Size::new(cols, rows),
        ..Config::default()
    })
}

/// The text of every row from the oldest to the cursor's, trailing blanks
/// cut.
fn texts(t: &Terminal) -> Vec<String> {
    let g = t.grid();
    let last = g.active_row_id(t.cursor().row).0;
    (g.oldest_row_id().0..=last)
        .filter_map(|id| g.row_by_id(RowId(id)))
        .map(|r| r.text().trim_end().to_owned())
        .collect()
}

/// Text and style of the non-empty cells of every row holding text.
fn cells(t: &Terminal) -> Vec<Vec<(String, Style)>> {
    let g = t.grid();
    let bottom = g.active_row_id(t.size().rows - 1).0;
    (g.oldest_row_id().0..=bottom)
        .filter_map(|id| g.row_by_id(RowId(id)))
        .map(|r| {
            r.cells()
                .filter(|c| !c.is_spacer() && !c.cell().is_empty())
                .map(|c| (c.text(), *c.style()))
                .collect::<Vec<_>>()
        })
        .filter(|r| !r.is_empty())
        .collect()
}

fn output(bytes: &[u8]) -> Output {
    Output {
        bytes: bytes.to_vec(),
        cols: 80,
        cut_before: 0,
        tail: None,
    }
}

fn text_of(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("UTF-8")
}

fn block(id: &str, lines: usize) -> Block {
    Block {
        id: id.to_owned(),
        command: format!("cmd {id}"),
        detail: None,
        badges: Vec::new(),
        tone: Tone::Normal,
        started: None,
        ended: None,
        exit: Some(0),
        body: Body::Lines((0..lines).map(|i| format!("{id} line {i}")).collect()),
    }
}

fn page_of(ids: &[&str], lines: usize, older: bool, newer: bool) -> Page {
    Page {
        title: "web-01: bash".to_owned(),
        blocks: ids.iter().map(|id| block(id, lines)).collect(),
        older,
        newer,
        note: None,
        pending: false,
    }
}

fn ids(from: usize, to: usize) -> Vec<String> {
    (from..to).map(|i| format!("b{i:03}")).collect()
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

// ------------------------------------------------------------- replay

#[test]
fn replayed_output_carries_no_osc_title_clipboard_or_links() {
    let hostile: &[u8] = b"\x1bc\x1b[?40h\x1b[?3hfirst\r\n\
        \x1b]0;evil title\x07\x1b]2;second title\x1b\\\
        \x1b]52;c;aGVsbG8=\x07\x1b]52;c;?\x07\
        \x1b]8;;https://evil.example/\x1b\\link\x1b]8;;\x1b\\\r\n\
        \x1b]9;notify\x07\x1b]777;notify;a;b\x07\x1b]99;;hi\x1b\\\x1b]7;file:///etc\x07\
        \x1b[5n\x1b[6n\x1b[c\x1b[>c\x1b[=c\x1b[18t\x1b]10;?\x07\x07\
        \x1b_Gf=24,s=1,v=1,a=T;AAAA\x1b\\\x1bP$qm\x1b\\\
        \x1b[?1049hON ALT\x1b[?1049l\
        after\r\n\x1b]133;A\x1b\\not a mark\r\n";
    let r = replay_output(&output(hostile), &ReplayLimits::default());
    assert!(only_text_and_sgr(&r.bytes), "{:?}", text_of(&r.bytes));
    let text = text_of(&r.bytes);
    assert!(text.contains("first"), "{text:?}");
    assert!(text.contains("link"), "{text:?}");
    assert!(text.contains("after"), "{text:?}");
    assert!(!text.contains("ON ALT"), "{text:?}");
    assert!(!r.alternate);
    // A display terminal that answers queries is fed the result: nothing
    // to answer, no title, no events, no links, no prompt marks.
    let mut d = display(80, 24);
    d.advance(&r.bytes);
    assert!(d.title().is_empty());
    assert!(d.icon_title().is_empty());
    assert!(!d.has_replies());
    assert_eq!(d.pop_event(), None);
    let g = d.grid();
    for id in g.oldest_row_id().0..=g.active_row_id(23).0 {
        let row = g.row_by_id(RowId(id)).unwrap();
        assert!(row.cells().all(|c| c.hyperlink().is_none()));
        assert!(row.row().prompt_marks().is_empty());
    }
    assert!(d.working_directory().is_none());
}

#[test]
fn colours_survive_the_replay() {
    let input: &[u8] = b"\x1b[31mred\x1b[m \x1b[38;5;200mpal\x1b[m \x1b[38;2;1;2;3mrgb\x1b[m \
        \x1b[1mbold\x1b[m \x1b[4munder\x1b[m \x1b[7mrev\x1b[m \x1b[42mbg\x1b[m\r\n";
    let r = replay_output(&output(input), &ReplayLimits::default());
    assert!(only_text_and_sgr(&r.bytes));
    let mut reference = display(80, 4);
    reference.advance(input);
    let mut shown = display(80, 4);
    shown.advance(&r.bytes);
    assert_eq!(cells(&reference), cells(&shown));
    let row = &cells(&shown)[0];
    let style = |word: &str| -> Style {
        let first = word.chars().next().unwrap().to_string();
        let i = (0..row.len())
            .find(|&i| {
                row[i].0 == first
                    && row[i..]
                        .iter()
                        .take(word.len())
                        .map(|c| c.0.as_str())
                        .collect::<String>()
                        == word
            })
            .unwrap();
        row[i].1
    };
    assert_eq!(style("red").fg, Color::Palette(1));
    assert_eq!(style("pal").fg, Color::Palette(200));
    assert_eq!(style("rgb").fg, Color::Rgb(1, 2, 3));
    assert!(style("bold").attributes.bold);
    assert_eq!(style("under").underline, Underline::Single);
    assert!(style("rev").attributes.inverse);
    assert_eq!(style("bg").bg, Color::Palette(2));
}

#[test]
fn a_cut_in_the_middle_shows_how_much_is_missing() {
    let o = Output {
        bytes: b"head line\r\n".to_vec(),
        cols: 80,
        cut_before: 0,
        tail: Some(OutputTail {
            skipped: (3 << 20) + (512 << 10),
            bytes: b"\x1b[32mtail line\x1b[m\r\n".to_vec(),
        }),
    };
    let r = replay_output(&o, &ReplayLimits::default());
    assert!(only_text_and_sgr(&r.bytes));
    let mut d = display(80, 10);
    d.advance(&r.bytes);
    let t = texts(&d);
    assert_eq!(
        &t[..3],
        &["head line", "··· 3.5 MiB not stored ···", "tail line"]
    );
    // The tail keeps its colour.
    assert_eq!(cells(&d)[2][0].1.fg, Color::Palette(2));
    assert_eq!(replay::size_text(1), "1 byte");
    assert_eq!(replay::size_text(512), "512 bytes");
    assert_eq!(replay::size_text(3 * 1024 + 205), "3.2 KiB");
    assert_eq!(replay::size_text(3 << 30), "3.0 GiB");
}

#[test]
fn cut_before_is_said_first() {
    let o = Output {
        cut_before: 2048,
        ..output(b"kept\r\n")
    };
    let r = replay_output(&o, &ReplayLimits::default());
    let mut d = display(80, 10);
    d.advance(&r.bytes);
    assert_eq!(&texts(&d)[..2], &["··· 2.0 KiB not stored ···", "kept"]);
    // It is dim.
    assert!(cells(&d)[0][0].1.attributes.faint);
}

#[test]
fn output_that_ends_on_the_alternate_screen_says_so() {
    let limits = ReplayLimits::default();
    let r = replay_output(&output(b"primary text\r\n\x1b[?1049hFULL SCREEN"), &limits);
    assert!(r.alternate);
    let text = text_of(&r.bytes);
    assert!(text.contains("primary text"));
    assert!(!text.contains("FULL SCREEN"));
    assert!(text.ends_with(&format!("{FULL_SCREEN_NOTE}\x1b[m\r\n")));
    // Left again inside the bytes: no note, nothing of that screen.
    let r = replay_output(&output(b"a\r\n\x1b[?1049hTOP\x1b[?1049lb\r\n"), &limits);
    assert!(!r.alternate);
    let text = text_of(&r.bytes);
    assert!(!text.contains("TOP") && !text.contains(FULL_SCREEN_NOTE));
    // Ending inside an unfinished sequence on the alternate screen (mode
    // 47 this time).
    let r = replay_output(&output(b"p\r\n\x1b[?47hX\x1b]0;unfinished"), &limits);
    assert!(r.alternate);
    let text = text_of(&r.bytes);
    assert!(text.starts_with("p\r\n") && text.contains(FULL_SCREEN_NOTE));
    assert!(only_text_and_sgr(&r.bytes));
}

#[test]
fn rows_beyond_the_scrollback_are_counted() {
    let mut input = Vec::new();
    for i in 0..6_000 {
        input.extend_from_slice(format!("line {i}\r\n").as_bytes());
    }
    let r = replay_output(&output(&input), &ReplayLimits::default());
    let text = text_of(&r.bytes);
    let first = text.lines().next().unwrap();
    assert_eq!(first, "\x1b[2m··· 951 earlier lines not shown ···\x1b[m");
    assert_eq!(r.rows_not_shown, 951);
    assert!(text.contains("line 951\r\n") && !text.contains("line 950\r\n"));
    assert!(text.ends_with("line 5999\r\n"));
    // Wide output keeps fewer rows (a million cells).
    let wide = Output {
        cols: 500,
        ..output(&input)
    };
    let r = replay_output(&wide, &ReplayLimits::default());
    assert_eq!(r.rows_not_shown, 6_000 - 2_050 + 1);
    // Over the text limit: rows go from the front and are counted.
    let small = ReplayLimits {
        text_bytes: 100,
        ..ReplayLimits::default()
    };
    let r = replay_output(&output(&input[..200]), &small);
    assert!(r.bytes.len() < 200);
    assert!(text_of(&r.bytes).starts_with("\x1b[2m··· "));
}

#[test]
fn blocks_get_prompt_marks_so_jump_and_select_work() {
    let zone = utc();
    let mut a = block("one", 1);
    a.body = Body::Output(output(b"\x1b[31mred out\x1b[m\r\n"));
    let mut b = block("two", 2);
    b.exit = Some(2);
    let mut c = block("three", 0);
    c.exit = None;
    c.body = Body::Missing("not stored".to_owned());
    let mut bytes = Vec::new();
    for x in [&a, &b, &c] {
        let one = replay_block(x, &zone, 80);
        assert!(only_text_sgr_and_marks(&one), "{:?}", text_of(&one));
        bytes.extend_from_slice(&one);
    }
    let mut d = display(80, 30);
    d.advance(&bytes);
    let g = d.grid();
    let mut marks = Vec::new();
    for id in g.oldest_row_id().0..=g.active_row_id(29).0 {
        for m in g.row_by_id(RowId(id)).unwrap().row().prompt_marks() {
            marks.push((id, m.kind, m.col, m.exit_code));
        }
    }
    use PromptKind::{CommandEnd as D, OutputStart as C, PromptStart as A};
    let kinds: Vec<_> = marks.iter().map(|m| m.1).collect();
    assert_eq!(kinds, [A, C, D, A, C, D, A, C, D]);
    assert!(marks.iter().all(|m| m.2 == 0), "{marks:?}");
    let exits: Vec<_> = marks.iter().filter(|m| m.1 == D).map(|m| m.3).collect();
    assert_eq!(exits, [Some(0), Some(2), None]);
    // The rows: header, then the body from the C mark to the D mark; the
    // next header is on the D mark's row.
    let t = texts(&d);
    let row = |k: usize| marks[k].0 as usize;
    assert_eq!(row(1), row(0) + 1);
    assert_eq!(t[row(1)], "red out");
    assert_eq!(row(2), row(3));
    assert_eq!(&t[row(4)..row(5)], &["two line 0", "two line 1"]);
    assert!(t[row(3)].starts_with("cmd two") && t[row(3)].contains("exit 2"));
    assert_eq!(t[row(7)], "not stored");
}

#[test]
fn header_text_cannot_inject_escape_sequences() {
    let zone = utc();
    let b = Block {
        id: "x".into(),
        command: "rm -rf /\x1b]0;pwned\x07\x1b[2J\u{202E}gnp.exe\u{9b}31m".into(),
        detail: Some("\u{202E}/srv\x07\x1b[5n".into()),
        badges: vec!["\x1b[31mroot".into(), "\u{2066}x\u{2069}".into()],
        tone: Tone::Error,
        started: Some(NOV_27_1405_UTC_MS),
        ended: Some(NOV_27_1405_UTC_MS + 1500),
        exit: Some(1),
        body: Body::Lines(vec!["\x1b]52;c;aGk=\x07line".into()]),
    };
    let header = replay::block_header(&b, &zone, 200);
    assert!(only_text_and_sgr(&header), "{:?}", text_of(&header));
    let text = text_of(&header);
    for bad in ['\u{202E}', '\u{2066}', '\u{2069}', '\u{9b}', '\x07'] {
        assert!(!text.contains(bad), "{bad:?} in {text:?}");
    }
    let whole = replay_block(&b, &zone, 200);
    assert!(only_text_sgr_and_marks(&whole));
    let mut d = display(200, 5);
    d.advance(&whole);
    assert!(d.title().is_empty() && !d.has_replies());
    let t = texts(&d);
    assert!(
        t[0].starts_with("2026-11-27 14:05  rm -rf /]0;pwned[2Jgnp.exe31m"),
        "{t:?}"
    );
    assert!(
        t[0].contains("exit 1 · 1s · [[31mroot] · [x] · /srv[5n"),
        "{t:?}"
    );
    // The command is bold in the error colour.
    let c = &cells(&d)[0];
    let at = c.iter().position(|x| x.0 == "r").unwrap();
    assert!(c[at].1.attributes.bold);
    assert_eq!(c[at].1.fg, Color::Palette(1));
    // Hits and details too.
    let hits = Hits {
        hits: vec![Hit {
            source: "s".into(),
            title: "t\x1b]2;x\x07".into(),
            excerpt: Some("\x1b[6n\u{202E}".into()),
            badges: vec!["\x1b[1m".into()],
            ..Hit::default()
        }],
        ..Hits::default()
    };
    let (h, _) = replay_hits(&hits, &zone, 80);
    assert!(only_text_and_sgr(&h));
    assert!(!text_of(&h).contains('\u{202E}'));
    let details = BlockDetails {
        title: "\x1b]0;t\x07".into(),
        fields: vec![("\x1b[6n".into(), FieldValue::Text("\x07v".into()))],
        actions: vec![("a".into(), "\x1b[2Jgo".into())],
    };
    assert!(only_text_and_sgr(&replay_details(&details, &zone)));
}

#[test]
fn row_counts_match_the_display() {
    let zone = utc();
    let mut b = block("wide", 0);
    b.command = "x".repeat(45);
    b.body = Body::Lines(vec![
        "中".repeat(15),
        "a".repeat(20),
        String::new(),
        "b".repeat(21),
    ]);
    for width in [20u16, 31, 80] {
        let bytes = replay_block(&b, &zone, width);
        let mut d = display(width, 3);
        d.advance(&bytes);
        let g = d.grid();
        let cursor = g.active_row_id(d.cursor().row).0 as usize;
        assert_eq!(count_rows(&bytes, width), cursor, "width {width}");
    }
}

// ------------------------------------------------------------- clamps

#[test]
fn answers_are_clamped_and_say_what_was_cut() {
    // Hits: count, strings, badges, next, note.
    let hit = Hit {
        source: "s".into(),
        block: Some("b".into()),
        title: "t".repeat(300),
        detail: Some("d".repeat(300)),
        excerpt: Some("e".repeat(600)),
        badges: vec!["x".repeat(20); 6],
        ..Hit::default()
    };
    let (h, cuts) = clamp_hits(Hits {
        hits: vec![hit; 600],
        next: Some("n".repeat(2000)),
        note: Some("o".repeat(300)),
        pending: true,
        selected: Some(1000),
    });
    assert_eq!(h.hits.len(), limits::HITS);
    assert_eq!(cuts.results, 100);
    let first = &h.hits[0];
    assert_eq!(first.title.chars().count(), 256);
    assert!(first.title.ends_with('…'));
    assert_eq!(first.detail.as_ref().unwrap().chars().count(), 256);
    assert_eq!(first.excerpt.as_ref().unwrap().chars().count(), 512);
    assert_eq!(first.badges.len(), 4);
    assert_eq!(first.badges[0].chars().count(), 16);
    assert_eq!(h.next, None);
    assert_eq!(h.note.as_ref().unwrap().chars().count(), 256);
    assert!(h.pending);
    assert_eq!(h.selected, None, "past the page: none");
    assert_eq!(
        cuts.note().unwrap(),
        format!(
            "Shortened by {}: 100 results not shown.",
            crabitty_brand::PRODUCT_NAME
        )
    );
    assert_eq!(ViewCuts::default().note(), None);

    // Blocks: count (oldest kept for newer pages, newest for older ones).
    let many = ids(0, 250);
    let (p, cuts) = clamp_page(page_of(&refs(&many), 0, true, true), Direction::Newer);
    assert_eq!(p.blocks.len(), 200);
    assert_eq!(p.blocks[0].id, "b000");
    assert_eq!(cuts.commands, 50);
    let (p, _) = clamp_page(page_of(&refs(&many), 0, true, true), Direction::Older);
    assert_eq!(p.blocks[0].id, "b050");
    assert_eq!(p.blocks[199].id, "b249");

    // A body over 1 MiB without a tail: the head is cut, the rest said.
    let mut b = block("big", 0);
    b.body = Body::Output(Output {
        bytes: vec![b'a'; (1 << 20) + (512 << 10)],
        cols: 0,
        cut_before: 0,
        tail: None,
    });
    let (p, cuts) = clamp_page(
        Page {
            blocks: vec![b],
            ..Page::default()
        },
        Direction::Around,
    );
    let Body::Output(o) = &p.blocks[0].body else {
        panic!("not output")
    };
    assert_eq!(o.bytes.len(), 1 << 20);
    assert_eq!(o.tail.as_ref().unwrap().skipped, 512 << 10);
    assert_eq!(o.cols, 80);
    assert_eq!(cuts.outputs_cut, 1);

    // Head and tail over 1 MiB together: half each, the rest said.
    let mut b = block("both", 0);
    b.body = Body::Output(Output {
        bytes: vec![b'h'; 800 << 10],
        cols: 5,
        cut_before: 0,
        tail: Some(OutputTail {
            skipped: 10,
            bytes: [b"\x1b[31m".as_slice(), &[b't'; 800 << 10]].concat(),
        }),
    });
    let (p, _) = clamp_page(
        Page {
            blocks: vec![b],
            ..Page::default()
        },
        Direction::Around,
    );
    let Body::Output(o) = &p.blocks[0].body else {
        panic!("not output")
    };
    let tail = o.tail.as_ref().unwrap();
    assert_eq!(o.bytes.len() + tail.bytes.len(), 1 << 20);
    assert_eq!(tail.bytes.len(), 512 << 10);
    assert_eq!(tail.skipped, 10 + ((1600 << 10) + 5 - (1 << 20)) as u64);
    assert_eq!(o.cols, 20);
    assert_eq!(limits::cols(900), 500);

    // Bodies past 4 MiB a page: counted from the oldest, or from the
    // newest for an older page.
    let five: Vec<Block> = (0..5)
        .map(|i| {
            let mut b = block(&format!("m{i}"), 0);
            b.body = Body::Output(output(&vec![b'x'; 1 << 20]));
            b
        })
        .collect();
    let page = Page {
        blocks: five,
        ..Page::default()
    };
    let (p, cuts) = clamp_page(page.clone(), Direction::Newer);
    assert_eq!(cuts.outputs_hidden, 1);
    assert_eq!(p.blocks[4].body, Body::Missing(PAGE_TOO_LARGE.to_owned()));
    let (p, _) = clamp_page(page, Direction::Older);
    assert_eq!(p.blocks[0].body, Body::Missing(PAGE_TOO_LARGE.to_owned()));
    assert!(matches!(p.blocks[4].body, Body::Output(_)));

    // Lines: count and length; a command's length.
    let mut b = block("lines", 0);
    let mut lines = vec!["l".to_owned(); 20_005];
    lines[0] = "w".repeat(2_500);
    lines[1] = "a\tb\x1b[31m".to_owned();
    b.body = Body::Lines(lines);
    b.command = "c".repeat(5_000);
    let (p, cuts) = clamp_page(
        Page {
            blocks: vec![b],
            ..Page::default()
        },
        Direction::Around,
    );
    let Body::Lines(l) = &p.blocks[0].body else {
        panic!("not lines")
    };
    assert_eq!(l.len(), 20_000);
    assert_eq!(cuts.lines, 5);
    assert_eq!(cuts.long_lines, 1);
    assert_eq!(l[0].chars().count(), 2_000);
    assert_eq!(l[1], "a       b[31m");
    assert_eq!(p.blocks[0].command.chars().count(), 4_096);

    // Details: fields, actions, labels, values.
    let (d, cuts) = clamp_details(BlockDetails {
        title: "T".repeat(200),
        fields: (0..40)
            .map(|i| {
                (
                    format!("{i}{}", "L".repeat(100)),
                    FieldValue::Text("v".repeat(2_000)),
                )
            })
            .collect(),
        actions: (0..10).map(|i| (format!("a{i}"), "A".repeat(40))).collect(),
    });
    assert_eq!(d.title.chars().count(), 128);
    assert_eq!(d.fields.len(), 32);
    assert_eq!(cuts.fields, 8);
    assert_eq!(d.fields[0].0.chars().count(), 64);
    assert_eq!(
        d.fields[0].1,
        FieldValue::Text(format!("{}…", "v".repeat(1_023)))
    );
    assert_eq!(d.actions.len(), 8);
    assert_eq!(cuts.actions, 2);
    assert_eq!(d.actions[0].1.chars().count(), 32);
    let note = cuts.note().unwrap();
    assert!(
        note.ends_with(": 8 fields not shown, 2 actions not shown."),
        "{note}"
    );

    // Errors.
    assert_eq!(clamp_error(""), "No reason was given.");
    assert_eq!(clamp_error("\x1b[31mboom\u{202E}\n"), "[31mboom");
    assert_eq!(clamp_error(&"e".repeat(400)).chars().count(), 256);
}

#[test]
fn bad_ids_are_dropped() {
    let good = Hit {
        source: "s".into(),
        ..Hit::default()
    };
    let bad = [
        Hit {
            source: String::new(),
            ..good.clone()
        },
        Hit {
            source: "s".repeat(257),
            ..good.clone()
        },
        Hit {
            block: Some(String::new()),
            ..good.clone()
        },
        Hit {
            block: Some("b\n".into()),
            ..good.clone()
        },
    ];
    let mut list = vec![good.clone()];
    list.extend(bad);
    list.push(Hit {
        source: "s".repeat(256),
        ..good
    });
    let (h, cuts) = clamp_hits(Hits {
        hits: list,
        ..Hits::default()
    });
    assert_eq!(h.hits.len(), 2);
    assert_eq!(cuts.unreadable, 4);
    assert!(
        cuts.note()
            .unwrap()
            .contains("4 entries that could not be read not shown")
    );

    let mut blocks = vec![block("a", 0), block("", 0), block("a", 1), block("b", 0)];
    blocks.push(block(&"x".repeat(257), 0));
    blocks.push(block("c\u{1}", 0));
    let (p, cuts) = clamp_page(
        Page {
            blocks,
            ..Page::default()
        },
        Direction::Around,
    );
    let kept: Vec<_> = p.blocks.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(kept, ["a", "b"]);
    assert_eq!(cuts.unreadable, 3);
    assert_eq!(cuts.commands, 1);
    // The first of a repeated id wins.
    assert_eq!(p.blocks[0].body, Body::Lines(Vec::new()));

    let (d, cuts) = clamp_details(BlockDetails {
        actions: vec![
            ("x".repeat(65), "Long".into()),
            (String::new(), "Empty".into()),
            ("ok".into(), String::new()),
        ],
        ..BlockDetails::default()
    });
    assert_eq!(d.actions, [("ok".to_owned(), "?".to_owned())]);
    assert_eq!(cuts.unreadable, 2);
}

// ------------------------------------------------------------- page window

fn feed(r: &Rebuild) -> (Vec<u8>, Option<usize>) {
    match r {
        Rebuild::Replace { bytes, top_row } => (bytes.clone(), *top_row),
        other => panic!("not a replace: {other:?}"),
    }
}

fn rows_text(bytes: &[u8]) -> Vec<String> {
    let mut d = display(80, 5);
    d.advance(bytes);
    texts(&d)
}

#[test]
fn paging_keeps_the_anchor_row() {
    let mut pw = PageWindow::new("s".into(), utc(), 80);
    let req = pw.first_request(Some("b010".into()));
    assert_eq!(
        req,
        ViewRequest::Timeline {
            source: "s".into(),
            anchor: Some("b010".into()),
            direction: Direction::Around,
            max: super::page::ASK_BLOCKS,
        }
    );
    let around = ids(8, 13);
    let r = pw.merge(page_of(&refs(&around), 3, true, false), Direction::Around);
    let (bytes, top) = feed(&r);
    // b008 and b009 come first: 4 rows each (header and three lines).
    assert_eq!(top, Some(8));
    assert_eq!(rows_text(&bytes)[8], "cmd b010");
    assert_eq!(pw.title(), "web-01: bash");

    // The screen shows rows 14 to 30: b011's third row at the top.
    let before = rows_text(&bytes)[14].clone();
    assert_eq!(before, "b011 line 1");
    let req = pw.request_for_scroll(14, 30).expect("asks older");
    assert_eq!(
        req,
        ViewRequest::Timeline {
            source: "s".into(),
            anchor: Some("b008".into()),
            direction: Direction::Older,
            max: super::page::ASK_BLOCKS,
        }
    );
    // One request at a time.
    assert_eq!(pw.request_for_scroll(14, 30), None);
    let older = ids(3, 8);
    let r = pw.merge(page_of(&refs(&older), 3, false, false), Direction::Older);
    let (bytes, top) = feed(&r);
    assert_eq!(top, Some(14 + 5 * 4));
    assert_eq!(rows_text(&bytes)[14 + 20], before);
    assert!(!pw.older());
    // Nothing older: no further request.
    assert_eq!(pw.request_for_scroll(34, 50), None);

    // A narrower display keeps the anchor too.
    let r = pw.set_width(5);
    let (bytes, top) = feed(&r);
    let mut d = display(5, 5);
    d.advance(&bytes);
    let t = texts(&d);
    let start = pw.block_rows("b011").unwrap().start;
    assert_eq!(t[start], "cmd b");
    assert_eq!(top, Some(start + 2));
}

#[test]
fn older_blocks_rebuild_newer_blocks_append() {
    let mut pw = PageWindow::new("s".into(), utc(), 80);
    let _ = pw.first_request(None);
    let first = ids(0, 3);
    let r = pw.merge(page_of(&refs(&first), 1, true, true), Direction::Older);
    let (bytes, top) = feed(&r);
    // No anchor yet: show the end.
    assert_eq!(top, None);
    let total = pw.total_rows();
    assert_eq!(total, 6);
    let req = pw
        .request_for_scroll(total + EDGE_ROWS, total + EDGE_ROWS + 10)
        .expect("asks newer");
    assert!(matches!(
        req,
        ViewRequest::Timeline {
            direction: Direction::Newer,
            ref anchor,
            ..
        } if anchor.as_deref() == Some("b002")
    ));
    // A repeated block is not loaded twice.
    let newer = ["b002", "b003", "b004"];
    let r = pw.merge(page_of(&newer, 1, false, false), Direction::Newer);
    let Rebuild::Append(more) = r else {
        panic!("not an append: {r:?}")
    };
    let mut appended = bytes.clone();
    appended.extend_from_slice(&more);
    let (whole, _) = feed(&pw.full());
    assert_eq!(appended, whole);
    assert_eq!(pw.len(), 5);
    assert!(!pw.newer());
    // Older blocks go in front: a rebuild.
    let req = pw.request_for_scroll(0, 3).expect("asks older");
    assert!(matches!(
        req,
        ViewRequest::Timeline {
            direction: Direction::Older,
            ..
        }
    ));
    let r = pw.merge(page_of(&["a000"], 1, false, false), Direction::Older);
    assert!(matches!(r, Rebuild::Replace { .. }));
    assert_eq!(pw.ids().next(), Some("a000"));
    // An empty answer ends that side.
    let mut pw = PageWindow::new("s".into(), utc(), 80);
    let _ = pw.first_request(None);
    let _ = pw.merge(page_of(&["x0", "x1"], 1, false, true), Direction::Older);
    let _ = pw.request_for_scroll(0, 10).expect("asks newer");
    assert_eq!(
        pw.merge(page_of(&[], 1, true, true), Direction::Newer),
        Rebuild::Nothing
    );
    assert!(!pw.newer());
}

#[test]
fn the_window_never_holds_more_than_its_block_limit() {
    let mut pw = PageWindow::new("s".into(), utc(), 80).with_limits(5, 10_000, 1 << 30);
    let _ = pw.first_request(Some("b010".into()));
    let _ = pw.merge(
        page_of(&refs(&ids(9, 12)), 0, true, true),
        Direction::Around,
    );
    let r = pw.merge(page_of(&refs(&ids(5, 9)), 0, true, false), Direction::Older);
    assert!(matches!(r, Rebuild::Replace { .. }));
    assert_eq!(pw.len(), 5);
    assert_eq!(
        refs(&pw.ids().map(str::to_owned).collect::<Vec<_>>()),
        ["b005", "b006", "b007", "b008", "b009"]
    );
    assert!(pw.newer());
    // Newer blocks that push older ones out cannot be appended.
    let r = pw.merge(
        page_of(&refs(&ids(10, 13)), 0, true, false),
        Direction::Newer,
    );
    assert!(matches!(r, Rebuild::Replace { .. }), "{r:?}");
    assert_eq!(pw.len(), 5);
    assert_eq!(pw.ids().next(), Some("b008"));
    assert!(pw.older());
    // The row limit too.
    let mut pw = PageWindow::new("s".into(), utc(), 80).with_limits(100, 10, 1 << 30);
    let _ = pw.first_request(None);
    let _ = pw.merge(
        page_of(&refs(&ids(0, 6)), 3, false, false),
        Direction::Older,
    );
    assert!(pw.total_rows() <= 10);
    assert_eq!(pw.len(), 2);
    // The default limit over several full pages.
    let mut pw = PageWindow::new("s".into(), utc(), 80);
    let _ = pw.first_request(None);
    let _ = pw.merge(
        page_of(&refs(&ids(400, 600)), 0, true, false),
        Direction::Older,
    );
    for (a, b) in [(200, 400), (0, 200)] {
        let _ = pw.request_for_scroll(0, 10).expect("asks older");
        let _ = pw.merge(page_of(&refs(&ids(a, b)), 0, true, false), Direction::Older);
        assert_eq!(pw.len(), super::page::MAX_BLOCKS);
    }
}

// ------------------------------------------------------------- navigation

fn asked(fx: &[ViewEffect]) -> (u64, ViewRequest, Option<std::time::Duration>) {
    fx.iter()
        .find_map(|e| match e {
            ViewEffect::Ask {
                id,
                request,
                debounce,
            } => Some((*id, request.clone(), *debounce)),
            _ => None,
        })
        .expect("asks")
}

fn shown(fx: &[ViewEffect]) -> Option<&Rebuild> {
    fx.iter().find_map(|e| match e {
        ViewEffect::Show(r) => Some(r),
        _ => None,
    })
}

fn two_hits() -> Hits {
    Hits {
        hits: vec![
            Hit {
                source: "s1".into(),
                block: Some("b002".into()),
                title: "make".into(),
                at: Some(NOV_27_1405_UTC_MS),
                ..Hit::default()
            },
            Hit {
                source: "s2".into(),
                title: "web-02: zsh".into(),
                ..Hit::default()
            },
        ],
        ..Hits::default()
    }
}

#[test]
fn search_enter_timeline_enter_details_back_back() {
    let (mut nav, fx) = ViewNav::new(ViewStart::Search(String::new()), utc(), 80);
    let (id, req, debounce) = asked(&fx);
    assert_eq!(
        req,
        ViewRequest::Search {
            query: String::new(),
            next: None,
            max: super::nav::ASK_HITS,
        }
    );
    assert_eq!(debounce, None);
    assert_eq!(nav.status(), Status::Loading);
    let fx = nav.answer(id, ViewAnswer::Hits(Ok(two_hits())));
    assert!(matches!(shown(&fx), Some(Rebuild::Replace { .. })));
    assert_eq!(nav.status(), Status::Text("2 results".into()));
    assert_eq!(nav.breadcrumb(), "Search");
    assert_eq!(nav.selected_rows(), Some(0..2));
    let _ = nav.key(ViewKey::Down);
    assert_eq!(nav.selected_rows(), Some(2..4));
    let _ = nav.key(ViewKey::Up);
    assert_eq!(nav.selected_rows(), Some(0..2));

    // Enter on the hit: its source's timeline around its block.
    let fx = nav.key(ViewKey::Enter);
    let (id, req, _) = asked(&fx);
    assert_eq!(
        req,
        ViewRequest::Timeline {
            source: "s1".into(),
            anchor: Some("b002".into()),
            direction: Direction::Around,
            max: super::page::ASK_BLOCKS,
        }
    );
    assert_eq!(nav.breadcrumb(), "Search › Timeline");
    assert_eq!(nav.status(), Status::Loading);
    let page = page_of(&["b001", "b002", "b003"], 1, false, false);
    let fx = nav.answer(id, ViewAnswer::Page(Ok(page)));
    assert_eq!(
        shown(&fx).map(|r| feed(r).1),
        Some(Some(2)),
        "the hit's block at the top"
    );
    assert_eq!(nav.breadcrumb(), "Search › web-01: bash");
    assert_eq!(nav.status(), Status::Text("3 commands".into()));
    assert_eq!(nav.selected_block(), Some("b002"));
    assert_eq!(nav.selected_rows(), Some(2..3));
    let _ = nav.key(ViewKey::Down);
    assert_eq!(nav.selected_block(), Some("b003"));
    let _ = nav.key(ViewKey::Up);

    // Enter on the block: its details.
    let fx = nav.key(ViewKey::AltEnter);
    let (id, req, _) = asked(&fx);
    assert_eq!(
        req,
        ViewRequest::Details {
            source: "s1".into(),
            block: "b002".into(),
        }
    );
    assert_eq!(nav.breadcrumb(), "Search › web-01: bash › Details");
    let fx = nav.answer(
        id,
        ViewAnswer::Details(Ok(BlockDetails {
            title: "make".into(),
            fields: vec![
                ("Started".into(), FieldValue::Time(NOV_27_1405_UTC_MS)),
                ("Took".into(), FieldValue::DurationMs(350)),
                ("Exit".into(), FieldValue::Exit(2)),
            ],
            actions: vec![("copy".into(), "Copy command".into())],
        })),
    );
    let (bytes, _) = feed(shown(&fx).unwrap());
    let t = rows_text(&bytes);
    assert_eq!(
        t,
        [
            "make",
            "",
            "Started: 2026-11-27 14:05",
            "Took: 350 ms",
            "Exit: 2",
            "",
            "1  Copy command",
            ""
        ]
    );
    assert_eq!(
        nav.status(),
        Status::Text("Press a number to run an action.".into())
    );
    let fx = nav.key(ViewKey::Digit(1));
    let (action_id, req, _) = asked(&fx);
    assert_eq!(
        req,
        ViewRequest::Action {
            source: "s1".into(),
            block: "b002".into(),
            action: "copy".into(),
        }
    );
    assert!(nav.key(ViewKey::Digit(2)).is_empty(), "no such action");

    // Back: the timeline as it was, nothing asked again.
    let fx = nav.key(ViewKey::Back);
    assert!(!fx.iter().any(|e| matches!(e, ViewEffect::Ask { .. })));
    assert_eq!(shown(&fx).map(|r| feed(r).1), Some(Some(2)));
    assert_eq!(nav.breadcrumb(), "Search › web-01: bash");
    // Back: the search as it was.
    let fx = nav.key(ViewKey::Back);
    assert!(!fx.iter().any(|e| matches!(e, ViewEffect::Ask { .. })));
    assert!(text_of(&feed(shown(&fx).unwrap()).0).contains("make"));
    assert_eq!(nav.breadcrumb(), "Search");
    assert_eq!(nav.selected_rows(), Some(0..2));
    // The action's answer arrives late: dropped.
    assert!(nav.answer(action_id, ViewAnswer::Done(Ok(()))).is_empty());
}

#[test]
fn a_stale_answer_is_dropped() {
    let (mut nav, fx) = ViewNav::new(ViewStart::Search(String::new()), utc(), 80);
    let (first, _, _) = asked(&fx);
    let (a, _, _) = asked(&nav.key(ViewKey::Char('a')));
    let (b, _, _) = asked(&nav.key(ViewKey::Char('b')));
    assert!(
        nav.answer(first, ViewAnswer::Hits(Ok(two_hits())))
            .is_empty()
    );
    assert!(nav.answer(a, ViewAnswer::Hits(Ok(two_hits()))).is_empty());
    assert_eq!(nav.status(), Status::Loading);
    // An answer of another kind is dropped too.
    assert!(
        nav.answer(b, ViewAnswer::Page(Ok(Page::default())))
            .is_empty()
    );
    assert!(!nav.answer(b, ViewAnswer::Hits(Ok(two_hits()))).is_empty());
    assert_eq!(nav.status(), Status::Text("2 results".into()));
    // Twice: dropped.
    assert!(
        nav.answer(b, ViewAnswer::Hits(Ok(Hits::default())))
            .is_empty()
    );
    assert!(!nav.is_current(b));
    // An error is cleaned and shown alone (the host's sentences name the
    // plugin already).
    let (c, _, _) = asked(&nav.key(ViewKey::Char('c')));
    let _ = nav.answer(c, ViewAnswer::Hits(Err("\x1b[31mno index\u{202E}".into())));
    assert_eq!(nav.status(), Status::Error("[31mno index".into()));
    assert_eq!(nav.status().text(), "[31mno index");
    // Leaving a screen forgets its requests.
    let (d, _, _) = asked(&nav.key(ViewKey::Char('d')));
    let _ = nav.answer(d, ViewAnswer::Hits(Ok(two_hits())));
    let (page_id, _, _) = asked(&nav.key(ViewKey::Enter));
    let _ = nav.key(ViewKey::Back);
    assert!(
        nav.answer(page_id, ViewAnswer::Page(Ok(Page::default())))
            .is_empty()
    );
}

/// A search whose first page is empty because a source is still loading
/// gets its hits in the next page, which the empty list asks for as soon as
/// it is shown. The first of them is selected, as in a first page: Enter
/// opens it at once, without waiting for the search to be asked again.
#[test]
fn hits_that_arrive_in_a_later_page_of_an_empty_list_are_selected() {
    let (mut nav, fx) = ViewNav::new(ViewStart::Search("make".into()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(
        id,
        ViewAnswer::Hits(Ok(Hits {
            next: Some("q1".into()),
            pending: true,
            ..Hits::default()
        })),
    );
    assert_eq!(nav.selected_rows(), None);
    assert!(nav.key(ViewKey::Enter).is_empty(), "nothing to open yet");
    // The empty list is shown: its end is in view, the next page is asked.
    let (id, req, _) = asked(&nav.scrolled(0, 20));
    assert!(matches!(req, ViewRequest::Search { next: Some(ref n), .. } if n == "q1"));
    let fx = nav.answer(id, ViewAnswer::Hits(Ok(two_hits())));
    assert!(matches!(shown(&fx), Some(Rebuild::Append(_))));
    assert_eq!(nav.selected_rows(), Some(0..2));
    let (_, req, _) = asked(&nav.key(ViewKey::Enter));
    assert!(matches!(
        req,
        ViewRequest::Timeline { ref source, ref anchor, .. }
            if source == "s1" && anchor.as_deref() == Some("b002")
    ));
    assert_eq!(nav.breadcrumb(), "Search › Timeline");
}

#[test]
fn typing_asks_a_debounced_search() {
    let (mut nav, _) = ViewNav::new(ViewStart::Search(String::new()), utc(), 80);
    let (_, req, debounce) = asked(&nav.key(ViewKey::Char('m')));
    assert_eq!(debounce, Some(SEARCH_DEBOUNCE));
    assert_eq!(SEARCH_DEBOUNCE, std::time::Duration::from_millis(150));
    assert!(matches!(req, ViewRequest::Search { ref query, next: None, .. } if query == "m"));
    let (_, req, _) = asked(&nav.key(ViewKey::Digit(5)));
    assert!(matches!(req, ViewRequest::Search { ref query, .. } if query == "m5"));
    assert!(nav.key(ViewKey::Char('\x1b')).is_empty());
    assert!(nav.key(ViewKey::Char('\u{202E}')).is_empty());
    assert_eq!(nav.query(), Some("m5"));
    let (_, req, debounce) = asked(&nav.key(ViewKey::Backspace));
    assert!(matches!(req, ViewRequest::Search { ref query, .. } if query == "m"));
    assert_eq!(debounce, Some(SEARCH_DEBOUNCE));
}

#[test]
fn back_on_an_empty_search_closes() {
    let (mut nav, _) = ViewNav::new(ViewStart::Search("x".into()), utc(), 80);
    // Back with a query clears it and asks at once.
    let (_, req, debounce) = asked(&nav.key(ViewKey::Back));
    assert!(matches!(req, ViewRequest::Search { ref query, .. } if query.is_empty()));
    assert_eq!(debounce, None);
    assert_eq!(nav.key(ViewKey::Back), [ViewEffect::Close]);
    assert_eq!(nav.key(ViewKey::Backspace), [ViewEffect::Close]);

    // A tab that starts in a timeline goes back to a search, then closes.
    let (mut nav, fx) = ViewNav::new(ViewStart::Timeline("s".into(), None), utc(), 80);
    let (_, req, _) = asked(&fx);
    assert_eq!(
        req,
        ViewRequest::Timeline {
            source: "s".into(),
            anchor: None,
            direction: Direction::Older,
            max: super::page::ASK_BLOCKS,
        }
    );
    assert_eq!(nav.breadcrumb(), "Timeline");
    let (_, req, _) = asked(&nav.key(ViewKey::Back));
    assert!(matches!(req, ViewRequest::Search { ref query, .. } if query.is_empty()));
    assert_eq!(nav.breadcrumb(), "Search");
    assert_eq!(nav.key(ViewKey::Back), [ViewEffect::Close]);
}

#[test]
fn invalidate_asks_the_current_screen_again() {
    let (mut nav, fx) = ViewNav::new(
        ViewStart::Timeline("s".into(), Some("b001".into())),
        utc(),
        80,
    );
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(
        id,
        ViewAnswer::Page(Ok(page_of(&["b000", "b001"], 1, false, false))),
    );
    assert!(nav.invalidate(Some("other")).is_empty());
    let (id, req, _) = asked(&nav.invalidate(Some("s")));
    assert!(matches!(
        req,
        ViewRequest::Timeline { direction: Direction::Around, ref anchor, .. }
            if anchor.as_deref() == Some("b001")
    ));
    let fx = nav.answer(
        id,
        ViewAnswer::Page(Ok(page_of(&["b000", "b001", "b002"], 1, false, false))),
    );
    assert_eq!(shown(&fx).map(|r| feed(r).1), Some(Some(2)));
    assert_eq!(nav.page().unwrap().len(), 3);
}

/// Broken, this shows the selection jump to the block at the top of the
/// screen when a timeline is read again (its stored output has come) and
/// the first answer says only that the source is still being read: the
/// empty answer emptied the timeline and gave up the selected block.
#[test]
fn a_still_loading_answer_keeps_the_timeline_and_its_selection() {
    let (mut nav, fx) = ViewNav::new(
        ViewStart::Timeline("s".into(), Some("b002".into())),
        utc(),
        80,
    );
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(
        id,
        ViewAnswer::Page(Ok(page_of(&["b000", "b001", "b002"], 1, false, false))),
    );
    assert_eq!(nav.selected_block(), Some("b002"));
    // The content is short, so the screen shows it from its first row, and
    // the anchor follows the screen.
    let _ = nav.scrolled(0, 20);
    let (id, req, _) = asked(&nav.invalidate(Some("s")));
    assert!(matches!(
        req,
        ViewRequest::Timeline { direction: Direction::Around, ref anchor, .. }
            if anchor.as_deref() == Some("b000")
    ));
    let loading = Page {
        pending: true,
        ..page_of(&[], 1, false, false)
    };
    let fx = nav.answer(id, ViewAnswer::Page(Ok(loading)));
    assert!(shown(&fx).is_none(), "what is shown stays");
    assert_eq!(nav.page().unwrap().len(), 3);
    assert_eq!(nav.selected_block(), Some("b002"));
    assert_eq!(
        nav.status(),
        Status::Text("3 commands \u{b7} Still loading\u{2026}".into())
    );
    let (id, _, _) = asked(&nav.invalidate(Some("s")));
    let _ = nav.answer(
        id,
        ViewAnswer::Page(Ok(page_of(
            &["b000", "b001", "b002", "b003"],
            1,
            false,
            false,
        ))),
    );
    assert_eq!(nav.page().unwrap().len(), 4);
    assert_eq!(nav.selected_block(), Some("b002"));
}

/// Broken, this shows a timeline that is opened at a result while its
/// source is still being read select another block when the rows come.
#[test]
fn a_timeline_opened_while_its_source_is_read_selects_its_block_when_the_rows_come() {
    let (mut nav, fx) = ViewNav::new(
        ViewStart::Timeline("s".into(), Some("b002".into())),
        utc(),
        80,
    );
    let (id, _, _) = asked(&fx);
    let loading = Page {
        pending: true,
        ..page_of(&[], 1, false, false)
    };
    let _ = nav.answer(id, ViewAnswer::Page(Ok(loading)));
    assert_eq!(nav.page().unwrap().len(), 0);
    assert_eq!(nav.selected_block(), Some("b002"));
    assert_eq!(nav.selected_rows(), None, "nothing to highlight yet");
    let (id, _, _) = asked(&nav.invalidate(Some("s")));
    let _ = nav.answer(
        id,
        ViewAnswer::Page(Ok(page_of(&["b000", "b001", "b002"], 1, false, false))),
    );
    assert_eq!(nav.selected_block(), Some("b002"));
    // Two rows a block: the third block's header is row 4.
    assert_eq!(nav.selected_rows(), Some(4..5));
}

/// A page that starts with a line about the search ("scope") and then its
/// results; `selected` as the plugin says it.
fn scoped(results: &[&str], selected: Option<usize>) -> Hits {
    let mut hits = vec![Hit {
        source: "scope".into(),
        title: "Searching this computer.".into(),
        ..Hit::default()
    }];
    hits.extend(results.iter().map(|r| Hit {
        source: format!("pane-{r}"),
        block: Some(format!("b-{r}")),
        title: (*r).to_owned(),
        ..Hit::default()
    }));
    Hits {
        hits,
        selected,
        ..Hits::default()
    }
}

fn opens(fx: &[ViewEffect]) -> (String, Option<String>) {
    match asked(fx).1 {
        ViewRequest::Timeline { source, anchor, .. } => (source, anchor),
        other => panic!("not a timeline: {other:?}"),
    }
}

#[test]
fn a_page_selects_the_hit_it_names_first_and_up_reaches_the_line_above() {
    // Broken, typing words and pressing Enter would open the line about
    // the search instead of the first result, the line above would not be
    // one Up away (or Enter there would not open it), a page without
    // results or the empty query's page would not select that line, or a
    // selection past the page would select nothing.
    // Results: the first result is selected, the line above is shown.
    let (mut nav, fx) = ViewNav::new(ViewStart::Search("make".into()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(
        id,
        ViewAnswer::Hits(Ok(scoped(&["make", "make test"], Some(1)))),
    );
    assert_eq!(nav.hits_shown().unwrap().len(), 3);
    assert_eq!(nav.selected_hit().unwrap().title, "make");
    let fx = nav.key(ViewKey::Enter);
    assert_eq!(opens(&fx), ("pane-make".into(), Some("b-make".into())));
    let _ = nav.key(ViewKey::Back);
    // Up from the first result: the line about the search; Enter opens it.
    let _ = nav.key(ViewKey::Up);
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
    assert_eq!(opens(&nav.key(ViewKey::Enter)), ("scope".into(), None));
    // No results: the line about the search is selected.
    let (mut nav, fx) = ViewNav::new(ViewStart::Search("nothing".into()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(scoped(&[], None))));
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
    assert_eq!(opens(&nav.key(ViewKey::Enter)), ("scope".into(), None));
    // The empty query: the line is selected, the panes come after it.
    let (mut nav, fx) = ViewNav::new(ViewStart::Search(String::new()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let mut panes = scoped(&[], None);
    panes.hits.push(Hit {
        source: "pane-1".into(),
        title: "work".into(),
        ..Hit::default()
    });
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(panes)));
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
    // A selection past the page (or a plugin that names none): the first.
    let (mut nav, fx) = ViewNav::new(ViewStart::Search("make".into()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(scoped(&["make"], Some(9)))));
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
}

#[test]
fn results_that_come_later_are_selected_unless_the_person_moved() {
    // Broken, a search whose results come after its first answer (a log
    // still loading) would keep the line about the search selected, so
    // Enter would open it; or a selection the person made would be taken
    // from them when the same search is answered again.
    let (mut nav, fx) = ViewNav::new(ViewStart::Search("make".into()), utc(), 80);
    let (id, _, _) = asked(&fx);
    let mut first = scoped(&[], None);
    first.pending = true;
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(first)));
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
    let (id, _, _) = asked(&nav.invalidate(None));
    let _ = nav.answer(
        id,
        ViewAnswer::Hits(Ok(scoped(&["make", "make test"], Some(1)))),
    );
    assert_eq!(nav.selected_hit().unwrap().title, "make");
    // The person goes to the second result; the same search answered
    // again keeps it there.
    let _ = nav.key(ViewKey::Down);
    assert_eq!(nav.selected_hit().unwrap().title, "make test");
    let (id, _, _) = asked(&nav.invalidate(None));
    let _ = nav.answer(
        id,
        ViewAnswer::Hits(Ok(scoped(&["make", "make test"], Some(1)))),
    );
    assert_eq!(nav.selected_hit().unwrap().title, "make test");
    // A new query starts from the page's own selection again.
    let (id, _, _) = asked(&nav.key(ViewKey::Char('!')));
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(scoped(&["make!"], Some(1)))));
    assert_eq!(nav.selected_hit().unwrap().title, "make!");
}

#[test]
fn a_result_appended_after_a_first_page_without_one_is_selected() {
    // Broken, a search whose first page holds only the line about the
    // search (its log was still loading) and whose results come as the
    // next page would keep that line selected: Enter would open the page
    // of what is searched instead of the result the person sees. Or the
    // selection would be taken from a person who moved meanwhile.
    let page = |titles: &[&str]| Hits {
        hits: titles
            .iter()
            .map(|t| Hit {
                source: format!("pane-{t}"),
                block: Some(format!("b-{t}")),
                title: (*t).to_owned(),
                ..Hit::default()
            })
            .collect(),
        ..Hits::default()
    };
    let start = || {
        let (mut nav, fx) = ViewNav::new(ViewStart::Search("make".into()), utc(), 80);
        let (id, _, _) = asked(&fx);
        // The page names its first result, the place after the line,
        // though none has come.
        let mut first = scoped(&[], Some(1));
        first.pending = true;
        first.next = Some("more".into());
        let _ = nav.answer(id, ViewAnswer::Hits(Ok(first)));
        assert_eq!(nav.selected_hit().unwrap().source, "scope");
        nav
    };
    let mut nav = start();
    let (id, req, _) = asked(&nav.scrolled(0, 20));
    assert!(matches!(req, ViewRequest::Search { next: Some(_), .. }));
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(page(&["make", "make test"]))));
    assert_eq!(nav.selected_hit().unwrap().title, "make");
    // Up from it is the line, as on a page that had its results at once.
    let _ = nav.key(ViewKey::Up);
    assert_eq!(nav.selected_hit().unwrap().source, "scope");

    // A page of results that is still empty changes nothing, and the
    // result that comes after it is selected.
    let mut nav = start();
    let (id, _, _) = asked(&nav.scrolled(0, 20));
    let mut empty = page(&[]);
    empty.next = Some("more2".into());
    empty.pending = true;
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(empty)));
    assert_eq!(nav.selected_hit().unwrap().source, "scope");
    let (id, _, _) = asked(&nav.scrolled(0, 20));
    let _ = nav.answer(id, ViewAnswer::Hits(Ok(page(&["make"]))));
    assert_eq!(nav.selected_hit().unwrap().title, "make");

    // The clamp keeps the named place after the page's last hit, and
    // only that: a page with its result has the result named.
    assert_eq!(clamp_hits(scoped(&[], Some(1))).0.selected, Some(1));
    assert_eq!(clamp_hits(scoped(&[], Some(7))).0.selected, Some(1));
    assert_eq!(clamp_hits(scoped(&["a"], Some(1))).0.selected, Some(1));
    assert_eq!(clamp_hits(scoped(&["a"], None)).0.selected, None);
}

#[test]
fn a_selection_named_by_the_plugin_follows_its_hit_through_the_clamp() {
    // Broken, a hit dropped before the named one would move the selection
    // onto another hit, or a dropped named hit would select its neighbour.
    let mut h = scoped(&["a", "b"], Some(2));
    h.hits.insert(
        1,
        Hit {
            source: String::new(),
            ..Hit::default()
        },
    );
    h.selected = Some(3);
    let (c, cuts) = clamp_hits(h.clone());
    assert_eq!(cuts.unreadable, 1);
    assert_eq!(c.selected, Some(2));
    assert_eq!(c.hits[2].title, "b");
    h.selected = Some(1);
    assert_eq!(clamp_hits(h).0.selected, None);
}

#[test]
fn the_view_types_are_send() {
    fn send<T: Send>() {}
    send::<ViewNav>();
    send::<PageWindow>();
    send::<super::page::PreparedPage>();
    send::<super::nav::Prepared>();
    send::<super::nav::Preparer>();
}

#[test]
fn fuzz_body_takes_short_and_hostile_input() {
    super::fuzz::view_replay(&[]);
    super::fuzz::view_replay(&[80, 0, 1, 4, 0, b'a', b'b', b'\x1b', b'[', b'?']);
    let mut d = vec![0xff, 0xff, 0xff, 0xff, 0xff];
    d.extend_from_slice(b"\x1b[?1049h\x1b]52;c;?\x07\x1bP+q544e\x1b\\\xff\xfe\xc2\x9b31m");
    super::fuzz::view_replay(&d);
}
