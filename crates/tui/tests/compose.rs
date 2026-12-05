//! The compositor through an outer vt-core engine (spec 9.1, 9.3; 26.3
//! TUIR): golden output for each capability level, the outer engine shows
//! exactly the composed frame, borders and junctions, status line, tray,
//! letterbox, selection, resize and zoom, and minimal updates.

mod support;

use crabitty_tui::PaneId;
use crabitty_tui::caps::{ColorDepth, OuterCaps};
use crabitty_tui::encode::{self, CellWidth, OuterColor};
use crabitty_tui::{
    Compositor, CursorSpot, PaneView, StatusLine, StatusSegment, TrayBand, TuiScene,
};
use crabitty_vt_core::Terminal;
use support::{assert_outer_matches, assert_outer_untouched, golden, outer, pane, rect};

fn caps(color: ColorDepth, rich: bool) -> OuterCaps {
    OuterCaps {
        color,
        styled_underline: rich,
        sync_output: rich,
        hyperlinks: rich,
        ..OuterCaps::default()
    }
}

fn levels() -> Vec<(&'static str, OuterCaps)> {
    vec![
        ("ansi16", caps(ColorDepth::Ansi16, false)),
        ("indexed256", caps(ColorDepth::Indexed256, false)),
        ("truecolor", caps(ColorDepth::TrueColor, true)),
    ]
}

fn seg(t: &str, h: bool) -> StatusSegment {
    StatusSegment {
        text: t.into(),
        highlight: h,
        col: None,
    }
}

/// Program output exercising colours of every form, attributes, styled
/// underlines, a hyperlink, wide characters and a combining sequence.
const LEFT: &[u8] =
    b"\x1b[31mred\x1b[0m \x1b[38;5;100mi100\x1b[0m \x1b[38;2;10;200;30mrgb\x1b[0m\r\n\
\x1b[1;3mbi\x1b[0m \x1b[4:3;58:2::255:0:0mcurly\x1b[0m \x1b[7minv\x1b[0m\r\n\
\x1b]8;;https://example.com/x\x1b\\link\x1b]8;;\x1b\\ \xe6\xbc\xa2\xe5\xad\x97 e\xcc\x81\r\n\
\x1b[48;2;0;0;128m  bg  \x1b[0m";

const RIGHT: &[u8] = b"$ ls\r\na b c";

fn two_panes<'a>(l: &'a Terminal, r: &'a Terminal) -> TuiScene<'a> {
    TuiScene {
        size: (34, 8),
        session_area: rect(0, 0, 32, 7),
        panes: vec![
            PaneView {
                pane: PaneId(1),
                rect: rect(0, 0, 20, 7),
                origin: (0, 0),
                terminal: l,
                scroll: 0,
                focused: true,
                selection: None,
                placeholders: true,
            },
            PaneView {
                pane: PaneId(2),
                rect: rect(21, 0, 11, 7),
                origin: (0, 0),
                terminal: r,
                scroll: 0,
                focused: false,
                selection: None,
                placeholders: true,
            },
        ],
        status: StatusLine {
            row: Some(7),
            left: vec![seg("[work]", false)],
            middle: vec![seg("1:sh", true), seg("2:vim", false)],
            right: vec![seg("host", false)],
            banner: None,
            separator: String::new(),
        },
        tray: None,
        letterbox: vec![rect(32, 0, 2, 7)],
        cursor: Some(CursorSpot {
            col: 5,
            row: 3,
            visible: true,
        }),
    }
}

/// Composes `scene`, feeds enter + frame to an outer engine and checks it.
fn through_outer(
    comp: &mut Compositor,
    scene: &TuiScene<'_>,
    caps: &OuterCaps,
    outer: &mut Terminal,
) -> Vec<u8> {
    let mut out = Vec::new();
    comp.frame(scene, caps, &mut out);
    crabitty_tui::fuzz::check_output(&out, caps.kitty_graphics, false).unwrap();
    outer.advance(&out);
    assert_outer_matches(outer, comp.last_frame().unwrap(), caps);
    assert_outer_untouched(outer);
    out
}

#[test]
fn golden_per_capability_level_and_outer_engine_agrees() {
    let l = pane(20, 7, LEFT);
    let r = pane(11, 7, RIGHT);
    for (name, caps) in levels() {
        let scene = two_panes(&l, &r);
        let mut comp = Compositor::default();
        let mut o = outer(34, 8);
        let mut enter = Vec::new();
        encode::enter(&caps, &mut enter);
        golden(&format!("enter_{name}"), &enter);
        o.advance(&enter);
        let out = through_outer(&mut comp, &scene, &caps, &mut o);
        golden(&format!("frame_{name}"), &out);
        // The outer cursor lands where the scene puts it.
        let c = o.cursor();
        assert_eq!((c.col, c.row, c.visible), (5, 3, true), "{name}");
        // An unchanged frame writes nothing.
        let mut again = Vec::new();
        comp.frame(&scene, &caps, &mut again);
        assert!(again.is_empty(), "{name}: unchanged frame wrote {again:?}");
        let mut leave = Vec::new();
        encode::leave(&caps, &mut leave);
        golden(&format!("leave_{name}"), &leave);
    }
}

#[test]
fn colours_reduce_to_the_outer_depth() {
    let l = pane(20, 7, LEFT);
    let r = pane(11, 7, RIGHT);
    let scene = two_panes(&l, &r);
    let fg_at = |caps: &OuterCaps, col: u16, row: u16| {
        let mut comp = Compositor::default();
        comp.frame(&scene, caps, &mut Vec::new());
        comp.last_frame().unwrap().cell(col, row).unwrap().style.fg
    };
    let [a16, a256, tc] = [
        caps(ColorDepth::Ansi16, false),
        caps(ColorDepth::Indexed256, false),
        caps(ColorDepth::TrueColor, false),
    ];
    // SGR 31 stays index 1 everywhere (the outer theme shows).
    for c in [&a16, &a256, &tc] {
        assert_eq!(fg_at(c, 0, 0), OuterColor::Index(1));
    }
    // 38;5;100 passes as an index unless only 16 colours exist.
    assert_eq!(fg_at(&tc, 4, 0), OuterColor::Index(100));
    assert_eq!(fg_at(&a256, 4, 0), OuterColor::Index(100));
    assert!(matches!(fg_at(&a16, 4, 0), OuterColor::Index(i) if i < 16));
    // Direct colour: RGB, nearest cube entry, nearest of 16.
    assert_eq!(fg_at(&tc, 9, 0), OuterColor::Rgb(10, 200, 30));
    assert!(matches!(fg_at(&a256, 9, 0), OuterColor::Index(i) if i >= 16));
    assert!(matches!(fg_at(&a16, 9, 0), OuterColor::Index(i) if i < 16));
}

#[test]
fn osc4_override_is_sent_as_rgb() {
    // The pane redefines palette entry 1; its index would show the outer
    // theme's red, so the override's RGB is sent instead.
    let p = pane(10, 2, b"\x1b]4;1;rgb:12/34/56\x1b\\\x1b[31mX");
    let scene = TuiScene {
        size: (10, 2),
        session_area: rect(0, 0, 10, 2),
        panes: vec![PaneView {
            pane: PaneId(3),
            rect: rect(0, 0, 10, 2),
            origin: (0, 0),
            terminal: &p,
            scroll: 0,
            focused: true,
            selection: None,
            placeholders: true,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    let mut comp = Compositor::default();
    let caps = caps(ColorDepth::TrueColor, false);
    let mut o = outer(10, 2);
    through_outer(&mut comp, &scene, &caps, &mut o);
    assert_eq!(
        comp.last_frame().unwrap().cell(0, 0).unwrap().style.fg,
        OuterColor::Rgb(0x12, 0x34, 0x56)
    );
}

fn grid_scene<'a>(
    panes: &'a [Terminal],
    rects: &[(u16, u16, u16, u16)],
    focus: usize,
) -> TuiScene<'a> {
    TuiScene {
        size: (21, 9),
        session_area: rect(0, 0, 21, 9),
        panes: panes
            .iter()
            .zip(rects)
            .enumerate()
            .map(|(i, (t, &(x, y, c, r)))| PaneView {
                pane: PaneId(i as u64 + 1),
                rect: rect(x, y, c, r),
                origin: (0, 0),
                terminal: t,
                scroll: 0,
                focused: i == focus,
                selection: None,
                placeholders: true,
            })
            .collect(),
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    }
}

#[test]
fn borders_and_junctions() {
    // Four panes around a cross, a fifth strip below: dividers form ┼, ├,
    // ┤, ┬, ┴ and straight runs.
    //  0..10 | 11..21 ; rows 0..4 / 5..9 -- with a full-width bottom pane.
    let ts: Vec<Terminal> = (0..5).map(|_| pane(10, 4, b"")).collect();
    let rects = [
        (0, 0, 10, 2),
        (11, 0, 10, 2),
        (0, 3, 10, 3),
        (11, 3, 10, 3),
        (0, 7, 21, 2),
    ];
    let scene = grid_scene(&ts, &rects, 0);
    let mut comp = Compositor::default();
    let caps = caps(ColorDepth::Ansi16, false);
    let mut o = outer(21, 9);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    let rows: Vec<String> = (0..9).map(|r| f.row_text(r)).collect();
    let expect = [
        "          │          ",
        "          │          ",
        "──────────┼──────────",
        "          │          ",
        "          │          ",
        "          │          ",
        "──────────┴──────────",
        "                     ",
        "                     ",
    ];
    assert_eq!(rows, expect);
    // The focused (top-left) pane's adjoining divider cells use the accent;
    // far ones do not.
    let accent = compose_accent();
    assert_eq!(f.cell(10, 0).unwrap().style, accent);
    assert_eq!(f.cell(0, 2).unwrap().style, accent);
    assert_eq!(f.cell(10, 2).unwrap().style, accent); // corner
    assert_ne!(f.cell(20, 2).unwrap().style, accent);
    assert_ne!(f.cell(10, 5).unwrap().style, accent);
}

fn compose_accent() -> crabitty_tui::encode::OuterStyle {
    crabitty_tui::compose::Theme::default().accent
}

#[test]
fn tees_against_the_session_edge() {
    // A vertical divider meeting a horizontal one on the right only: ├.
    let ts: Vec<Terminal> = (0..3).map(|_| pane(10, 4, b"")).collect();
    let rects = [(0, 0, 10, 9), (11, 0, 10, 4), (11, 5, 10, 4)];
    let scene = grid_scene(&ts, &rects, 1);
    let mut comp = Compositor::default();
    comp.frame(&scene, &caps(ColorDepth::Ansi16, false), &mut Vec::new());
    let f = comp.last_frame().unwrap();
    assert_eq!(f.row_text(4), "          ├──────────");
    assert_eq!(f.row_text(0), "          │          ");
}

#[test]
fn status_line_tray_letterbox_and_banner() {
    let l = pane(20, 7, b"hello");
    let r = pane(11, 7, b"");
    let mut scene = two_panes(&l, &r);
    scene.tray = Some(TrayBand {
        top: 5,
        lines: vec![
            "\u{2026} build: running".into(),
            "tests: \x1b[31mended".into(),
        ],
        selected: Some(1),
    });
    let caps = caps(ColorDepth::Indexed256, false);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    let status = f.row_text(7);
    assert!(status.starts_with("[work] 1:sh 2:vim"), "{status:?}");
    assert!(status.ends_with("host"), "{status:?}");
    assert_eq!(status.chars().count(), 34);
    // The tray rows are drawn over the panes, and the program-controlled
    // text in them is sanitised (the ESC is gone).
    assert!(f.row_text(5).starts_with("\u{2026} build: running"));
    assert!(
        f.row_text(6).starts_with("tests: \u{fffd}[31mended"),
        "{:?}",
        f.row_text(6)
    );
    // Letterbox strip.
    assert_eq!(f.cell(32, 0).unwrap().ch, '·');
    assert_eq!(f.cell(33, 4).unwrap().ch, '·');
    // A banner takes the whole status line.
    scene.status.banner = Some(seg("transport lost; reconnecting\x07", true));
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    assert!(f.row_text(7).starts_with("transport lost; reconnecting"));
    assert!(!f.row_text(7).contains("host"));
}

/// Broken, this shows a status line laid out by the status bar's model
/// drawn packed instead of where the model put each segment (a centred
/// middle group would sit at the left), or a separator missing between two
/// segments of one group or drawn between two groups.
#[test]
fn placed_status_segments_keep_their_columns_and_separators() {
    let l = pane(20, 7, b"");
    let r = pane(11, 7, b"");
    let mut scene = two_panes(&l, &r);
    let at = |t: &str, col: u16| StatusSegment {
        text: t.into(),
        highlight: false,
        col: Some(col),
    };
    scene.status.left = vec![at("a", 0), at("b", 4)];
    scene.status.middle = vec![at("mid", 15)];
    scene.status.right = vec![at("z", 33)];
    scene.status.separator = " | ".into();
    let caps = caps(ColorDepth::Indexed256, false);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    let status = f.row_text(7);
    assert_eq!(status.chars().count(), 34);
    assert!(status.starts_with("a | b"), "{status:?}");
    assert_eq!(status.chars().skip(15).take(3).collect::<String>(), "mid");
    assert!(status.ends_with('z'), "{status:?}");
    // No separator between the groups: blank from after b to mid.
    assert!(
        status.chars().skip(5).take(10).all(|c| c == ' '),
        "{status:?}"
    );
}

#[test]
fn status_text_is_clipped_and_wide_safe() {
    let l = pane(20, 7, b"");
    let r = pane(11, 7, b"");
    let mut scene = two_panes(&l, &r);
    scene.status.left = vec![seg("名前名前名前名前名前名前名前名前名前名前", false)];
    scene.status.right = vec![seg("右側", true)];
    let caps = caps(ColorDepth::TrueColor, true);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    assert!(f.row_text(7).ends_with("右側"));
    // Nothing wider than the line.
    let w: usize = (0..34)
        .map(|c| match f.cell(c, 7).unwrap().width {
            CellWidth::Spacer => 0,
            _ => 1,
        })
        .sum::<usize>();
    assert!(w <= 34);
}

#[test]
fn selection_and_reverse_video() {
    let p = pane(10, 3, b"abcdefghij\r\nklmnopqrst\r\nuvwxyz");
    let scene = TuiScene {
        size: (10, 3),
        session_area: rect(0, 0, 10, 3),
        panes: vec![PaneView {
            pane: PaneId(5),
            rect: rect(0, 0, 10, 3),
            origin: (0, 0),
            terminal: &p,
            scroll: 0,
            focused: true,
            selection: Some((1, 5, 0, 8)), // reversed order is normalised
            placeholders: true,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    let caps = caps(ColorDepth::Ansi16, false);
    let mut comp = Compositor::default();
    let mut o = outer(10, 3);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    let inv = |c, r| f.cell(c, r).unwrap().style.attrs & encode::attr::INVERSE != 0;
    assert!(!inv(7, 0) && inv(8, 0) && inv(9, 0));
    assert!(inv(0, 1) && inv(5, 1) && !inv(6, 1));
    assert!(!inv(0, 2));
    // DECSCNM inverts the whole pane (and a selection back).
    let mut p2 = pane(10, 3, b"abc\x1b[?5h");
    p2.advance(b"");
    let mut scene2 = scene;
    scene2.panes[0].terminal = &p2;
    scene2.panes[0].selection = None;
    let mut comp = Compositor::default();
    comp.frame(&scene2, &caps, &mut Vec::new());
    let f = comp.last_frame().unwrap();
    assert!(f.cell(0, 0).unwrap().style.attrs & encode::attr::INVERSE != 0);
    assert!(f.cell(9, 2).unwrap().style.attrs & encode::attr::INVERSE != 0);
}

/// A pane the viewport clips on its left and top (a client smaller than
/// the session, spec 5.3): `origin` names the first grid column and row
/// shown, so the visible part is drawn, not the pane's top-left corner.
/// A wide character whose head is clipped off shows as a blank, and the
/// selection stays in grid coordinates.
#[test]
fn pane_clipped_on_the_left_and_top_draws_its_visible_part() {
    let p = pane(
        8,
        4,
        "abcdefgh\r\nijklmnop\r\nq\u{6f22}rstuv\r\nwxyz0123".as_bytes(),
    );
    let scene = TuiScene {
        size: (6, 3),
        session_area: rect(0, 0, 6, 3),
        panes: vec![PaneView {
            pane: PaneId(9),
            rect: rect(0, 0, 6, 3),
            origin: (2, 1),
            terminal: &p,
            scroll: 0,
            focused: true,
            // Grid row 1, columns 4 to 5: "mn".
            selection: Some((1, 4, 1, 5)),
            placeholders: true,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    let caps = caps(ColorDepth::Ansi16, false);
    let mut comp = Compositor::default();
    let mut o = outer(6, 3);
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    assert_eq!(f.row_text(0), "klmnop");
    // Row 2 is "q", the wide character in columns 1 and 2, "rstuv": its
    // tail at column 2 is cut off and drawn blank.
    assert_eq!(f.row_text(1).trim_start(), "rstuv");
    assert_eq!(f.cell(1, 1).unwrap().ch, 'r');
    assert!(f.cell(0, 1).unwrap().text().trim().is_empty());
    assert_eq!(f.row_text(2), "yz0123");
    let inv = |c, r| f.cell(c, r).unwrap().style.attrs & encode::attr::INVERSE != 0;
    assert!(!inv(1, 0) && inv(2, 0) && inv(3, 0) && !inv(4, 0));
    assert!(!inv(2, 1));
    // The same pane unclipped shows its top-left corner.
    let mut whole = scene;
    whole.panes[0].origin = (0, 0);
    whole.panes[0].selection = None;
    let mut comp = Compositor::default();
    let mut o = outer(6, 3);
    through_outer(&mut comp, &whole, &caps, &mut o);
    assert_eq!(comp.last_frame().unwrap().row_text(0), "abcdef");
}

#[test]
fn scrolled_view_shows_history() {
    let mut bytes = Vec::new();
    for i in 0..10 {
        bytes.extend_from_slice(format!("line{i}\r\n").as_bytes());
    }
    let p = pane(8, 3, &bytes);
    let mut scene = TuiScene {
        size: (8, 3),
        session_area: rect(0, 0, 8, 3),
        panes: vec![PaneView {
            pane: PaneId(6),
            rect: rect(0, 0, 8, 3),
            origin: (0, 0),
            terminal: &p,
            scroll: 0,
            focused: true,
            selection: None,
            placeholders: true,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    let caps = caps(ColorDepth::Ansi16, false);
    let mut comp = Compositor::default();
    let mut o = outer(8, 3);
    through_outer(&mut comp, &scene, &caps, &mut o);
    assert_eq!(comp.last_frame().unwrap().row_text(0).trim_end(), "line8");
    scene.panes[0].scroll = 2;
    through_outer(&mut comp, &scene, &caps, &mut o);
    assert_eq!(comp.last_frame().unwrap().row_text(0).trim_end(), "line6");
    // Scrolling past the oldest row clamps.
    scene.panes[0].scroll = 10_000;
    through_outer(&mut comp, &scene, &caps, &mut o);
    let f = comp.last_frame().unwrap();
    assert!(f.row_text(0).starts_with("line"), "{:?}", f.row_text(0));
}

#[test]
fn resize_repaints_fully_and_zoom_shows_one_pane() {
    let l = pane(20, 7, LEFT);
    let r = pane(11, 7, RIGHT);
    let caps = caps(ColorDepth::TrueColor, true);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &two_panes(&l, &r), &caps, &mut o);

    // The outer terminal grows: full repaint at the new size, letterbox to
    // the right and below the session.
    let mut big = two_panes(&l, &r);
    big.size = (40, 10);
    big.letterbox = vec![rect(32, 0, 8, 9), rect(0, 7, 32, 2)];
    big.status.row = Some(9);
    o.resize(crabitty_vt_core::Size::new(40, 10));
    let out = through_outer(&mut comp, &big, &caps, &mut o);
    assert!(
        out.windows(4).any(|w| w == b"\x1b[2J"),
        "a resize repaints in full"
    );

    // Zoom: the focused pane takes the whole session area; no dividers.
    let lz = pane(32, 7, LEFT);
    let mut zoom = two_panes(&lz, &r);
    zoom.size = (40, 10);
    zoom.panes = vec![PaneView {
        pane: PaneId(7),
        rect: rect(0, 0, 32, 7),
        origin: (0, 0),
        terminal: &lz,
        scroll: 0,
        focused: true,
        selection: None,
        placeholders: true,
    }];
    zoom.letterbox = big.letterbox.clone();
    zoom.status.row = Some(9);
    zoom.status.middle = vec![seg("1:sh Z", true)];
    let out = through_outer(&mut comp, &zoom, &caps, &mut o);
    assert!(!out.windows(4).any(|w| w == b"\x1b[2J"), "zoom is a diff");
    let f = comp.last_frame().unwrap();
    assert!((0..7).all(|row| !f.row_text(row).contains('│')));

    // Shrinking below the session: the panes are clipped, nothing wraps.
    let mut small = two_panes(&l, &r);
    small.size = (12, 4);
    small.status.row = Some(3);
    small.cursor = Some(CursorSpot {
        col: 30,
        row: 30,
        visible: true,
    });
    o.resize(crabitty_vt_core::Size::new(12, 4));
    through_outer(&mut comp, &small, &caps, &mut o);
    assert!(!o.cursor().visible, "a cursor outside the screen is hidden");
}

#[test]
fn minimal_update_writes_only_the_change() {
    let mut l = pane(20, 7, LEFT);
    let r = pane(11, 7, RIGHT);
    let caps = caps(ColorDepth::TrueColor, true);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &two_panes(&l, &r), &caps, &mut o);
    l.advance(b"\x1b[6;1Hz");
    let out = through_outer(&mut comp, &two_panes(&l, &r), &caps, &mut o);
    // Sync wrapper, cursor hide, one CUP, the character, cursor restore.
    assert!(
        out.len() < 60,
        "{} bytes: {:?}",
        out.len(),
        String::from_utf8_lossy(&out)
    );
    assert!(out.windows(7).any(|w| w == b"\x1b[6;1Hz"));
}

#[test]
fn invalidate_repaints_everything() {
    let l = pane(20, 7, LEFT);
    let r = pane(11, 7, RIGHT);
    let caps = caps(ColorDepth::Ansi16, false);
    let mut comp = Compositor::default();
    let mut o = outer(34, 8);
    through_outer(&mut comp, &two_panes(&l, &r), &caps, &mut o);
    // Something else scribbled on the outer terminal; prefix r repairs it.
    o.advance(b"\x1b[2;2Hgarbage");
    comp.invalidate();
    through_outer(&mut comp, &two_panes(&l, &r), &caps, &mut o);
}

#[test]
fn full_frame_size_budget() {
    // Spec 9.8: a full 200×60 frame with every cell changed is under 100 KB.
    let mut bytes = Vec::new();
    for row in 0..60u32 {
        for col in 0..200u32 {
            if col % 8 == 0 {
                bytes.extend_from_slice(format!("\x1b[38;5;{}m", (row * 7 + col) % 256).as_bytes());
            }
            bytes.push(b'a' + ((row + col) % 26) as u8);
        }
    }
    let p = pane(200, 60, &bytes);
    let scene = TuiScene {
        size: (200, 60),
        session_area: rect(0, 0, 200, 60),
        panes: vec![PaneView {
            pane: PaneId(8),
            rect: rect(0, 0, 200, 60),
            origin: (0, 0),
            terminal: &p,
            scroll: 0,
            focused: true,
            selection: None,
            placeholders: true,
        }],
        status: StatusLine::default(),
        tray: None,
        letterbox: vec![],
        cursor: None,
    };
    for (name, caps) in levels() {
        let mut comp = Compositor::default();
        let mut out = Vec::new();
        comp.frame(&scene, &caps, &mut out);
        assert!(out.len() < 100_000, "{name}: {} bytes", out.len());
    }
}
