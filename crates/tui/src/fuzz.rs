//! Fuzz target bodies (docs/specs/remote-sessions.md 23.4), shared by
//! the cargo-fuzz binaries in `fuzz/` and the crate's stable replay
//! test over `fuzz/seeds/` and `fuzz/regressions/`. Each body must never
//! panic on any input. Owner: WP-TUIR.
//!
//! [`check_output`] is the no-pass-through oracle (threat model 9 item 6):
//! it accepts only the vocabulary the encoder emits, and the `compose`
//! target and the crate's property tests run every frame through it.

use std::time::{Duration, Instant};

use crabitty_vt_core::{Config, Size, Terminal};

use crate::caps::{ColorDepth, OuterCaps};
use crate::input::{MAX_PASTE_EVENT_BYTES, OuterInput, PrefixMachine, PrefixOutcome};
use crate::{
    CellRect, Compositor, CursorSpot, PaneId, PaneView, StatusLine, StatusSegment, TuiScene,
};

/// Outer-terminal input: keys, mouse, paste, focus, probe replies.
pub fn outer_input(data: &[u8]) {
    let now = Instant::now();
    let mut d = crate::InputDecoder::default();
    let mut m = PrefixMachine::default();
    // Feed in two pieces at a data-chosen split, then let the timeout fire.
    let cut = data.first().map_or(0, |&b| usize::from(b)).min(data.len());
    let mut evs = d.feed(&data[..cut], now);
    evs.extend(d.feed(&data[cut..], now + Duration::from_millis(1)));
    evs.extend(d.timeout(now + Duration::from_millis(100)));
    for e in evs {
        match e {
            OuterInput::Paste(p) => assert!(p.len() <= 3 * MAX_PASTE_EVENT_BYTES),
            OuterInput::Key(k) => {
                assert!(k.text.chars().all(|c| !c.is_control()));
                if let PrefixOutcome::Action(a) = m.key(k) {
                    assert!(!a.is_empty());
                }
            }
            _ => {}
        }
    }
    let mut p = crate::Probe::new(now);
    let _ = p.request_bytes();
    let _ = p.feed(&data[..cut], now);
    let st = p.feed(&data[cut..], now);
    let _ = p.poll(now + Duration::from_millis(600));
    let rest = p.take_unconsumed();
    assert!(rest.len() <= crate::probe::MAX_UNCONSUMED_BYTES);
    if let crate::ProbeState::Done(c) = st
        && let Some(v) = c.version
    {
        assert!(v.bytes().all(|b| (0x20..0x7f).contains(&b)));
    }
}

/// Program output into a pane, composed for the outer terminal: the frames
/// must hold only the encoder's own vocabulary.
pub fn compose(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let half = rest.len() / 2;
    let caps = caps_for(sel);
    let mut a = Terminal::new(Config {
        size: Size::new(30, 8),
        ..Config::default()
    });
    let mut b = Terminal::new(Config {
        size: Size::new(9, 8),
        ..Config::default()
    });
    a.advance(&rest[..half]);
    b.advance(&rest[half..]);
    let title = String::from_utf8_lossy(&rest[..rest.len().min(40)]).into_owned();
    let mut comp = Compositor::default();
    let mut out = Vec::new();
    for round in 0..2u16 {
        let scene = scene_for(&a, &b, &title, sel, round);
        out.clear();
        comp.frame(&scene, &caps, &mut out);
        if let Err(e) = check_output(&out, caps.kitty_graphics, false) {
            panic!("frame {round} leaks: {e}");
        }
        a.advance(&rest[half..]);
        b.advance(&rest[..half]);
    }
}

fn caps_for(sel: u8) -> OuterCaps {
    OuterCaps {
        color: match sel % 3 {
            0 => ColorDepth::Ansi16,
            1 => ColorDepth::Indexed256,
            _ => ColorDepth::TrueColor,
        },
        styled_underline: sel & 4 != 0,
        sync_output: sel & 8 != 0,
        hyperlinks: sel & 16 != 0,
        kitty_graphics: sel & 32 != 0,
        ..OuterCaps::default()
    }
}

fn scene_for<'a>(
    a: &'a Terminal,
    b: &'a Terminal,
    title: &str,
    sel: u8,
    round: u16,
) -> TuiScene<'a> {
    let seg = |t: &str, h: bool| StatusSegment {
        text: t.to_owned(),
        highlight: h,
        col: None,
    };
    TuiScene {
        size: (44, 10),
        session_area: CellRect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 9,
        },
        panes: vec![
            PaneView {
                pane: PaneId(1),
                rect: CellRect {
                    x: 0,
                    y: 0,
                    cols: 30,
                    rows: 8,
                },
                origin: (0, 0),
                terminal: a,
                scroll: usize::from(round),
                focused: true,
                selection: (sel & 64 != 0).then_some((1, 2, 3, 4)),
                placeholders: sel & 128 != 0,
            },
            PaneView {
                pane: PaneId(2),
                rect: CellRect {
                    x: 31,
                    y: 0,
                    cols: 9,
                    rows: 8,
                },
                origin: (0, 0),
                terminal: b,
                scroll: 0,
                focused: false,
                selection: None,
                placeholders: true,
            },
        ],
        status: StatusLine {
            row: Some(9),
            left: vec![seg(title, false)],
            middle: vec![seg("1:sh", true), seg(title, false)],
            right: vec![seg(title, round == 1)],
            banner: None,
            separator: String::new(),
        },
        tray: None,
        letterbox: vec![CellRect {
            x: 40,
            y: 0,
            cols: 4,
            rows: 9,
        }],
        cursor: Some(CursorSpot {
            col: 3,
            row: 2,
            visible: true,
        }),
    }
}

/// Checks bytes written to the outer terminal against the encoder's
/// vocabulary (see [`crate::encode`]): valid UTF-8; no control character
/// but `ESC` (and `BEL` with `allow_metadata`); every `ESC` starts a `CUP`,
/// `SGR`, `ED 2`, a known mode set or reset, a Kitty keyboard push or pop,
/// an `OSC 8` with a printable URI (with `allow_metadata` also `OSC 2`,
/// `52`, `9`, `99`, `777` with printable bodies), or (with
/// `allow_graphics`) a Kitty graphics command made of keys and base64.
///
/// # Errors
/// A description of the first byte sequence outside that vocabulary.
pub fn check_output(out: &[u8], allow_graphics: bool, allow_metadata: bool) -> Result<(), String> {
    let s = std::str::from_utf8(out).map_err(|e| format!("not UTF-8: {e}"))?;
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == 0x07 && allow_metadata {
            i += 1;
            continue;
        }
        if c != 0x1b {
            if c < 0x20 || c == 0x7f {
                return Err(format!("control byte {c:#04x} at {i}"));
            }
            // Multi-byte characters: reject C1 controls U+0080..U+009F.
            let ch = s[i..].chars().next().unwrap_or('\0');
            if ch.is_control() {
                return Err(format!("control character {ch:?} at {i}"));
            }
            i += ch.len_utf8();
            continue;
        }
        let kind = *b.get(i + 1).ok_or("trailing ESC")?;
        match kind {
            b'[' => {
                let mut j = i + 2;
                while j < b.len() && matches!(b[j], b'0'..=b'9' | b';' | b':' | b'?' | b'<' | b'>')
                {
                    j += 1;
                }
                let fin = *b.get(j).ok_or("unterminated CSI")?;
                let params = &s[i + 2..j];
                let ok = match fin {
                    b'H' => {
                        params.split(';').count() <= 2 && !params.contains(['?', '<', '>', ':'])
                    }
                    b'm' => !params.contains(['?', '<', '>']),
                    b'J' => params == "2",
                    b'h' | b'l' => params.strip_prefix('?').is_some_and(|m| {
                        matches!(
                            m,
                            "1049"
                                | "7"
                                | "25"
                                | "1000"
                                | "1002"
                                | "1003"
                                | "1006"
                                | "2004"
                                | "1004"
                                | "2026"
                                | "2027"
                        )
                    }),
                    b'u' => {
                        params == "<"
                            || params
                                .strip_prefix('>')
                                .is_some_and(|f| f.parse::<u8>().is_ok())
                    }
                    _ => false,
                };
                if !ok {
                    return Err(format!("CSI {params:?} {:?} at {i}", char::from(fin)));
                }
                i = j + 1;
            }
            b']' => {
                let end = s[i..].find("\x1b\\").ok_or("unterminated OSC")? + i;
                let body = &s[i + 2..end];
                if body.chars().any(char::is_control) {
                    return Err(format!("control in OSC at {i}"));
                }
                let ok = if let Some(uri) = body.strip_prefix("8;;") {
                    uri.bytes().all(|c| (0x21..0x7f).contains(&c))
                } else {
                    allow_metadata
                        && ["2;", "52;c;", "9;", "99;", "777;notify;"]
                            .iter()
                            .any(|p| body.starts_with(p))
                };
                if !ok {
                    return Err(format!("OSC {:?} at {i}", &body[..body.len().min(20)]));
                }
                i = end + 2;
            }
            b'_' if allow_graphics => {
                let end = s[i..].find("\x1b\\").ok_or("unterminated APC")? + i;
                let body = &s[i + 2..end];
                let g = body.strip_prefix('G').ok_or("APC not graphics")?;
                let (keys, payload) = g.split_once(';').unwrap_or((g, ""));
                let keys_ok = keys.split(',').all(|kv| {
                    kv.split_once('=').is_some_and(|(k, v)| {
                        k.len() == 1
                            && k.bytes().all(|c| c.is_ascii_alphabetic())
                            && !v.is_empty()
                            && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    })
                });
                let payload_ok = payload
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=');
                if !keys_ok || !payload_ok {
                    return Err(format!(
                        "graphics command {:?} at {i}",
                        &body[..body.len().min(40)]
                    ));
                }
                i = end + 2;
            }
            _ => return Err(format!("ESC {:?} at {i}", char::from(kind))),
        }
    }
    Ok(())
}
