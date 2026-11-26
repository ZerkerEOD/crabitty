//! The approval prompt (session-control 6.3, in-terminal client): a
//! program asks to type into a pane, and the person at this client allows
//! it or not.
//!
//! What is shown: who asks (its label, marked as its own claim, its
//! process and how it connected), which pane, how many bytes, whether the
//! text ends by pressing Enter, and the bytes themselves. The bytes go
//! through `shown_bytes` only: every control character, escape sequence,
//! invisible or direction-changing character and every byte that is not
//! UTF-8 is drawn escaped, never as itself, and never through a terminal
//! engine.
//!
//! How it is answered: no key counts for [`KEY_DELAY`] after the prompt
//! appears, so that typing meant for a pane cannot answer it. Deny is the
//! default: `d`, `n`, Escape and Enter deny. Allowing takes two keys, each
//! after its own pause: `a` (once) or `s` (for the session, when offered)
//! chooses, then `y` confirms. Enter alone never allows, and no single key
//! a person types into a shell allows.

use std::time::{Duration, Instant};

use crabitty_core::session::shown_bytes;
use crabitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use super::link::{Allow, ApprovalView, ApprovalWhat};
use super::status;

/// How long the prompt takes no key after it appears, and after an allow
/// was chosen.
pub const KEY_DELAY: Duration =
    Duration::from_millis(crabitty_core::session::APPROVAL_KEY_DELAY_MS);

/// What a key did to the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The prompt stays open.
    Stay,
    /// The person answered.
    Answer(Allow),
}

/// One open approval prompt.
#[derive(Clone, Debug)]
pub struct Prompt {
    /// The request.
    pub view: ApprovalView,
    /// When it was first shown (set at the first frame or key).
    opened: Option<Instant>,
    /// An allow chosen and waiting for its confirmation, and since when.
    armed: Option<(Allow, Instant)>,
    /// The first line of the bytes shown.
    scroll: usize,
    /// The bytes as they are shown, built once.
    shown: String,
}

impl Prompt {
    /// A prompt for `view`, not shown yet.
    #[must_use]
    pub fn new(view: ApprovalView) -> Self {
        let shown = shown_bytes(&view.bytes);
        Self {
            view,
            opened: None,
            armed: None,
            scroll: 0,
            shown,
        }
    }

    /// The prompt is on the screen at `now` (the first time counts).
    pub fn shown_at(&mut self, now: Instant) {
        self.opened.get_or_insert(now);
    }

    /// The prompt lost the screen to another one: it starts again when it
    /// is shown next.
    pub fn hidden(&mut self) {
        self.opened = None;
        self.armed = None;
    }

    /// The request's id.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.view.id
    }

    /// A key at `now`.
    pub fn key(&mut self, ev: &KeyEvent, now: Instant) -> KeyOutcome {
        if ev.kind == KeyEventKind::Release {
            return KeyOutcome::Stay;
        }
        let opened = *self.opened.get_or_insert(now);
        if now.saturating_duration_since(opened) < KEY_DELAY {
            return KeyOutcome::Stay;
        }
        match ev.key {
            Key::Named(NamedKey::Up) => {
                self.scroll = self.scroll.saturating_sub(1);
                return KeyOutcome::Stay;
            }
            Key::Named(NamedKey::Down) => {
                self.scroll = self.scroll.saturating_add(1);
                return KeyOutcome::Stay;
            }
            Key::Named(NamedKey::PageUp) => {
                self.scroll = self.scroll.saturating_sub(8);
                return KeyOutcome::Stay;
            }
            Key::Named(NamedKey::PageDown) => {
                self.scroll = self.scroll.saturating_add(8);
                return KeyOutcome::Stay;
            }
            _ => {}
        }
        let plain = [
            Modifiers::CTRL,
            Modifiers::ALT,
            Modifiers::SUPER,
            Modifiers::SHIFT,
        ]
        .into_iter()
        .all(|m| !ev.mods.contains(m));
        let ch = match ev.key {
            Key::Char(c) if plain => Some(c),
            _ => None,
        };
        let escape = matches!(ev.key, Key::Named(NamedKey::Escape));
        let enter = matches!(ev.key, Key::Named(NamedKey::Enter));
        if let Some((choice, at)) = self.armed {
            if now.saturating_duration_since(at) < KEY_DELAY {
                return KeyOutcome::Stay;
            }
            if matches!(ch, Some('y')) {
                return KeyOutcome::Answer(choice);
            }
            // Anything else takes the choice back; the prompt stays.
            self.armed = None;
            return KeyOutcome::Stay;
        }
        match ch {
            Some('d' | 'n') => KeyOutcome::Answer(Allow::Deny),
            Some('a') => {
                self.armed = Some((Allow::Once, now));
                KeyOutcome::Stay
            }
            Some('s') if self.view.may_grant => {
                self.armed = Some((Allow::Session, now));
                KeyOutcome::Stay
            }
            _ if escape || enter => KeyOutcome::Answer(Allow::Deny),
            _ => KeyOutcome::Stay,
        }
    }

    /// The status line while the prompt is open: what the keys do now.
    #[must_use]
    pub fn banner(&self, now: Instant) -> String {
        let waiting = self
            .opened
            .is_none_or(|o| now.saturating_duration_since(o) < KEY_DELAY);
        if waiting {
            return "Allow this program to type? Read it first; keys work in a moment.".into();
        }
        match self.armed {
            Some((Allow::Once, _)) => "Allow this one write? y: yes   any other key: back".into(),
            Some((Allow::Session, _)) => {
                "Allow this and later writes to this pane? y: yes   any other key: back".into()
            }
            _ if self.view.may_grant => {
                "d or Enter: deny   a: allow once   s: allow for this session   arrows: scroll"
                    .into()
            }
            _ => "d or Enter: deny   a: allow once   arrows: scroll".into(),
        }
    }

    /// The lines of the band above the status line: at most `max_rows`,
    /// each at most `cols` cells wide.
    #[must_use]
    pub fn lines(&self, cols: u16, max_rows: usize) -> Vec<String> {
        let v = &self.view;
        let cols = usize::from(cols.max(20));
        let mut who = format!(
            " A program that says it is \"{}\"",
            status::clip(&v.label, 64)
        );
        if let Some(t) = &v.token {
            who.push_str(&format!(" (token {})", status::clip(t, 64)));
        }
        if let Some(pid) = v.pid {
            who.push_str(&format!(", process {pid}"));
        }
        who.push_str(&format!(", {},", v.transport));
        let pane = v
            .wire_pane
            .map_or_else(|| "a pane".to_owned(), |p| format!("pane {p}"));
        let what = match v.what {
            ApprovalWhat::Run => format!(" wants to run a command in {pane}:"),
            ApprovalWhat::Paste => format!(" wants to paste into {pane}:"),
            ApprovalWhat::Raw => format!(" wants to type into {pane}:"),
        };
        let enter = if ends_with_enter(&v.bytes) {
            "it ends by pressing Enter"
        } else {
            "it does not end by pressing Enter"
        };
        let size = format!(
            " {} {}, {enter}. Escaped characters are shown as \\x, \\u or \\r.",
            v.bytes.len(),
            if v.bytes.len() == 1 { "byte" } else { "bytes" }
        );
        let mut head: Vec<String> = Vec::new();
        for l in [who, what, size] {
            head.extend(wrap(&l, cols));
        }
        let body = wrap(&self.shown, cols.saturating_sub(2).max(10));
        let mut room = max_rows.saturating_sub(head.len()).max(1);
        let cut = body.len() > room;
        if cut {
            // One row says where in the text the view is.
            room = room.saturating_sub(1).max(1);
        }
        let first = self.scroll.min(body.len().saturating_sub(room));
        let shown_rows = body.len().saturating_sub(first).min(room);
        let mut out = head;
        for l in body.iter().skip(first).take(shown_rows) {
            out.push(format!("  {l}"));
        }
        if cut {
            out.push(format!(
                " (lines {} to {} of {}; arrows scroll)",
                first + 1,
                first + shown_rows,
                body.len()
            ));
        }
        out.truncate(max_rows.max(1));
        out
    }
}

/// Whether the bytes end by pressing Enter (a carriage return or a line
/// feed last).
#[must_use]
pub fn ends_with_enter(bytes: &[u8]) -> bool {
    matches!(bytes.last(), Some(b'\r' | b'\n'))
}

/// `s` cut into lines of at most `cols` cells.
fn wrap(s: &str, cols: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    let mut w = 0usize;
    for g in crabitty_vt_core::unicode::graphemes(s) {
        let gw = usize::from(status::width(g)).max(1);
        if w + gw > cols && !line.is_empty() {
            out.push(std::mem::take(&mut line));
            w = 0;
        }
        line.push_str(g);
        w += gw;
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests;
