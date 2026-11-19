//! A real shell start-up, byte for byte: fish 4 with a starship prompt and a
//! fastfetch greeting, recorded in a private PTY with this engine answering
//! (package GLYPHS, owner report of a stray `[` at the top-left after the
//! shell started). User, host, paths and token are replaced by neutral
//! text; the control sequences are as recorded. Every query must be
//! consumed (nothing of it on screen, the parser back at ground) and
//! answered once.

mod term_support;

use crabitty_vt_core::config::Identity;
use crabitty_vt_core::{Config, Size, Terminal};
use term_support::*;

/// 80 x 24 with an XTVERSION answer, as the product configures it.
fn shell_term() -> Terminal {
    Terminal::new(Config {
        size: Size::new(80, 24),
        identity: Identity {
            xtversion: "test-term(1.0)".into(),
            ..Identity::default()
        },
        ..Config::default()
    })
}

/// fish 4's start-up queries in one write: kitty keyboard flags, XTVERSION,
/// the background colour (OSC 11 with ST), the alternate screen around two
/// XTGETTCAP requests (`indn`, `query-os-name`), and primary DA last.
const FISH_QUERIES: &[u8] = b"\x1b[?u\x1b[>0q\x1b]11;?\x1b\\\x1b[?1049h\
\x1bP+q696e646e\x1b\\\x1bP+q71756572792d6f732d6e616d65\x1b\\\x1b[?1049l\x1b[0c";

/// The greeting's first lines: colour 16 (black) text, box drawing in bold
/// white, a private-use icon in a 256-colour.
const GREETING: &[u8] = "\r\x1b[38;5;16m     ______    \r\n\x1b[m\x1b[m\r\n     \
\x1b[m\x1b[1m\x1b[37m\u{256D}\u{2500}\u{256E}\x1b[m\x1b[m  \x1b[m\x1b[m\r\n     \
\x1b[m\x1b[1m\x1b[37m\u{2502} \x1b[38;5;17m\u{EFC5}\x1b[37m  mem   \x1b[m\x1b[m  \
\x1b[m\x1b[38;5;17m 1 GiB\x1b[37m \u{2502}\x1b[m\r\n\r\n"
    .as_bytes();

/// The prompt: OSC 7 (BEL), the job report OSC 6133 (BEL), OSC 133 A (ST),
/// DECSCUSR, OSC 0 title, OSC 11 query, CPR and DA1 queries, bracketed
/// paste, colour-scheme reports (2031), kitty keyboard flags `CSI = 5 u`,
/// OSC 133 A with an option, then the two-sided prompt with OSC 133 B and
/// cursor moves.
const PROMPT: &[u8] = "\x1b]7;file://host/tmp/dir\x07\x1b]6133;jobs;TOKEN;\x07\
\x1b]133;A\x1b\\\x1b[2 q\x1b]0;/t/dir\x1b\\\x1b[m\x1b]11;?\x1b\\\x1b[6n\x1b[0c\
\x1b[?2004h\x1b[?2031h\x1b[=5u\x1b[K\x1b]133;A;click_events=1\x1b\\\x1b[J\
\x1b[1;30m          \x1b[0m\r\n\x1b[3;37m\u{25C4} 0s \x1b[1;93m\u{25CE}\x1b[0m \
\x1b]133;B\x1b\\\x1b[K\r\x1b[30C\x1b[3;34m\u{25A1} dir\x1b[0mon \
\x1b[1;34m\u{2601}\u{FE0F}  user@example.org\x1b[0m \x1b[2;3;37m 23:27\x1b[0m\
\r\x1b[30C\r\x1b[7C"
    .as_bytes();

#[test]
fn fish_start_up_queries_are_consumed_and_answered_once() {
    let mut t = shell_term();
    t.advance(FISH_QUERIES);
    assert!(t.at_ground());
    assert_eq!(
        screen(&t).replace('|', ""),
        "",
        "nothing of the queries is drawn"
    );
    assert_eq!(cur(&t), (0, 0, false));
    let r = replies(&mut t);
    // In order: kitty flags, XTVERSION (DCS > |), OSC 11, two XTGETTCAP
    // answers (unknown names: DCS 0 + r), DA1 last (fish waits for it).
    let kitty = r.find("\x1b[?0u").expect("kitty flags reply");
    let version = r.find("\x1bP>|").expect("XTVERSION reply");
    let bg = r.find("\x1b]11;rgb:").expect("OSC 11 reply");
    let tcap = r.find("\x1bP0+r\x1b\\").expect("XTGETTCAP reply");
    assert!(kitty < version && version < bg && bg < tcap, "{r:?}");
    assert_eq!(r.matches("\x1bP0+r\x1b\\").count(), 2, "{r:?}");
    assert!(
        r.ends_with("c") && r.matches("\x1b[?").count() == 2,
        "{r:?}"
    );
    // Every reply is a complete sequence: fed back to an engine (a shell
    // that echoes what it did not read), none of it is drawn.
    let mut echo = shell_term();
    echo.advance(r.as_bytes());
    assert!(echo.at_ground());
    assert_eq!(screen(&echo).replace('|', ""), "", "{r:?}");
}

#[test]
fn fish_start_up_draws_only_the_greeting_and_the_prompt() {
    let mut t = shell_term();
    t.advance(FISH_QUERIES);
    let _ = replies(&mut t);
    t.advance(GREETING);
    t.advance(PROMPT);
    assert!(t.at_ground());
    assert_eq!(line(&t, 0), "     ______");
    assert_eq!(line(&t, 1), "");
    assert_eq!(line(&t, 2), "     \u{256D}\u{2500}\u{256E}");
    assert_eq!(
        line(&t, 3),
        "     \u{2502} \u{EFC5}  mem      1 GiB \u{2502}"
    );
    assert_eq!(line(&t, 5), "");
    let prompt = line(&t, 6);
    assert!(
        prompt.starts_with("\u{25C4} 0s \u{25CE} "),
        "the prompt starts at column 0: {prompt:?}"
    );
    assert!(prompt.contains("user@example.org"), "{prompt:?}");
    assert!(!prompt.contains('['), "{prompt:?}");
    // Nowhere a stray `[` (the owner's report) or other residue of a
    // sequence.
    for row in 0..24 {
        let text = line(&t, row);
        assert!(
            !text.contains('[') && !text.contains('\u{1b}'),
            "row {row}: {text:?}"
        );
    }
    let r = replies(&mut t);
    assert!(r.contains("\x1b]11;rgb:"), "{r:?}");
    assert!(r.contains("\x1b[6;1R"), "CPR at the prompt line: {r:?}");
}
