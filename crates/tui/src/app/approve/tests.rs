use std::time::{Duration, Instant};

use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::*;

fn view(bytes: &[u8], may_grant: bool) -> ApprovalView {
    ApprovalView {
        id: 7,
        label: "an assistant".into(),
        pid: Some(4242),
        transport: "on this computer",
        token: None,
        pane: None,
        wire_pane: Some(3),
        what: ApprovalWhat::Run,
        bytes: bytes.to_vec(),
        may_grant,
    }
}

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        mods: Modifiers::NONE,
        kind: KeyEventKind::Press,
        shifted: None,
        base_layout: None,
        text: match k {
            Key::Char(c) => c.to_string(),
            Key::Named(_) => String::new(),
        },
    }
}

fn ch(c: char) -> KeyEvent {
    key(Key::Char(c))
}

const MS: Duration = Duration::from_millis(1);

#[test]
fn no_key_counts_in_the_first_half_second() {
    let t = Instant::now();
    let mut p = Prompt::new(view(b"ls\r", true));
    p.shown_at(t);
    // Typing meant for the pane, 100 ms after the prompt appeared.
    for k in [
        ch('l'),
        ch('s'),
        key(Key::Named(NamedKey::Enter)),
        ch('a'),
        ch('y'),
    ] {
        assert_eq!(p.key(&k, t + MS * 100), KeyOutcome::Stay);
    }
    assert_eq!(p.key(&ch('y'), t + MS * 499), KeyOutcome::Stay);
    // After it, Enter and Escape deny.
    assert_eq!(
        p.key(&key(Key::Named(NamedKey::Enter)), t + MS * 500),
        KeyOutcome::Answer(Allow::Deny)
    );
    let mut p = Prompt::new(view(b"x", true));
    p.shown_at(t);
    assert_eq!(
        p.key(&key(Key::Named(NamedKey::Escape)), t + MS * 600),
        KeyOutcome::Answer(Allow::Deny)
    );
}

#[test]
fn allowing_takes_two_keys_each_after_a_pause() {
    let t = Instant::now();
    let mut p = Prompt::new(view(b"ls\r", true));
    p.shown_at(t);
    assert_eq!(p.key(&ch('a'), t + MS * 600), KeyOutcome::Stay);
    // The confirmation right after the choice does not count.
    assert_eq!(p.key(&ch('y'), t + MS * 700), KeyOutcome::Stay);
    assert_eq!(
        p.key(&ch('y'), t + MS * 1100),
        KeyOutcome::Answer(Allow::Once)
    );

    // Any other key takes the choice back.
    let mut p = Prompt::new(view(b"ls\r", true));
    p.shown_at(t);
    assert_eq!(p.key(&ch('s'), t + MS * 600), KeyOutcome::Stay);
    assert_eq!(p.key(&ch('x'), t + MS * 1200), KeyOutcome::Stay);
    assert_eq!(p.key(&ch('y'), t + MS * 1300), KeyOutcome::Stay);
    assert_eq!(p.key(&ch('s'), t + MS * 1400), KeyOutcome::Stay);
    assert_eq!(
        p.key(&ch('y'), t + MS * 2000),
        KeyOutcome::Answer(Allow::Session)
    );
}

#[test]
fn the_session_choice_is_there_only_when_offered_and_enter_never_allows() {
    let t = Instant::now();
    let mut p = Prompt::new(view(b"ls\r", false));
    p.shown_at(t);
    assert_eq!(p.key(&ch('s'), t + MS * 600), KeyOutcome::Stay);
    assert_eq!(p.key(&ch('y'), t + MS * 1200), KeyOutcome::Stay);
    assert!(!p.banner(t + MS * 1200).contains("session"));
    // A capital letter or a modified key is not a choice.
    let mut shifted = ch('A');
    shifted.mods = Modifiers::SHIFT;
    assert_eq!(p.key(&shifted, t + MS * 1300), KeyOutcome::Stay);
    let mut ctrl = ch('a');
    ctrl.mods = Modifiers::CTRL;
    assert_eq!(p.key(&ctrl, t + MS * 1400), KeyOutcome::Stay);
    // Enter after a choice takes it back; it never confirms.
    assert_eq!(p.key(&ch('a'), t + MS * 1500), KeyOutcome::Stay);
    assert_eq!(
        p.key(&key(Key::Named(NamedKey::Enter)), t + MS * 2100),
        KeyOutcome::Stay
    );
    assert_eq!(
        p.key(&key(Key::Named(NamedKey::Enter)), t + MS * 2200),
        KeyOutcome::Answer(Allow::Deny)
    );
}

#[test]
fn the_bytes_are_shown_escaped_with_who_asks_and_their_size() {
    let mut v = view(b"\x1b[200~rm -rf ~\x1b[201~\r", true);
    v.label = "helper".into();
    let p = Prompt::new(v);
    let lines = p.lines(80, 20);
    let all = lines.join("\n");
    assert!(all.contains("says it is \"helper\""), "{all}");
    assert!(all.contains("process 4242"), "{all}");
    assert!(all.contains("pane 3"), "{all}");
    assert!(all.contains("21 bytes, it ends by pressing Enter"), "{all}");
    assert!(all.contains("\\x1b[200~rm -rf ~\\x1b[201~\\r"), "{all}");
    assert!(lines.iter().all(|l| !l.chars().any(char::is_control)));
    assert!(ends_with_enter(b"x\n"));
    assert!(!ends_with_enter(b"x"));
}

#[test]
fn a_long_text_scrolls_and_every_line_fits() {
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 256) as u8).collect();
    let t = Instant::now();
    let mut p = Prompt::new(view(&bytes, true));
    p.shown_at(t);
    let lines = p.lines(40, 10);
    assert_eq!(lines.len(), 10);
    assert!(lines.last().unwrap().contains("lines 1 to"), "{lines:?}");
    for l in &lines {
        assert!(status::width(l) <= 40, "{l:?}");
        assert!(!l.chars().any(char::is_control), "{l:?}");
    }
    assert_eq!(
        p.key(&key(Key::Named(NamedKey::PageDown)), t + MS * 600),
        KeyOutcome::Stay
    );
    let after = p.lines(40, 10);
    assert!(after.last().unwrap().contains("lines 9 to"), "{after:?}");
}
