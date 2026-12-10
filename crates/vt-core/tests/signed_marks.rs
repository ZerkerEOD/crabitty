//! OSC 133 marks that carry the terminal's key (`k=<key>`): what tells the
//! marks of the shell the embedder started from those of any program in it.

use crabitty_vt_core::event::Event;
use crabitty_vt_core::grid::PromptKind;
use crabitty_vt_core::term::CaptureMark;
use crabitty_vt_core::{Config, Size, Terminal};

const KEY: &str = "0123456789abcdef0123456789abcdef";

fn term(key: Option<&str>) -> Terminal {
    let mut t = Terminal::new(Config {
        size: Size::new(30, 6),
        ..Config::default()
    });
    t.set_mark_key(key.map(str::as_bytes));
    t
}

/// (kind, exit, signed) of every mark event.
fn marks(t: &mut Terminal) -> Vec<(PromptKind, Option<i32>, bool)> {
    t.drain_events()
        .filter_map(|e| match e {
            Event::PromptMark {
                kind,
                exit_code,
                signed,
                ..
            } => Some((kind, exit_code, signed)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_mark_with_the_key_is_signed_and_keeps_its_exit_status() {
    // Broken, this shows the shell's own marks read as any program's: the
    // terminal could not tell them apart, or lost a command end's status.
    let mut t = term(Some(KEY));
    t.advance(format!("\x1b]133;A;k={KEY}\x07$ \x1b]133;B;k={KEY}\x07").as_bytes());
    t.advance(format!("\x1b]133;C;k={KEY}\x07out\r\n\x1b]133;D;3;k={KEY}\x1b\\").as_bytes());
    assert_eq!(
        marks(&mut t),
        [
            (PromptKind::PromptStart, None, true),
            (PromptKind::CommandStart, None, true),
            (PromptKind::OutputStart, None, true),
            (PromptKind::CommandEnd, Some(3), true),
        ]
    );
    // Options the terminal does not know around the key change nothing.
    t.advance(format!("\x1b]133;A;click_events=1;k={KEY};x=y\x07").as_bytes());
    assert_eq!(marks(&mut t), [(PromptKind::PromptStart, None, true)]);
}

#[test]
fn a_mark_without_the_key_or_with_another_is_not_signed() {
    // Broken, this shows a program that does not know the key (one that
    // guesses, cuts or lengthens it, or sends none) passing as the shell.
    let mut t = term(Some(KEY));
    let other = "f".repeat(32);
    let short = &KEY[..31];
    let long = format!("{KEY}0");
    for bad in [
        String::new(),
        format!(";k={other}"),
        format!(";k={short}"),
        format!(";k={long}"),
        format!(";K={KEY}"),
        format!(";key={KEY}"),
        ";k=".to_owned(),
    ] {
        t.advance(format!("\x1b]133;C{bad}\x07").as_bytes());
        assert_eq!(
            marks(&mut t),
            [(PromptKind::OutputStart, None, false)],
            "{bad:?}"
        );
    }
    // A command end whose status is missing reads no status from the key.
    t.advance(format!("\x1b]133;D;k={KEY}\x07").as_bytes());
    assert_eq!(marks(&mut t), [(PromptKind::CommandEnd, None, true)]);
}

#[test]
fn without_a_key_every_mark_is_unsigned_as_before() {
    // Broken, this shows a terminal with no key (every pane whose shell
    // was given none) treating a mark that names some key as its shell's.
    for key in [None, Some("")] {
        let mut t = term(key);
        assert!(!t.has_mark_key());
        t.advance(format!("\x1b]133;C;k={KEY}\x07\x1b]133;D;0\x07").as_bytes());
        assert_eq!(
            marks(&mut t),
            [
                (PromptKind::OutputStart, None, false),
                (PromptKind::CommandEnd, Some(0), false),
            ]
        );
    }
    let mut t = term(Some(KEY));
    assert!(t.has_mark_key());
    t.set_mark_key(None);
    t.advance(format!("\x1b]133;C;k={KEY}\x07").as_bytes());
    assert_eq!(marks(&mut t), [(PromptKind::OutputStart, None, false)]);
}

#[test]
fn the_capture_record_says_what_the_event_says() {
    // Broken, this shows the output capture following other marks than
    // the event: a shell's command and a program's entry would be cut
    // apart differently on the two sides.
    let mut t = term(Some(KEY));
    t.set_capture(true);
    t.advance(format!("\x1b]133;C;k={KEY}\x07x\x1b]133;C\x07").as_bytes());
    let (got, overflow) = t.capture_marks();
    assert!(!overflow);
    let signed: Vec<bool> = got
        .iter()
        .filter_map(|m| match m {
            CaptureMark::Prompt { signed, .. } => Some(*signed),
            CaptureMark::Screen { .. } => None,
        })
        .collect();
    assert_eq!(signed, [true, false]);
    assert_eq!(
        marks(&mut t)
            .iter()
            .map(|m| m.2)
            .collect::<Vec<_>>(),
        signed
    );
}
