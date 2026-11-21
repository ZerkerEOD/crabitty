//! Toasts: the short confirmations a window draws over its content. What
//! shows one (the copy action, a program's allowed clipboard write, a
//! clean config reload) and what does not, how one replaces another, how
//! it ends through the frame report, the `window.toasts` switch, and that
//! clicks and keys never see it.

mod support;

use std::time::{Duration, Instant};

use crabitty_config::model::Osc52Write;
use crabitty_config::{ActionRef, ReloadEvent, Sources};
use crabitty_core::chrome::ChromeHit;
use crabitty_core::render::Image;
use crabitty_core::{
    ClipboardKind, InputEvent, KeyInput, MouseInput, MouseInputKind, RenderReport, TerminalWindow,
};
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton, NamedKey};
use support::{Harness, config};

const COPIED: &str = "Copied";
const PROGRAM_COPIED: &str = "A program copied to the clipboard";
const CONFIG_RELOADED: &str = "Config reloaded";

/// OSC 52: "hi" for the clipboard.
const WRITE: &[u8] = b"\x1b]52;c;aGk=\x07";

const CS: Modifiers = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);

fn mouse(h: &mut Harness, kind: MouseInputKind, x: f64, y: f64, clicks: u8) {
    h.send(InputEvent::Mouse(MouseInput {
        kind,
        x,
        y,
        mods: Modifiers::NONE,
        clicks,
    }));
}

/// Drags from the start of one cell to the end of another.
fn select(h: &mut Harness, from: (u16, u16), to: (u16, u16)) {
    let (x, y) = h.cell_center(from.0, from.1);
    mouse(h, MouseInputKind::Press(MouseButton::Left), x, y, 1);
    let (x, y) = h.cell_center(to.0, to.1);
    mouse(h, MouseInputKind::Motion, x + 4.0, y, 0);
    mouse(h, MouseInputKind::Release(MouseButton::Left), x + 4.0, y, 0);
}

fn key(h: &mut Harness, k: Key, mods: Modifiers, text: &str) {
    h.send(InputEvent::Key(KeyInput {
        event: KeyEvent {
            key: k,
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: text.into(),
        },
        physical: None,
    }));
}

fn act(h: &mut Harness, action: &str) {
    let a = ActionRef::parse(action).expect("valid action");
    h.window.perform(&mut h.host, &a).expect(action);
}

fn frame(h: &mut Harness, now: Instant) -> (Image, RenderReport) {
    let mut img = Image::new(1, 1);
    let report = h
        .window
        .render(&mut h.backend, &mut img, now)
        .expect("soft backend draws");
    (img, report)
}

fn reload(h: &mut Harness, c: crabitty_config::Config) {
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
}

fn without_toasts() -> crabitty_config::Config {
    let mut c = config();
    c.window.toasts = false;
    c
}

// ------------------------------------------------------------------- copy

#[test]
fn copy_says_copied_and_counts_the_lines() {
    let mut h = Harness::new(40, 8);
    h.output(b"hello world\r\nsecond line\r\nthird");
    // Selecting says nothing: only the copy action does.
    select(&mut h, (0, 0), (4, 0));
    assert_eq!(h.window.toast(), None);
    key(&mut h, Key::Char('c'), CS, "");
    assert_eq!(
        h.host.clipboard.last(),
        Some(&(ClipboardKind::Clipboard, "hello".to_owned()))
    );
    assert_eq!(h.window.toast(), Some(COPIED));
    // Two lines, by the action's id (the palette, a menu).
    select(&mut h, (0, 0), (5, 1));
    act(&mut h, "copy");
    assert_eq!(copied_lines(&h), ["hello world", "second"]);
    assert_eq!(h.window.toast(), Some("Copied 2 lines"));
    // Three, from the context menu's Copy.
    select(&mut h, (6, 0), (2, 2));
    let copy = ActionRef::parse("copy").unwrap();
    h.window.menu_selected(&mut h.host, &copy);
    assert_eq!(copied_lines(&h), ["world", "second line", "thi"]);
    assert_eq!(h.window.toast(), Some("Copied 3 lines"));
}

/// The lines last put on the clipboard, without trailing spaces.
fn copied_lines(h: &Harness) -> Vec<String> {
    let (kind, text) = h.host.clipboard.last().expect("something was copied");
    assert_eq!(*kind, ClipboardKind::Clipboard);
    text.lines().map(|l| l.trim_end().to_owned()).collect()
}

#[test]
fn copy_without_a_selection_says_nothing() {
    let mut h = Harness::new(40, 8);
    h.output(b"hello world");
    let redraws = h.host.redraws;
    key(&mut h, Key::Char('c'), CS, "");
    assert!(h.host.clipboard.is_empty(), "{:?}", h.host.clipboard);
    assert_eq!(h.window.toast(), None);
    assert_eq!(h.window.toast_rect(), None);
    assert_eq!(h.host.redraws, redraws, "nothing to draw");
}

#[test]
fn copy_on_select_says_nothing() {
    let mut c = config();
    c.clipboard.copy_on_select = true;
    let mut h = Harness::with_config(40, 8, c);
    h.output(b"hello world");
    select(&mut h, (0, 0), (4, 0));
    assert!(
        h.host
            .clipboard
            .contains(&(ClipboardKind::Clipboard, "hello".to_owned()))
    );
    assert_eq!(h.window.toast(), None);
}

// ------------------------------------------------------- one at a time

#[test]
fn a_new_toast_replaces_the_one_showing() {
    let mut h = Harness::new(40, 8);
    h.output(b"hello world");
    select(&mut h, (0, 0), (4, 0));
    act(&mut h, "copy");
    assert_eq!(h.window.toast(), Some(COPIED));
    let first = h.window.toast_rect().expect("drawn");
    h.output(WRITE);
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));
    let second = h.window.toast_rect().expect("drawn");
    assert!(second[2] > first[2], "{first:?} then {second:?}");
    act(&mut h, "copy");
    assert_eq!(h.window.toast(), Some(COPIED));
    assert_eq!(h.window.toast_rect(), Some(first));
    // The replacement has its own full time.
    let now = Instant::now();
    let (_, r) = frame(&mut h, now);
    let end = r.wake_at.expect("a toast shows");
    assert!(end > now + TerminalWindow::TOAST_TIME - Duration::from_millis(500));
}

// ------------------------------------------------------------------- time

#[test]
fn it_goes_after_its_time_and_the_frame_report_says_when() {
    let mut h = Harness::new(40, 8);
    h.output(b"hello world\r\nsecond line");
    select(&mut h, (0, 0), (4, 0));
    let (before, r) = frame(&mut h, Instant::now());
    assert_eq!(r.wake_at, None, "nothing is timed without a toast");
    let (wakes, redraws) = (h.host.wakes.len(), h.host.redraws);

    let t0 = Instant::now();
    key(&mut h, Key::Char('c'), CS, "");
    let t1 = Instant::now();
    assert!(h.host.redraws > redraws, "showing it asks for a frame");
    assert_eq!(h.host.wakes.len(), wakes, "and for no wake");

    // The frame that draws it says when it ends.
    let (with, r) = frame(&mut h, t1);
    let end = r.wake_at.expect("the frame says when the toast ends");
    assert!(end >= t0 + TerminalWindow::TOAST_TIME, "{:?}", end - t0);
    assert!(end <= t1 + TerminalWindow::TOAST_TIME, "{:?}", end - t1);
    assert!(r.drew);
    // Only the pill differs from the frame before.
    let [px, py, pw, ph] = h.window.toast_rect().expect("drawn");
    let mut changed = 0;
    for y in 0..with.height {
        for x in 0..with.width {
            let i = ((y * with.width + x) * 4) as usize;
            if with.pixels[i..i + 4] != before.pixels[i..i + 4] {
                assert!(
                    x >= px && x < px + pw && y >= py && y < py + ph,
                    "pixel {x},{y} outside the pill"
                );
                changed += 1;
            }
        }
    }
    assert!(changed > (pw * ph) / 2, "{changed} of {}", pw * ph);

    // Until then every frame draws it and repeats the time.
    let (again, r) = frame(&mut h, end - Duration::from_millis(1));
    assert_eq!(r.wake_at, Some(end));
    assert!(!r.drew, "nothing changed between the two frames");
    assert_eq!(again.pixels, with.pixels);
    assert_eq!(h.window.toast(), Some(COPIED));

    // The frame at its end is drawn without it and times nothing.
    let (after, r) = frame(&mut h, end);
    assert_eq!(h.window.toast(), None);
    assert_eq!(h.window.toast_rect(), None);
    assert_eq!(r.wake_at, None);
    assert!(r.drew);
    assert_eq!(after.pixels, before.pixels);
    assert_eq!(h.host.wakes.len(), wakes, "no wake was scheduled for it");
    let (_, r) = frame(&mut h, end + Duration::from_secs(1));
    assert!(!r.drew);
}

// ---------------------------------------------------------------- setting

#[test]
fn with_the_setting_off_there_is_none() {
    let mut h = Harness::with_config(40, 8, without_toasts());
    h.output(b"hello world");
    select(&mut h, (0, 0), (4, 0));
    let redraws = h.host.redraws;
    act(&mut h, "copy");
    assert_eq!(
        h.host.clipboard.last(),
        Some(&(ClipboardKind::Clipboard, "hello".to_owned()))
    );
    assert_eq!(h.window.toast(), None);
    assert_eq!(h.host.redraws, redraws);
    h.output(WRITE);
    assert_eq!(
        h.host.clipboard.last(),
        Some(&(ClipboardKind::Clipboard, "hi".to_owned()))
    );
    assert_eq!(h.window.toast(), None);
    let (_, r) = frame(&mut h, Instant::now());
    assert_eq!(r.wake_at, None);
}

#[test]
fn the_setting_is_live() {
    let mut h = Harness::new(40, 8);
    h.output(b"hello world");
    select(&mut h, (0, 0), (4, 0));
    act(&mut h, "copy");
    assert_eq!(h.window.toast(), Some(COPIED));
    // Turned off: the one showing goes with it.
    reload(&mut h, without_toasts());
    assert_eq!(h.window.toast(), None);
    act(&mut h, "copy");
    assert_eq!(h.window.toast(), None);
    // And on again. A reload that was not asked for says nothing.
    reload(&mut h, config());
    assert_eq!(h.window.toast(), None);
    act(&mut h, "copy");
    assert_eq!(h.window.toast(), Some(COPIED));
}

// ----------------------------------------------------------------- OSC 52

#[test]
fn a_program_copying_is_said_only_when_the_write_is_allowed() {
    let mut h = Harness::new(40, 8);
    h.output(WRITE);
    assert_eq!(
        h.host.clipboard,
        [(ClipboardKind::Clipboard, "hi".to_owned())]
    );
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));

    // The primary selection is a copy too.
    let mut h = Harness::new(40, 8);
    h.output(b"\x1b]52;p;aGk=\x07");
    assert_eq!(
        h.host.clipboard,
        [(ClipboardKind::Primary, "hi".to_owned())]
    );
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));

    // Refused by the policy: no write, no toast.
    let mut c = config();
    c.clipboard.osc52_write = Osc52Write::Deny;
    let mut h = Harness::with_config(40, 8, c);
    h.output(WRITE);
    h.output(b"\x1b]52;p;aGk=\x07");
    assert!(h.host.clipboard.is_empty(), "{:?}", h.host.clipboard);
    assert_eq!(h.window.toast(), None);

    // The policy is live: allowed, then refused.
    let mut h = Harness::new(40, 8);
    let mut c = config();
    c.clipboard.osc52_write = Osc52Write::Deny;
    reload(&mut h, c);
    h.output(WRITE);
    assert_eq!(h.window.toast(), None);
    reload(&mut h, config());
    h.output(WRITE);
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));
}

/// A write with nothing in it only clears the clipboard: nothing was
/// copied, so nothing is said.
#[test]
fn a_program_clearing_the_clipboard_says_nothing() {
    let mut h = Harness::new(40, 8);
    h.output(b"\x1b]52;c;\x07");
    assert_eq!(
        h.host.clipboard,
        [(ClipboardKind::Clipboard, String::new())]
    );
    assert_eq!(h.window.toast(), None);
}

// ------------------------------------------------------------------ input

/// What a window did with a double click, a key, a right click and, with
/// mouse reporting on, a press, all at one point.
#[derive(Debug, PartialEq)]
struct Seen {
    hit: ChromeHit,
    selected: Option<String>,
    clipboard: Vec<(ClipboardKind, String)>,
    typed: Vec<u8>,
    menus: usize,
    reported: Vec<u8>,
}

fn poke(h: &mut Harness, x: f64, y: f64) -> Seen {
    let hit = h.window.chrome_hit(x, y);
    mouse(h, MouseInputKind::Press(MouseButton::Left), x, y, 2);
    mouse(h, MouseInputKind::Release(MouseButton::Left), x, y, 0);
    let selected = h.window.selection_text();
    h.written();
    key(h, Key::Char('a'), Modifiers::NONE, "a");
    let typed = h.written();
    mouse(h, MouseInputKind::Press(MouseButton::Right), x, y, 1);
    mouse(h, MouseInputKind::Release(MouseButton::Right), x, y, 0);
    let menus = h.host.menus.len();
    // The program asks for mouse reports: the press is its own.
    h.input.feed(b"\x1b[?1000h\x1b[?1006h");
    h.wake();
    h.written();
    mouse(h, MouseInputKind::Press(MouseButton::Left), x, y, 1);
    mouse(h, MouseInputKind::Release(MouseButton::Left), x, y, 0);
    Seen {
        hit,
        selected,
        clipboard: h.host.clipboard.clone(),
        typed,
        menus,
        reported: h.written(),
    }
}

#[test]
fn clicks_and_keys_go_to_what_is_under_it() {
    let text: String = (0..7)
        .map(|i| format!("row{i} abcdefghijklmnopqrstuvwxyz 0123\r\n"))
        .collect();
    let start = |c: crabitty_config::Config| {
        let mut h = Harness::with_config(40, 8, c);
        h.output(text.as_bytes());
        h.output(WRITE);
        h
    };
    let mut with = start(config());
    let mut without = start(without_toasts());
    assert_eq!(with.window.toast(), Some(PROGRAM_COPIED));
    assert_eq!(without.window.toast(), None);
    let [x, y, w, h] = with.window.toast_rect().expect("drawn");
    let (x, y) = (f64::from(x + w / 2), f64::from(y + h / 2));

    let seen = poke(&mut with, x, y);
    assert_eq!(seen, poke(&mut without, x, y));
    // And it was a real click on real text.
    assert_eq!(seen.hit, ChromeHit::Client);
    assert_eq!(seen.selected.as_deref(), Some("abcdefghijklmnopqrstuvwxyz"));
    assert_eq!(seen.typed, b"a");
    assert_eq!(seen.menus, 1);
    assert!(
        seen.reported.starts_with(b"\x1b[<0;"),
        "{:?}",
        seen.reported
    );
    // None of it took the toast away.
    assert_eq!(with.window.toast(), Some(PROGRAM_COPIED));
}

// ------------------------------------------------------------------ place

#[test]
fn it_shrinks_in_a_narrow_window_and_is_left_out_of_a_tiny_one() {
    // Wide enough for the whole text: 33 cells and the two ends.
    let mut h = Harness::new(40, 8);
    h.output(WRITE);
    let surface = h.window.geometry().surface;
    let r = h.window.toast_rect().expect("drawn");
    assert_eq!(r[2], 33 * 10 + 2 * 17);
    assert_eq!(r[0], (surface.width - r[2]) / 2, "centred");
    assert_eq!(r[1] + r[3] + 16, surface.height, "a row above the bottom");

    // Narrower than the text: a cell free on each side, the text is cut.
    let mut h = Harness::new(20, 8);
    h.output(WRITE);
    let surface = h.window.geometry().surface;
    assert_eq!(
        h.window.toast_rect(),
        Some([10, surface.height - 16 - 24, surface.width - 20, 24])
    );

    // No room for four cells of text, or for the pill's height: it is
    // not drawn at all, and the frame is the one without it.
    for (cols, rows) in [(8, 8), (40, 2)] {
        let mut h = Harness::new(cols, rows);
        let (before, _) = frame(&mut h, Instant::now());
        h.output(WRITE);
        assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));
        assert_eq!(h.window.toast_rect(), None, "{cols} by {rows}");
        let (with, _) = frame(&mut h, Instant::now());
        assert_eq!(with.pixels, before.pixels, "{cols} by {rows}");
    }
}

#[test]
fn it_keeps_clear_of_the_search_bar() {
    // Three rows: the bar at the top and the pill at the bottom would
    // share pixels, so the pill is left out while the bar is open.
    let mut h = Harness::new(40, 3);
    h.output(WRITE);
    assert!(h.window.toast_rect().is_some());
    act(&mut h, "search");
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));
    assert_eq!(h.window.toast_rect(), None);
    key(&mut h, Key::Named(NamedKey::Escape), Modifiers::NONE, "");
    assert!(h.window.toast_rect().is_some());

    // With room for both, both show.
    let mut h = Harness::new(40, 8);
    h.output(WRITE);
    act(&mut h, "search");
    assert!(h.window.toast_rect().is_some());
}

#[test]
fn it_sits_between_the_strip_and_the_bottom_of_the_content() {
    let mut h = Harness::new(40, 8);
    let _spawned = support::record_spawns(&mut h.window, h.waker.clone());
    h.output(WRITE);
    let alone = h.window.toast_rect().expect("drawn");
    // A second tab brings the strip: the content, and the pill's centre
    // line with it, are the same width; the bottom edge has not moved.
    act(&mut h, "new_tab");
    assert!(h.window.strip_layout().height() > 0);
    h.output(WRITE);
    assert_eq!(h.window.toast(), Some(PROGRAM_COPIED));
    assert_eq!(h.window.toast_rect(), Some(alone));
    let (x, y) = (f64::from(alone[0] + 1), f64::from(alone[1] + 1));
    assert_eq!(h.window.chrome_hit(x, y), ChromeHit::Client);
}

// ----------------------------------------------------------------- reload

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("toast-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reload_config_says_so_only_when_the_files_load_cleanly() {
    let dir = TempDir::new("reload");
    let user = dir.0.join("config.toml");
    std::fs::write(&user, "[scrollback]\nlines = 1000\n").unwrap();
    let sources = Sources {
        user: Some(user.clone()),
        ..Sources::default()
    };
    let loaded = crabitty_config::load(&sources).expect("the file loads");
    let mut h = Harness::with_config(40, 8, loaded.config);
    h.window.process_state().config().know_sources(&sources);

    // Nothing changed in the file: still a reload that worked.
    act(&mut h, "reload_config");
    assert_eq!(h.window.toast(), Some(CONFIG_RELOADED));
    assert_eq!(h.window.banner(), None);
    // A change.
    std::fs::write(&user, "[scrollback]\nlines = 4321\n").unwrap();
    act(&mut h, "reload_config");
    assert_eq!(h.window.config().scrollback.lines.get(), Some(4321));
    assert_eq!(h.window.toast(), Some(CONFIG_RELOADED));
    // Loaded, with a warning: the banner tells it, the toast of the
    // reload before is gone.
    std::fs::write(&user, "[scrollback]\nlines = 4321\nno_such_key = 1\n").unwrap();
    act(&mut h, "reload_config");
    assert!(h.window.banner().is_some());
    assert_eq!(h.window.toast(), None);
    // Clean again.
    std::fs::write(&user, "[scrollback]\nlines = 4321\n").unwrap();
    act(&mut h, "reload_config");
    assert_eq!(h.window.banner(), None);
    assert_eq!(h.window.toast(), Some(CONFIG_RELOADED));
    // Refused: the banner, the old configuration, no toast.
    std::fs::write(&user, "[scrollback]\nlines = \"many\"\n").unwrap();
    act(&mut h, "reload_config");
    assert!(h.window.banner().is_some_and(|b| b.contains("config.toml")));
    assert_eq!(h.window.config().scrollback.lines.get(), Some(4321));
    assert_eq!(h.window.toast(), None);
    // The reload that turns toasts off says nothing either.
    std::fs::write(&user, "[window]\ntoasts = false\n").unwrap();
    act(&mut h, "reload_config");
    assert_eq!(h.window.banner(), None);
    assert!(!h.window.config().window.toasts);
    assert_eq!(h.window.toast(), None);
}
