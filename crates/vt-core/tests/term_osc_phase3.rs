//! Phase 3 OSC additions (`docs/specs/daily-driver.md` section 13): OSC 99
//! desktop notifications, OSC 9;4 progress and OSC 22 pointer shapes, with
//! malformed and oversized input, chunk reassembly limits and
//! split-at-every-byte equivalence.
//!
//! Primary sources:
//! - OSC 99: kitty "Desktop notifications" protocol,
//!   <https://sw.kovidgoyal.net/kitty/desktop-notifications/> (metadata
//!   `key=value` pairs separated by `:`, keys `d`, `e`, `i`, `p`; chunks with
//!   `d=0` are held and concatenated; `p=?` query and its reply form;
//!   unknown keys must be ignored; identifiers from `[a-zA-Z0-9_-+.]`).
//! - OSC 9;4: ConEmu "ANSI escape codes" (`ESC ] 9 ; 4 ; st ; pr ST`: 0
//!   remove, 1 value `pr` 0-100, 2 error with optional `pr`, 3
//!   indeterminate, 4 paused with optional `pr`); Microsoft Learn, Windows
//!   Terminal "Set the progress bar" (`<progress>` is 0..=100 inclusive,
//!   state 3 ignores it).
//! - OSC 22: xterm ctlseqs "Ps = 2 2 ⇒ Change pointer cursor shape to Pt"
//!   (empty restores the default); the CSS cursor names and the optional
//!   `=` set prefix from kitty "Mouse pointer shapes"
//!   (<https://sw.kovidgoyal.net/kitty/pointer-shapes/>).

mod term_support;

use hermitty_vt_core::config::EngineRole;
use hermitty_vt_core::event::{Event, NotificationSource, PointerShapeName, ProgressState};
use hermitty_vt_core::snapshot::SaveOptions;
use hermitty_vt_core::{Config, Size, Terminal};
use term_support::*;

fn cfg() -> Config {
    Config {
        size: Size::new(20, 4),
        ..Config::default()
    }
}

fn feed(bytes: &str) -> Terminal {
    let mut t = Terminal::new(cfg());
    t.advance(bytes.as_bytes());
    t
}

fn events(t: &mut Terminal) -> Vec<Event> {
    t.drain_events().collect()
}

const TERMS: [&str; 2] = ["\x07", "\x1b\\"];

fn note(title: &str, body: &str) -> Event {
    Event::Notification {
        source: NotificationSource::Osc99,
        title: title.into(),
        body: body.into(),
        urgency: None,
    }
}

fn progress(state: ProgressState, percent: Option<u8>) -> Event {
    Event::Progress { state, percent }
}

fn shape(name: &str) -> Event {
    Event::PointerShape(PointerShapeName(name.into()))
}

// ------------------------------------------------------------------ OSC 9;4

#[test]
fn progress_states_table() {
    use ProgressState::*;
    let table: &[(&str, Option<Event>)] = &[
        ("0", Some(progress(Hidden, None))),
        ("0;50", Some(progress(Hidden, None))),
        ("1;0", Some(progress(Normal, Some(0)))),
        ("1;50", Some(progress(Normal, Some(50)))),
        ("1;100", Some(progress(Normal, Some(100)))),
        // Clamped to 0..=100 (spec 13; Windows Terminal: 0 to 100 inclusive).
        ("1;101", Some(progress(Normal, Some(100)))),
        (
            "1;99999999999999999999999",
            Some(progress(Normal, Some(100))),
        ),
        ("1;007", Some(progress(Normal, Some(7)))),
        ("2;30", Some(progress(Error, Some(30)))),
        // ConEmu: pr optional for 2 and 4.
        ("2", Some(progress(Error, None))),
        ("2;", Some(progress(Error, None))),
        // Windows Terminal: state 3 ignores the value.
        ("3", Some(progress(Indeterminate, None))),
        ("3;77", Some(progress(Indeterminate, None))),
        ("4;80", Some(progress(Paused, Some(80)))),
        ("4", Some(progress(Paused, None))),
        // Extra fields are ignored.
        ("1;50;x", Some(progress(Normal, Some(50)))),
        // Malformed: ignored whole.
        ("1", None),
        ("1;", None),
        ("1;-1", None),
        ("1;+5", None),
        ("1;5x", None),
        ("1; 5", None),
        ("5;50", None),
        ("9", None),
        ("", None),
        ("01;50", None),
        ("x;1", None),
    ];
    for st in TERMS {
        for (args, want) in table {
            let mut t = feed(&format!("\x1b]9;4;{args}{st}"));
            let got = events(&mut t);
            match want {
                Some(e) => assert_eq!(got, std::slice::from_ref(e), "9;4;{args}"),
                None => assert_eq!(got, [], "9;4;{args}"),
            }
            assert_eq!(replies(&mut t), "");
            assert_eq!(cur(&t), (0, 0, false));
        }
    }
    // `OSC 9 ; 4` with no state is not a notification either.
    let mut t = feed("\x1b]9;4\x07");
    assert_eq!(events(&mut t), []);
}

#[test]
fn progress_coalesces_to_latest_per_drain() {
    let mut t = feed("\x1b]9;4;1;10\x07\x1b]2;x\x07\x1b]9;4;1;20\x07\x1b]9;4;2;30\x07");
    assert_eq!(
        events(&mut t),
        [
            progress(ProgressState::Error, Some(30)),
            Event::TitleChanged
        ]
    );
    t.advance(b"\x1b]9;4;0\x07");
    assert_eq!(events(&mut t), [progress(ProgressState::Hidden, None)]);
    // A flood takes one event slot.
    let mut t = Terminal::new(cfg());
    for i in 0..5000u32 {
        t.advance(format!("\x1b]9;4;1;{}\x07", i % 101).as_bytes());
    }
    assert_eq!(
        events(&mut t),
        [progress(ProgressState::Normal, Some(50))] // 4999 % 101
    );
}

#[test]
fn osc9_text_still_notifies() {
    // OSC 9 text that is not `4` or `4;…` keeps its Phase 1 meaning.
    for text in ["hello", "40", "4x", "; 4;1;50"] {
        let mut t = feed(&format!("\x1b]9;{text}\x07"));
        assert_eq!(
            events(&mut t),
            [Event::Notification {
                source: NotificationSource::Osc9,
                title: String::new(),
                body: text.into(),
                urgency: None,
            }],
            "{text}"
        );
    }
}

// ------------------------------------------------------------------ OSC 22

/// The allow-list of `docs/specs/daily-driver.md` section 13.
const SHAPES: [&str; 23] = [
    "default",
    "text",
    "pointer",
    "crosshair",
    "move",
    "not-allowed",
    "wait",
    "progress",
    "help",
    "col-resize",
    "row-resize",
    "ew-resize",
    "ns-resize",
    "grab",
    "grabbing",
    "cell",
    "vertical-text",
    "context-menu",
    "alias",
    "copy",
    "no-drop",
    "zoom-in",
    "zoom-out",
];

#[test]
fn pointer_shape_allow_list() {
    for st in TERMS {
        for name in SHAPES {
            let mut t = feed(&format!("\x1b]22;{name}{st}"));
            assert_eq!(events(&mut t), [shape(name)], "{name}");
            // kitty's explicit set prefix.
            let mut t = feed(&format!("\x1b]22;={name}{st}"));
            assert_eq!(events(&mut t), [shape(name)], "={name}");
        }
        // Empty restores the default (xterm ctlseqs).
        let mut t = feed(&format!("\x1b]22;{st}"));
        assert_eq!(events(&mut t), [shape("")]);
        let mut t = feed(&format!("\x1b]22;={st}"));
        assert_eq!(events(&mut t), [shape("")]);
    }
}

#[test]
fn pointer_shape_rejections() {
    let long = "a".repeat(40);
    for name in [
        "xterm",    // X cursor-font name: not on the allow-list
        "left_ptr", // idem
        "Pointer",  // case matters (CSS names are lowercase)
        "pointer ", // trailing space
        "pointer,text",
        ">pointer", // push: not supported
        "<",        // pop: not supported
        "?pointer", // query: not supported, no reply
        "?__current__",
        "==pointer",
        "url(x)",
        long.as_str(),
        "point\u{e9}r",
    ] {
        let mut t = feed(&format!("\x1b]22;{name}\x07"));
        assert_eq!(events(&mut t), [], "{name:?}");
        assert_eq!(replies(&mut t), "", "{name:?}");
    }
    // No `;` at all: ignored.
    let mut t = feed("\x1b]22\x07");
    assert_eq!(events(&mut t), []);
}

#[test]
fn pointer_shape_coalesces() {
    let mut t = feed("\x1b]22;pointer\x07\x1b]22;text\x07\x1b]22;wait\x07");
    assert_eq!(events(&mut t), [shape("wait")]);
}

// ------------------------------------------------------------------ OSC 99

#[test]
fn osc99_single_chunk_title() {
    for st in TERMS {
        // kitty: "printf '\x1b]99;;Hello world\x1b\\'".
        let mut t = feed(&format!("\x1b]99;;Hello world{st}"));
        assert_eq!(events(&mut t), [note("Hello world", "")]);
        assert_eq!(replies(&mut t), "");
        assert_eq!(cur(&t), (0, 0, false));
    }
}

#[test]
fn osc99_title_and_body_chunks_by_id() {
    // kitty's example: `i=1:d=0;Hello world` then `i=1:p=body;This is cool`.
    let mut t = feed("\x1b]99;i=1:d=0;Hello world\x1b\\");
    assert_eq!(events(&mut t), []);
    t.advance(b"\x1b]99;i=1:p=body;This is cool\x1b\\");
    assert_eq!(events(&mut t), [note("Hello world", "This is cool")]);
    // The id is free again: a later chunk starts a new notification.
    t.advance(b"\x1b]99;i=1;Again\x07");
    assert_eq!(events(&mut t), [note("Again", "")]);
}

#[test]
fn osc99_repeated_parts_are_concatenated() {
    let mut t = feed(
        "\x1b]99;i=a:d=0;Hel\x07\x1b]99;i=a:d=0;lo\x07\
         \x1b]99;i=a:d=0:p=body;wor\x07\x1b]99;i=a:p=body:d=1;ld; ok\x07",
    );
    assert_eq!(events(&mut t), [note("Hello", "world; ok")]);
}

#[test]
fn osc99_chunks_without_id_share_one_slot() {
    let mut t = feed("\x1b]99;d=0;T\x07\x1b]99;p=body;B\x07");
    assert_eq!(events(&mut t), [note("T", "B")]);
}

#[test]
fn osc99_interleaved_ids_assemble_separately() {
    let mut t = feed(
        "\x1b]99;i=x:d=0;X title\x07\x1b]99;i=y:d=0;Y title\x07\
         \x1b]99;i=y:p=body;Y body\x07\x1b]99;i=x:p=body;X body\x07",
    );
    assert_eq!(
        events(&mut t),
        [note("Y title", "Y body"), note("X title", "X body")]
    );
}

#[test]
fn osc99_base64_payloads() {
    // RFC 4648 base64 of "Hello" = SGVsbG8=, of "wörld" = d8O2cmxk.
    let mut t = feed("\x1b]99;e=1;SGVsbG8=\x07");
    assert_eq!(events(&mut t), [note("Hello", "")]);
    // Padding optional on the last chunk (kitty).
    let mut t = feed("\x1b]99;e=1;SGVsbG8\x07");
    assert_eq!(events(&mut t), [note("Hello", "")]);
    // Chunked after encoding, split inside a 4-symbol group.
    let mut t =
        feed("\x1b]99;i=b:e=1:d=0;SGV\x07\x1b]99;i=b:e=1:d=0;sbG\x07\x1b]99;i=b:e=1;8=\x07");
    assert_eq!(events(&mut t), [note("Hello", "")]);
    // Chunked before encoding: each chunk padded on its own.
    let mut t = feed("\x1b]99;i=c:e=1:d=0;SGU=\x07\x1b]99;i=c:e=1;bGxv\x07");
    assert_eq!(events(&mut t), [note("Hello", "")]);
    // Mixed: plain title, base64 body.
    let mut t = feed("\x1b]99;i=d:d=0;T\x07\x1b]99;i=d:p=body:e=1;d8O2cmxk\x07");
    assert_eq!(events(&mut t), [note("T", "w\u{f6}rld")]);
    // Invalid base64 makes that chunk carry nothing.
    let mut t = feed("\x1b]99;i=e:e=1:d=0;!!!!\x07\x1b]99;i=e;ok\x07");
    assert_eq!(events(&mut t), [note("ok", "")]);
    // Decoded control characters are removed, like plain text.
    // "a\x07b\xc2\x85c" = YQdiwoVj
    let mut t = feed("\x1b]99;e=1;YQdiwoVj\x07");
    assert_eq!(events(&mut t), [note("abc", "")]);
}

#[test]
fn osc99_unknown_keys_and_unsupported_payloads() {
    // Unknown keys must be ignored (kitty); so are the keys the spec does
    // not scope (a, o, w, ...). `u` is carried (osc99_urgency).
    let mut t = feed("\x1b]99;a=focus:o=unfocused:u=2:w=1000:Z=zz:f=YQ==;Hi\x07");
    assert_eq!(
        events(&mut t),
        [Event::Notification {
            source: NotificationSource::Osc99,
            title: "Hi".into(),
            body: String::new(),
            urgency: Some(2),
        }]
    );
    // Elements without `=` and empty elements are skipped.
    let mut t = feed("\x1b]99;::junk:i=k;Hi\x07");
    assert_eq!(events(&mut t), [note("Hi", "")]);
    // Payload types the spec does not support: no event, no reply.
    for p in ["close", "alive", "icon", "buttons", "nonsense", ""] {
        let mut t = feed(&format!("\x1b]99;i=z:p={p};payload\x07"));
        assert_eq!(events(&mut t), [], "p={p}");
        assert_eq!(replies(&mut t), "", "p={p}");
    }
}

#[test]
fn osc99_malformed_is_ignored() {
    for seq in [
        // kitty: both semicolons must be present.
        "\x1b]99\x07",
        "\x1b]99;\x07",
        "\x1b]99;i=1\x07",
        // Bad values of known keys ignore the whole sequence.
        "\x1b]99;d=2x;Hi\x07",
        "\x1b]99;d=;Hi\x07",
        "\x1b]99;e=2;Hi\x07",
        "\x1b]99;e=;Hi\x07",
        // Identifier outside [a-zA-Z0-9_-+.].
        "\x1b]99;i=a/b;Hi\x07",
        "\x1b]99;i=a b;Hi\x07",
        "\x1b]99;i=\u{e9};Hi\x07",
        // Empty title and body: nothing to show.
        "\x1b]99;;\x07",
        "\x1b]99;p=body;\x07",
    ] {
        let mut t = feed(seq);
        assert_eq!(events(&mut t), [], "{seq:?}");
        assert_eq!(replies(&mut t), "", "{seq:?}");
    }
    // An identifier of 64 bytes is accepted, 65 is not.
    let ok = "a".repeat(64);
    let mut t = feed(&format!("\x1b]99;i={ok};Hi\x07"));
    assert_eq!(events(&mut t), [note("Hi", "")]);
    let bad = "a".repeat(65);
    let mut t = feed(&format!("\x1b]99;i={bad};Hi\x07"));
    assert_eq!(events(&mut t), []);
}

#[test]
fn osc99_control_characters_removed() {
    let mut t = feed("\x1b]99;;a\u{85}b\u{9b}c\x7fd\x07");
    assert_eq!(events(&mut t), [note("abcd", "")]);
}

#[test]
fn osc99_total_capped_across_chunks() {
    let mut c = cfg();
    c.limits.notification_max_bytes = 16;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]99;i=1:d=0;0123456789\x07");
    t.advance("\x1b]99;i=1:d=0;abc\u{e9}\u{e9}\x07".as_bytes());
    t.advance(b"\x1b]99;i=1:p=body;more body\x07");
    let ev = events(&mut t);
    assert_eq!(ev, [note("0123456789abc\u{e9}", "m")]);
    // A flood of chunks never grows past the cap.
    let mut t = Terminal::new(cfg());
    let chunk = format!("\x1b]99;i=f:d=0;{}\x07", "x".repeat(1000));
    for _ in 0..200 {
        t.advance(chunk.as_bytes());
    }
    t.advance(b"\x1b]99;i=f:p=body;tail\x07");
    let ev = events(&mut t);
    let Event::Notification { title, body, .. } = &ev[0] else {
        panic!("{ev:?}");
    };
    assert_eq!(
        title.len() + body.len(),
        t.config().limits.notification_max_bytes
    );
    assert_eq!(body, "");
}

#[test]
fn osc99_pending_notifications_bounded() {
    // At most 8 notifications are assembled at once; the oldest is dropped.
    let mut t = Terminal::new(cfg());
    for i in 0..9 {
        t.advance(format!("\x1b]99;i=n{i}:d=0;title {i}\x07").as_bytes());
    }
    for i in 0..9 {
        t.advance(format!("\x1b]99;i=n{i}:p=body;body {i}\x07").as_bytes());
    }
    let ev = events(&mut t);
    // n0 was evicted: its final chunk shows alone.
    assert_eq!(ev[0], note("", "body 0"));
    assert_eq!(ev.len(), 9);
    for (i, e) in ev.iter().enumerate().skip(1) {
        assert_eq!(*e, note(&format!("title {i}"), &format!("body {i}")));
    }
}

#[test]
fn osc99_urgency() {
    let with_u = |title: &str, body: &str, u: Option<u8>| Event::Notification {
        source: NotificationSource::Osc99,
        title: title.into(),
        body: body.into(),
        urgency: u,
    };
    for (meta, want) in [
        ("u=0", Some(0)),
        ("u=1", Some(1)),
        ("u=2", Some(2)),
        ("i=a:u=2", Some(2)),
        ("u=2:u=0", Some(0)),
        // Out of range or malformed: ignored like an absent key; the
        // notification still shows.
        ("u=3", None),
        ("u=", None),
        ("u=01", None),
        ("u=x", None),
        ("", None),
    ] {
        let mut t = feed(&format!("\x1b]99;{meta};T\x07"));
        assert_eq!(events(&mut t), [with_u("T", "", want)], "{meta}");
    }
    // Chunks: the last chunk naming an urgency sets it.
    let mut t = feed("\x1b]99;i=1:d=0:u=2;T\x07\x1b]99;i=1:p=body;B\x07");
    assert_eq!(events(&mut t), [with_u("T", "B", Some(2))]);
    let mut t = feed("\x1b]99;i=1:d=0:u=2;T\x07\x1b]99;i=1:p=body:u=0;B\x07");
    assert_eq!(events(&mut t), [with_u("T", "B", Some(0))]);
    // OSC 9 and OSC 777 carry none.
    let mut t = feed("\x1b]9;x\x07\x1b]777;notify;a;b\x07");
    for e in events(&mut t) {
        let Event::Notification { urgency, .. } = e else {
            panic!("{e:?}");
        };
        assert_eq!(urgency, None);
    }
}

#[test]
fn osc99_urgency_is_not_state() {
    // Carried on the event only: neither the snapshot nor the digest sees
    // it, also while a chunked notification with an urgency is pending.
    let mut a = Terminal::new(cfg());
    let mut b = Terminal::new(cfg());
    a.advance(b"\x1b]99;i=1:d=0:u=2;T\x07\x1b]99;u=0;x\x07");
    b.advance(b"\x1b]99;i=1:d=0;T\x07\x1b]99;x\x07");
    assert_eq!(a.digest(), b.digest());
    assert_eq!(
        a.save_state(&SaveOptions::default()),
        b.save_state(&SaveOptions::default())
    );
}

#[test]
fn osc99_query_reply() {
    for st in TERMS {
        let mut t = feed(&format!("\x1b]99;i=q1:p=?;{st}"));
        assert_eq!(events(&mut t), []);
        assert_eq!(
            replies(&mut t),
            format!("\x1b]99;i=q1:p=?;a=focus:o=always:p=title,body:u=0,1,2{st}")
        );
    }
    // Without an id the reply has none either.
    let mut t = feed("\x1b]99;p=?;\x07");
    assert_eq!(
        replies(&mut t),
        "\x1b]99;p=?;a=focus:o=always:p=title,body:u=0,1,2\x07"
    );
    // The query does not disturb a notification being assembled.
    let mut t = feed("\x1b]99;i=1:d=0;T\x07\x1b]99;i=1:p=?;\x07\x1b]99;i=1:p=body;B\x07");
    assert!(!replies(&mut t).is_empty());
    assert_eq!(events(&mut t), [note("T", "B")]);
    // A mirror engine never answers (ADR 0112).
    let mut c = cfg();
    c.role = EngineRole::Mirror;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b]99;i=q:p=?;\x07");
    assert_eq!(replies(&mut t), "");
    // 8-bit replies after S8C1T.
    let mut c = cfg();
    c.c1 = hermitty_vt_core::config::C1Policy::Execute;
    let mut t = Terminal::new(c);
    t.advance(b"\x1b G\x1b]99;p=?;\x1b\\");
    assert_eq!(
        replies(&mut t),
        "\u{9d}99;p=?;a=focus:o=always:p=title,body:u=0,1,2\u{9c}"
    );
}

#[test]
fn osc99_pending_chunks_are_not_snapshot_state() {
    // Spec 13 / vt-core spec 8: a half-assembled notification is transient
    // like an event; it changes neither the snapshot nor the digest.
    let mut t = Terminal::new(cfg());
    let before = (t.save_state(&SaveOptions::default()), t.digest());
    t.advance(b"\x1b]99;i=1:d=0;pending\x07");
    let after = (t.save_state(&SaveOptions::default()), t.digest());
    assert_eq!(before, after);
}

// ------------------------------------------------------------------ split equivalence

/// Every new sequence, fed whole and split at every byte, gives the same
/// events and replies.
#[test]
fn split_at_every_byte_is_equivalent() {
    let stream = "\x1b]99;i=1:d=0;Hel\x07\x1b]99;i=1:d=0:e=1;bG8=\x1b\\\
                  \x1b]99;i=1:p=body;b\u{f6}dy\x07\x1b]99;i=9:p=?;\x1b\\\
                  \x1b]9;4;1;42\x07\x1b]22;pointer\x1b\\\x1b]9;hi\x07\
                  \x1b]99;e=1;SGV\u{85}\x07\x1b]9;4;3\x1b\\x"
        .as_bytes();
    let run = |pieces: &[&[u8]]| {
        let mut t = Terminal::new(cfg());
        let mut ev = Vec::new();
        let mut rep = Vec::new();
        for p in pieces {
            t.advance(p);
        }
        ev.extend(t.drain_events());
        t.take_replies(&mut rep);
        (ev, rep, t.save_state(&SaveOptions::default()))
    };
    let whole = run(&[stream]);
    assert!(
        whole.0.contains(&note("Hello", "b\u{f6}dy")),
        "{:?}",
        whole.0
    );
    assert!(!whole.1.is_empty());
    for k in 0..=stream.len() {
        let (a, b) = stream.split_at(k);
        assert_eq!(run(&[a, b]), whole, "split at {k}");
    }
    let bytes: Vec<&[u8]> = stream.chunks(1).collect();
    assert_eq!(run(&bytes), whole, "byte by byte");
}
