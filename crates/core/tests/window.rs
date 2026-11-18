//! `TerminalWindow` behaviour without a PTY (renderer spec sections 9 and
//! 11.4): selection and copy, mouse reporting and scrolling, OSC 52 policy,
//! clipboard answers, hot reload, exit handling, resize, title and bell.

mod support;

use std::time::Instant;

use hermitty_config::model::{OnExit, Osc52Read, Osc52Write};
use hermitty_config::{Change, ReloadEvent};
use hermitty_core::{
    ClipboardKind, InputEvent, KeyInput, MouseInput, MouseInputKind, PointerShape, ScrollInput,
};
use hermitty_pty::ExitStatus;
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, MouseButton};
use support::{Harness, config};

fn press(h: &mut Harness, col: u16, row: u16, clicks: u8, mods: Modifiers) {
    let (x, y) = h.cell_center(col, row);
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Press(MouseButton::Left),
        x,
        y,
        mods,
        clicks,
    }));
}

fn drag_to(h: &mut Harness, col: u16, row: u16) {
    let (x, y) = h.cell_center(col, row);
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Motion,
        x: x + 4.0, // right half: the boundary after the cell
        y,
        mods: Modifiers::NONE,
        clicks: 0,
    }));
}

fn release(h: &mut Harness, col: u16, row: u16) {
    let (x, y) = h.cell_center(col, row);
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Release(MouseButton::Left),
        x: x + 4.0,
        y,
        mods: Modifiers::NONE,
        clicks: 0,
    }));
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

const CS: Modifiers = Modifiers(Modifiers::CTRL.0 | Modifiers::SHIFT.0);

#[test]
fn drag_selects_sets_primary_and_copy_uses_clipboard() {
    let mut h = Harness::new(20, 5);
    h.output(b"hello world\r\nsecond line");
    press(&mut h, 0, 0, 1, Modifiers::NONE);
    drag_to(&mut h, 4, 0);
    release(&mut h, 4, 0);
    assert_eq!(
        h.host.clipboard,
        [(ClipboardKind::Primary, "hello".to_owned())]
    );
    key(&mut h, Key::Char('c'), CS, "");
    assert_eq!(
        h.host.clipboard.last(),
        Some(&(ClipboardKind::Clipboard, "hello".to_owned()))
    );
    // Nothing was typed.
    assert!(h.written().is_empty());
    // A click without a drag clears the selection.
    press(&mut h, 3, 1, 1, Modifiers::NONE);
    h.send(InputEvent::Mouse(MouseInput {
        kind: MouseInputKind::Release(MouseButton::Left),
        x: h.cell_center(3, 1).0,
        y: h.cell_center(3, 1).1,
        mods: Modifiers::NONE,
        clicks: 0,
    }));
    assert!(h.window.selection().is_none());
}

#[test]
fn double_and_triple_click() {
    let mut h = Harness::new(30, 3);
    h.output(b"ls /usr/local/bin now\r\nx");
    press(&mut h, 6, 0, 2, Modifiers::NONE);
    release(&mut h, 6, 0);
    assert_eq!(h.window.selection_text().as_deref(), Some("/usr/local/bin"));
    press(&mut h, 6, 0, 3, Modifiers::NONE);
    release(&mut h, 6, 0);
    assert_eq!(
        h.window.selection_text().as_deref(),
        Some("ls /usr/local/bin now")
    );
}

#[test]
fn copy_on_select_and_block_selection() {
    let mut c = config();
    c.clipboard.copy_on_select = true;
    let mut h = Harness::with_config(10, 3, c);
    h.output(b"0123456789\r\nabcdefghij\r\nABCDEFGHIJ");
    press(&mut h, 2, 0, 1, Modifiers::ALT);
    drag_to(&mut h, 4, 2);
    release(&mut h, 4, 2);
    assert!(
        h.host
            .clipboard
            .contains(&(ClipboardKind::Clipboard, "234\ncde\nCDE".to_owned()))
    );
}

#[test]
fn mouse_reporting_and_shift_override() {
    let mut h = Harness::new(20, 5);
    h.output(b"\x1b[?1000h\x1b[?1006h");
    assert!(h.host.pointers.is_empty() || h.host.pointers.last() == Some(&PointerShape::Default));
    press(&mut h, 3, 1, 1, Modifiers::NONE);
    release(&mut h, 3, 1);
    assert_eq!(h.written(), b"\x1b[<0;4;2M\x1b[<0;4;2m");
    // Shift selects instead of reporting.
    let shift = Modifiers::SHIFT;
    press(&mut h, 0, 0, 1, shift);
    assert!(h.written().is_empty());
    assert!(h.window.selection().is_some());
}

#[test]
fn motion_reports_once_per_cell() {
    let mut h = Harness::new(20, 5);
    h.output(b"\x1b[?1003h\x1b[?1006h");
    for dx in [0.0, 2.0, 3.0] {
        let (x, y) = h.cell_center(5, 2);
        h.send(InputEvent::Mouse(MouseInput {
            kind: MouseInputKind::Motion,
            x: x - 3.0 + dx,
            y,
            mods: Modifiers::NONE,
            clicks: 0,
        }));
    }
    assert_eq!(h.written(), b"\x1b[<35;6;3M");
}

#[test]
fn wheel_scrolls_history_reports_or_sends_arrows() {
    let mut h = Harness::new(10, 3);
    for i in 0..20 {
        h.output(format!("line{i}\r\n").as_bytes());
    }
    let wheel = |lines: f64| {
        InputEvent::Scroll(ScrollInput {
            lines,
            columns: 0.0,
            x: 5.0,
            y: 5.0,
            mods: Modifiers::NONE,
            precise: false,
        })
    };
    h.send(wheel(3.0));
    assert_eq!(h.window.scroll_back(), 3);
    // New output does not move a scrolled-back viewport.
    h.output(b"more\r\n");
    assert_eq!(h.window.scroll_back(), 4);
    h.send(wheel(-100.0));
    assert_eq!(h.window.scroll_back(), 0);
    // Shift+PageUp scrolls a page; typing goes back to the bottom.
    key(
        &mut h,
        Key::Named(hermitty_vt_core::input::NamedKey::PageUp),
        Modifiers::SHIFT,
        "",
    );
    assert_eq!(h.window.scroll_back(), 3);
    key(&mut h, Key::Char('x'), Modifiers::NONE, "x");
    assert_eq!(h.window.scroll_back(), 0);
    assert_eq!(h.written(), b"x");
    assert_eq!(h.host.pointers.last(), Some(&PointerShape::Hidden));

    // Tracking: one wheel report per notch (3 lines).
    h.output(b"\x1b[?1000h\x1b[?1006h");
    h.send(wheel(6.0));
    let w = h.written();
    assert_eq!(w, b"\x1b[<64;1;1M\x1b[<64;1;1M");
    h.output(b"\x1b[?1000l");
    // Alternate screen with mode 1007: one arrow per line.
    h.output(b"\x1b[?1049h\x1b[?1007h");
    h.send(wheel(-2.0));
    assert_eq!(h.written(), b"\x1b[B\x1b[B");
}

#[test]
fn osc52_write_policy_is_live() {
    let mut h = Harness::new(20, 3);
    // "hi" in base64.
    h.output(b"\x1b]52;c;aGk=\x07");
    assert_eq!(
        h.host.clipboard,
        [(ClipboardKind::Clipboard, "hi".to_owned())]
    );
    h.output(b"\x1b]52;p;aGk=\x07");
    assert_eq!(
        h.host.clipboard.last(),
        Some(&(ClipboardKind::Primary, "hi".to_owned()))
    );
    let mut c = config();
    c.clipboard.osc52_write = Osc52Write::Deny;
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    h.output(b"\x1b]52;c;aGk=\x07");
    assert_eq!(h.host.clipboard.len(), 2);
}

/// `clipboard.osc52_write = "deny"` from the start (threat model check 7):
/// a local pane's OSC 52 writes reach neither selection.
#[test]
fn osc52_write_deny_drops_local_pane_writes() {
    let mut c = config();
    c.clipboard.osc52_write = Osc52Write::Deny;
    let mut h = Harness::with_config(20, 3, c);
    h.output(b"\x1b]52;c;aGk=\x07\x1b]52;p;aGk=\x07\x1b]52;cp;aGk=\x1b\\");
    assert!(h.host.clipboard.is_empty(), "{:?}", h.host.clipboard);
    assert!(h.written().is_empty(), "nothing is answered");
}

#[test]
fn osc52_read_asks_once_and_answers() {
    let mut h = Harness::new(20, 3);
    h.output(b"\x1b]52;c;?\x07");
    assert_eq!(h.host.prompts.len(), 1);
    // A second request while the prompt is open is refused at once.
    h.output(b"\x1b]52;c;?\x07");
    assert_eq!(h.host.prompts.len(), 1);
    let refused = h.written();
    assert!(
        refused.is_empty() || refused.starts_with(b"\x1b]52;"),
        "{refused:?}"
    );
    let id = h.host.prompts[0];
    h.window.answer_clipboard_prompt(id, true);
    h.wake();
    let (kind, token) = *h.host.reads.last().expect("clipboard read after allow");
    assert_eq!(kind, ClipboardKind::Clipboard);
    h.window.clipboard_text(token, Some("secret".into()));
    let reply = h.written();
    // "secret" in base64.
    assert!(
        reply.windows(8).any(|w| w == b"c2VjcmV0"),
        "{}",
        String::from_utf8_lossy(&reply)
    );

    // Deny: no read, a refusal (or nothing) only.
    h.output(b"\x1b]52;c;?\x07");
    let id = *h.host.prompts.last().unwrap();
    let reads = h.host.reads.len();
    h.window.answer_clipboard_prompt(id, false);
    h.wake();
    assert_eq!(h.host.reads.len(), reads);
    assert!(!h.written().windows(4).any(|w| w == b"c2Vj"));

    // Policy deny: never prompts; allow: reads directly.
    let mut c = config();
    c.clipboard.osc52_read = Osc52Read::Deny;
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c.clone()),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    let prompts = h.host.prompts.len();
    h.output(b"\x1b]52;c;?\x07");
    assert_eq!(h.host.prompts.len(), prompts);
    c.clipboard.osc52_read = Osc52Read::Allow;
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    let reads = h.host.reads.len();
    h.output(b"\x1b]52;c;?\x07");
    assert_eq!(h.host.reads.len(), reads + 1);
    assert_eq!(h.host.prompts.len(), prompts);
}

#[test]
fn reload_banner_and_live_changes() {
    let mut h = Harness::new(20, 3);
    let diag = hermitty_config::Diagnostic {
        severity: hermitty_config::Severity::Error,
        layer: hermitty_config::Layer::User,
        file: Some("/c/config.toml".into()),
        line: 3,
        column: 7,
        message: "bad value".into(),
    };
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Rejected {
            diagnostics: vec![diag.clone(), diag],
        },
    );
    let b = h.window.banner().unwrap().to_owned();
    assert!(b.contains("/c/config.toml:3:7"), "{b}");
    assert!(b.ends_with("(1 more)"), "{b}");
    // The banner is drawn over the top row.
    let img = h.render();
    let row0 = &img.pixels[(img.width * 4 * 4) as usize..(img.width * 4 * 5) as usize];
    assert!(
        row0.chunks(4).any(|p| p[0] > 0x80 && p[1] < 0x40),
        "no red banner"
    );
    // A successful load with no changes clears it (config contract).
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(config()),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    assert_eq!(h.window.banner(), None);

    // Live colour change reaches the engine.
    let mut c = config();
    c.colors.background = hermitty_config::ColorValue::new(0x10, 0x20, 0x30);
    let changes: Vec<Change> = hermitty_config::diff(&config(), &c);
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes,
            warnings: Vec::new(),
        },
    );
    let img = h.render();
    assert_eq!(&img.pixels[0..4], &[0x10, 0x20, 0x30, 0xff]);

    // Live key bindings.
    let mut c = config();
    c.keybinds
        .insert("ctrl+shift+c".into(), hermitty_config::Action::None.into());
    h.window.config_reloaded(
        &mut h.host,
        ReloadEvent::Applied {
            config: Box::new(c),
            changes: Vec::new(),
            warnings: Vec::new(),
        },
    );
    key(&mut h, Key::Char('c'), CS, "");
    assert!(
        !h.written().is_empty(),
        "ctrl+shift+c now reaches the program"
    );
}

#[test]
fn font_size_bindings_resize_the_grid() {
    let mut h = Harness::new(40, 10);
    let before = h.window.geometry();
    let mut plus = KeyEvent {
        key: Key::Char('='),
        mods: CS,
        kind: KeyEventKind::Press,
        shifted: Some('+'),
        base_layout: None,
        text: String::new(),
    };
    for _ in 0..4 {
        h.send(InputEvent::Key(KeyInput {
            event: plus.clone(),
            physical: None,
        }));
    }
    let after = h.window.geometry();
    assert!(after.cell_height > before.cell_height);
    assert!(after.grid.rows < before.grid.rows);
    // The engine and the PTY follow.
    assert_eq!(h.window.pane().lock().size(), after.grid);
    let sizes = h.sink.sizes.lock().unwrap().clone();
    assert_eq!(
        sizes.last().map(|s| (s.cols, s.rows)),
        Some((after.grid.cols, after.grid.rows))
    );
    plus.key = Key::Char('0');
    plus.mods = Modifiers::CTRL;
    h.send(InputEvent::Key(KeyInput {
        event: plus,
        physical: None,
    }));
    assert_eq!(h.window.geometry().grid, before.grid);
}

#[test]
fn surface_resize_reaches_engine_and_source() {
    let mut h = Harness::new(20, 5);
    let g = h.window.geometry();
    let mut s = g.surface;
    s.width += u32::from(g.cell_width) * 10;
    s.height += u32::from(g.cell_height) * 2;
    h.window.surface_changed(&mut h.host, s);
    let size = h.window.pane().lock().size();
    assert_eq!((size.cols, size.rows), (30, 7));
    let last = *h.sink.sizes.lock().unwrap().last().unwrap();
    assert_eq!((last.cols, last.rows), (30, 7));
    assert_eq!(last.pixel_width, 30 * g.cell_width);
}

#[test]
fn a_drag_reaches_the_pty_once_with_its_last_size() {
    // The engine follows every size at once; the PTY (the shell's
    // SIGWINCH) only gets the size that stayed for the debounce.
    let mut h = Harness::new(40, 10);
    h.window
        .set_pty_resize_debounce(std::time::Duration::from_millis(100));
    let g = h.window.geometry();
    let before = h.sink.sizes.lock().unwrap().len();
    for cols in [38u16, 35, 31, 30] {
        let mut s = g.surface;
        s.width = u32::from(g.cell_width) * u32::from(cols)
            + (g.surface.width - u32::from(g.cell_width) * u32::from(g.grid.cols));
        h.window.surface_changed(&mut h.host, s);
        h.render();
        assert_eq!(
            h.window.pane().lock().size().cols,
            cols,
            "the engine follows"
        );
    }
    let mut img = hermitty_core::render::Image::new(1, 1);
    let report = h
        .window
        .render(&mut h.backend, &mut img, std::time::Instant::now())
        .unwrap();
    assert!(report.wake_at.is_some(), "a wake for the held size");
    assert_eq!(
        h.sink.sizes.lock().unwrap().len(),
        before,
        "no SIGWINCH yet"
    );
    std::thread::sleep(std::time::Duration::from_millis(120));
    h.render();
    let sizes = h.sink.sizes.lock().unwrap().clone();
    assert_eq!(sizes.len(), before + 1, "{sizes:?}");
    assert_eq!(sizes.last().map(|s| s.cols), Some(30));
    h.render();
    assert_eq!(h.sink.sizes.lock().unwrap().len(), before + 1, "once");
}

#[test]
fn title_bell_notification_and_size_request() {
    let mut h = Harness::new(20, 3);
    // Phase 3: notifications pass the policy (daily-driver spec 11), which
    // by default shows them only while the window is not focused, and name
    // the source tab.
    h.output(b"\x1b]777;notify;T;B\x07");
    assert!(h.host.notifications.is_empty(), "focused: not shown");
    h.send(InputEvent::Focus(false));
    h.output(b"\x1b]2;hel\tlo\x07\x07\x07\x1b]777;notify;T;B\x07");
    assert_eq!(h.host.titles.last().map(String::as_str), Some("hello"));
    assert_eq!(h.host.bells, 1);
    assert_eq!(
        h.host.notifications,
        [("T".to_owned(), "B\nin hello".to_owned())]
    );
    // DECCOLM with mode 40.
    h.output(b"\x1b[?40h\x1b[?3h");
    assert_eq!(h.host.surface_requests.len(), 1);
    // Until the shell answers, the program keeps its 132 columns.
    let _ = h.render();
    assert_eq!(h.window.pane().lock().size().cols, 132);
    // The shell could not resize (maximised): it reports the old surface,
    // and the window's grid wins.
    let s = h.window.geometry().surface;
    h.window.surface_changed(&mut h.host, s);
    assert_eq!(h.window.pane().lock().size().cols, 20);
}

#[test]
fn exit_closes_or_holds() {
    let mut h = Harness::new(20, 3);
    h.input
        .post(hermitty_core::PaneEvent::Exited(Some(ExitStatus {
            code: Some(0),
            signal: None,
        })));
    h.wake();
    assert!(h.host.closed.is_some());

    let mut c = config();
    c.shell.on_exit = OnExit::HoldOnError;
    let mut h = Harness::with_config(20, 3, c);
    let failed = ExitStatus {
        code: Some(3),
        signal: None,
    };
    h.input.post(hermitty_core::PaneEvent::Exited(Some(failed)));
    h.wake();
    assert!(h.host.closed.is_none());
    assert!(h.window.banner().unwrap().contains("code 3"));
    // Any key closes; nothing is written to the dead program.
    key(&mut h, Key::Char('q'), Modifiers::NONE, "q");
    assert_eq!(h.host.closed, Some(Some(failed)));
    assert!(h.written().is_empty());
}

#[test]
fn replies_are_written_back() {
    let mut h = Harness::new(20, 3);
    h.output(b"ab\x1b[6n\x1b[c");
    let w = h.written();
    assert!(
        w.starts_with(b"\x1b[1;3R"),
        "{}",
        String::from_utf8_lossy(&w)
    );
    assert!(w.windows(3).any(|x| x == b"\x1b[?"), "DA reply");
}

#[test]
fn render_reports_first_content_once() {
    let mut h = Harness::new(20, 3);
    let mut backend = hermitty_core::render::SoftBackend::new();
    let mut img = hermitty_core::render::Image::new(1, 1);
    let r = h
        .window
        .render(&mut backend, &mut img, Instant::now())
        .unwrap();
    assert!(!r.first_content);
    h.output(b"$ ");
    let r = h
        .window
        .render(&mut backend, &mut img, Instant::now())
        .unwrap();
    assert!(r.first_content && r.drew);
    let r = h
        .window
        .render(&mut backend, &mut img, Instant::now())
        .unwrap();
    assert!(!r.first_content && !r.drew);
    // A synchronized update holds the frame and asks for a timed render.
    h.output(b"\x1b[?2026hxyz");
    let r = h
        .window
        .render(&mut backend, &mut img, Instant::now())
        .unwrap();
    assert!(r.wake_at.is_some());
}

#[test]
fn ime_preedit_is_drawn_and_hides_the_cursor() {
    let mut h = Harness::new(20, 3);
    h.output(b"$ ");
    let plain = h.render();
    h.send(InputEvent::Ime(hermitty_core::ImeEvent::Preedit {
        text: "ab".into(),
        caret: Some(1),
        highlight: Some((0, 1)),
    }));
    assert!(!h.host.ime_areas.is_empty());
    let with = h.render();
    assert_ne!(plain, with);
    // Out-of-range caret and highlight from a misbehaving IME are ignored.
    h.send(InputEvent::Ime(hermitty_core::ImeEvent::Preedit {
        text: "é".into(),
        caret: Some(1),
        highlight: Some((5, 2)),
    }));
    let _ = h.render();
}

#[test]
fn cursor_blinks_only_when_enabled_and_asked() {
    // Spec 7.2: `cursor.blink` applies while the program has not chosen a
    // style; a style chosen with DECSCUSR 1-6 blinks only when it asks.
    let blink_timer = |c: hermitty_config::Config, setup: &[u8]| {
        let mut h = Harness::with_config(10, 2, c);
        h.output(setup);
        let t0 = Instant::now();
        h.window.on_wake(&mut h.host, t0);
        h.host.wakes.last().copied().map(|at| {
            let before = h.render();
            h.window.on_wake(&mut h.host, at);
            assert_ne!(before, h.render(), "blink phase flipped");
        })
    };
    let mut c = config();
    c.cursor.blink = true;
    c.cursor.blink_interval_ms = 100;
    assert!(
        blink_timer(c.clone(), b"").is_some(),
        "not chosen: configured blink"
    );
    assert!(
        blink_timer(c.clone(), b"\x1b[2 q").is_none(),
        "steady block chosen"
    );
    assert!(
        blink_timer(c.clone(), b"\x1b[6 q").is_none(),
        "steady bar chosen"
    );
    assert!(
        blink_timer(c.clone(), b"\x1b[1 q").is_some(),
        "blinking block chosen"
    );
    assert!(
        blink_timer(c.clone(), b"\x1b[2 q\x1b[0 q").is_some(),
        "DECSCUSR 0"
    );
    // Mode 12 reset (xterm's cnorm) does not override the configuration.
    assert!(
        blink_timer(c.clone(), b"\x1b[?12l").is_some(),
        "mode 12 alone"
    );
    c.cursor.blink = false;
    assert!(blink_timer(c.clone(), b"").is_none(), "blinking disabled");
    assert!(
        blink_timer(c, b"\x1b[1 q").is_none(),
        "disabled whatever the program asks"
    );
}
