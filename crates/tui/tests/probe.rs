//! The start-up probe (spec 9.2; 26.3 TUIR): the request, replies from our
//! own engine and from scripted terminals, the timeout, environment and
//! overrides, and replies from a hostile outer terminal.

mod support;

use std::time::{Duration, Instant};

use crabitty_tui::caps::{
    CapsOverrides, ColorDepth, NotifyProtocol, OuterCaps, names_this_product,
};
use crabitty_tui::probe::{MAX_UNCONSUMED_BYTES, ProbeContext};
use crabitty_tui::{InputDecoder, OuterInput, Probe, ProbeState};
use crabitty_vt_core::{Config, Terminal};
use support::Rng;

fn done(s: ProbeState) -> OuterCaps {
    match s {
        ProbeState::Done(c) => c,
        ProbeState::Waiting => panic!("still waiting"),
    }
}

#[test]
fn request_golden() {
    let p = Probe::new(Instant::now());
    support::golden("probe_request", &p.request_bytes());
    // DA1 is the last query.
    assert!(p.request_bytes().ends_with(b"\x1b[c"));
}

#[test]
fn the_version_reply_of_this_product_is_recognised() {
    let name = crabitty_brand::BINARY_NAME;
    // What the window sets as its engine's identity: the program name,
    // then the version in parentheses.
    let t0 = Instant::now();
    let mut probe = Probe::new(t0);
    let mut cfg = Config::default();
    cfg.identity.xtversion = format!("{name}(1.2.3)");
    let mut term = Terminal::new(cfg);
    term.advance(&probe.request_bytes());
    let mut replies = Vec::new();
    term.take_replies(&mut replies);
    let caps = done(probe.feed(&replies, t0));
    assert!(
        caps.version.as_deref().is_some_and(names_this_product),
        "{caps:?}"
    );
    assert!(names_this_product(&format!("{name}()")));
    // Other terminals, and names that only begin or end like it.
    for other in [
        String::new(),
        name.to_owned(),
        format!("{name} 1.2.3"),
        format!("{name}-like(1.2.3)"),
        format!("x{name}(1.2.3)"),
        format!(" {name}(1.2.3)"),
        format!("{}(1.2.3)", name.to_ascii_uppercase()),
        "kitty(0.40.1)".to_owned(),
        "tmux 3.5a".to_owned(),
    ] {
        assert!(!names_this_product(&other), "{other:?}");
    }
}

#[test]
fn our_own_engine_as_the_outer_terminal() {
    let t0 = Instant::now();
    let mut probe = Probe::new(t0);
    let mut cfg = Config {
        cell_pixels: (9, 18),
        ..Config::default()
    };
    // The GUI sets its identity; the engine's default answers no XTVERSION.
    cfg.identity.xtversion = format!("{} 0.0.0", crabitty_brand::PRODUCT_NAME);
    let mut term = Terminal::new(cfg);
    term.advance(&probe.request_bytes());
    let mut replies = Vec::new();
    term.take_replies(&mut replies);
    assert!(!replies.is_empty());
    let caps = done(probe.feed(&replies, t0));
    // Our engine answers XTVERSION with the product name, which is on the
    // allow-list; it implements 2026, 2004, 1004 and 1006, the Kitty
    // keyboard protocol and the graphics query.
    assert!(
        caps.version.as_deref().is_some_and(|v| v
            .to_ascii_lowercase()
            .starts_with(&crabitty_brand::PRODUCT_NAME.to_ascii_lowercase())),
        "{caps:?}"
    );
    assert!(caps.sync_output && caps.bracketed_paste && caps.focus_events && caps.sgr_mouse);
    assert!(caps.kitty_keyboard, "{caps:?}");
    assert!(caps.styled_underline && caps.hyperlinks);
    assert_eq!(caps.cell_px, (9, 18));
    assert!(caps.osc52);
    assert!(probe.take_unconsumed().is_empty());
}

#[test]
fn scripted_kitty_reply_split_byte_by_byte() {
    let reply: &[u8] =
        b"\x1bP>|kitty(0.40.1)\x1b\\\x1b[>1;4000;29c\x1b[?1u\x1b[?2026;2$y\x1b[?2027;0$y\
\x1b[?2004;2$y\x1b[?1004;2$y\x1b[?1006;2$y\x1b_Gi=31;OK\x1b\\\x1bP1+r524742=382F382F38\x1b\\\
\x1bP0+r\x1b\\\x1b[6;20;10t\x1b[?62;22;52c";
    let t0 = Instant::now();
    let mut p = Probe::new(t0);
    let mut last = ProbeState::Waiting;
    for b in reply {
        assert_eq!(last, ProbeState::Waiting);
        last = p.feed(std::slice::from_ref(b), t0);
    }
    let c = done(last);
    assert_eq!(c.version.as_deref(), Some("kitty(0.40.1)"));
    assert_eq!(c.color, ColorDepth::TrueColor); // XTGETTCAP RGB
    assert!(c.kitty_keyboard && c.kitty_graphics && c.sync_output && c.styled_underline);
    assert!(!c.grapheme_clusters);
    assert_eq!(c.cell_px, (10, 20));
    assert_eq!(c.notify, NotifyProtocol::Osc99);
}

#[test]
fn timeout_gives_what_is_known_and_env_colours() {
    let t0 = Instant::now();
    let ctx = ProbeContext {
        colorterm: None,
        term: Some("xterm-256color".into()),
        overrides: CapsOverrides::default(),
    };
    let mut p = Probe::with_context(t0, ctx);
    assert_eq!(p.feed(b"\x1b[?2004;1$y", t0), ProbeState::Waiting);
    assert_eq!(p.poll(t0 + Duration::from_millis(499)), ProbeState::Waiting);
    let c = done(p.poll(t0 + Duration::from_millis(500)));
    assert_eq!(c.color, ColorDepth::Indexed256);
    assert!(c.bracketed_paste);
    assert!(!c.sync_output && !c.kitty_keyboard && !c.kitty_graphics && !c.hyperlinks);
    assert_eq!(p.deadline(), t0 + Duration::from_millis(500));

    let ctx = ProbeContext {
        colorterm: Some("24bit".into()),
        ..ProbeContext::default()
    };
    let mut p = Probe::with_context(t0, ctx);
    assert_eq!(done(p.feed(b"\x1b[?1;2c", t0)).color, ColorDepth::TrueColor);
}

#[test]
fn overrides_force_capabilities() {
    let t0 = Instant::now();
    let mut o = CapsOverrides::default();
    o.set("kitty_graphics", Some(true)).unwrap();
    o.set("truecolor", Some(false)).unwrap();
    o.set("osc52", Some(false)).unwrap();
    o.set("sync_output", Some(false)).unwrap();
    assert!(o.set("telepathy", Some(true)).is_err());
    let ctx = ProbeContext {
        colorterm: Some("truecolor".into()),
        term: None,
        overrides: o,
    };
    let mut p = Probe::with_context(t0, ctx);
    let c = done(p.feed(b"\x1b[?2026;1$y\x1b[?62c", t0));
    assert!(c.kitty_graphics && !c.osc52 && !c.sync_output);
    assert_eq!(c.color, ColorDepth::Indexed256);
}

#[test]
fn keys_typed_during_the_probe_are_kept_in_order() {
    let t0 = Instant::now();
    let mut p = Probe::new(t0);
    assert_eq!(p.feed(b"ab\x1b[?2026;2$y", t0), ProbeState::Waiting);
    let c = done(p.feed(b"\x1b[Ac\x1b[?62c\x1b[B", t0));
    assert!(c.sync_output);
    let rest = p.take_unconsumed();
    assert_eq!(rest, b"ab\x1b[Ac\x1b[B");
    let mut d = InputDecoder::default();
    let evs = d.feed(&rest, t0);
    assert_eq!(evs.len(), 5);
    assert!(evs.iter().all(|e| matches!(e, OuterInput::Key(_))));
    // After the probe, everything is input.
    p.feed(b"z", t0);
    assert_eq!(p.take_unconsumed(), b"z");
}

#[test]
fn hostile_replies_only_toggle_features() {
    let t0 = Instant::now();
    let base = |bytes: &[u8]| {
        let mut p = Probe::new(t0);
        p.feed(bytes, t0);
        let c = done(p.poll(t0 + Duration::from_secs(1)));
        (c, p.take_unconsumed())
    };
    // Control characters and escapes in XTVERSION are dropped; long ones
    // are capped.
    let (c, _) = base(b"\x1bP>|ev\x07il\x7f\x1b\\");
    assert_eq!(c.version.as_deref(), Some("evil"));
    // A reply cut by another escape is not a reply at all.
    let (c, _) = base(b"\x1bP>|evil\x07\x1b]2;pwned\x1b\\");
    assert_eq!(c.version, None);
    let mut long = b"\x1bP>|".to_vec();
    long.extend(std::iter::repeat_n(b'k', 3000));
    long.extend_from_slice(b"\x1b\\");
    let (c, _) = base(&long);
    assert_eq!(c.version.as_deref().map(str::len), Some(64));
    // Absurd numbers are ignored, not wrapped.
    let (c, _) = base(b"\x1b[6;99999999999;10t\x1b[6;0;10t\x1b[6;70000;5t");
    assert_eq!(c.cell_px, (0, 0));
    // A graphics reply for another id or an error does not enable graphics.
    let (c, _) = base(b"\x1b_Gi=7;OK\x1b\\\x1b_Gi=31;ENOTSUPPORTED:no\x1b\\");
    assert!(!c.kitty_graphics);
    // DECRQM "not recognised" and "permanently reset" are not support.
    let (c, _) = base(b"\x1b[?2026;0$y\x1b[?2004;4$y");
    assert!(!c.sync_output && !c.bracketed_paste);
    // A flood of garbage is capped.
    let mut r = Rng::new(7);
    let junk = r.bytes(100_000);
    let mut p = Probe::new(t0);
    for chunk in junk.chunks(997) {
        let _ = p.feed(chunk, t0);
    }
    let _ = p.poll(t0 + Duration::from_secs(1));
    assert!(p.take_unconsumed().len() <= MAX_UNCONSUMED_BYTES);
    // Random replies never panic and never produce a version with controls.
    for i in 0..500 {
        let mut p = Probe::new(t0);
        let mut bytes = Vec::new();
        for _ in 0..r.below(12) {
            let frag: &[u8] = r.pick(&[
                b"\x1bP>|".as_slice(),
                b"\x1b\\",
                b"\x1b[?",
                b"$y",
                b"\x1b_G",
                b"i=31;OK",
                b"\x1b[6;",
                b";",
                b"c",
                b"\x1bP1+r",
                b"\x1b",
            ]);
            bytes.extend_from_slice(frag);
            let n = r.below(6) as usize;
            bytes.extend(r.bytes(n));
        }
        let _ = p.feed(&bytes[..bytes.len() / 2], t0);
        let s = p.feed(&bytes[bytes.len() / 2..], t0);
        let c = match s {
            ProbeState::Done(c) => c,
            ProbeState::Waiting => done(p.poll(t0 + Duration::from_millis(500 + i))),
        };
        if let Some(v) = c.version {
            assert!(v.bytes().all(|b| (0x20..0x7f).contains(&b)));
        }
    }
}
