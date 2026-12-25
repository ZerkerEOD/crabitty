//! Input routing: keys, IME and paste go to the focused pane; mouse
//! presses and the wheel to the pane under the pointer (a press in an
//! unfocused pane focuses it and acts there as in a focused one; with
//! `splits.focus_follows_mouse` the pointer moving into a pane focuses it,
//! guarded by [`PointerFocus`]); presses on the strip and on dividers are
//! the window's (daily-driver spec sections 3.2, 3.3, 4.2, 14.5).

use std::time::{Duration, Instant};

use crabitty_config::edit::Edit;
use crabitty_config::model::RightClick;
use crabitty_config::{Action, ActionRef};
use crabitty_render::{CellHit, SurfaceSize};
use crabitty_vt_core::grid::RowId;
use crabitty_vt_core::input::{
    KeyEvent, KeyEventKind, Modifiers, MouseButton, MouseEncoding, MouseEvent, MouseEventKind,
    MouseTracking,
};

use super::{AUTOSCROLL_INTERVAL, AUTOSCROLL_MAX_LINES, strip_controls};
use super::{BannerKind, CloseTarget, DIVIDER_GRAB, NoHost, ReadPurpose, TerminalWindow};
use crate::chrome::{CaptionButton, ChromeHit};
use crate::input::{ImeEvent, KeyInput, MouseInput, MouseInputKind, ScrollInput};
use crate::layout::{Axis, PaneId, TabId};
use crate::selection::{GridPoint, Selection, SelectionMode};
use crate::{ClipboardKind, ClipboardToken, Host, InputEvent, MenuItem, PointerShape, PromptId};

/// Where a key goes besides the bindings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTarget {
    Palette,
    Search,
    Pane,
}

fn menu(label: &str, action: &str) -> MenuItem {
    MenuItem::Action {
        label: label.into(),
        action: ActionRef::parse(action).unwrap_or_else(|_| ActionRef::none()),
        chord: None,
        enabled: true,
    }
}

/// What the window keeps about the right button while a program in a
/// pane reports the mouse (`mouse.right_click`).
#[derive(Clone, Debug, Default)]
pub(super) struct RightButton {
    /// The last right press went to the program of this pane: its release
    /// goes there too, wherever the pointer is and whatever is held then.
    to_program: Option<PaneId>,
    /// The right press the window kept from the program to open its menu;
    /// the menu's "Send Right-Click to the Program" sends it after all.
    kept: Option<KeptClick>,
    /// The question about right-clicks was asked in this window in this
    /// run (it is asked at most once per window and run).
    asked: bool,
    /// The bar that asks it, while it shows.
    question: Option<PromptId>,
    /// macOS: a Control+click is taken as a right-click until its release.
    control_click: bool,
}

/// A right press kept from the program, and where it was.
#[derive(Clone, Copy, Debug)]
struct KeptClick {
    pane: PaneId,
    input: MouseInput,
    hit: CellHit,
}

/// How far the pointer must travel, in logical pixels, from where it
/// rested when the focus moved without it (a key, a new split, a closed
/// pane, another tab) before it may take the focus again (our choice; the
/// surface scale multiplies it as it does [`DIVIDER_GRAB`]).
pub(super) const HOVER_TRAVEL: f64 = 8.0;

/// How long a session window waits for the session daemon's word on a
/// focus change the pointer asked for before it no longer counts as on
/// its way (our choice).
pub(super) const POINTER_INTENT_WAIT: Duration = Duration::from_secs(1);

/// A focus change the pointer asked a following session window's session
/// daemon for, not yet answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingFocus {
    /// The pane asked for.
    pub(super) pane: PaneId,
    /// When it was asked.
    pub(super) sent: Instant,
    /// The layout revision the daemon gave the change, once it answered
    /// that it applied it.
    pub(super) rev: Option<u64>,
}

/// What focus follows the pointer needs between events. The focus the
/// pointer last saw is compared with the focus at the next pointer event,
/// so no action has to report a focus change to this code.
#[derive(Clone, Debug, Default)]
pub(super) struct PointerFocus {
    /// The pointer at the last event; `None` before the first event after
    /// it entered, after it left, and after the surface changed.
    pub(super) last: Option<(f64, f64)>,
    /// The last event was at another position than the one before it.
    pub(super) moved: bool,
    /// The buttons down, a bit each, from the raw presses and releases;
    /// cleared when the pointer leaves, when the window loses the
    /// keyboard and (for the button) when a native menu takes the release.
    pub(super) buttons: u16,
    /// The tab and focused pane the pointer last saw or made.
    pub(super) known: Option<(TabId, PaneId)>,
    /// Where the pointer rested when the focus moved without it: it takes
    /// the focus only after travelling more than [`HOVER_TRAVEL`] from
    /// here.
    pub(super) anchor: Option<(f64, f64)>,
    /// A following session window's focus change on its way.
    pub(super) pending: Option<PendingFocus>,
    /// The pane the pointer moved into while `pending` was on its way to
    /// another: asked for once `pending` is answered.
    pub(super) queued: Option<PaneId>,
    /// The pane of an earlier focus change of the pointer's that a press
    /// overtook before its document came: that document is still the
    /// pointer's own, not a focus change made without it.
    pub(super) overtaken: Option<PaneId>,
}

impl PendingFocus {
    /// `pane` asked for at `sent`.
    pub(super) fn new(pane: PaneId, sent: Instant) -> Self {
        Self {
            pane,
            sent,
            rev: None,
        }
    }
}

/// The bit of `b` in [`PointerFocus::buttons`].
fn button_bit(b: MouseButton) -> u16 {
    let n = match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 3,
        MouseButton::WheelDown => 4,
        MouseButton::WheelLeft => 5,
        MouseButton::WheelRight => 6,
        MouseButton::Back => 7,
        MouseButton::Forward => 8,
    };
    1 << n
}

/// How a pointer event reaches [`TerminalWindow::pane_mouse_as`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// In the focused pane (or one a drag or a press began in).
    Focused,
    /// The press that focuses the pane; `was` had the focus before it.
    Focusing { was: PaneId },
    /// The pointer moving over a pane without the focus: its link and its
    /// pointer shape, nothing reported to its program.
    Hover,
}

/// Whether a right press in a pane whose program reports the mouse opens
/// the window's menu (`true`) or goes to the program (`false`). Holding
/// Shift does the other one. `ask` opens the menu until the person
/// chooses.
pub(super) fn right_press_opens_menu(setting: RightClick, shift: bool) -> bool {
    match setting {
        RightClick::Menu | RightClick::Ask => !shift,
        RightClick::Program => shift,
    }
}

/// macOS takes Control with a click of the main button as a right-click.
/// With `mac`, a left press with Control held becomes a right press
/// without Control, and the left release that ends it a right release
/// (`active` remembers which press it was; a later plain press of the main
/// button ends it when that release never came). A press over a link with
/// its modifier held (`over_link`) stays a left press: it opens the link.
/// Everything else, and every event elsewhere, is unchanged.
pub(super) fn control_click_as_right(
    mut m: MouseInput,
    active: &mut bool,
    mac: bool,
    over_link: bool,
) -> MouseInput {
    let without_control = |mods: Modifiers| Modifiers(mods.0 & !Modifiers::CTRL.0);
    match m.kind {
        MouseInputKind::Press(MouseButton::Left)
            if mac && !over_link && m.mods.contains(Modifiers::CTRL) =>
        {
            *active = true;
            m.kind = MouseInputKind::Press(MouseButton::Right);
            m.mods = without_control(m.mods);
        }
        // A new press of the main button without Control: the release of
        // the Control+click before it never came (the menu it opened took
        // it), so this press and its release are an ordinary click.
        MouseInputKind::Press(MouseButton::Left) if *active => {
            *active = false;
        }
        MouseInputKind::Release(MouseButton::Left) if *active => {
            *active = false;
            m.kind = MouseInputKind::Release(MouseButton::Right);
            m.mods = without_control(m.mods);
        }
        _ => {}
    }
    m
}

/// The bar's lines: the question, then where the choice can be changed.
fn right_click_question() -> Vec<String> {
    vec![
        "This program asked for the mouse. What should a right-click do while a program has \
         the mouse?"
            .to_owned(),
        "You can change this at any time in Settings, under Clipboard and mouse.".to_owned(),
    ]
}

/// The bar's buttons, in the order [`TerminalWindow::offer_answered`]
/// reads them.
fn right_click_buttons() -> Vec<String> {
    vec![
        format!("Open {}'s menu", crabitty_brand::PRODUCT_NAME),
        "Give it to the program".to_owned(),
        "Not now".to_owned(),
    ]
}

/// Lines (or columns) of touchpad travel for one wheel report to a program
/// that takes the mouse: the rate of the default `mouse.scroll_lines`, kept
/// apart from that setting so that more lines per notch do not slow a
/// touchpad down in such programs.
const TOUCHPAD_REPORT_LINES: f64 = 3.0;

/// Said in a banner instead when the shell cannot show the bar.
const RIGHT_CLICK_NOTE: &str = "This program asked for the mouse, so a right-click opens this \
     menu and Shift+right-click gives the click to the program. You can change this at any \
     time in Settings, under Clipboard and mouse.";

impl TerminalWindow {
    /// Handles one input event: key bindings first, then IME, selection,
    /// scrolling and mouse reporting, then encoding for the PTY (renderer
    /// spec section 9).
    pub fn handle_input(&mut self, host: &mut dyn Host, event: InputEvent) {
        self.plugin_ui_busy();
        self.record_input(&event);
        // Every pointer event, wherever it goes next, tells focus follows
        // the pointer where the pointer is and what it holds.
        if let InputEvent::Mouse(m) = &event {
            self.pointer_note(m, Instant::now());
        }
        // The overview takes keys, text and the pointer (`overview`).
        if self.overview_input(host, &event) {
            return;
        }
        // A key that was held down when the window opened comes up here.
        self.touched |= match &event {
            InputEvent::Key(k) => k.event.kind != KeyEventKind::Release,
            InputEvent::Ime(_) => true,
            _ => false,
        };
        match event {
            InputEvent::Key(k) => self.key(host, k),
            InputEvent::Ime(e) => self.ime(host, e),
            InputEvent::Mouse(m) => self.mouse(host, m),
            InputEvent::Scroll(s) => self.scroll(host, s),
            InputEvent::Focus(f) => {
                self.focused = f;
                if !f {
                    // A release that happens while another window has the
                    // keyboard may never come here: no button counts as
                    // held any more.
                    self.mouse.hover.buttons = 0;
                    self.mouse.held = None;
                    self.mouse.held_in = None;
                }
                let id = self.focused_pane();
                self.send_focus(id, f);
                if f {
                    self.process.plugin_window_focused(self.id);
                }
                self.reset_blink(host);
                host.request_redraw();
            }
        }
    }

    /// Mode 1004 focus report to one pane. A session window writes none:
    /// the session daemon reports focus to its programs itself, from the
    /// layout's focused pane and the presence of the windows that follow
    /// it, so a report of the window's own would reach the program a
    /// second time (or, from a view of its own, when the session's focus
    /// is elsewhere).
    pub(super) fn send_focus(&self, id: PaneId, focused: bool) {
        if self.daemon_reports_focus() {
            return;
        }
        if let Some(st) = self.panes.get(&id) {
            let mut out = Vec::new();
            st.with_term(|t| t.encode_focus(focused, &mut out));
            st.write(out);
        }
    }

    pub(super) fn reset_blink(&mut self, host: &mut dyn Host) {
        self.blink_on = true;
        if self.next_blink.is_some() {
            let at = Instant::now() + self.blink_interval();
            self.next_blink = Some(at);
            host.schedule_wake(at);
        }
    }

    pub(super) fn blink_interval(&self) -> Duration {
        Duration::from_millis(u64::from(
            self.config.cursor.blink_interval_ms.clamp(100, 5000),
        ))
    }

    fn key(&mut self, host: &mut dyn Host, mut k: KeyInput) {
        let ev = &mut k.event;
        if ev.base_layout.is_none()
            && let Some(c) = k.physical.and_then(|p| p.us_base_char())
            && ev.key != crabitty_vt_core::input::Key::Char(c)
        {
            ev.base_layout = Some(c);
        }
        let ev = k.event;
        let pressed = ev.kind != KeyEventKind::Release;
        let id = self.focused_pane();
        let target = if self.palette.is_some() {
            KeyTarget::Palette
        } else if self.search_has_keyboard() {
            KeyTarget::Search
        } else {
            KeyTarget::Pane
        };
        // The palette has the keyboard: nothing reaches bindings or the
        // program (spec 6.4).
        if target == KeyTarget::Palette {
            if pressed {
                self.consumed_keys.insert(ev.key);
                self.palette_key(host, &ev);
            } else {
                self.consumed_keys.remove(&ev.key);
            }
            return;
        }
        // A view tab shown takes the key (`views`).
        if target != KeyTarget::Search && self.view_key(host, &ev) {
            return;
        }
        // A window that holds after its session ended (`auto`): a key
        // closes it, as in an ordinary window whose last shell exited.
        if target == KeyTarget::Pane
            && let Some(status) = self.session_held()
        {
            if ev.kind == KeyEventKind::Press {
                host.close(status);
            }
            return;
        }
        if target == KeyTarget::Pane
            && let Some(status) = self.state(id).exited
        {
            if ev.kind == KeyEventKind::Press {
                // A connection the host refused with its command marks:
                // Enter connects again without them (`events`).
                let enter = matches!(
                    ev.key,
                    crabitty_vt_core::input::Key::Named(
                        crabitty_vt_core::input::NamedKey::Enter
                            | crabitty_vt_core::input::NamedKey::Keypad(
                                crabitty_vt_core::input::KeypadKey::Enter
                            )
                    )
                );
                if !self.ssh_retry_key(host, id, enter) {
                    self.close_exited(host, id, status);
                }
            }
            return;
        }
        if pressed
            && let Some(action) = self.keymap.lookup(&ev)
            && !self.help_key_is_the_programs(&action, &ev, target == KeyTarget::Pane, id)
        {
            match self.perform(host, &action) {
                Ok(()) => {
                    self.consumed_keys.insert(ev.key);
                    return;
                }
                Err(crate::action::ActionError::BadArgument(m)) => {
                    self.show_banner(format!("{}: {m}", action.as_str()), BannerKind::Warning);
                    self.consumed_keys.insert(ev.key);
                    host.request_redraw();
                    return;
                }
                // A binding to a plugin action before the plugin host read
                // its index: inert, the chord does nothing (plugins spec
                // 4.1 item 4).
                Err(_) if self.plugin_binding_inert(&action) => {
                    self.consumed_keys.insert(ev.key);
                    return;
                }
                // Not available here (a plugin that is not loaded, no
                // search open): the key goes on, as Phase 2 did with every
                // binding it did not run.
                Err(_) => {}
            }
        }
        if !pressed && self.consumed_keys.remove(&ev.key) {
            return;
        }
        if target == KeyTarget::Search {
            if pressed {
                self.consumed_keys.insert(ev.key);
                self.search_key(host, &ev, Instant::now());
            }
            return;
        }
        if self.preedit.is_some() {
            return;
        }
        // Ctrl+Z parks a running command (background-tasks spec 8).
        if pressed && self.ctrl_z(host, &ev) {
            self.consumed_keys.insert(ev.key);
            return;
        }
        let id = self.focused_pane();
        let st = self.state(id);
        let mut out = Vec::new();
        let wrote = st.with_term(|t| t.encode_key(&ev, &mut out));
        if wrote && !out.is_empty() {
            st.write(out);
            if pressed {
                self.after_typing(host);
            }
        }
    }

    pub(super) fn after_typing(&mut self, host: &mut dyn Host) {
        self.views.note_typing();
        let id = self.focused_pane();
        if let Some(st) = self.panes.get_mut(&id)
            && st.scroll_top.is_some()
        {
            st.scroll_top = None;
            host.request_redraw();
        }
        if self.config.mouse.hide_while_typing && self.pointer != PointerShape::Hidden {
            self.pointer = PointerShape::Hidden;
            host.set_pointer(PointerShape::Hidden);
        }
        self.reset_blink(host);
    }

    /// The Phase 2 actions, on the focused pane.
    pub(super) fn action(&mut self, host: &mut dyn Host, action: Action) {
        let id = self.focused_pane();
        let rows = i64::from(self.geometry().grid.rows);
        match action {
            Action::None => {}
            Action::Copy => {
                if let Some(text) = self.selection_text() {
                    let said = super::toast::copied(&text);
                    host.set_clipboard(ClipboardKind::Clipboard, text);
                    self.show_toast(host, said, Instant::now());
                }
            }
            Action::Paste => {
                self.request_read(host, id, ClipboardKind::Clipboard, ReadPurpose::Paste)
            }
            Action::PasteSelection => {
                let kind = if cfg!(windows) {
                    ClipboardKind::Clipboard
                } else {
                    ClipboardKind::Primary
                };
                self.request_read(host, id, kind, ReadPurpose::Paste);
            }
            Action::IncreaseFontSize => self.change_font_size(host, 1.0),
            Action::DecreaseFontSize => self.change_font_size(host, -1.0),
            Action::ResetFontSize => {
                self.font_size = None;
                self.apply_fonts(host);
            }
            Action::ScrollLineUp => self.scroll_and_redraw(host, id, 1),
            Action::ScrollLineDown => self.scroll_and_redraw(host, id, -1),
            Action::ScrollPageUp => self.scroll_and_redraw(host, id, rows),
            Action::ScrollPageDown => self.scroll_and_redraw(host, id, -rows),
            Action::ScrollToTop => self.scroll_and_redraw(host, id, i64::from(u32::MAX)),
            Action::ScrollToBottom => {
                if let Some(st) = self.panes.get_mut(&id) {
                    st.scroll_top = None;
                }
                host.request_redraw();
            }
        }
    }

    fn scroll_and_redraw(&mut self, host: &mut dyn Host, id: PaneId, lines: i64) {
        if let Some(st) = self.panes.get_mut(&id) {
            st.scroll_by(lines);
        }
        host.request_redraw();
    }

    fn change_font_size(&mut self, host: &mut dyn Host, delta: f32) {
        let cur = self.font_size.unwrap_or(self.config.font.size);
        let new = (cur + delta).clamp(
            crate::apply::FONT_SIZE_RANGE.0,
            crate::apply::FONT_SIZE_RANGE.1,
        );
        self.font_size = Some(new);
        self.apply_fonts(host);
    }

    /// Applies `[font]` (and the per-window size) to the font system; on
    /// error the previous faces stay and the error is shown. Every pane
    /// shares the window's font size (spec section 3.4).
    pub(super) fn apply_fonts(&mut self, host: &mut dyn Host) {
        let fc = crate::apply::font_config(&self.config, self.font_size);
        let first_changed = self
            .renderer
            .fonts()
            .faces()
            .regular
            .as_ref()
            .map(|r| &r.family)
            != Some(&fc.families.first().cloned().unwrap_or_default());
        match self.renderer.fonts_mut().set_config(&fc) {
            Ok(_) => {
                let surface = self.renderer.geometry().surface;
                self.renderer.relayout(surface);
                self.sync_grid();
                if first_changed && self.background.started {
                    self.start_discovery();
                }
            }
            Err(e) => self.show_banner(e.to_string(), BannerKind::Warning),
        }
        host.request_redraw();
    }

    fn request_read(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        kind: ClipboardKind,
        purpose: ReadPurpose,
    ) {
        let token = self.next_token;
        self.next_token += 1;
        self.reads.insert(token, (id, purpose));
        host.read_clipboard(kind, ClipboardToken(token));
    }

    pub(super) fn paste(&mut self, host: &mut dyn Host, id: PaneId, text: &str) {
        // Clipboards on Windows (and some Linux apps) use CRLF; send one
        // line end, not two. vt-core removes every control character that
        // could end the bracket or act as a command, and turns LF into CR
        // without bracketed paste (vt-core spec section 9).
        let text = text.replace("\r\n", "\n");
        let Some(st) = self.panes.get(&id) else {
            return;
        };
        let mut out = Vec::new();
        st.with_term(|t| t.encode_paste(&text, &mut out));
        if !out.is_empty() {
            st.write(out);
            if let Some(st) = self.panes.get_mut(&id)
                && st.scroll_top.is_some()
            {
                st.scroll_top = None;
                host.request_redraw();
            }
            if id == self.focused_pane() {
                self.after_typing(host);
            }
        }
    }

    fn ime(&mut self, host: &mut dyn Host, e: ImeEvent) {
        match e {
            ImeEvent::Preedit {
                text,
                caret,
                highlight,
            } => {
                if text.is_empty() {
                    self.preedit = None;
                } else {
                    let ok = |b: usize| b <= text.len() && text.is_char_boundary(b);
                    let caret = caret.filter(|&c| ok(c));
                    let highlight = highlight.filter(|&(a, b)| a <= b && ok(a) && ok(b));
                    self.preedit = Some(crabitty_render::Preedit {
                        text: strip_controls(&text),
                        caret: caret.filter(|_| !text.chars().any(char::is_control)),
                        highlight: highlight.filter(|_| !text.chars().any(char::is_control)),
                    });
                }
                self.update_ime_area(host, true);
                host.request_redraw();
            }
            ImeEvent::Commit(text) => {
                self.preedit = None;
                let text = strip_controls(&text);
                if self.palette.is_some() {
                    self.palette_text(host, &text);
                } else if self.search_has_keyboard() {
                    self.search_text(host, &text, Instant::now());
                } else if self.view_text(host, &text) {
                    // A view tab's query took it (`views`).
                } else if !text.is_empty() {
                    self.state(self.focused_pane()).write(text.into_bytes());
                    self.after_typing(host);
                }
                host.request_redraw();
            }
        }
    }

    /// Tells the shell where the focused pane's cursor cell is, when it
    /// moved.
    pub(super) fn update_ime_area(&mut self, host: &mut dyn Host, force: bool) {
        if self.view_ime_area(host, force) {
            return;
        }
        let st = self.state(self.focused_pane());
        let (col, row) = {
            let t = st.pane.lock();
            let c = t.cursor();
            let sb = st.scroll_back_in(&t);
            (
                c.col,
                (u32::from(c.row) + sb).min(u32::from(u16::MAX)) as u16,
            )
        };
        let g = self.geometry();
        // The nearest cell shown (`first` is past (0, 0) only in a window
        // showing a part of its session).
        let last = (
            g.first.0.saturating_add(g.grid.cols - 1),
            g.first.1.saturating_add(g.grid.rows - 1),
        );
        let rect = g.cell_rect(col.clamp(g.first.0, last.0), row.clamp(g.first.1, last.1));
        if force || self.ime_area != Some(rect) {
            self.ime_area = Some(rect);
            host.set_ime_cursor_area(rect);
        }
    }

    /// The key of "Help…" pressed without a modifier while a full-screen
    /// program has the pane (one on the alternate screen: an editor, a file
    /// manager, a process viewer). Such programs use F1 themselves, so the
    /// key is theirs and goes to them. The help window still opens from the
    /// menus and the palette, and from a key with a modifier.
    fn help_key_is_the_programs(
        &self,
        action: &ActionRef,
        ev: &KeyEvent,
        in_pane: bool,
        id: PaneId,
    ) -> bool {
        in_pane
            && action.id() == "open_help"
            && ev.mods.0 & crate::keybind::BINDING_MODS == 0
            && self.tracking(id).2
    }

    fn tracking(&self, id: PaneId) -> (MouseTracking, MouseEncoding, bool, bool) {
        let t = self.state(id).pane.lock();
        let m = t.input_modes();
        (
            m.mouse_tracking,
            m.mouse_encoding,
            m.alternate_screen,
            m.alternate_scroll,
        )
    }

    /// The pane's usual pointer: the I-beam, or with mouse reporting on
    /// the arrow or the shape the program chose with OSC 22 (spec 13: only
    /// while it reports the mouse); a hovered link with the modifier held
    /// shows the hand (spec 14.2).
    pub(super) fn pointer_for_modes(&self, id: PaneId) -> PointerShape {
        let usual = if self.tracking(id).0 == MouseTracking::Off {
            PointerShape::Text
        } else {
            match self.panes.get(&id).and_then(|s| s.program_pointer) {
                Some(p) => PointerShape::Program(p),
                None => PointerShape::Default,
            }
        };
        crate::links::pointer_shape(self.link_armed(id), true, usual)
    }

    fn set_pointer(&mut self, host: &mut dyn Host, shape: PointerShape) {
        if self.pointer != shape {
            self.pointer = shape;
            host.set_pointer(shape);
        }
    }

    /// The divider pointer for a split axis (spec 3.3).
    fn divider_pointer(axis: Option<Axis>) -> PointerShape {
        match axis {
            Some(Axis::Vertical) => PointerShape::RowResize,
            _ => PointerShape::ColResize,
        }
    }

    fn pane_geom(&self, id: PaneId) -> crabitty_render::GridGeometry {
        self.pane_geometry(id)
            .unwrap_or_else(|| self.renderer.geometry())
    }

    fn mouse(&mut self, host: &mut dyn Host, m: MouseInput) {
        self.mouse.pos = (m.x, m.y);
        let over_link = self.link.hover.link().is_some()
            && crate::links::modifier_held(self.config.links.modifier, m.mods, true);
        let m = control_click_as_right(
            m,
            &mut self.mouse.right.control_click,
            cfg!(target_os = "macos"),
            over_link,
        );
        // A press of a button whose release never came (it happened in
        // another window, or a native menu took it): what that press left
        // behind goes first.
        if let MouseInputKind::Press(b) = m.kind {
            if self.mouse.swallow == Some(b) {
                self.mouse.swallow = None;
            }
            if self.mouse.held == Some(b) {
                self.mouse.held = None;
                self.mouse.held_in = None;
            }
        }
        // The release of a right press the program got goes to the same
        // program, wherever the pointer is now (strip, tray, another pane).
        if let MouseInputKind::Release(MouseButton::Right) = m.kind
            && let Some(p) = self.mouse.right.to_program
        {
            if self.pane_state(p).is_some() {
                self.pane_mouse(host, p, m);
            } else {
                self.mouse.right.to_program = None;
            }
            return;
        }
        // A press a program got: the drag and the release go to the same
        // program, wherever the pointer is now (another pane, the strip).
        if let Some(p) = self.mouse.held_in {
            let held = self.mouse.held;
            match m.kind {
                MouseInputKind::Release(b) if held == Some(b) => {
                    if self.pane_state(p).is_some() {
                        self.pane_mouse(host, p, m);
                    }
                    self.mouse.held_in = None;
                    if self.mouse.held == Some(b) {
                        self.mouse.held = None;
                    }
                    return;
                }
                // While a button is down; a drag whose release was lost
                // (`pointer_note` forgot its button) is not followed.
                MouseInputKind::Motion
                    if self.mouse.hover.buttons != 0 && self.pane_state(p).is_some() =>
                {
                    self.pane_mouse(host, p, m);
                    return;
                }
                _ => {}
            }
        }
        // A selection or a divider drag that began in a pane keeps every
        // mouse event until its release, wherever the pointer is by then:
        // a release over the strip or the bar must still end the drag.
        let pane_drag = self.mouse.selecting.is_some() || self.mouse.divider.is_some();
        if !pane_drag
            && (self.strip_or_bar() || self.mouse.tab_drag.is_some())
            && self.strip_mouse(host, &m)
        {
            return;
        }
        if self.mouse.selecting.is_none()
            && self.mouse.divider.is_none()
            && (self.tray_ui.pressed.is_some() || self.tray_height_now() > 0)
            && self.tray_mouse(host, &m)
        {
            return;
        }
        if let MouseInputKind::Press(MouseButton::Left) = m.kind
            && self.mouse.selecting.is_none()
            && self.mouse.divider.is_none()
            && self.job_chip_press(host, m.x, m.y)
        {
            self.mouse.swallow = Some(MouseButton::Left);
            return;
        }
        if let Some((tab, path)) = self.mouse.divider.clone() {
            match m.kind {
                MouseInputKind::Motion => self.drag_divider(host, tab, &path, m.x, m.y),
                MouseInputKind::Release(MouseButton::Left) => self.mouse.divider = None,
                _ => {}
            }
            return;
        }
        if let MouseInputKind::Leave = m.kind
            && self.clear_link()
        {
            host.request_redraw();
        }
        if self.view_mouse(host, &m) {
            return;
        }
        let focused = self.focused_pane();
        if self.single_view() {
            self.pane_mouse(host, focused, m);
            return;
        }
        if let Some(p) = self.mouse.selecting {
            self.pane_mouse(host, p, m);
            return;
        }
        if let MouseInputKind::Release(b) = m.kind
            && self.mouse.swallow == Some(b)
        {
            self.mouse.swallow = None;
            return;
        }
        // An edge marker of a window smaller than its session: a press
        // moves the view, and is not a click in a pane.
        if let MouseInputKind::Press(MouseButton::Left) = m.kind
            && self.press_edge_marker(m.x, m.y)
        {
            self.mouse.swallow = Some(MouseButton::Left);
            host.request_redraw();
            return;
        }
        let layout = self.layout();
        let scale = f64::from(self.renderer.geometry().surface.scale.0);
        if let Some(path) = layout.divider_at(m.x, m.y, DIVIDER_GRAB * scale) {
            let axis = self.model.active_tab().tree().axis_at(path);
            match m.kind {
                MouseInputKind::Press(MouseButton::Left) => {
                    self.mouse.divider = Some((self.active_tab(), path.clone()));
                    self.set_pointer(host, Self::divider_pointer(axis));
                    return;
                }
                MouseInputKind::Motion => {
                    self.set_pointer(host, Self::divider_pointer(axis));
                    if self.clear_link() {
                        host.request_redraw();
                    }
                    return;
                }
                _ => {}
            }
        }
        let Some(target) = layout.pane_at(m.x, m.y) else {
            return;
        };
        if target != focused {
            match m.kind {
                // The press that focuses a pane acts there as in a focused
                // pane: it selects, pastes, opens a link or the menu, or
                // goes to a program that uses the mouse, its release too.
                // The focus moves first, so that nothing the focus change
                // does undoes what the press starts.
                MouseInputKind::Press(_) => {
                    let was = focused;
                    self.pointer_focus(host, target);
                    self.pane_mouse_as(host, target, m, Entry::Focusing { was });
                    return;
                }
                MouseInputKind::Motion => {
                    if self.hover_may_focus(target) {
                        self.pointer_focus(host, target);
                    }
                    // Not focused (the setting is off, a guard held, or a
                    // session window waits for its document): the pane's
                    // link and pointer shape only.
                    if self.focused_pane() != target {
                        self.pane_mouse_as(host, target, m, Entry::Hover);
                        return;
                    }
                }
                _ => return,
            }
        }
        self.pane_mouse(host, target, m);
    }

    /// Notes one pointer event for focus follows the pointer, before
    /// anything else sees it: where the pointer is, whether it really
    /// moved, which buttons are down, and whether the focus moved without
    /// the pointer since the last event (then the pointer waits until it
    /// has travelled [`HOVER_TRAVEL`] from where it rested).
    pub(super) fn pointer_note(&mut self, m: &MouseInput, now: Instant) {
        let focus = (self.active_tab(), self.focused_pane());
        let scale = f64::from(self.renderer.geometry().surface.scale.0);
        let h = &mut self.mouse.hover;
        if let Some(p) = h.pending {
            if p.pane == focus.1 {
                h.pending = None;
            } else if now.saturating_duration_since(p.sent) > POINTER_INTENT_WAIT {
                // Never answered: the pointer did not move the focus, and
                // the focus did not move under it either.
                h.pending = None;
                h.known = Some(focus);
            }
        }
        if h.pending.is_none() && h.known != Some(focus) {
            h.anchor = h.last;
            h.known = Some(focus);
        }
        // Windows reports a pointer that left at (0, 0): never a position.
        if m.kind == MouseInputKind::Leave {
            h.last = None;
            h.moved = false;
            h.buttons = 0;
            return;
        }
        let at = (m.x, m.y);
        h.moved = h.last.is_some_and(|l| l != at);
        h.last = Some(at);
        match m.kind {
            MouseInputKind::Press(b) => h.buttons |= button_bit(b),
            MouseInputKind::Release(b) => h.buttons &= !button_bit(b),
            _ => {}
        }
        if h.moved
            && let Some(a) = h.anchor
            && (a.0 - at.0).hypot(a.1 - at.1) > HOVER_TRAVEL * scale
        {
            h.anchor = None;
        }
    }

    /// Whether the pointer that moved into `target` takes the focus now:
    /// the setting is on; the pointer really moved; no button is held and
    /// no drag is on; the window has the keyboard and nothing else has the
    /// keyboard or the pointer; after a focus change that did not come
    /// from the pointer it has travelled far enough. A following session
    /// window waiting for its answer about another pane remembers
    /// `target` for later instead.
    pub(super) fn hover_may_focus(&mut self, target: PaneId) -> bool {
        if !self.config.splits.focus_follows_mouse || !self.mouse.hover.moved {
            return false;
        }
        // The press states (`swallow`, `held`, `held_in`, the right press
        // that went to the program) are live only while their button is
        // down, which `buttons` says; a release lost with the pointer or
        // the keyboard leaving does not stop focus following for ever.
        let m = &self.mouse;
        if m.hover.buttons != 0
            || m.selecting.is_some()
            || m.divider.is_some()
            || m.tab_drag.is_some()
            || m.drop_mark.is_some()
            || self.tray_ui.pressed.is_some()
        {
            return false;
        }
        if !self.focused
            || self.palette.is_some()
            || self.search_has_keyboard()
            || self.preedit.is_some()
            || self.overview.is_some()
            || self.views.active().is_some()
            || self.handover_busy()
            || self.session_held().is_some()
            || self.session.as_ref().is_some_and(|s| s.end.is_some())
        {
            return false;
        }
        if self.mouse.hover.anchor.is_some() {
            return false;
        }
        if let Some(p) = self.mouse.hover.pending
            && p.pane != target
        {
            self.mouse.hover.queued = Some(target);
            return false;
        }
        true
    }

    /// Asks for the pane the pointer moved into while another focus change
    /// was on its way, once nothing is: if the pointer is still over it and
    /// it does not have the focus.
    pub(super) fn pointer_queue(&mut self, host: &mut dyn Host) {
        if self.mouse.hover.pending.is_some() {
            return;
        }
        let Some(q) = self.mouse.hover.queued.take() else {
            return;
        };
        let Some((x, y)) = self.mouse.hover.last else {
            return;
        };
        if self.layout().pane_at(x, y) == Some(q)
            && self.focused_pane() != q
            && self.hover_may_focus(q)
        {
            self.pointer_focus(host, q);
        }
    }

    /// The session daemon's answer to the focus change the pointer asked
    /// for `pane`: no word is shown whatever it says. Applied at a
    /// revision the window has (the answer to a change of nothing), or
    /// refused: it is no longer on its way. Applied at a newer revision:
    /// on its way until that document.
    pub(super) fn pointer_outcome(
        &mut self,
        host: &mut dyn Host,
        pane: PaneId,
        outcome: &crabitty_session_proto::intent::IntentOutcome,
    ) {
        use crabitty_session_proto::intent::IntentOutcome;
        let current = self.session.as_ref().map_or(0, |s| s.rev);
        let Some(p) = self.mouse.hover.pending.as_mut().filter(|p| p.pane == pane) else {
            return;
        };
        if let IntentOutcome::Applied { rev } = outcome
            && *rev > current
        {
            p.rev = Some(*rev);
            return;
        }
        self.mouse.hover.pending = None;
        // The focus did not move: the pointer saw it where it is.
        self.mouse.hover.known = Some((self.active_tab(), self.focused_pane()));
        self.pointer_queue(host);
    }

    /// A layout document arrived (revision `rev`; the focus was `before`
    /// and is `after`): the pointer's focus change is no longer on its way
    /// when the document has its revision, gives the focus to its pane, or
    /// moved the focus elsewhere. In the last case the pane the pointer
    /// moved into meanwhile is forgotten (the pointer waits for travel);
    /// otherwise it is asked for now.
    pub(super) fn pointer_document(
        &mut self,
        host: &mut dyn Host,
        rev: u64,
        before: PaneId,
        after: PaneId,
    ) {
        let Some(p) = self.mouse.hover.pending else {
            self.mouse.hover.overtaken = None;
            return;
        };
        if before != after && after != p.pane && self.mouse.hover.overtaken.take() == Some(after) {
            // The document of the pointer's earlier change; the later one
            // is still on its way.
            return;
        }
        let reached = p.rev.is_some_and(|r| rev >= r);
        if after != p.pane && before == after && !reached {
            return;
        }
        self.mouse.hover.pending = None;
        if after != p.pane && before != after {
            self.mouse.hover.queued = None;
        } else {
            self.pointer_queue(host);
        }
    }

    /// Moves a divider being dragged to the pointer, in whole cells; the
    /// PTYs follow at the next frame (at most one resize per frame).
    fn drag_divider(
        &mut self,
        host: &mut dyn Host,
        tab: crate::layout::TabId,
        path: &crate::layout::SplitPath,
        x: f64,
        y: f64,
    ) {
        let Some(t) = self.model.tab(tab) else {
            return;
        };
        let axis = t.tree().axis_at(path);
        let pos = match axis {
            Some(Axis::Horizontal) => x,
            Some(Axis::Vertical) => y,
            None => return,
        };
        // In the window's pixels (`model`).
        let before = t.tree().clone();
        let drag = crabitty_session_proto::intent::Intent::DragDivider {
            tab: super::model::wt(tab),
            path: path.0.clone(),
            pos: pos.clamp(0.0, f64::from(u16::MAX)) as u16,
        };
        let _ = self.apply_intent_in(&drag, Instant::now());
        if self.model.tab(tab).is_some_and(|t| t.tree() != &before) {
            host.request_redraw();
        }
        self.set_pointer(host, Self::divider_pointer(axis));
    }

    /// Pointer events on the strip; returns whether they were the strip's.
    pub(super) fn strip_mouse(&mut self, host: &mut dyn Host, m: &MouseInput) -> bool {
        if self.tab_drag_native() {
            // The platform's drag has the pointer: what still comes here
            // for it is not ours until `tab_drag_ended`. A new left press
            // means the shell lost that drag: it is over, and the press is
            // handled as any other.
            if m.kind != MouseInputKind::Press(MouseButton::Left) {
                return true;
            }
            self.tab_drag_reset(host);
        }
        if let Some(dragged) = self.mouse.tab_drag {
            match m.kind {
                MouseInputKind::Motion => {
                    // Out of the strip: the platform's drag between
                    // windows, when the shell has one.
                    if self.tab_drag_leaves(host, dragged, m.x, m.y) {
                        return true;
                    }
                    if let Some(over) = self.strip_layout().tab_at_x(m.x)
                        && over != dragged
                        && let Some(to) = self.model.index_of(over)
                        && self.model.index_of(dragged).is_some()
                    {
                        // The dragged tab is the selected one (a press
                        // selects it); the selection follows it.
                        let index = u16::try_from(to).unwrap_or(u16::MAX);
                        let tab = super::model::wt(dragged);
                        let mv = crabitty_session_proto::intent::Intent::MoveTab { tab, index };
                        let _ = self.apply_intent(&mv, Instant::now());
                        host.request_redraw();
                    }
                }
                MouseInputKind::Release(MouseButton::Left) => {
                    self.mouse.tab_drag = None;
                    self.mouse.tab_drag_out = super::tab_drag::DragOut::Inside;
                }
                _ => {}
            }
            return true;
        }
        let hit = self.chrome_hit(m.x, m.y);
        if hit == ChromeHit::Client {
            if self.chrome_state.hover.take().is_some() {
                host.set_tooltip(None);
                host.request_redraw();
            }
            return false;
        }
        match m.kind {
            MouseInputKind::Motion => {
                if self.chrome_state.hover != Some(hit) {
                    self.chrome_state.hover = Some(hit);
                    host.set_tooltip(self.chrome_tooltip(hit).as_deref());
                    host.request_redraw();
                }
                if self.pointer != PointerShape::Default {
                    self.pointer = PointerShape::Default;
                    host.set_pointer(PointerShape::Default);
                }
            }
            MouseInputKind::Leave => {
                self.chrome_state.hover = None;
                host.set_tooltip(None);
                host.request_redraw();
            }
            MouseInputKind::Press(MouseButton::Left) => {
                self.chrome_state.pressed = Some(hit);
                match hit {
                    ChromeHit::Tab(id) => {
                        self.select_tab_id(host, id);
                        self.mouse.tab_drag = Some(id);
                        self.mouse.tab_drag_out = super::tab_drag::DragOut::Inside;
                    }
                    ChromeHit::Drag if m.clicks >= 2 => host.toggle_maximize(),
                    ChromeHit::Drag => host.begin_move(),
                    ChromeHit::Resize(edge) => host.begin_resize(edge),
                    _ => {}
                }
                host.request_redraw();
            }
            MouseInputKind::Press(MouseButton::Middle) => {
                if let ChromeHit::Tab(id) | ChromeHit::TabClose(id) = hit {
                    self.request_close(host, CloseTarget::Tab(id));
                }
            }
            MouseInputKind::Press(MouseButton::Right) => match hit {
                ChromeHit::Drag | ChromeHit::Caption(_) => host.show_window_menu(m.x, m.y),
                ChromeHit::Tab(id) | ChromeHit::TabClose(id) => {
                    self.select_tab_id(host, id);
                    let items = self.tab_menu();
                    let tips = self.move_tips(&items);
                    host.show_menu_tipped(&items, &tips, m.x, m.y);
                }
                _ => {}
            },
            MouseInputKind::Release(MouseButton::Left) => {
                let pressed = self.chrome_state.pressed.take();
                if pressed == Some(hit) {
                    match hit {
                        ChromeHit::TabClose(id) => self.request_close(host, CloseTarget::Tab(id)),
                        ChromeHit::NewTab => {
                            let _ = self.perform(
                                host,
                                &ActionRef::parse("new_tab").unwrap_or_else(|_| ActionRef::none()),
                            );
                        }
                        ChromeHit::ProfileMenu => {
                            let items = self.profile_menu();
                            host.show_menu(&items, m.x, m.y);
                        }
                        ChromeHit::Caption(CaptionButton::Minimize) => host.minimize(),
                        ChromeHit::Caption(CaptionButton::Maximize) => host.toggle_maximize(),
                        ChromeHit::Caption(CaptionButton::Close) => {
                            self.request_close(host, CloseTarget::Window)
                        }
                        // The window's label opens its own menu.
                        ChromeHit::Status(0) => host.show_menu(&self.chip_menu(), m.x, m.y),
                        ChromeHit::Status(i) => {
                            if !self.sharing_clicked(host, i, m.x, m.y)
                                && !self.controls_clicked(host, i)
                            {
                                self.status_clicked(host, i);
                            }
                        }
                        // The plugin page lists who uses what (spec 7.2).
                        ChromeHit::Indicator => host.open_settings(),
                        ChromeHit::Bar(i) => self.bar_clicked(host, i, m.x, m.y),
                        _ => {}
                    }
                }
                host.request_redraw();
            }
            _ => {}
        }
        true
    }

    /// The tab context menu (spec section 4.2; the items with action ids).
    pub(super) fn tab_menu(&self) -> Vec<MenuItem> {
        if self.views.active().is_some() {
            return vec![menu("Close Tab", "close_tab")];
        }
        let mut others = menu("Close Other Tabs", "close_other_tabs");
        let mut out = menu("Move Tab to New Window", "move_tab_to_new_window");
        for item in [&mut others, &mut out] {
            if let MenuItem::Action { enabled, .. } = item {
                *enabled = self.model.len() > 1;
            }
        }
        let mut items = vec![
            menu("Rename Tab", "rename_tab"),
            menu("Duplicate Tab", "duplicate_tab"),
            out,
            self.window_item(super::moves::MoveKind::TabToWindow),
            MenuItem::Separator,
            menu("Close Tab", "close_tab"),
            others,
        ];
        let plugins = self.plugin_menu_items(crate::plugins::MenuPlace::Tab);
        if !plugins.is_empty() {
            items.push(MenuItem::Separator);
            items.extend(plugins);
        }
        items
    }

    /// A menu item that shows the chord bound to its action, if any.
    pub(super) fn keyed(&self, label: &str, action: &str, enabled: bool) -> MenuItem {
        let action = ActionRef::parse(action).unwrap_or_else(|_| ActionRef::none());
        MenuItem::Action {
            label: label.into(),
            chord: self.keymap.chord_for(&action).map(|c| c.to_string()),
            action,
            enabled,
        }
    }

    /// The new-tab drop-down (spec 8.4): the default, then every visible
    /// profile ([`profile::entries`](crate::profile::entries): user
    /// profiles, then the detected ones), then the session pickers (greyed
    /// out when this build has no sessions), then plugin items.
    pub(super) fn profile_menu(&self) -> Vec<MenuItem> {
        let mut items = vec![self.keyed("New Tab", "new_tab", true)];
        for e in self.profile_entries() {
            if let Ok(action) = ActionRef::parse(&format!("new_tab:{}", e.id)) {
                items.push(MenuItem::Action {
                    label: e.title,
                    action,
                    chord: None,
                    enabled: true,
                });
            }
        }
        let sessions = crate::instance::session_connector().is_some();
        // A plain window can become a session; a session window can only
        // be detached.
        let handover = self.handover_possible();
        items.extend([
            MenuItem::Separator,
            self.keyed("New Session\u{2026}", "open_palette:session_new", sessions),
            self.keyed("Sessions\u{2026}", "open_palette:sessions", sessions),
            self.keyed("Overview\u{2026}", "open_overview", true),
            self.keyed(
                "Make This Window a Session",
                "session_promote",
                handover && !self.is_session(),
            ),
            self.keyed(
                "Detach This Window",
                "session_detach",
                handover || self.is_session(),
            ),
        ]);
        let plugins = self.plugin_menu_items(crate::plugins::MenuPlace::NewTab);
        if !plugins.is_empty() {
            items.push(MenuItem::Separator);
            items.extend(plugins);
        }
        items
    }

    /// The pane context menu (spec section 14.5; search and links join
    /// through their packages): while the pane's program has the mouse,
    /// the right-click kept back from it first; then the clipboard, the
    /// panes, the sessions, the plugins' items, and the overview,
    /// settings, help and about. Items that cannot run here are greyed
    /// out.
    pub(super) fn context_menu(&self, id: PaneId) -> Vec<MenuItem> {
        let has_selection = self.selection_text_of(id).is_some();
        let mut items = Vec::new();
        if self.tracking(id).0 != MouseTracking::Off {
            let kept = self.mouse.right.kept.is_some_and(|k| k.pane == id);
            items.extend([
                self.keyed("Send Right-Click to the Program", "send_right_click", kept),
                MenuItem::Separator,
            ]);
        }
        items.extend([
            self.keyed("Copy", "copy", has_selection),
            self.keyed("Paste", "paste", true),
            self.keyed("Select All", "select_all", true),
            self.keyed("Search for Selection", "search", has_selection),
            MenuItem::Separator,
            self.keyed("Split Right", "split_right", true),
            self.keyed("Split Down", "split_down", true),
            self.keyed("Close Pane", "close_pane", true),
            MenuItem::Separator,
        ]);
        // Moving the pane: to a tab of its own, into another tab, to
        // another window (`moves`).
        items.extend(self.pane_move_items());
        items.extend([
            MenuItem::Separator,
            self.keyed("Park Pane", "park_pane", self.can_park()),
            self.keyed(
                "Restore Parked Pane\u{2026}",
                "restore_parked",
                self.can_restore(),
            ),
            MenuItem::Separator,
        ]);
        // A session window's pane leaves as a session of its own when it
        // may write; a plain window's pane goes to the daemon when this
        // window could.
        let detach_pane = match &self.session {
            Some(s) => s.info.role != crate::session::Role::ReadOnly,
            None => self.handover_possible(),
        };
        items.push(self.keyed("Detach Pane", "detach_pane", detach_pane));
        if self.is_session() {
            items.push(self.keyed("Detach Session", "session_detach", true));
        }
        // Whether the daemon runs is not known without asking it (which a
        // menu cannot wait for): the item shows wherever sessions can
        // exist, and the action says when there are none.
        if self.is_session() || crate::instance::session_connector().is_some() {
            items.push(self.keyed("End All Sessions\u{2026}", "session_end_all", true));
        }
        let plugins = self.plugin_menu_items(crate::plugins::MenuPlace::Context);
        if !plugins.is_empty() {
            items.push(MenuItem::Separator);
            items.extend(plugins);
        }
        items.extend([
            MenuItem::Separator,
            self.keyed("Overview\u{2026}", "open_overview", true),
            self.keyed("Settings", "open_settings", true),
            self.keyed("Help\u{2026}", "open_help", true),
            self.keyed("About", "show_about", true),
        ]);
        items
    }

    /// Shows the pane menu of `id`, with why each greyed move cannot be
    /// done. The native menu takes the release of the press that opened
    /// it: that button no longer counts as held.
    fn show_context_menu(&mut self, host: &mut dyn Host, id: PaneId, x: f64, y: f64) {
        let items = self.context_menu(id);
        let tips = self.move_tips(&items);
        self.mouse.hover.buttons &= !button_bit(MouseButton::Right);
        if self.mouse.right.control_click {
            // macOS: the button really down is the main one.
            self.mouse.hover.buttons &= !button_bit(MouseButton::Left);
        }
        host.show_menu_tipped(&items, &tips, x, y);
    }

    /// Mouse input inside one pane (the Phase 2 rules).
    pub(super) fn pane_mouse(&mut self, host: &mut dyn Host, id: PaneId, m: MouseInput) {
        self.pane_mouse_as(host, id, m, Entry::Focused);
    }

    /// Mouse input inside one pane, reached as `entry` says.
    pub(super) fn pane_mouse_as(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        m: MouseInput,
        entry: Entry,
    ) {
        let g = self.pane_geom(id);
        let hit = g.cell_at(m.x, m.y);
        if matches!(m.kind, MouseInputKind::Motion | MouseInputKind::Press(_))
            && self.mouse.selecting.is_none()
            && self.hover_link(id, hit.col, hit.row, m.mods)
        {
            host.request_redraw();
        }
        if self.pointer == PointerShape::Hidden || m.kind == MouseInputKind::Motion {
            let want = self.pointer_for_modes(id);
            self.set_pointer(host, want);
        }
        // A pane without the focus under a moving pointer: nothing reaches
        // its program.
        if entry == Entry::Hover {
            return;
        }
        // A click on a link with the modifier held opens it (spec 14.2),
        // before selection and mouse reporting; its release is not passed
        // on either.
        if let MouseInputKind::Press(MouseButton::Left) = m.kind
            && self.link_armed(id)
        {
            self.mouse.swallow = Some(MouseButton::Left);
            self.open_hovered_link(host);
            return;
        }
        if let MouseInputKind::Release(b) = m.kind
            && self.mouse.swallow == Some(b)
        {
            self.mouse.swallow = None;
            return;
        }
        // A click on the banner dismisses it. The banner shows over the
        // pane that had the focus: a press that focuses another pane acts
        // there and leaves the banner.
        let banner_pane = match entry {
            Entry::Focusing { was } => was,
            _ => self.focused_pane(),
        };
        if let MouseInputKind::Press(_) = m.kind
            && hit.row == g.first.1
            && id == banner_pane
            && self.banner.is_some()
        {
            self.banner = None;
            host.request_redraw();
            return;
        }
        let shift = m.mods.contains(Modifiers::SHIFT);
        let (tracking, _, _, _) = self.tracking(id);
        if self.right_button(host, id, m, hit, tracking) {
            return;
        }
        if tracking != MouseTracking::Off && !shift && self.mouse.selecting.is_none() {
            self.report_mouse(id, m, hit);
            return;
        }
        match m.kind {
            MouseInputKind::Press(MouseButton::Left) => {
                let alt = m.mods.contains(Modifiers::ALT);
                let existing = self.state(id).selection;
                // Shift+click extends the selection (spec 14.5) when there
                // is one and mouse reporting is off.
                if shift
                    && tracking == MouseTracking::Off
                    && m.clicks <= 1
                    && let Some(mut s) = existing
                {
                    s.head = self.point_at(id, hit, s.mode);
                    self.pane_state_mut(id).expect("pane").selection = Some(s);
                } else {
                    let mode = match m.clicks {
                        0 | 1 if alt => SelectionMode::Block,
                        0 | 1 => SelectionMode::Cells,
                        2 => SelectionMode::Words,
                        _ => SelectionMode::Lines,
                    };
                    let p = self.point_at(id, hit, mode);
                    self.pane_state_mut(id).expect("pane").selection =
                        Some(Selection::new(p, mode));
                }
                self.mouse.selecting = Some(id);
                host.request_redraw();
            }
            MouseInputKind::Motion if self.mouse.selecting == Some(id) => {
                self.mouse.drag_pos = (m.x, m.y);
                self.extend_selection(host, id, hit);
                self.update_autoscroll(host, id, m.y, Instant::now());
            }
            MouseInputKind::Release(MouseButton::Left) if self.mouse.selecting == Some(id) => {
                self.mouse.selecting = None;
                self.mouse.autoscroll = 0;
                self.mouse.autoscroll_at = None;
                match self.selection_text_of(id) {
                    Some(text) => {
                        if self.config.clipboard.copy_on_select {
                            host.set_clipboard(ClipboardKind::Clipboard, text.clone());
                        }
                        host.set_clipboard(ClipboardKind::Primary, text);
                    }
                    None => {
                        self.pane_state_mut(id).expect("pane").selection = None;
                        host.request_redraw();
                    }
                }
            }
            MouseInputKind::Press(MouseButton::Middle) if !cfg!(windows) => {
                self.request_read(host, id, ClipboardKind::Primary, ReadPurpose::Paste);
            }
            MouseInputKind::Press(MouseButton::Right) => {
                self.show_context_menu(host, id, m.x, m.y);
            }
            _ => {}
        }
    }

    /// The right button in a pane whose program reports the mouse
    /// (`mouse.right_click`); returns whether it took the event. A press
    /// either opens the menu, kept back from the program, or goes to the
    /// program; its release follows it. With `ask`, the first plain
    /// right-click of the window also asks which to keep. Other buttons,
    /// the wheel and motion are not its.
    fn right_button(
        &mut self,
        host: &mut dyn Host,
        id: PaneId,
        m: MouseInput,
        hit: CellHit,
        tracking: MouseTracking,
    ) -> bool {
        if let MouseInputKind::Press(b) = m.kind
            && b != MouseButton::Right
        {
            self.mouse.right.kept = None;
        }
        // Shift only chooses where the click goes: the program gets a
        // plain right-click.
        let plain = MouseInput {
            mods: Modifiers(m.mods.0 & !Modifiers::SHIFT.0),
            ..m
        };
        match m.kind {
            MouseInputKind::Press(MouseButton::Right)
                if tracking != MouseTracking::Off && self.mouse.selecting.is_none() =>
            {
                let setting = self.config.mouse.right_click;
                let shift = m.mods.contains(Modifiers::SHIFT);
                if right_press_opens_menu(setting, shift) {
                    self.mouse.right.to_program = None;
                    self.mouse.right.kept = Some(KeptClick {
                        pane: id,
                        input: m,
                        hit,
                    });
                    // Its release is not the program's either.
                    self.mouse.swallow = Some(MouseButton::Right);
                    if setting == RightClick::Ask && !shift {
                        self.ask_right_click(host);
                    }
                    self.show_context_menu(host, id, m.x, m.y);
                } else {
                    self.mouse.right.to_program = Some(id);
                    self.mouse.right.kept = None;
                    if self.mouse.swallow == Some(MouseButton::Right) {
                        self.mouse.swallow = None;
                    }
                    self.report_mouse(id, plain, hit);
                }
                true
            }
            MouseInputKind::Release(MouseButton::Right)
                if self.mouse.right.to_program.is_some() =>
            {
                self.mouse.right.to_program = None;
                self.report_mouse(id, plain, hit);
                true
            }
            _ => false,
        }
    }

    /// The question about right-clicks, once per window and run: in a bar
    /// over the terminal where the shell has one, else said in a banner.
    fn ask_right_click(&mut self, host: &mut dyn Host) {
        if self.mouse.right.asked {
            return;
        }
        self.mouse.right.asked = true;
        let id = PromptId(self.next_token);
        self.next_token += 1;
        if host.show_offer(id, &right_click_question(), &right_click_buttons()) {
            self.mouse.right.question = Some(id);
        } else {
            self.show_banner(RIGHT_CLICK_NOTE.to_owned(), BannerKind::Warning);
            host.request_redraw();
        }
    }

    /// The shell's answer to a bar shown with [`Host::show_offer`]: the
    /// index of the button pressed, or `None` when the bar went without
    /// one. For the question about right-clicks, the first button keeps
    /// the menu and the second gives right-clicks to the program: the
    /// choice is written to the config file and is in force at once (in
    /// the other windows when they read the file again). Any other way
    /// leaves `ask`.
    pub fn offer_answered(&mut self, host: &mut dyn Host, id: PromptId, button: Option<usize>) {
        // The older session daemon's notice (`sessions_ui::daemon_notice`).
        if self.daemon_offer_answered(host, id, button) {
            return;
        }
        if self.mouse.right.question != Some(id) {
            return;
        }
        self.mouse.right.question = None;
        let (value, setting) = match button {
            Some(0) => ("menu", RightClick::Menu),
            Some(1) => ("program", RightClick::Program),
            _ => return,
        };
        let saved = self
            .process
            .config()
            .sources()
            .and_then(|s| s.user)
            .ok_or_else(|| "the config file location is not known".to_owned())
            .and_then(|path| {
                crate::instance::apply_edits_to(&path, &[Edit::set("mouse.right_click", value)])
                    .map_err(|e| e.to_string())
            });
        // This window follows at once; the others with the reload.
        self.config.mouse.right_click = setting;
        match saved {
            Ok(()) => {
                if !self.process.config().watching() {
                    let _ = self.reload_now(host);
                }
            }
            Err(e) => {
                self.show_banner(
                    format!("Cannot save the choice: {e}. It applies to this window for now."),
                    BannerKind::Warning,
                );
                host.request_redraw();
            }
        }
    }

    /// Sends the right-click the window kept back for its menu to the
    /// program after all: its press and its release, without Shift.
    pub(super) fn send_kept_right_click(&mut self) -> Result<(), crate::action::ActionError> {
        use crate::action::ActionError;
        let Some(k) = self.mouse.right.kept.take() else {
            return Err(ActionError::Unavailable(
                "no right-click is waiting for the program",
            ));
        };
        if self.pane_state(k.pane).is_none() || self.tracking(k.pane).0 == MouseTracking::Off {
            return Err(ActionError::Unavailable(
                "the program no longer uses the mouse",
            ));
        }
        let mods = Modifiers(k.input.mods.0 & !Modifiers::SHIFT.0);
        let press = MouseInput {
            kind: MouseInputKind::Press(MouseButton::Right),
            mods,
            ..k.input
        };
        let release = MouseInput {
            kind: MouseInputKind::Release(MouseButton::Right),
            ..press
        };
        self.report_mouse(k.pane, press, k.hit);
        self.report_mouse(k.pane, release, k.hit);
        Ok(())
    }

    /// Moves the selection head to `hit`.
    fn extend_selection(&mut self, host: &mut dyn Host, id: PaneId, hit: CellHit) {
        if let Some(mut s) = self.state(id).selection {
            s.head = self.point_at(id, hit, s.mode);
            let st = self.pane_state_mut(id).expect("pane");
            if st.selection != Some(s) {
                st.selection = Some(s);
                host.request_redraw();
            }
        }
    }

    /// Starts, changes or stops selection autoscroll for a drag at
    /// physical `y`: above the grid scrolls towards older output, below it
    /// towards the bottom, one line per [`AUTOSCROLL_INTERVAL`] plus one
    /// per cell height of distance (our choice), at most
    /// [`AUTOSCROLL_MAX_LINES`].
    fn update_autoscroll(&mut self, host: &mut dyn Host, id: PaneId, y: f64, now: Instant) {
        let g = self.pane_geom(id);
        let top = f64::from(g.origin.1);
        let bottom = top + f64::from(g.grid.rows) * f64::from(g.cell_height);
        let ch = f64::from(g.cell_height.max(1));
        let speed = |d: f64| (1 + (d / ch) as i64).min(AUTOSCROLL_MAX_LINES);
        let dir = if y < top {
            speed(top - y)
        } else if y >= bottom {
            -speed(y - bottom)
        } else {
            0
        };
        self.mouse.autoscroll = dir;
        if dir == 0 {
            self.mouse.autoscroll_at = None;
        } else if self.mouse.autoscroll_at.is_none() {
            let at = now + AUTOSCROLL_INTERVAL;
            self.mouse.autoscroll_at = Some(at);
            host.schedule_wake(at);
        }
    }

    /// One autoscroll step, from `on_wake`; returns whether it scrolled.
    pub(super) fn autoscroll_step(&mut self, host: &mut dyn Host, now: Instant) -> bool {
        let Some(at) = self.mouse.autoscroll_at else {
            return false;
        };
        let Some(id) = self
            .mouse
            .selecting
            .filter(|p| self.pane_state(*p).is_some())
        else {
            self.mouse.autoscroll_at = None;
            return false;
        };
        if self.mouse.autoscroll == 0 {
            self.mouse.autoscroll_at = None;
            return false;
        }
        if now < at {
            host.schedule_wake(at);
            return false;
        }
        let step = self.mouse.autoscroll;
        let st = self.pane_state_mut(id).expect("pane");
        let sb = |st: &super::PaneState| {
            let t = st.pane.lock();
            st.scroll_back_in(&t)
        };
        let before = sb(st);
        st.scroll_by(step);
        let after = sb(st);
        let (x, y) = self.mouse.drag_pos;
        let hit = self.pane_geom(id).cell_at(x, y);
        self.extend_selection(host, id, hit);
        let next = now + AUTOSCROLL_INTERVAL;
        self.mouse.autoscroll_at = Some(next);
        host.schedule_wake(next);
        before != after
    }

    fn point_at(&self, id: PaneId, hit: CellHit, mode: SelectionMode) -> GridPoint {
        let st = self.state(id);
        let t = st.pane.lock();
        let top = st.viewport_top(&t);
        let cols = t.size().cols;
        let col = match mode {
            SelectionMode::Cells | SelectionMode::Block => {
                (hit.col + u16::from(hit.right_half)).min(cols)
            }
            SelectionMode::Words | SelectionMode::Lines => hit.col,
        };
        GridPoint {
            row: RowId(top.0 + u64::from(hit.row)),
            col,
        }
    }

    fn report_mouse(&mut self, id: PaneId, m: MouseInput, hit: CellHit) {
        let (kind, button) = match m.kind {
            MouseInputKind::Press(b) => {
                self.mouse.held = Some(b);
                self.mouse.held_in = Some(id);
                (MouseEventKind::Press, Some(b))
            }
            MouseInputKind::Release(b) => {
                if self.mouse.held == Some(b) {
                    self.mouse.held = None;
                    self.mouse.held_in = None;
                }
                (MouseEventKind::Release, Some(b))
            }
            MouseInputKind::Motion => (MouseEventKind::Motion, self.mouse.held),
            MouseInputKind::Leave => return,
        };
        let st = self.state(id);
        let sb = {
            let t = st.pane.lock();
            st.scroll_back_in(&t)
        };
        let row = (u32::from(hit.row).saturating_sub(sb)) as u16;
        let cell = (hit.col, row);
        let pixels = self.tracking(id).1 == MouseEncoding::SgrPixels;
        if kind == MouseEventKind::Motion && !pixels && self.mouse.last_cell == Some(cell) {
            return;
        }
        self.mouse.last_cell = Some(cell);
        let ev = MouseEvent {
            kind,
            button,
            col: hit.col,
            row,
            pixel: hit.pixel,
            mods: m.mods,
        };
        let st = self.state(id);
        let mut out = Vec::new();
        st.with_term(|t| t.encode_mouse(&ev, &mut out));
        st.write(out);
    }

    fn scroll(&mut self, host: &mut dyn Host, s: ScrollInput) {
        self.scroll_at(host, s, Instant::now());
    }

    /// The wheel or the touchpad at `now`. The speed settings apply first
    /// ([`Self::paced`]), so one rule reaches every place the wheel goes:
    /// the overview, a view tab, and the pane under the pointer (its
    /// scrollback, a program that takes the mouse, or arrow keys).
    pub(super) fn scroll_at(&mut self, host: &mut dyn Host, s: ScrollInput, now: Instant) {
        let s = self.paced(s, now);
        // The overview takes the wheel while it is open, unless the
        // palette is over it (`overview`).
        if self.overview.is_some() {
            if self.palette.is_none() {
                self.overview_scroll(host, &s);
            }
            return;
        }
        if self.view_scroll(host, &s) {
            return;
        }
        // The wheel goes to the pane under the pointer, focused or not.
        let id = if self.single_view() {
            self.focused_pane()
        } else {
            match self.layout().pane_at(s.x, s.y) {
                Some(p) => p,
                None => return,
            }
        };
        let shift = s.mods.contains(Modifiers::SHIFT);
        let (tracking, _, alt_screen, alt_scroll) = self.tracking(id);
        let per_notch = f64::from(self.config.mouse.scroll_lines.max(1));
        let report = tracking != MouseTracking::Off && !shift;
        if s.columns.is_finite() && s.columns != 0.0 {
            self.mouse.hscroll_accum = (self.mouse.hscroll_accum + s.columns).clamp(-1e6, 1e6);
            if report {
                // One wheel-left/right report (buttons 6 and 7) per notch,
                // or per `TOUCHPAD_REPORT_LINES` columns of a touchpad.
                let unit = if s.precise {
                    TOUCHPAD_REPORT_LINES
                } else {
                    per_notch
                };
                let steps = (self.mouse.hscroll_accum / unit).trunc();
                self.mouse.hscroll_accum -= steps * unit;
                let button = if steps > 0.0 {
                    MouseButton::WheelLeft
                } else {
                    MouseButton::WheelRight
                };
                self.report_wheel(id, s, button, steps);
            } else {
                // Nothing scrolls horizontally without mouse reporting.
                self.mouse.hscroll_accum = 0.0;
            }
        }
        if !s.lines.is_finite() || s.lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum = (self.mouse.scroll_accum + s.lines).clamp(-1e6, 1e6);
        let arrows = !report && alt_screen && alt_scroll && !shift;
        if report || arrows {
            // Tracking: `mouse.program_scroll_steps` wheel reports per
            // notch of the wheel, one per `TOUCHPAD_REPORT_LINES` lines of
            // a touchpad; alternate scroll: one arrow key per line.
            let (count, unit) = if !report {
                (1.0, 1.0)
            } else if s.precise {
                (1.0, TOUCHPAD_REPORT_LINES)
            } else {
                let steps = self.config.mouse.program_scroll_steps.clamp(1, 20);
                (f64::from(steps), per_notch)
            };
            // `count` reports for each `unit` lines, in that order so that
            // whole numbers stay exact.
            let steps = (self.mouse.scroll_accum * count / unit).trunc();
            if steps == 0.0 {
                return;
            }
            self.mouse.scroll_accum -= steps * unit / count;
            let button = if steps > 0.0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            self.report_wheel(id, s, button, steps);
            return;
        }
        let lines = self.mouse.scroll_accum.trunc();
        if lines == 0.0 {
            return;
        }
        self.mouse.scroll_accum -= lines;
        self.scroll_and_redraw(host, id, lines as i64);
    }

    /// `s` with the speed settings applied: a touchpad's amounts times
    /// `mouse.touchpad_scroll_speed`; a wheel's lines times the factor of
    /// `mouse.scroll_acceleration` for how fast it turns ([`WheelPace`]).
    /// A wheel's horizontal amount is not accelerated. With the defaults
    /// the amounts are unchanged.
    ///
    /// [`WheelPace`]: super::wheel::WheelPace
    fn paced(&mut self, mut s: ScrollInput, now: Instant) -> ScrollInput {
        let m = &self.config.mouse;
        if s.precise {
            let speed = f64::from(m.touchpad_scroll_speed);
            let speed = if speed.is_finite() {
                speed.clamp(0.1, 10.0)
            } else {
                1.0
            };
            s.lines *= speed;
            s.columns *= speed;
        } else if s.lines.is_finite() && s.lines != 0.0 {
            let notches = s.lines / f64::from(m.scroll_lines.max(1));
            let max = f64::from(m.scroll_acceleration);
            s.lines *= self.mouse.pace.factor(now, notches, max);
        }
        s
    }

    /// Encodes `steps` presses of a wheel button at the pointer (as mouse
    /// reports, or as arrow keys under alternate scroll: vt-core decides).
    fn report_wheel(&mut self, id: PaneId, s: ScrollInput, button: MouseButton, steps: f64) {
        if steps == 0.0 {
            return;
        }
        let hit = self.pane_geom(id).cell_at(s.x, s.y);
        let ev = MouseEvent {
            kind: MouseEventKind::Press,
            button: Some(button),
            col: hit.col,
            row: hit.row,
            pixel: hit.pixel,
            mods: s.mods,
        };
        let st = self.state(id);
        let mut out = Vec::new();
        let n = (steps.abs() as u32).min(1000);
        st.with_term(|t| {
            for _ in 0..n {
                t.encode_mouse(&ev, &mut out);
            }
        });
        st.write(out);
    }

    // ------------------------------------------------------------ surface

    /// The surface changed size or scale. Resizes the engines (under their
    /// locks) and then the PTYs whose grid changed, and requests a redraw.
    pub fn surface_changed(&mut self, host: &mut dyn Host, surface: SurfaceSize) {
        let _ = self.renderer.set_surface(surface);
        // The shell's answer to a size request (or a user resize): the
        // window's grid wins from here on.
        self.awaiting_surface = false;
        self.sync_grid();
        self.ime_area = None;
        // The panes moved under the pointer: its next event only places it.
        self.mouse.hover.last = None;
        let h = self.strip_height_now();
        let bar = self.bar_height_now();
        if h != self.strip_height || bar != self.bar.height {
            self.strip_height = h;
            self.bar.height = bar;
            host.chrome_changed();
        }
        host.request_redraw();
    }

    // --------------------------------------------------------- clipboard

    /// Answers [`Host::read_clipboard`]: `None` if the clipboard was empty
    /// or not text.
    pub fn clipboard_text(&mut self, token: ClipboardToken, text: Option<String>) {
        match self.reads.remove(&token.0) {
            Some((id, ReadPurpose::Paste)) => {
                if let Some(text) = text {
                    let mut host = NoHost;
                    self.paste(&mut host, id, &text);
                    // Scrolled to the bottom: draw on the next wake.
                    self.redraw_pending = true;
                    self.pane().waker().wake();
                }
            }
            Some((id, ReadPurpose::Osc52(req))) => {
                self.answer_read(id, req, text.as_deref().map(str::as_bytes))
            }
            Some((_, ReadPurpose::Session(req))) => self.answer_session_read(req, text),
            None => {}
        }
    }

    /// Text dropped on the window (files dragged in are their quoted
    /// paths): pasted into the focused pane as the clipboard is, bracketed
    /// when the program asked for that.
    pub fn drop_text(&mut self, host: &mut dyn Host, text: &str) {
        let id = self.focused_pane();
        self.paste(host, id, text);
        host.request_redraw();
    }

    pub(super) fn answer_read(
        &mut self,
        id: PaneId,
        req: crabitty_vt_core::event::ClipboardRequestId,
        data: Option<&[u8]>,
    ) {
        if let Some(st) = self.panes.get(&id) {
            st.with_term(|t| t.answer_clipboard_read(req, data));
        }
    }

    /// Answers [`Host::ask_clipboard_read`].
    pub fn answer_clipboard_prompt(&mut self, id: PromptId, allow: bool) {
        let Some((pid, pane, req, kind)) = self.prompt else {
            return;
        };
        if pid != id {
            return;
        }
        self.prompt = None;
        if allow {
            // The read goes through the host on the next wake.
            self.pending_prompt_read = Some((pane, req, kind));
            self.pane().waker().wake();
        } else {
            self.answer_read(pane, req, None);
        }
    }

    pub(super) fn take_pending_read(&mut self, host: &mut dyn Host) {
        if let Some((pane, req, kind)) = self.pending_prompt_read.take() {
            self.request_read(host, pane, kind, ReadPurpose::Osc52(req));
        }
    }

    pub(super) fn ask_clipboard(
        &mut self,
        host: &mut dyn Host,
        pane: PaneId,
        req: crabitty_vt_core::event::ClipboardRequestId,
        kind: ClipboardKind,
    ) {
        let pid = PromptId(self.next_token);
        self.next_token += 1;
        self.prompt = Some((pid, pane, req, kind));
        host.ask_clipboard_read(pid);
    }

    pub(super) fn read_for(
        &mut self,
        host: &mut dyn Host,
        pane: PaneId,
        req: crabitty_vt_core::event::ClipboardRequestId,
        kind: ClipboardKind,
    ) {
        self.request_read(host, pane, kind, ReadPurpose::Osc52(req));
    }
}

#[cfg(test)]
#[path = "right_click_tests.rs"]
mod right_click_tests;

#[cfg(test)]
#[path = "wheel_tests.rs"]
mod wheel_tests;
