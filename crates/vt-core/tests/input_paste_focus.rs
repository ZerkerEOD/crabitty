//! Focus reports (xterm ctlseqs "FocusIn/FocusOut", mode 1004) and paste
//! (ctlseqs "Bracketed Paste Mode", mode 2004; spec vt-core section 9:
//! C0 other than HT, CR and LF, plus DEL and C1, are removed; without 2004
//! LF becomes CR).

use crabitty_vt_core::input::{InputModes, encode_focus, encode_paste};

fn bracketed() -> InputModes {
    InputModes {
        bracketed_paste: true,
        ..InputModes::default()
    }
}

fn paste(text: &str, m: &InputModes) -> Vec<u8> {
    let mut out = Vec::new();
    encode_paste(text, m, &mut out);
    out
}

#[test]
fn focus_reports() {
    let mut out = Vec::new();
    assert!(!encode_focus(true, &InputModes::default(), &mut out));
    assert!(!encode_focus(false, &InputModes::default(), &mut out));
    assert!(out.is_empty());
    let m = InputModes {
        focus_reporting: true,
        ..InputModes::default()
    };
    assert!(encode_focus(true, &m, &mut out));
    assert_eq!(out, b"\x1b[I");
    out.clear();
    assert!(encode_focus(false, &m, &mut out));
    assert_eq!(out, b"\x1b[O");
}

#[test]
fn bracketed_wraps() {
    assert_eq!(paste("hello", &bracketed()), b"\x1b[200~hello\x1b[201~");
    assert_eq!(
        paste("a\tb\r\nc\nd", &bracketed()),
        b"\x1b[200~a\tb\r\nc\nd\x1b[201~"
    );
    assert_eq!(
        paste("ünï ✓ 😀", &bracketed()),
        "\x1b[200~ünï ✓ 😀\x1b[201~".as_bytes()
    );
    // Nothing to paste: nothing is sent.
    assert_eq!(paste("", &bracketed()), b"");
    // Everything filtered: the program still sees an (empty) paste.
    assert_eq!(paste("\x1b\x07", &bracketed()), b"\x1b[200~\x1b[201~");
}

#[test]
fn unbracketed_policy() {
    let m = InputModes::default();
    assert_eq!(paste("ls\n", &m), b"ls\r");
    // CR LF is one line end, not two.
    assert_eq!(paste("a\r\nb\rc\nd\n\n", &m), b"a\rb\rc\rd\r\r");
    assert_eq!(paste("tab\there", &m), b"tab\there");
    assert_eq!(paste("x\x1b[31my", &m), b"x[31my");
    assert_eq!(paste("", &m), b"");
}

/// The injection test: a paste must not be able to end the bracket early or
/// smuggle any control sequence through.
#[test]
fn paste_cannot_break_out_of_the_bracket() {
    let attacks = [
        "\x1b[201~rm -rf /\n",
        "a\x1b[201~\x1b[200~b",
        // C1 CSI (U+009B) followed by the end marker's parameters.
        "\u{9b}201~whoami\r",
        // 7-bit and C1 string controls, OSC, DCS, APC, ST.
        "\x1b]52;c;ZXZpbA==\x07\u{9d}0;t\u{9c}\x1bP+q\x1b\\\u{90}x\u{9c}\x1b_y\x1b\\",
        // Control characters that act on a line editor.
        "\x03\x04\x15\x17\x1a\x7f\x08\x00\x18\x1b",
        // Every C0, DEL and C1 code point.
        &(0u32..0xa0).filter_map(char::from_u32).collect::<String>(),
    ];
    for text in attacks {
        let out = paste(text, &bracketed());
        assert!(out.starts_with(b"\x1b[200~"));
        assert!(out.ends_with(b"\x1b[201~"));
        let body = &out[6..out.len() - 6];
        // No ESC, no other C0 except HT/CR/LF, no DEL, no UTF-8 C1 (C2 80..9F).
        for (i, &b) in body.iter().enumerate() {
            assert!(
                b >= 0x20 && b != 0x7f || matches!(b, b'\t' | b'\r' | b'\n'),
                "control byte {b:#x} in {:?}",
                body.escape_ascii().to_string()
            );
            if b == 0xc2 {
                assert!(!(0x80..=0x9f).contains(&body[i + 1]), "C1 in body");
            }
        }
        assert!(std::str::from_utf8(body).is_ok());
        // Exactly one end marker.
        let marker = b"\x1b[201~";
        let count = out.windows(marker.len()).filter(|w| w == marker).count();
        assert_eq!(count, 1, "{text:?}");
        // Unbracketed paste is filtered the same way.
        let plain = paste(text, &InputModes::default());
        assert!(!plain.contains(&0x1b));
        assert!(!plain.contains(&b'\n'));
    }
    assert_eq!(
        paste("\x1b[201~rm -rf /\n", &bracketed()),
        b"\x1b[200~[201~rm -rf /\n\x1b[201~"
    );
    assert_eq!(
        paste("\u{9b}201~x", &bracketed()),
        b"\x1b[200~201~x\x1b[201~"
    );
    // Non-control characters that look like controls survive (U+00A0, U+0085
    // is C1 and goes, U+2028 stays).
    assert_eq!(
        paste("\u{a0}\u{85}\u{2028}", &bracketed()),
        "\x1b[200~\u{a0}\u{2028}\x1b[201~".as_bytes()
    );
}

#[test]
fn paste_appends() {
    let mut out = b"prefix".to_vec();
    encode_paste("x", &InputModes::default(), &mut out);
    assert_eq!(out, b"prefixx");
}
