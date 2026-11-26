//! Tests of the input module over a pane built directly (MTERM's
//! `with_focused` is not needed): paste and OSC 52 policy, IME
//! composition, scrolling and taps, selection geometry, links, search,
//! visible text.

use std::sync::{Arc, Mutex};

use crabitty_core::session::{
    ChannelId, ClientAnswer, ConnectionState, IntentId, Presence, Role, SessionInfoView,
    SessionLink, SessionUpdate, ViewMode,
};
use crabitty_core::{Pane, PaneInput, PaneSource, WinSize};
use crabitty_render::{GridGeometry, SurfaceSize};
use crabitty_text::Scale;
use crabitty_vt_core::config::EngineRole;
use crabitty_vt_core::{Config, Size, Terminal};

use super::ops;
use super::session::{ClipboardOutcome, SessionInput};
use crate::api::{
    KeyCode, KeyEvent, Modifiers, Osc52Policy, PasteOutcome, Point, SelectionHandle, SelectionInfo,
    TapOutcome,
};
use crate::term::FocusedPane;
use crate::testing::{RecordingTerminalEvents, TerminalEvent};

// ------------------------------------------------------------------ rig

#[derive(Default)]
struct Src(Mutex<Vec<u8>>);

impl PaneSource for Src {
    fn write(&self, bytes: Vec<u8>) {
        self.0.lock().unwrap().extend(bytes);
    }
    fn resize(&self, _: WinSize) {}
    fn terminate(&self) {}
    fn engine_role(&self) -> EngineRole {
        EngineRole::Owner
    }
}

struct NoWake;
impl crabitty_core::Waker for NoWake {
    fn wake(&self) {}
}

#[derive(Default)]
struct Link(Mutex<Vec<ClientAnswer>>);

impl SessionLink for Link {
    fn info(&self) -> SessionInfoView {
        SessionInfoView {
            name: "s".into(),
            host: "h".into(),
            alias: None,
            role: Role::ReadWrite,
            view: ViewMode::Follow,
            state: ConnectionState::Connected { screen_mode: false },
            tmux: false,
        }
    }
    fn send_intent(&self, _: crabitty_session_proto::intent::Intent) -> IntentId {
        IntentId(1)
    }
    fn take_updates(&self) -> Vec<SessionUpdate> {
        Vec::new()
    }
    fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
    fn presence(&self, _: Presence) {}
    fn answer(&self, a: ClientAnswer) {
        self.0.lock().unwrap().push(a);
    }
    fn set_view(&self, _: ViewMode) {}
    fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
        Err(String::new())
    }
    fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
    fn detach(&self) {}
}

const CW: u16 = 10;
const CH: u16 = 20;

struct Rig {
    pane: Pane,
    feed: PaneInput,
    src: Arc<Src>,
    link: Link,
    geometry: GridGeometry,
    read_only: bool,
    si: SessionInput,
    events: Arc<RecordingTerminalEvents>,
}

impl Rig {
    fn new(cols: u16, rows: u16) -> Self {
        let src = Arc::new(Src::default());
        let term = Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        });
        let (pane, feed) = Pane::from_source(term, src.clone(), Arc::new(NoWake));
        let events = Arc::new(RecordingTerminalEvents::default());
        let si = SessionInput::default();
        si.set_events(events.clone());
        Self {
            pane,
            feed,
            src,
            link: Link::default(),
            geometry: GridGeometry {
                grid: Size::new(cols, rows),
                cell_width: CW,
                cell_height: CH,
                origin: (0, 0),
                first: (0, 0),
                surface: SurfaceSize {
                    width: u32::from(cols * CW),
                    height: u32::from(rows * CH),
                    scale: Scale(1.0),
                },
            },
            read_only: false,
            si,
            events,
        }
    }

    fn fp(&self) -> FocusedPane<'_> {
        FocusedPane {
            pane: &self.pane,
            pane_id: crabitty_core::layout::PaneId(1),
            geometry: self.geometry,
            read_only: self.read_only,
            link: &self.link,
        }
    }

    fn output(&mut self, b: &[u8]) {
        self.feed.feed(b);
        self.take();
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.src.0.lock().unwrap())
    }

    fn emitted(&self) -> Vec<TerminalEvent> {
        self.events.0.take()
    }

    fn selections(&self) -> Vec<Option<SelectionInfo>> {
        self.emitted()
            .into_iter()
            .filter_map(|e| match e {
                TerminalEvent::Selection(s) => Some(s),
                _ => None,
            })
            .collect()
    }
}

/// The centre of cell (`col`, `row`).
fn at(col: u16, row: u16) -> Point {
    Point {
        x: f32::from(col * CW) + 2.0,
        y: f32::from(row * CH) + 5.0,
    }
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: Modifiers::default(),
        repeat: false,
        release: false,
        hardware: false,
    }
}

// ------------------------------------------------------------- keys, IME

#[test]
fn keys_are_encoded_and_refused_when_view_only() {
    let mut r = Rig::new(20, 5);
    assert!(ops::key(&r.si, &r.fp(), &press(KeyCode::Up)));
    assert_eq!(r.take(), b"\x1b[A");
    r.read_only = true;
    assert!(!ops::key(&r.si, &r.fp(), &press(KeyCode::Up)));
    ops::text(&r.si, &r.fp(), "x");
    ops::delete_backward(&r.si, &r.fp(), 3);
    assert!(r.take().is_empty());
}

#[test]
fn bad_keys_send_nothing() {
    let r = Rig::new(20, 5);
    for code in [
        KeyCode::F { n: 0 },
        KeyCode::F { n: 25 },
        KeyCode::Character { text: "ab".into() },
        KeyCode::Character {
            text: String::new(),
        },
        KeyCode::Character {
            text: "\u{1b}".into(),
        },
    ] {
        assert!(!ops::key(&r.si, &r.fp(), &press(code)));
    }
    assert!(r.take().is_empty());
}

#[test]
fn compose_cursor_counts_chars_and_is_clamped() {
    let si = SessionInput::default();
    si.compose("日本語", 2);
    let p = si.preedit().unwrap();
    assert_eq!(p.text, "日本語");
    // Two chars in: byte 6 (each is three bytes in UTF-8, one UTF-16 unit).
    assert_eq!(p.caret, Some(6));
    si.compose("日本語", 99);
    assert_eq!(si.preedit().unwrap().caret, Some(9));
    si.compose("a😀b", 2);
    // The emoji is one char (two UTF-16 units, four bytes).
    assert_eq!(si.preedit().unwrap().caret, Some(5));
    si.compose("", 0);
    assert!(si.preedit().is_none());
}

#[test]
fn composition_is_never_sent_and_a_commit_is_sent_once() {
    let r = Rig::new(20, 5);
    r.si.compose("にほ", 2);
    // The IME has the keys while composing.
    assert!(!ops::key(
        &r.si,
        &r.fp(),
        &press(KeyCode::Character { text: "a".into() })
    ));
    assert!(r.take().is_empty());
    ops::text(&r.si, &r.fp(), "日本");
    assert!(r.si.preedit().is_none());
    // The platform ends the composition after its commit: nothing more.
    r.si.compose("", 0);
    assert_eq!(r.take(), "日本".as_bytes());
    // Cancelling a composition sends nothing.
    r.si.compose("か", 1);
    r.si.compose("", 0);
    assert!(r.take().is_empty());
}

#[test]
fn committed_line_breaks_and_tabs_are_keys() {
    let mut r = Rig::new(20, 5);
    ops::text(&r.si, &r.fp(), "ls\n");
    assert_eq!(r.take(), b"ls\r");
    ops::text(&r.si, &r.fp(), "a\r\nb\tc\u{7}");
    assert_eq!(r.take(), b"a\rb\tc");
    r.output(b"\x1b[20h"); // LNM: Enter sends CR LF
    ops::text(&r.si, &r.fp(), "\n");
    assert_eq!(r.take(), b"\r\n");
}

#[test]
fn delete_backward_sends_backspaces_bounded() {
    let mut r = Rig::new(20, 5);
    ops::delete_backward(&r.si, &r.fp(), 3);
    assert_eq!(r.take(), b"\x7f\x7f\x7f");
    r.output(b"\x1b[?67h"); // DECBKM
    ops::delete_backward(&r.si, &r.fp(), 1);
    assert_eq!(r.take(), b"\x08");
    ops::delete_backward(&r.si, &r.fp(), u32::MAX);
    assert_eq!(r.take().len(), super::keys::MAX_DELETE as usize);
}

// ---------------------------------------------------------------- paste

#[test]
fn paste_policy() {
    let mut r = Rig::new(20, 5);
    let fp = r.fp();
    assert_eq!(ops::paste(&r.si, &fp, "hello", false), PasteOutcome::Sent);
    assert_eq!(r.take(), b"hello");
    // A line break without bracketed paste asks first.
    assert_eq!(
        ops::paste(&r.si, &fp, "a\r\nb\nc\n", false),
        PasteOutcome::NeedsConfirm { lines: 3 }
    );
    assert_eq!(
        ops::paste(&r.si, &fp, "x\ry", false),
        PasteOutcome::NeedsConfirm { lines: 1 }
    );
    assert!(r.take().is_empty());
    // Confirmed: LF becomes CR, controls go.
    assert_eq!(
        ops::paste(&r.si, &fp, "a\r\nb\u{3}\n", true),
        PasteOutcome::Sent
    );
    assert_eq!(r.take(), b"a\rb\r");
    // Bracketed paste: sent at once, the end marker cannot be injected.
    r.output(b"\x1b[?2004h");
    let fp = r.fp();
    assert_eq!(
        ops::paste(&r.si, &fp, "a\x1b[201~rm -rf ~\n", false),
        PasteOutcome::Sent
    );
    assert_eq!(r.take(), b"\x1b[200~a[201~rm -rf ~\n\x1b[201~");
    assert_eq!(ops::paste(&r.si, &fp, "", false), PasteOutcome::Sent);
    assert!(r.take().is_empty());
    r.read_only = true;
    assert!(matches!(
        ops::paste(&r.si, &r.fp(), "x", true),
        PasteOutcome::Refused { .. }
    ));
    assert!(r.take().is_empty());
}

// --------------------------------------------------------------- OSC 52

fn clipboards(r: &Rig) -> Vec<String> {
    r.emitted()
        .into_iter()
        .filter_map(|e| match e {
            TerminalEvent::Clipboard(c) => Some(c.text),
            _ => None,
        })
        .collect()
}

#[test]
fn osc52_writes_follow_the_policy() {
    let r = Rig::new(20, 5);
    // Default (no settings): ask.
    assert_eq!(r.si.clipboard_write(b"one"), ClipboardOutcome::Offered);
    assert_eq!(clipboards(&r), ["one"]);
    // One request at a time.
    assert_eq!(r.si.clipboard_write(b"two"), ClipboardOutcome::Busy);
    assert!(clipboards(&r).is_empty());
    r.si.answer_clipboard(false);
    // Allow fires the same callback, marked allowed (the shell writes
    // without asking and answers nothing: no write waits).
    r.si.set_policy(Osc52Policy::Allow);
    assert_eq!(r.si.clipboard_write(b"three"), ClipboardOutcome::Offered);
    assert_eq!(r.si.clipboard_write(b"three b"), ClipboardOutcome::Offered);
    let allowed: Vec<bool> = r
        .emitted()
        .into_iter()
        .filter_map(|e| match e {
            TerminalEvent::Clipboard(c) => Some(c.allowed),
            _ => None,
        })
        .collect();
    assert_eq!(allowed, [true, true]);
    r.si.answer_clipboard(true);
    // Never: no callback.
    r.si.set_policy(Osc52Policy::Never);
    assert_eq!(r.si.clipboard_write(b"four"), ClipboardOutcome::Refused);
    assert!(clipboards(&r).is_empty());
    // Empty and oversized writes are dropped; invalid UTF-8 is replaced.
    r.si.set_policy(Osc52Policy::Ask);
    assert_eq!(r.si.clipboard_write(b""), ClipboardOutcome::Refused);
    let big = vec![b'a'; super::session::MAX_CLIPBOARD_BYTES + 1];
    assert_eq!(r.si.clipboard_write(&big), ClipboardOutcome::Refused);
    assert_eq!(r.si.clipboard_write(b"a\xffb"), ClipboardOutcome::Offered);
    assert_eq!(clipboards(&r), ["a\u{fffd}b"]);
}

#[test]
fn osc52_reads_are_refused() {
    let r = Rig::new(20, 5);
    super::refuse_clipboard_read(&r.link, 7);
    assert_eq!(
        *r.link.0.lock().unwrap(),
        [ClientAnswer::Clipboard { id: 7, data: None }]
    );
}

// ------------------------------------------------------ scroll and taps

fn fill(r: &mut Rig, lines: usize) {
    for i in 0..lines {
        r.output(format!("line{i}\r\n").as_bytes());
    }
}

#[test]
fn scroll_moves_the_scrollback_in_the_primary_screen() {
    let mut r = Rig::new(20, 5);
    fill(&mut r, 30);
    let fp = r.fp();
    ops::scroll(&r.si, &fp, f32::from(CH) * 3.0);
    let t = r.pane.lock();
    assert_eq!(r.si.scrolled_back(&r.pane, &t), 3);
    drop(t);
    assert!(r.take().is_empty());
    // Half a line is kept for the next move.
    ops::scroll(&r.si, &fp, -f32::from(CH) * 1.5);
    let t = r.pane.lock();
    assert_eq!(r.si.scrolled_back(&r.pane, &t), 2);
    drop(t);
    // Clamped at the oldest row and at the bottom.
    ops::scroll(&r.si, &fp, 1e9);
    ops::scroll(&r.si, &fp, f32::NAN);
    let t = r.pane.lock();
    let hist = t.grid().history_len() as u32;
    assert_eq!(r.si.scrolled_back(&r.pane, &t), hist);
    drop(t);
    ops::scroll(&r.si, &fp, -1e9);
    let t = r.pane.lock();
    assert_eq!(r.si.scrolled_back(&r.pane, &t), 0);
    drop(t);
    // Typing returns to the bottom.
    ops::scroll(&r.si, &fp, f32::from(CH) * 4.0);
    ops::key(&r.si, &fp, &press(KeyCode::Character { text: "a".into() }));
    let t = r.pane.lock();
    assert_eq!(r.si.scrolled_back(&r.pane, &t), 0);
}

#[test]
fn scroll_sends_wheel_reports_with_mouse_reporting() {
    let mut r = Rig::new(20, 5);
    r.output(b"\x1b[?1000h\x1b[?1006h");
    ops::scroll(&r.si, &r.fp(), f32::from(CH) * 6.0);
    // Two wheel-up reports (three lines each) at the middle cell.
    assert_eq!(r.take(), b"\x1b[<64;11;3M\x1b[<64;11;3M");
    ops::scroll(&r.si, &r.fp(), -f32::from(CH) * 3.0);
    assert_eq!(r.take(), b"\x1b[<65;11;3M");
    r.read_only = true;
    ops::scroll(&r.si, &r.fp(), f32::from(CH) * 6.0);
    assert!(r.take().is_empty());
}

#[test]
fn scroll_sends_arrows_in_the_alternate_screen() {
    let mut r = Rig::new(20, 5);
    r.output(b"\x1b[?1049h");
    ops::scroll(&r.si, &r.fp(), f32::from(CH) * 2.0);
    assert_eq!(r.take(), b"\x1b[A\x1b[A");
    ops::scroll(&r.si, &r.fp(), -f32::from(CH));
    assert_eq!(r.take(), b"\x1b[B");
    // DECCKM applies, as for typed arrows.
    r.output(b"\x1b[?1h");
    ops::scroll(&r.si, &r.fp(), f32::from(CH));
    assert_eq!(r.take(), b"\x1bOA");
}

#[test]
fn tap_clicks_shows_keyboard_or_opens_links() {
    let mut r = Rig::new(40, 5);
    r.output(b"see https://example.org/x here");
    assert_eq!(
        ops::tap(&r.si, &r.fp(), at(0, 0)).0,
        TapOutcome::ShowKeyboard
    );
    match ops::tap(&r.si, &r.fp(), at(8, 0)).0 {
        TapOutcome::Link { link } => {
            assert_eq!(link.url, "https://example.org/x");
            assert!(link.openable);
            assert!(!link.explicit);
        }
        other => panic!("{other:?}"),
    }
    r.read_only = true;
    assert_eq!(ops::tap(&r.si, &r.fp(), at(0, 3)).0, TapOutcome::Nothing);
    r.read_only = false;
    r.output(b"\x1b[?1000h\x1b[?1006h");
    assert_eq!(
        ops::tap(&r.si, &r.fp(), at(3, 2)).0,
        TapOutcome::SentToProgram
    );
    assert_eq!(r.take(), b"\x1b[<0;4;3M\x1b[<0;4;3m");
}

// ---------------------------------------------------------------- links

#[test]
fn link_policy() {
    for (url, openable) in [
        ("https://example.org/", true),
        ("http://example.org/a?b", true),
        ("mailto:someone@example.org", true),
        ("HTTPS://example.org/", true),
        ("file:///etc/passwd", false),
        ("ftp://example.org/", false),
        ("javascript:alert(1)", false),
        ("ssh://host", false),
        ("https://", false),
        ("https://exa mple.org", false),
        ("", false),
    ] {
        let l = ops::link_policy(url, true);
        assert_eq!(l.openable, openable, "{url}");
        assert_eq!(l.url, url, "the full URL is shown");
    }
    let session = format!("{}://session/host", crabitty_brand::BINARY_NAME);
    assert!(!ops::link_policy(&session, true).openable);
}

#[test]
fn osc8_links_show_their_target_not_their_text() {
    let mut r = Rig::new(40, 5);
    r.output(b"\x1b]8;;https://evil.example/\x1b\\https://bank.example\x1b]8;;\x1b\\ ok");
    let l = ops::link_at(&r.si, &r.fp(), at(3, 0)).unwrap();
    assert_eq!(l.url, "https://evil.example/");
    assert!(l.explicit && l.openable);
    assert!(ops::link_at(&r.si, &r.fp(), at(25, 0)).is_none());
    r.output(b"\r\n\x1b]8;;file:///tmp/x\x1b\\file\x1b]8;;\x1b\\");
    let l = ops::link_at(&r.si, &r.fp(), at(1, 1)).unwrap();
    assert_eq!(l.url, "file:///tmp/x");
    assert!(l.explicit && !l.openable);
}

// ------------------------------------------------------------ selection

fn info(r: &Rig) -> SelectionInfo {
    r.selections().pop().flatten().expect("a selection")
}

#[test]
fn long_press_selects_a_word_with_handle_geometry() {
    let mut r = Rig::new(40, 5);
    r.output(b"one two_three four\r\n");
    r.si.finish(Some(ops::long_press(&r.si, &r.fp(), at(6, 0))));
    let i = info(&r);
    // "two_three" is columns 4..13: start at the top of row 0, end at the
    // bottom of row 0.
    assert_eq!(i.start, Point { x: 40.0, y: 0.0 });
    assert_eq!(i.end, Point { x: 130.0, y: 20.0 });
    assert_eq!(i.chars, 9);
    assert_eq!(ops::selection_text(&r.si, &r.fp()).unwrap(), "two_three");
}

#[test]
fn double_tap_expands_word_then_line() {
    let mut r = Rig::new(10, 5);
    // A logical line wrapped over two rows, then another line.
    r.output(b"abc defghijkl\r\nnext\r\n");
    r.si.finish(Some(ops::double_tap(&r.si, &r.fp(), at(1, 0))));
    assert_eq!(ops::selection_text(&r.si, &r.fp()).unwrap(), "abc");
    r.si.finish(Some(ops::double_tap(&r.si, &r.fp(), at(1, 0))));
    assert_eq!(
        ops::selection_text(&r.si, &r.fp()).unwrap(),
        "abc defghijkl"
    );
    let i = info(&r);
    assert_eq!(i.start, Point { x: 0.0, y: 0.0 });
    // Ends after the last column of the wrapped row 1 (the line's end).
    assert_eq!(i.end.y, 40.0);
    // A double tap elsewhere starts again with a word.
    r.si.finish(Some(ops::double_tap(&r.si, &r.fp(), at(1, 2))));
    assert_eq!(ops::selection_text(&r.si, &r.fp()).unwrap(), "next");
}

#[test]
fn handles_move_by_cell_boundaries() {
    let mut r = Rig::new(40, 5);
    r.output(b"alpha beta gamma\r\nsecond row");
    r.si.finish(Some(ops::long_press(&r.si, &r.fp(), at(7, 0))));
    assert_eq!(ops::selection_text(&r.si, &r.fp()).unwrap(), "beta");
    // End handle into row 1, right half of column 2: boundary 3.
    let to = Point {
        x: 2.0 * 10.0 + 7.0,
        y: 25.0,
    };
    r.si.finish(Some(ops::move_handle(
        &r.si,
        &r.fp(),
        SelectionHandle::End,
        to,
    )));
    assert_eq!(
        ops::selection_text(&r.si, &r.fp()).unwrap(),
        "beta gamma\nsec"
    );
    let i = info(&r);
    assert_eq!(i.start, Point { x: 60.0, y: 0.0 });
    assert_eq!(i.end, Point { x: 30.0, y: 40.0 });
    // Start handle, left half of column 1: boundary 1.
    let to = Point { x: 12.0, y: 3.0 };
    r.si.finish(Some(ops::move_handle(
        &r.si,
        &r.fp(),
        SelectionHandle::Start,
        to,
    )));
    assert_eq!(
        ops::selection_text(&r.si, &r.fp()).unwrap(),
        "lpha beta gamma\nsec"
    );
    // Crossing the other handle swaps the ends.
    let to = Point {
        x: 35.0 * 10.0,
        y: 30.0,
    };
    r.si.finish(Some(ops::move_handle(
        &r.si,
        &r.fp(),
        SelectionHandle::Start,
        to,
    )));
    assert_eq!(ops::selection_text(&r.si, &r.fp()).unwrap(), "ond row");
}

#[test]
fn selection_geometry_follows_the_scroll_position() {
    let mut r = Rig::new(20, 5);
    fill(&mut r, 20);
    r.si.finish(Some(ops::long_press(&r.si, &r.fp(), at(1, 1))));
    let before = info(&r);
    ops::scroll(&r.si, &r.fp(), f32::from(CH) * 2.0);
    r.si.finish(Some(ops::select_all(&r.si, &r.fp())));
    let all = info(&r);
    // Select all starts at the oldest row, far above the view.
    assert!(all.start.y < 0.0);
    assert!(all.chars > 100);
    r.si.finish(Some(ops::long_press(&r.si, &r.fp(), at(1, 1))));
    let after = info(&r);
    assert_eq!(before.start.y, after.start.y);
    assert_ne!(
        ops::selection_text(&r.si, &r.fp()),
        None,
        "the scrolled word is selected"
    );
}

#[test]
fn tap_and_clear_end_the_selection() {
    let mut r = Rig::new(20, 5);
    r.output(b"word");
    r.si.finish(Some(ops::long_press(&r.si, &r.fp(), at(1, 0))));
    r.emitted();
    r.si.finish(Some(ops::tap(&r.si, &r.fp(), at(10, 3))));
    assert_eq!(r.selections(), [None]);
    assert!(ops::selection_text(&r.si, &r.fp()).is_none());
    // Clearing an empty selection says nothing.
    r.si.finish(Some(r.si.clear_selection()));
    assert!(r.selections().is_empty());
    // A handle with no selection does nothing.
    r.si.finish(Some(ops::move_handle(
        &r.si,
        &r.fp(),
        SelectionHandle::End,
        at(3, 3),
    )));
    assert!(r.selections().is_empty());
}

// --------------------------------------------------------------- search

#[test]
fn search_finds_steps_and_reveals_matches() {
    let mut r = Rig::new(20, 5);
    for i in 0..40 {
        let s = if i % 10 == 0 {
            format!("needle{i}\r\n")
        } else {
            format!("hay{i}\r\n")
        };
        r.output(s.as_bytes());
    }
    let fp = r.fp();
    let s = ops::search(&r.si, &fp, "needle", true);
    assert_eq!(s.matches, 4);
    assert!(s.complete);
    // The newest match first, scrolled into view.
    assert_eq!(s.current, 4);
    let s = ops::search(&r.si, &fp, "needle", true);
    assert_eq!(s.current, 3);
    let t = r.pane.lock();
    assert!(r.si.scrolled_back(&r.pane, &t) > 0);
    drop(t);
    let s = ops::search(&r.si, &fp, "needle", false);
    assert_eq!(s.current, 4);
    let s = ops::search(&r.si, &fp, "needle", false);
    assert_eq!(s.current, 1, "wraps");
    // Smart case: an upper-case letter makes it exact.
    assert_eq!(ops::search(&r.si, &fp, "NEEDLE", true).matches, 0);
    assert_eq!(ops::search(&r.si, &fp, "Hay1", true).matches, 0);
    // hay1 and hay11 to hay19.
    assert_eq!(ops::search(&r.si, &fp, "hay1", true).matches, 10);
    let s = ops::search(&r.si, &fp, "", true);
    assert_eq!((s.matches, s.current, s.complete), (0, 0, true));
    r.si.search_end();
    assert!(r.si.lock().search.is_none());
}

// -------------------------------------------------- accessibility, font

#[test]
fn visible_text_is_the_view_rows_trimmed() {
    let mut r = Rig::new(20, 5);
    r.output(b"top   \r\n\r\n  mid  \r\n");
    assert_eq!(ops::visible_text(&r.si, &r.fp()), "top\n\n  mid");
    fill(&mut r, 10);
    ops::scroll(&r.si, &r.fp(), f32::from(CH));
    let text = ops::visible_text(&r.si, &r.fp());
    assert!(text.starts_with("line5\n"), "{text:?}");
}

#[test]
fn font_size_is_clamped_and_taken_once() {
    let si = SessionInput::default();
    si.set_font_size(2.0);
    assert_eq!(si.take_font_size(), Some(6.0));
    assert_eq!(si.take_font_size(), None);
    si.set_font_size(100.0);
    si.set_font_size(f32::NAN);
    assert_eq!(si.take_font_size(), Some(32.0));
    assert_eq!(si.font_size(), Some(32.0));
}

#[test]
fn cursor_rect_is_the_cursor_cell() {
    let mut r = Rig::new(20, 5);
    r.output(b"ab\r\ncd");
    let rect = ops::cursor_rect(&r.si, &r.fp()).unwrap();
    assert_eq!((rect.x, rect.y, rect.w, rect.h), (20.0, 20.0, 10.0, 20.0));
}
