//! Operating system commands (WP-osc): every policy of vt-core spec section
//! 4, including each rejection path, with both terminators.

mod term_support;

use crabitty_vt_core::config::{ClipboardAccess, EngineRole};
use crabitty_vt_core::event::{ClipboardRequestId, ClipboardTargets, Event, NotificationSource};
use crabitty_vt_core::grid::{PromptKind, Rgb};
use crabitty_vt_core::{Config, Size, Terminal};
use term_support::*;

fn cfg() -> Config {
    Config {
        size: Size::new(20, 4),
        ..Config::default()
    }
}

fn events(t: &mut Terminal) -> Vec<Event> {
    t.drain_events().collect()
}

/// Both OSC terminators: BEL and ST (xterm ctlseqs "Operating System
/// Commands").
const TERMS: [&str; 2] = ["\x07", "\x1b\\"];

// ------------------------------------------------------------------ titles

#[test]
fn titles_set_by_osc_0_1_2_with_both_terminators() {
    // xterm ctlseqs: OSC 0 sets icon name and title, 1 icon name, 2 title.
    for st in TERMS {
        let mut t = Terminal::new(cfg());
        t.advance(format!("\x1b]2;win{st}").as_bytes());
        assert_eq!((t.title(), t.icon_title()), ("win", ""));
        assert_eq!(events(&mut t), [Event::TitleChanged]);
        t.advance(format!("\x1b]1;ico{st}").as_bytes());
        assert_eq!((t.title(), t.icon_title()), ("win", "ico"));
        assert_eq!(events(&mut t), [Event::IconTitleChanged]);
        t.advance(format!("\x1b]0;both{st}").as_bytes());
        assert_eq!((t.title(), t.icon_title()), ("both", "both"));
        let ev = events(&mut t);
        assert!(ev.contains(&Event::TitleChanged) && ev.contains(&Event::IconTitleChanged));
    }
}

#[test]
fn title_keeps_semicolons_and_unicode() {
    let t = with(10, 2, "\x1b]2;a;b;\u{e9}\u{1f600}\x07");
    assert_eq!(t.title(), "a;b;\u{e9}\u{1f600}");
}

#[test]
fn title_control_characters_removed() {
    // Spec "Titles": control characters removed (C1 included; C0 inside an
    // OSC string is already dropped by the parser).
    let t = with(10, 2, "\x1b]2;a\u{85}b\u{9b}c\x7fd\x07");
    assert_eq!(t.title(), "abcd");
}

#[test]
fn title_truncated_at_char_boundary() {
    // Spec "Titles": capped at title_max_bytes, cut at a character boundary.
    let mut c = cfg();
    c.limits.title_max_bytes = 16;
    let mut t = Terminal::new(c);
    // 15 ASCII bytes then a 2-byte character: 17 bytes, so the é goes.
    t.advance("\x1b]2;abcdefghijklmno\u{e9}\x07".as_bytes());
    assert_eq!(t.title(), "abcdefghijklmno");
    t.advance("\x1b]2;abcdefghijklmn\u{e9}xyz\x07".as_bytes());
    assert_eq!(t.title(), "abcdefghijklmn\u{e9}");
}

#[test]
fn empty_title_clears() {
    let t = with(10, 2, "\x1b]2;x\x07\x1b]2;\x07");
    assert_eq!(t.title(), "");
}

#[test]
fn title_without_separator_is_ignored() {
    let t = with(10, 2, "\x1b]2;keep\x07\x1b]2\x07");
    assert_eq!(t.title(), "keep");
}

// ------------------------------------------------------------------ palette

fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb::new(r, g, b)
}

#[test]
fn osc4_sets_palette_entries_x11_forms() {
    // X11 colour strings (Xlib XParseColor): rgb:h/h/h scaled per channel,
    // 1-4 digits; #rgb forms are most-significant bits, not scaled.
    let cases: [(&str, Rgb); 10] = [
        ("rgb:ff/80/00", rgb(0xff, 0x80, 0x00)),
        ("rgb:f/8/0", rgb(0xff, 0x88, 0x00)),
        ("rgb:fff/800/000", rgb(0xff, 0x80, 0x00)),
        ("rgb:ffff/8080/0000", rgb(0xff, 0x80, 0x00)),
        ("RGB:1/22/333", rgb(0x11, 0x22, 0x33)),
        ("#f80", rgb(0xf0, 0x80, 0x00)),
        ("#ff8000", rgb(0xff, 0x80, 0x00)),
        ("#fff800000", rgb(0xff, 0x80, 0x00)),
        ("#ffff80000000", rgb(0xff, 0x80, 0x00)),
        ("#AbC", rgb(0xa0, 0xb0, 0xc0)),
    ];
    for (spec, want) in cases {
        let t = with(10, 2, &format!("\x1b]4;1;{spec}\x07"));
        assert_eq!(t.palette_color(1), want, "{spec}");
    }
}

#[test]
fn osc4_bad_specs_are_ignored() {
    let default = Terminal::new(cfg()).palette_color(1);
    for spec in [
        "",
        "red",
        "rgb:",
        "rgb:1/2",
        "rgb:1/2/3/4",
        "rgb:12345/0/0",
        "rgb:g/0/0",
        "rgb://",
        "#",
        "#ff",
        "#fffff",
        "#ggg",
        "#1234567890abc",
        "rgbi:1/0/0",
    ] {
        let t = with(10, 2, &format!("\x1b]4;1;{spec}\x07"));
        assert_eq!(t.palette_color(1), default, "{spec:?}");
    }
}

#[test]
fn osc4_multiple_pairs_and_bad_index_skipped() {
    // Spec section 7: palette index outside 0..=255 -> that entry ignored.
    let t = with(
        10,
        2,
        "\x1b]4;256;#111;-1;#222;x;#333;2;#444;255;#555\x1b\\",
    );
    assert_eq!(t.palette_color(2), rgb(0x40, 0x40, 0x40));
    assert_eq!(t.palette_color(255), rgb(0x50, 0x50, 0x50));
}

#[test]
fn osc4_query_uses_request_terminator() {
    for (st, want_st) in [("\x07", "\x07"), ("\x1b\\", "\x1b\\")] {
        let mut t = with(10, 2, &format!("\x1b]4;1;#ff0000\x07\x1b]4;1;?{st}"));
        assert_eq!(
            replies(&mut t),
            format!("\x1b]4;1;rgb:ffff/0000/0000{want_st}")
        );
    }
}

#[test]
fn osc4_query_of_theme_entry_and_several_queries() {
    let mut t = with(10, 2, "\x1b]4;0;?;15;?\x07");
    assert_eq!(
        replies(&mut t),
        "\x1b]4;0;rgb:0000/0000/0000\x07\x1b]4;15;rgb:ffff/ffff/ffff\x07"
    );
}

#[test]
fn osc4_repeated_sets_do_not_grow() {
    let mut t = Terminal::new(cfg());
    for i in 0..2000u32 {
        t.advance(format!("\x1b]4;{};#{:03x}\x07", i % 256, i % 4096).as_bytes());
    }
    t.advance(b"\x1b]4;7;#123\x07");
    assert_eq!(t.palette_color(7), rgb(0x10, 0x20, 0x30));
}

#[test]
fn osc104_resets_listed_or_all() {
    let mut t = with(10, 2, "\x1b]4;1;#111;2;#222;3;#333\x07");
    let d = Terminal::new(cfg());
    t.advance(b"\x1b]104;1;999;x\x07");
    assert_eq!(t.palette_color(1), d.palette_color(1));
    assert_eq!(t.palette_color(2), rgb(0x20, 0x20, 0x20));
    t.advance(b"\x1b]104\x1b\\");
    assert_eq!(t.palette_color(2), d.palette_color(2));
    assert_eq!(t.palette_color(3), d.palette_color(3));
    t.advance(b"\x1b]4;3;#333\x07\x1b]104;\x07");
    assert_eq!(t.palette_color(3), d.palette_color(3));
}

// ---------------------------------------------------------- special colours

/// The reply to `OSC 5 ; n ; ?` (BEL-terminated).
fn special(t: &mut Terminal, n: u8) -> String {
    t.advance(format!("\x1b]5;{n};?\x07").as_bytes());
    replies(t)
}

#[test]
fn osc5_special_colours_set_query_and_reject() {
    // xterm ctlseqs OSC 5 ; c ; spec: special colours 0..=4 (colorBD,
    // colorUL, colorBL, colorRV, colorIT); `rgb:` and `#` forms as OSC 4.
    // Unset, a special colour reads as the theme foreground (xterm(1):
    // these resources default to XtDefaultForeground).
    let fg = Terminal::new(cfg()).foreground_color();
    let theme = format!(
        "rgb:{:04x}/{:04x}/{:04x}",
        u16::from(fg.r) * 257,
        u16::from(fg.g) * 257,
        u16::from(fg.b) * 257
    );
    let cases: &[(&str, u8, String)] = &[
        ("", 0, theme.clone()),
        (
            "\x1b]5;0;rgb:f0f0/f0f0/f0f0\x07",
            0,
            "rgb:f0f0/f0f0/f0f0".into(),
        ),
        ("\x1b]5;1;#fff\x07", 1, "rgb:f0f0/f0f0/f0f0".into()),
        ("\x1b]5;2;#808080\x07", 2, "rgb:8080/8080/8080".into()),
        ("\x1b]5;3;#800800800\x07", 3, "rgb:8080/8080/8080".into()),
        ("\x1b]5;4;#aaaabbbbcccc\x07", 4, "rgb:aaaa/bbbb/cccc".into()),
        // Several pairs in one control.
        ("\x1b]5;0;#111;1;#222\x07", 1, "rgb:2020/2020/2020".into()),
        // Rejected: unparsable specs and the X11 colour spaces vt-core does
        // not implement leave the colour alone.
        ("\x1b]5;0;rgbi:1/1/1\x07", 0, theme.clone()),
        ("\x1b]5;0;CIEXYZ:1/1/1\x07", 0, theme.clone()),
        ("\x1b]5;0;red\x07", 0, theme.clone()),
        ("\x1b]5;0;#12\x07", 0, theme.clone()),
        ("\x1b]5;0;rgb:1/2\x07", 0, theme.clone()),
    ];
    for (set, n, want) in cases {
        let mut t = with(10, 2, set);
        assert_eq!(
            special(&mut t, *n),
            format!("\x1b]5;{n};{want}\x07"),
            "{set:?}"
        );
    }
    // Numbers past 4, and non-numbers, are ignored: no reply, no change.
    let mut t = with(10, 2, "\x1b]5;5;#111;x;#222;1000;#333\x07");
    for q in ["5", "x", "1000", "-1", ""] {
        t.advance(format!("\x1b]5;{q};?\x07").as_bytes());
        assert_eq!(replies(&mut t), "", "{q:?}");
    }
    for n in 0..5 {
        assert_eq!(special(&mut t, n), format!("\x1b]5;{n};{theme}\x07"));
    }
}

#[test]
fn osc5_query_mirrors_terminator_and_honours_policy() {
    for (st, want_st) in [("\x07", "\x07"), ("\x1b\\", "\x1b\\")] {
        let mut t = with(10, 2, &format!("\x1b]5;1;#123\x07\x1b]5;1;?{st}"));
        assert_eq!(
            replies(&mut t),
            format!("\x1b]5;1;rgb:1010/2020/3030{want_st}")
        );
    }
    let mut c = cfg();
    c.reports.color_query = false;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]5;1;?\x07\x1b]4;257;?\x07");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn osc4_past_the_palette_names_the_special_colours() {
    // ctlseqs OSC 5: "The special colors can also be set by adding the
    // maximum number of colors (e.g., 88 or 256) to these codes in an OSC 4
    // control"; XTGETTCAP reports Co=256. The reply keeps the OSC 4 form.
    let mut t = with(10, 2, "\x1b]4;256;#f00;260;#0f0\x07");
    t.advance(b"\x1b]4;256;?;260;?\x07");
    assert_eq!(
        replies(&mut t),
        "\x1b]4;256;rgb:f0f0/0000/0000\x07\x1b]4;260;rgb:0000/f0f0/0000\x07"
    );
    assert_eq!(special(&mut t, 0), "\x1b]5;0;rgb:f0f0/0000/0000\x07");
    // OSC 5 is visible through OSC 4 as well.
    t.advance(b"\x1b]5;3;#00f\x07\x1b]4;259;?\x07");
    assert_eq!(replies(&mut t), "\x1b]4;259;rgb:0000/0000/f0f0\x07");
    // 261 and beyond name nothing; the palette is untouched.
    let d = Terminal::new(cfg());
    t.advance(b"\x1b]4;261;#fff;999;#fff\x07\x1b]4;261;?\x07");
    assert_eq!(replies(&mut t), "");
    for i in 0..=255u8 {
        assert_eq!(t.palette_color(i), d.palette_color(i));
    }
}

#[test]
fn osc105_resets_listed_or_all_special_colours() {
    // ctlseqs OSC 105 ; c: reset special colour c; no parameter resets all.
    let theme = special(&mut Terminal::new(cfg()), 0)
        .trim_start_matches("\x1b]5;0;")
        .to_owned();
    let mut t = with(10, 2, "\x1b]5;0;#111;1;#222;2;#333\x07");
    t.advance(b"\x1b]105;0;9;x\x07");
    assert_eq!(special(&mut t, 0), format!("\x1b]5;0;{theme}"));
    assert_eq!(special(&mut t, 1), "\x1b]5;1;rgb:2020/2020/2020\x07");
    t.advance(b"\x1b]105\x1b\\");
    assert_eq!(special(&mut t, 1), format!("\x1b]5;1;{theme}"));
    assert_eq!(special(&mut t, 2), format!("\x1b]5;2;{theme}"));
    t.advance(b"\x1b]5;2;#333\x07\x1b]105;\x07");
    assert_eq!(special(&mut t, 2), format!("\x1b]5;2;{theme}"));
    // OSC 104 does not touch the special colours, OSC 105 not the palette.
    let mut t = with(10, 2, "\x1b]5;0;#111\x07\x1b]104\x07\x1b]4;1;#222\x07");
    assert_eq!(special(&mut t, 0), "\x1b]5;0;rgb:1010/1010/1010\x07");
    t.advance(b"\x1b]105\x07");
    assert_eq!(t.palette_color(1), rgb(0x20, 0x20, 0x20));
    // RIS restores everything.
    let mut t = with(10, 2, "\x1b]5;0;#111\x07\x1bc");
    assert_eq!(special(&mut t, 0), format!("\x1b]5;0;{theme}"));
}

#[test]
fn dynamic_colors_set_query_reset() {
    // xterm ctlseqs: OSC 10 fg, 11 bg, 12 cursor; 110/111/112 reset.
    let mut t = with(
        10,
        2,
        "\x1b]10;#102030\x07\x1b]11;rgb:4/5/6\x07\x1b]12;#abcdef\x07",
    );
    assert_eq!(t.foreground_color(), rgb(0x10, 0x20, 0x30));
    assert_eq!(t.background_color(), rgb(0x44, 0x55, 0x66));
    assert_eq!(t.cursor_color(), Some(rgb(0xab, 0xcd, 0xef)));
    t.advance(b"\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]12;?\x07");
    assert_eq!(
        replies(&mut t),
        "\x1b]10;rgb:1010/2020/3030\x07\x1b]11;rgb:4444/5555/6666\x1b\\\
         \x1b]12;rgb:abab/cdcd/efef\x07"
    );
    t.advance(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07");
    let d = Terminal::new(cfg());
    assert_eq!(t.foreground_color(), d.foreground_color());
    assert_eq!(t.background_color(), d.background_color());
    assert_eq!(t.cursor_color(), d.cursor_color());
}

#[test]
fn dynamic_colors_chain_to_next_number() {
    // xterm ctlseqs: "OSC 10 ; fg ; bg" sets 10 then 11.
    let mut t = with(10, 2, "\x1b]10;#111;#222;#333\x07");
    assert_eq!(t.foreground_color(), rgb(0x10, 0x10, 0x10));
    assert_eq!(t.background_color(), rgb(0x20, 0x20, 0x20));
    assert_eq!(t.cursor_color(), Some(rgb(0x30, 0x30, 0x30)));
    t.advance(b"\x1b]11;?;?\x07");
    assert_eq!(
        replies(&mut t),
        "\x1b]11;rgb:2020/2020/2020\x07\x1b]12;rgb:3030/3030/3030\x07"
    );
}

#[test]
fn cursor_color_query_falls_back_to_foreground() {
    let mut t = with(10, 2, "\x1b]10;#102030\x07\x1b]12;?\x07");
    assert_eq!(replies(&mut t), "\x1b]12;rgb:1010/2020/3030\x07");
}

#[test]
fn color_queries_off_by_policy_and_mirror() {
    let mut c = cfg();
    c.reports.color_query = false;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]4;1;?\x07\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07");
    assert_eq!(replies(&mut t), "");
    // Sets still apply.
    t.advance(b"\x1b]10;#fff\x07");
    assert_eq!(t.foreground_color(), rgb(0xf0, 0xf0, 0xf0));

    let mut c = cfg();
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]4;1;?\x07\x1b]10;?\x07");
    assert_eq!(replies(&mut t), "");
}

#[test]
fn color_query_8bit_after_s8c1t() {
    let mut c = cfg();
    c.c1 = crabitty_vt_core::config::C1Policy::Execute;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b G\x1b]10;?\x1b\\");
    assert_eq!(replies(&mut t), "\u{9d}10;rgb:e5e5/e5e5/e5e5\u{9c}");
}

#[test]
fn ris_restores_colors() {
    let mut t = with(10, 2, "\x1b]4;1;#123\x07\x1b]10;#456\x07\x1bc");
    let d = Terminal::new(cfg());
    assert_eq!(t.palette_color(1), d.palette_color(1));
    assert_eq!(t.foreground_color(), d.foreground_color());
    let _ = events(&mut t);
}

// ------------------------------------------------------------------ OSC 7

#[test]
fn osc7_accepts_file_uri() {
    for st in TERMS {
        let mut t = with(10, 2, &format!("\x1b]7;file://host/tmp/a%20b{st}"));
        let wd = t.working_directory().unwrap();
        assert_eq!(wd.host.as_deref(), Some("host"));
        assert_eq!(wd.path, "/tmp/a b");
        assert_eq!(events(&mut t), [Event::WorkingDirectoryChanged]);
    }
    // Empty host means local; scheme case-insensitive (RFC 3986 3.1);
    // UTF-8 percent-encoded path; query and fragment are not part of it.
    let t = with(10, 2, "\x1b]7;FILE:///h%C3%A9?q#f\x07");
    let wd = t.working_directory().unwrap();
    assert_eq!(wd.host, None);
    assert_eq!(wd.path, "/h\u{e9}");
}

#[test]
fn osc7_rejections() {
    let mut c = cfg();
    c.limits.cwd_max_bytes = 16;
    for uri in [
        "http://host/tmp",              // not file
        "file:/tmp",                    // no authority
        "file://host",                  // no path
        "/tmp",                         // no scheme
        "file://ho st/tmp",             // bad host byte
        "file://host/a%2",              // malformed escape
        "file://host/a%zz",             // malformed escape
        "file://host/%ff%fe",           // invalid UTF-8 after decoding
        "file://host/a%00b",            // control character
        "file://host/0123456789abcdef", // 17 bytes > cwd_max_bytes
    ] {
        let mut t = Terminal::new(c.clone());
        t.advance(format!("\x1b]7;{uri}\x07").as_bytes());
        assert_eq!(t.working_directory(), None, "{uri}");
        assert_eq!(events(&mut t), [], "{uri}");
    }
    // Exactly at the cap is accepted.
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]7;file://h/123456789abcdef\x07");
    assert_eq!(t.working_directory().unwrap().path, "/123456789abcdef");
}

#[test]
fn osc7_rejection_keeps_previous() {
    let t = with(10, 2, "\x1b]7;file:///a\x07\x1b]7;http://x/b\x07");
    assert_eq!(t.working_directory().unwrap().path, "/a");
}

// ------------------------------------------------------------------ OSC 8

fn link_at(t: &Terminal, row: u16, col: u16) -> Option<String> {
    let r = t.grid().active_row(row)?;
    let span = r
        .row()
        .hyperlink_spans()
        .iter()
        .find(|s| s.start <= col && col < s.end)
        .copied()?;
    Some(t.hyperlink_by_id(span.link)?.uri().to_owned())
}

#[test]
fn osc8_attaches_link_with_both_terminators() {
    for st in TERMS {
        let t = with(
            20,
            2,
            &format!("\x1b]8;;https://example.com/{st}ab\x1b]8;;{st}c"),
        );
        assert_eq!(line(&t, 0), "abc");
        assert_eq!(link_at(&t, 0, 0).as_deref(), Some("https://example.com/"));
        assert_eq!(link_at(&t, 0, 1).as_deref(), Some("https://example.com/"));
        assert_eq!(link_at(&t, 0, 2), None);
    }
}

#[test]
fn osc8_same_id_and_uri_interned_once() {
    // Spec "OSC 8": same explicit id plus same URI gives the same link;
    // without id every opening is a new link.
    let t = with(
        20,
        2,
        "\x1b]8;id=x;http://a/\x07a\x1b]8;;\x07 \x1b]8;id=x;http://a/\x07b\x1b]8;;\x07 \
         \x1b]8;;http://a/\x07c\x1b]8;;\x07 \x1b]8;;http://a/\x07d\x1b]8;;\x07",
    );
    let id = |col| {
        let r = t.grid().active_row(0).unwrap();
        r.row()
            .hyperlink_spans()
            .iter()
            .find(|s| s.start <= col && col < s.end)
            .map(|s| s.link)
    };
    assert_eq!(id(0), id(2));
    assert_ne!(id(4), id(6));
    assert_ne!(id(0), id(4));
    let l = t.hyperlink_by_id(id(0).unwrap()).unwrap();
    assert_eq!(l.id(), Some("x"));
}

#[test]
fn osc8_other_params_ignored() {
    let t = with(20, 2, "\x1b]8;foo=bar:id=k:z;mailto:a@b\x07x");
    assert_eq!(link_at(&t, 0, 0).as_deref(), Some("mailto:a@b"));
}

#[test]
fn osc8_rejections_print_plain() {
    let mut c = cfg();
    c.limits.hyperlink_uri_max_bytes = 32;
    c.limits.hyperlink_id_max_bytes = 4;
    let cases = [
        ("", "javascript:alert(1)"),                // scheme not allowed
        ("", "ftp://x/"),                           // scheme not allowed
        ("", "noscheme"),                           // no scheme
        ("", "1http://x/"),                         // scheme must start alpha
        ("", "http://x/ y"),                        // space byte
        ("", "http://x/\u{e9}"),                    // non-ASCII byte
        ("", "http://x/0123456789012345678901234"), // 33 bytes > 32
        ("id=12345", "http://x/"),                  // id 5 bytes > 4
    ];
    for (params, uri) in cases {
        let mut t = Terminal::new(c.clone());
        // An accepted link first, so rejection must also drop it.
        t.advance(b"\x1b]8;;http://ok/\x07");
        t.advance(format!("\x1b]8;{params};{uri}\x07z").as_bytes());
        assert_eq!(line(&t, 0), "z", "{uri}");
        assert_eq!(link_at(&t, 0, 0), None, "{uri}");
        assert_eq!(t.stats().hyperlinks_rejected, 1, "{uri}");
    }
    // At the caps exactly: accepted. Scheme compared case-insensitively.
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]8;id=1234;HTTP://x/01234567890123456789012\x07z");
    assert!(link_at(&t, 0, 0).is_some());
}

#[test]
fn osc8_custom_scheme_list() {
    let mut c = cfg();
    c.hyperlink_schemes = vec!["SSH".into()];
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]8;;ssh://h\x07a\x1b]8;;https://x\x07b");
    assert_eq!(link_at(&t, 0, 0).as_deref(), Some("ssh://h"));
    assert_eq!(link_at(&t, 0, 1), None);
}

#[test]
fn osc8_malformed_is_ignored() {
    // No URI field: not an OSC 8 at all; the pen keeps its link.
    let t = with(20, 2, "\x1b]8;;http://a/\x07\x1b]8\x07\x1b]8;id=1\x07x");
    assert_eq!(link_at(&t, 0, 0).as_deref(), Some("http://a/"));
}

#[test]
fn osc8_table_full_rejects_then_sweeps() {
    // Spec section 7: live hyperlinks capped; sweep, then reject.
    let mut c = cfg();
    c.limits.hyperlinks_max = 16;
    let mut t = Terminal::new(c);
    // 16 live links held by cells.
    for i in 0..16 {
        t.advance(format!("\x1b]8;;http://h/{i}\x07x\x1b]8;;\x07").as_bytes());
    }
    t.advance(b"\x1b]8;;http://h/new\x07y\x1b]8;;\x07");
    assert_eq!(t.stats().hyperlinks_rejected, 1);
    // Erase the screen: the links become unreferenced and get swept. The
    // sweep backoff (max/16 = 1 attempt) is spent first.
    t.advance(b"\x1b[2J\x1b[H");
    t.advance(b"\x1b]8;;http://h/a\x07a\x1b]8;;\x07");
    t.advance(b"\x1b]8;;http://h/b\x07b\x1b]8;;\x07");
    assert_eq!(link_at(&t, 0, 1).as_deref(), Some("http://h/b"));
}

#[test]
fn osc8_pen_and_saved_cursor_links_are_roots() {
    let mut c = cfg();
    c.limits.hyperlinks_max = 16;
    let mut t = Terminal::new(c);
    // Saved cursor holds link A (no cells refer to it).
    t.advance(b"\x1b]8;;http://saved/\x07\x1b7\x1b]8;;\x07");
    for i in 0..15 {
        t.advance(format!("\x1b]8;;http://h/{i}\x07\x1b]8;;\x07").as_bytes());
    }
    // Table full of unreferenced links except A; this intern sweeps.
    t.advance(b"\x1b]8;;http://n/\x07");
    // Restore the cursor: its link must still resolve.
    t.advance(b"\x1b8q");
    assert_eq!(link_at(&t, 0, 0).as_deref(), Some("http://saved/"));
}

// ------------------------------------------------------------------ notifications

#[test]
fn osc9_notification() {
    for st in TERMS {
        let mut t = with(10, 2, &format!("\x1b]9;hello; world{st}"));
        assert_eq!(
            events(&mut t),
            [Event::Notification {
                source: NotificationSource::Osc9,
                title: String::new(),
                body: "hello; world".into(),
                urgency: None,
            }]
        );
    }
}

#[test]
fn osc9_progress_is_not_a_notification() {
    // OSC 9;4 is the progress report (Phase 3, daily-driver spec 13; full
    // table in term_osc_phase3.rs), never a notification.
    let mut t = with(10, 2, "\x1b]9;4;1;50\x07\x1b]9;4\x07");
    assert_eq!(
        events(&mut t),
        [Event::Progress {
            state: crabitty_vt_core::event::ProgressState::Normal,
            percent: Some(50),
        }]
    );
}

#[test]
fn osc777_notification_and_caps() {
    let mut t = with(10, 2, "\x1b]777;notify;Title;Body; more\x1b\\");
    assert_eq!(
        events(&mut t),
        [Event::Notification {
            source: NotificationSource::Osc777,
            title: "Title".into(),
            body: "Body; more".into(),
            urgency: None,
        }]
    );
    let mut t = with(10, 2, "\x1b]777;other;a;b\x07\x1b]777;notify\x07");
    assert_eq!(
        events(&mut t),
        [Event::Notification {
            source: NotificationSource::Osc777,
            title: String::new(),
            body: String::new(),
            urgency: None,
        }]
    );
    let mut c = cfg();
    c.limits.notification_max_bytes = 16;
    let mut t = Terminal::new(c);
    t.advance("\x1b]777;notify;0123456789;abcdefghij\u{e9}\x07".as_bytes());
    t.advance("\x1b]9;0123456789abcde\u{e9}\u{85}\x07".as_bytes());
    let ev = events(&mut t);
    assert_eq!(
        ev[0],
        Event::Notification {
            source: NotificationSource::Osc777,
            title: "0123456789".into(),
            body: "abcdef".into(),
            urgency: None,
        }
    );
    assert_eq!(
        ev[1],
        Event::Notification {
            source: NotificationSource::Osc9,
            title: String::new(),
            body: "0123456789abcde".into(),
            urgency: None,
        }
    );
}

// ------------------------------------------------------------------ OSC 52

fn targets(c: bool, p: bool, s: bool, cut: u8) -> ClipboardTargets {
    ClipboardTargets {
        clipboard: c,
        primary: p,
        secondary: false,
        select: s,
        cut_buffers: cut,
    }
}

#[test]
fn osc52_write_decodes_base64() {
    for st in TERMS {
        let mut t = with(10, 2, &format!("\x1b]52;c;aGVsbG8={st}"));
        assert_eq!(
            events(&mut t),
            [Event::ClipboardWrite {
                targets: targets(true, false, false, 0),
                data: b"hello".to_vec(),
            }]
        );
    }
    // Unpadded, several targets, empty Pc means "s0".
    let mut t = with(10, 2, "\x1b]52;pc;aGk\x07\x1b]52;;YQ==\x07");
    assert_eq!(
        events(&mut t),
        [
            Event::ClipboardWrite {
                targets: targets(true, true, false, 0),
                data: b"hi".to_vec(),
            },
            Event::ClipboardWrite {
                targets: targets(false, false, true, 1),
                data: b"a".to_vec(),
            },
        ]
    );
}

#[test]
fn osc52_invalid_base64_clears() {
    // Spec "OSC 52": neither `?` nor valid base64 -> write with empty data.
    for pd in ["!!!!", "aGVsbG8", "a", "aGk=x", "aG k", "====", "aGk==="] {
        let mut t = with(10, 2, &format!("\x1b]52;c;{pd}\x07"));
        let ev = events(&mut t);
        // "aGVsbG8" is valid unpadded base64 ("hello"); everything else clears.
        if pd == "aGVsbG8" {
            assert_eq!(
                ev,
                [Event::ClipboardWrite {
                    targets: targets(true, false, false, 0),
                    data: b"hello".to_vec()
                }]
            );
        } else {
            assert_eq!(
                ev,
                [Event::ClipboardWrite {
                    targets: targets(true, false, false, 0),
                    data: vec![]
                }],
                "{pd}"
            );
        }
    }
}

#[test]
fn osc52_malformed_and_deny_write() {
    // No Pd field, or a Pc with no known target: ignored.
    let mut t = with(10, 2, "\x1b]52;c\x07\x1b]52;xyz;YQ==\x07");
    assert_eq!(events(&mut t), []);
    let mut c = cfg();
    c.clipboard.write = ClipboardAccess::Deny;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]52;c;YQ==\x07");
    assert_eq!(events(&mut t), []);
}

#[test]
fn osc52_read_request_and_answer_with_terminator() {
    for (st, want_st) in [("\x07", "\x07"), ("\x1b\\", "\x1b\\")] {
        let mut t = with(10, 2, &format!("\x1b]52;c;?{st}"));
        let ev = events(&mut t);
        let [Event::ClipboardReadRequest { id, targets: tg }] = ev.as_slice() else {
            panic!("{ev:?}");
        };
        assert_eq!(*tg, targets(true, false, false, 0));
        assert_eq!(replies(&mut t), "", "only the answer replies");
        assert!(t.answer_clipboard_read(*id, Some(b"hello")));
        assert_eq!(replies(&mut t), format!("\x1b]52;c;aGVsbG8={want_st}"));
        // Answered once only.
        assert!(!t.answer_clipboard_read(*id, Some(b"x")));
    }
}

#[test]
fn osc52_answer_refused_or_unknown() {
    let mut t = with(10, 2, "\x1b]52;ps0;?\x07");
    let Some(Event::ClipboardReadRequest { id, .. }) = t.pop_event() else {
        panic!()
    };
    assert!(!t.answer_clipboard_read(ClipboardRequestId(999), Some(b"x")));
    assert!(!t.answer_clipboard_read(id, None));
    assert_eq!(replies(&mut t), "");
    // The refused request is gone.
    assert!(!t.answer_clipboard_read(id, Some(b"x")));
}

#[test]
fn osc52_answer_pc_canonical_and_empty_data() {
    let mut t = with(10, 2, "\x1b]52;7sqpc0;?\x07");
    let Some(Event::ClipboardReadRequest { id, .. }) = t.pop_event() else {
        panic!()
    };
    assert!(t.answer_clipboard_read(id, Some(b"")));
    assert_eq!(replies(&mut t), "\x1b]52;cpqs07;\x07");
}

#[test]
fn osc52_at_most_four_outstanding_reads() {
    let mut t = Terminal::new(cfg());
    for _ in 0..6 {
        t.advance(b"\x1b]52;c;?\x07");
    }
    let ids: Vec<_> = events(&mut t)
        .into_iter()
        .filter_map(|e| match e {
            Event::ClipboardReadRequest { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 4);
    // Answering one frees a slot.
    assert!(t.answer_clipboard_read(ids[0], Some(b"a")));
    t.advance(b"\x1b]52;c;?\x07");
    assert_eq!(events(&mut t).len(), 1);
}

#[test]
fn osc52_read_denied_silently() {
    let mut c = cfg();
    c.clipboard.read = ClipboardAccess::Deny;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]52;c;?\x07");
    assert_eq!(events(&mut t), []);
    assert_eq!(replies(&mut t), "");
    // Allow behaves like Ask for the engine: an event, the embedder answers.
    let mut c = cfg();
    c.clipboard.read = ClipboardAccess::Allow;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]52;c;?\x07");
    assert_eq!(events(&mut t).len(), 1);
}

#[test]
fn osc52_answer_respects_reply_cap_and_mirror() {
    let mut c = cfg();
    c.limits.replies_max_bytes = 256;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]52;c;?\x07");
    let Some(Event::ClipboardReadRequest { id, .. }) = t.pop_event() else {
        panic!()
    };
    assert!(!t.answer_clipboard_read(id, Some(&[b'x'; 1000])));
    assert_eq!(replies(&mut t), "");
    assert_eq!(t.stats().replies_dropped, 1);

    let mut c = cfg();
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]52;c;?\x07");
    let Some(Event::ClipboardReadRequest { id, .. }) = t.pop_event() else {
        panic!()
    };
    assert!(!t.answer_clipboard_read(id, Some(b"x")));
    assert_eq!(replies(&mut t), "");
}

#[test]
fn osc52_read_not_registered_when_event_dropped() {
    let mut c = cfg();
    c.limits.events_max = 16;
    let mut t = Terminal::new(c);
    for i in 0..16 {
        t.advance(format!("\x1b]9;n{i}\x07").as_bytes());
    }
    t.advance(b"\x1b]52;c;?\x07");
    let _ = events(&mut t);
    // All four slots must still be free.
    for _ in 0..4 {
        t.advance(b"\x1b]52;c;?\x07");
    }
    assert_eq!(events(&mut t).len(), 4);
}

#[test]
fn osc52_large_write_within_osc_cap() {
    let data = vec![b'A'; 3000];
    let mut b64 = String::new();
    // "AAAA" decodes to 3 bytes 0x00.
    for _ in 0..1000 {
        b64.push_str("AAAA");
    }
    let mut t = with(10, 2, &format!("\x1b]52;c;{b64}\x07"));
    let Some(Event::ClipboardWrite { data: got, .. }) = t.pop_event() else {
        panic!()
    };
    assert_eq!(got.len(), data.len());
}

// ------------------------------------------------------------------ OSC 133

#[test]
fn osc133_marks_on_cursor_row_of_primary() {
    for st in TERMS {
        let mut t = with(
            20,
            4,
            &format!(
                "\x1b]133;A{st}$ \x1b]133;B{st}ls\r\n\x1b]133;C;x=1{st}out\r\n\x1b]133;D;-2{st}"
            ),
        );
        let ev = events(&mut t);
        let g = t.primary_grid();
        let want = [
            (PromptKind::PromptStart, 0u16, None),
            (PromptKind::CommandStart, 0, None),
            (PromptKind::OutputStart, 1, None),
            (PromptKind::CommandEnd, 2, Some(-2)),
        ];
        assert_eq!(ev.len(), 4);
        for (e, (kind, row, code)) in ev.iter().zip(want) {
            assert_eq!(
                *e,
                Event::PromptMark {
                    kind,
                    row: g.active_row_id(row),
                    exit_code: code,
                    signed: false,
                }
            );
        }
        let marks = g.active_row(0).unwrap().row().prompt_marks().to_vec();
        assert_eq!(marks.len(), 2);
        assert_eq!((marks[0].kind, marks[0].col), (PromptKind::PromptStart, 0));
        assert_eq!((marks[1].kind, marks[1].col), (PromptKind::CommandStart, 2));
        let d = g.active_row(2).unwrap().row().prompt_marks().to_vec();
        assert_eq!(d[0].exit_code, Some(-2));
    }
}

#[test]
fn osc133_bad_exit_code_and_unknown_kind() {
    let mut t = with(
        10,
        2,
        "\x1b]133;D;abc\x07\x1b]133;D;99999999999\x07\x1b]133;Z\x07\x1b]133\x07",
    );
    let ev = events(&mut t);
    assert_eq!(ev.len(), 2);
    for e in ev {
        assert!(matches!(
            e,
            Event::PromptMark {
                kind: PromptKind::CommandEnd,
                exit_code: None,
                ..
            }
        ));
    }
}

#[test]
fn osc133_ignored_on_alternate_screen() {
    let mut t = Terminal::new(cfg());
    t.advance(b"\x1b[?1049h");
    if t.active_screen() == crabitty_vt_core::Screen::Alternate {
        let _ = events(&mut t);
        t.advance(b"\x1b]133;A\x07");
        assert!(
            !events(&mut t)
                .iter()
                .any(|e| matches!(e, Event::PromptMark { .. }))
        );
    }
}

// ------------------------------------------------------------------ misc

#[test]
fn unknown_and_malformed_osc_ignored() {
    let mut t = with(
        10,
        2,
        "\x1b]999;x\x07\x1b]x;y\x07\x1b];\x07\x1b]\x07\x1b]5;1;#fff\x07z",
    );
    assert_eq!(line(&t, 0), "z");
    assert_eq!(events(&mut t), []);
    assert_eq!(replies(&mut t), "");
}

#[test]
fn osc_does_not_move_cursor_or_print() {
    let t = with(
        20,
        2,
        "ab\x1b]2;t\x07\x1b]4;1;?\x07\x1b]7;file:///x\x07\x1b]133;A\x07\x1b]52;c;?\x07cd",
    );
    assert_eq!(line(&t, 0), "abcd");
    assert_eq!(cur(&t), (0, 4, false));
}

// --------------------------------------------------------- OSC 6133 (jobs)

/// `OSC 6133 ; payload` passes the payload on raw (background-tasks spec
/// 7.1), with both terminators, coalesced to the latest per drain; the
/// engine prints nothing and does not interpret it.
#[test]
fn osc6133_passes_the_job_report_on_raw() {
    for st in TERMS {
        let mut t = Terminal::new(cfg());
        t.advance(format!("a\x1b]6133;jobs;tok;1:r:sleep%20100{st}b").as_bytes());
        assert_eq!(
            events(&mut t),
            [Event::ShellJobs(b"jobs;tok;1:r:sleep%20100".to_vec())]
        );
        assert_eq!(line(&t, 0), "ab");
        // Two reports before a drain: the latest wins, one event.
        t.advance(format!("\x1b]6133;one{st}\x1b]6133;two{st}").as_bytes());
        assert_eq!(events(&mut t), [Event::ShellJobs(b"two".to_vec())]);
        // An empty payload is passed on too (the core refuses it).
        t.advance(format!("\x1b]6133;{st}").as_bytes());
        assert_eq!(events(&mut t), [Event::ShellJobs(Vec::new())]);
    }
}

/// Too long, on the alternate screen, or without a payload: ignored.
#[test]
fn osc6133_refused_when_too_long_or_on_the_alternate_screen() {
    use crabitty_vt_core::event::JOBS_REPORT_MAX;
    let mut t = Terminal::new(cfg());
    let at_cap = "x".repeat(JOBS_REPORT_MAX);
    t.advance(format!("\x1b]6133;{at_cap}\x07").as_bytes());
    assert_eq!(events(&mut t).len(), 1, "exactly the cap is accepted");
    let over = "x".repeat(JOBS_REPORT_MAX + 1);
    t.advance(format!("\x1b]6133;{over}\x07").as_bytes());
    assert!(events(&mut t).is_empty());
    t.advance(b"\x1b]6133\x07");
    assert!(events(&mut t).is_empty());
    t.advance(b"\x1b[?1049h");
    let _ = events(&mut t);
    t.advance(b"\x1b]6133;jobs;tok;\x07");
    assert!(events(&mut t).is_empty(), "alternate screen");
    t.advance(b"\x1b[?1049l");
    let _ = events(&mut t);
    t.advance(b"\x1b]6133;jobs;tok;\x07");
    assert_eq!(events(&mut t), [Event::ShellJobs(b"jobs;tok;".to_vec())]);
}
