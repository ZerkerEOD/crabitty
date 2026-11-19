//! Device control strings (WP-osc): DECRQSS and XTGETTCAP, spec section 4.

mod term_support;

use crabitty_vt_core::config::{C1Policy, EngineRole, Identity};
use crabitty_vt_core::{Config, Size, Terminal};
use term_support::*;

fn cfg() -> Config {
    Config {
        size: Size::new(80, 24),
        ..Config::default()
    }
}

fn ask(t: &mut Terminal, req: &str) -> String {
    t.advance(req.as_bytes());
    replies(t)
}

#[test]
fn decrqss_table() {
    // VT510 DECRQSS / xterm ctlseqs: valid -> DCS 1 $ r Pt ST, where Pt is
    // the control function that restores the setting.
    let mut t = Terminal::new(cfg());
    let cases = [
        ("m", "\x1bP1$r0m\x1b\\"),
        ("r", "\x1bP1$r1;24r\x1b\\"),
        ("s", "\x1bP1$r1;80s\x1b\\"),
        (" q", "\x1bP1$r2 q\x1b\\"),
        ("\"q", "\x1bP1$r0\"q\x1b\\"),
        ("\"p", "\x1bP1$r65;1\"p\x1b\\"),
    ];
    for (pt, want) in cases {
        assert_eq!(ask(&mut t, &format!("\x1bP$q{pt}\x1b\\")), want, "{pt:?}");
    }
}

#[test]
fn decrqss_invalid_requests() {
    // xterm ctlseqs: an invalid request gets DCS 0 $ r ST.
    let mut t = Terminal::new(cfg());
    for pt in ["", "x", "mm", "q", "$}", " m", "\"r", "1m"] {
        assert_eq!(
            ask(&mut t, &format!("\x1bP$q{pt}\x1b\\")),
            "\x1bP0$r\x1b\\",
            "{pt:?}"
        );
    }
}

#[test]
fn decrqss_mirror_and_aborted() {
    let mut c = cfg();
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    assert_eq!(ask(&mut t, "\x1bP$qm\x1b\\"), "");
    // CAN aborts the string: no reply (ECMA-48 8.3.6; DEC parser).
    let mut t = Terminal::new(cfg());
    assert_eq!(ask(&mut t, "\x1bP$qm\x18"), "");
    // An ESC that is not ST aborts too, then the following text prints.
    assert_eq!(ask(&mut t, "\x1bP$qm\x1b[0mX"), "");
    assert_eq!(line(&t, 0), "X");
}

#[test]
fn dcs_over_cap_produces_no_reply() {
    // Spec section 7: DECRQSS/XTGETTCAP data over dcs_max_bytes -> ignored.
    let mut c = cfg();
    c.limits.dcs_max_bytes = 64;
    let mut t = Terminal::new(c);
    let long = "m".repeat(100);
    assert_eq!(ask(&mut t, &format!("\x1bP$q{long}\x1b\\")), "");
    let names = "544E;".repeat(20);
    assert_eq!(ask(&mut t, &format!("\x1bP+q{names}\x1b\\")), "");
    // The terminal still works afterwards.
    assert_eq!(ask(&mut t, "\x1bP$qm\x1b\\"), "\x1bP1$r0m\x1b\\");
}

#[test]
fn decrqss_8bit_after_s8c1t() {
    let mut c = cfg();
    c.c1 = C1Policy::Execute;
    let mut t = Terminal::new(c);
    assert_eq!(
        ask(&mut t, "\x1b G\x1bP$q\"p\x1b\\"),
        "\u{90}1$r65;0\"p\u{9c}"
    );
}

#[test]
fn unknown_dcs_ignored() {
    let mut t = Terminal::new(cfg());
    assert_eq!(
        ask(&mut t, "\x1bPqabc\x1b\\\x1bP1;2|x\x1b\\\x1bP?$qm\x1b\\Z"),
        ""
    );
    assert_eq!(line(&t, 0), "Z");
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02X}")).collect()
}

#[test]
fn xtgettcap_known_names() {
    // xterm ctlseqs XTGETTCAP: names and values hex-encoded,
    // DCS 1 + r name=value ST per name.
    let mut c = cfg();
    c.identity = Identity {
        terminal_name: "my-term".into(),
        ..Identity::default()
    };
    let mut t = Terminal::new(c);
    for (name, value) in [
        ("TN", "my-term"),
        ("name", "my-term"),
        ("Co", "256"),
        ("colors", "256"),
        ("RGB", "8"),
    ] {
        assert_eq!(
            ask(&mut t, &format!("\x1bP+q{}\x1b\\", hex(name))),
            format!("\x1bP1+r{}={}\x1b\\", hex(name), hex(value)),
            "{name}"
        );
    }
    // Lower-case hex in the request is accepted; the reply uses upper case.
    assert_eq!(
        ask(&mut t, "\x1bP+q436f\x1b\\"),
        format!("\x1bP1+r436F={}\x1b\\", hex("256"))
    );
}

#[test]
fn xtgettcap_several_names_stop_at_invalid() {
    let mut t = Terminal::new(cfg());
    let req = format!("\x1bP+q{};{};{}\x1b\\", hex("Co"), hex("kbs"), hex("RGB"));
    assert_eq!(
        ask(&mut t, &req),
        format!("\x1bP1+r{}={}\x1b\\\x1bP0+r\x1b\\", hex("Co"), hex("256"))
    );
}

#[test]
fn xtgettcap_invalid_requests() {
    // Unknown capability, empty TN, malformed hex: DCS 0 + r ST.
    let mut t = Terminal::new(cfg());
    for pt in [
        hex("kbs"),
        hex("TN"),
        String::new(),
        "5".into(),
        "ZZ".into(),
        "544".into(),
    ] {
        assert_eq!(
            ask(&mut t, &format!("\x1bP+q{pt}\x1b\\")),
            "\x1bP0+r\x1b\\",
            "{pt:?}"
        );
    }
}

#[test]
fn xtgettcap_mirror_silent() {
    let mut c = cfg();
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    assert_eq!(ask(&mut t, &format!("\x1bP+q{}\x1b\\", hex("Co"))), "");
}

#[test]
fn dcs_replies_respect_cap() {
    let mut c = cfg();
    c.limits.replies_max_bytes = 256;
    let mut t = Terminal::new(c);
    for _ in 0..100 {
        t.advance(b"\x1bP$qr\x1b\\");
    }
    let r = replies(&mut t);
    let one = "\x1bP1$r1;24r\x1b\\".len();
    assert!(r.len() <= 256 && r.len().is_multiple_of(one));
    assert!(t.stats().replies_dropped > 0);
}

#[test]
fn dcs_split_across_chunks() {
    let mut t = Terminal::new(cfg());
    for b in b"\x1bP$q\"p\x1b\\" {
        t.advance(&[*b]);
    }
    assert_eq!(replies(&mut t), "\x1bP1$r65;1\"p\x1b\\");
}
