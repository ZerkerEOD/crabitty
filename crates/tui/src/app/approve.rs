//! The approval prompt (session-control 6.3, in-terminal client): a
//! program asks to type into a pane, and the person at this client allows
//! it or not.
//!
//! What is shown: who asks (its label, marked as its own claim, its
//! process and how it connected), which pane, how many bytes, whether the
//! text ends by pressing Enter, and the bytes themselves. When the daemon
//! held the write because it repeats text the terminal just showed the
//! program (the replay guard), one more sentence says so; it is part of
//! what has to fit for anything to be allowed. The bytes go
//! through `shown_bytes` only: every control character, escape sequence,
//! invisible or direction-changing character and every byte that is not
//! UTF-8 is drawn escaped, never as itself, and never through a terminal
//! engine.
//!
//! How it is answered: no key counts for [`KEY_DELAY`] after the prompt
//! appears, so that typing meant for a pane cannot answer it. Deny is the
//! default: `d`, `n`, Escape and Enter deny. Allowing takes two keys, each
//! after its own pause: `a` (once) or `s` (for the session, when offered)
//! chooses, then `y` confirms. Any other key in the pause after the choice
//! takes it back, so that a person who goes on typing never confirms.
//! Enter alone never allows, and no single key a person types into a shell
//! allows.
//!
//! What can be allowed is only what was on the screen: the keys that allow
//! do nothing until the end of the text has been shown (a long text has to
//! be scrolled to its end first), and nothing can be allowed in a terminal
//! too small to show the text at all. Denying always works.
//!
//! A program can also ask for a token that types without asking. Then the
//! prompt says which name the program gave it (marked as the program's
//! own), which session it could type into (or any), until when, and every
//! right it would hold, in plain words; there are no bytes. The same keys
//! and rules hold, and there is no "for this session".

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
    /// The end of the text has been on the screen. It stays so: a person
    /// who read to the end may scroll back before they answer.
    seen_all: bool,
    /// The last frame had no room for the text.
    too_small: bool,
}

/// The narrowest terminal the prompt shows its text in.
const MIN_COLS: u16 = 20;

impl Prompt {
    /// A prompt for `view`, not shown yet.
    #[must_use]
    pub fn new(view: ApprovalView) -> Self {
        let shown = match &view.what {
            ApprovalWhat::Mint {
                rights,
                session,
                until,
            } => mint_text(
                view.token.as_deref().unwrap_or(""),
                rights,
                session.as_deref(),
                until,
            ),
            _ => shown_bytes(&view.bytes),
        };
        Self {
            view,
            opened: None,
            armed: None,
            scroll: 0,
            shown,
            seen_all: false,
            too_small: false,
        }
    }

    /// The prompt is drawn at `now` (the first time starts the pause of
    /// the keys): the lines of the band above the status line, at most
    /// `max_rows`, each at most `cols` cells wide. What this frame shows
    /// is remembered: whether the end of the text has been on the screen,
    /// and whether there was room for the text at all.
    pub fn frame(&mut self, cols: u16, max_rows: usize, now: Instant) -> Vec<String> {
        self.opened.get_or_insert(now);
        let Some(page) = self.page(cols, max_rows) else {
            self.too_small = true;
            // Nothing can be allowed, so a choice made before is gone.
            self.armed = None;
            let mut out = wrap(self.too_small_text(), usize::from(cols.max(1)));
            out.truncate(max_rows.max(1));
            return out;
        };
        self.too_small = false;
        self.scroll = page.first;
        self.seen_all |= page.to_end;
        page.lines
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
            Key::Named(NamedKey::Home) => {
                self.scroll = 0;
                return KeyOutcome::Stay;
            }
            Key::Named(NamedKey::End) => {
                // The next frame brings it back to the last page.
                self.scroll = usize::MAX;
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
            let yes = matches!(ch, Some('y'));
            if now.saturating_duration_since(at) < KEY_DELAY {
                // Too early to confirm. A `y` is only too early; any other
                // key is a person still typing, and takes the choice back.
                if !yes {
                    self.armed = None;
                }
                return KeyOutcome::Stay;
            }
            if yes && self.may_allow() {
                return KeyOutcome::Answer(choice);
            }
            // Anything else takes the choice back; the prompt stays.
            self.armed = None;
            return KeyOutcome::Stay;
        }
        match ch {
            Some('d' | 'n') => KeyOutcome::Answer(Allow::Deny),
            Some('a') if self.may_allow() => {
                self.armed = Some((Allow::Once, now));
                KeyOutcome::Stay
            }
            Some('s') if self.offers_session() && self.may_allow() => {
                self.armed = Some((Allow::Session, now));
                KeyOutcome::Stay
            }
            _ if escape || enter => KeyOutcome::Answer(Allow::Deny),
            _ => KeyOutcome::Stay,
        }
    }

    /// Whether the keys that allow do anything: the whole text has been
    /// on the screen, and the last frame had room for it.
    const fn may_allow(&self) -> bool {
        self.seen_all && !self.too_small
    }

    /// The prompt asks for a token rather than a write.
    const fn is_mint(&self) -> bool {
        matches!(self.view.what, ApprovalWhat::Mint { .. })
    }

    /// "Allow for this session" is offered: for a write the daemon said
    /// may be, never for a token.
    const fn offers_session(&self) -> bool {
        self.view.may_grant && !self.is_mint()
    }

    const fn too_small_text(&self) -> &'static str {
        if self.is_mint() {
            TOO_SMALL_MINT
        } else if self.view.plugin {
            TOO_SMALL_PLUGIN
        } else {
            TOO_SMALL
        }
    }

    /// The status line while the prompt is open: what the keys do now.
    #[must_use]
    pub fn banner(&self, now: Instant) -> String {
        let waiting = self
            .opened
            .is_none_or(|o| now.saturating_duration_since(o) < KEY_DELAY);
        if waiting && self.is_mint() {
            return "Give this program a token? Read it first; keys work in a moment.".into();
        }
        if waiting {
            return "Allow this program to type? Read it first; keys work in a moment.".into();
        }
        if self.too_small {
            return "d or Enter: deny   To allow, make the terminal larger first.".into();
        }
        if !self.seen_all {
            return "d or Enter: deny   To allow, read to the end first: Page Down or End".into();
        }
        if self.is_mint() {
            return match self.armed {
                Some(_) => "Give this token? y: yes   any other key: back".into(),
                None => "d or Enter: deny   a: allow   arrows: scroll".into(),
            };
        }
        match self.armed {
            Some((Allow::Once, _)) => "Allow this one write? y: yes   any other key: back".into(),
            Some((Allow::Session, _)) => {
                "Allow this and later writes to this pane? y: yes   any other key: back".into()
            }
            _ if self.offers_session() => {
                "d or Enter: deny   a: allow once   s: allow for this session   arrows: scroll"
                    .into()
            }
            _ => "d or Enter: deny   a: allow once   arrows: scroll".into(),
        }
    }

    /// The lines of the band as [`Prompt::frame`] would draw them now,
    /// without counting as shown.
    #[must_use]
    pub fn lines(&self, cols: u16, max_rows: usize) -> Vec<String> {
        self.page(cols, max_rows).map_or_else(
            || {
                let mut out = wrap(self.too_small_text(), usize::from(cols.max(1)));
                out.truncate(max_rows.max(1));
                out
            },
            |p| p.lines,
        )
    }

    /// The band at this size: who asks, then the part of the text the
    /// scroll position shows. `None` when the terminal is too narrow, or
    /// has no row left for the text under the lines that say who asks.
    fn page(&self, cols: u16, max_rows: usize) -> Option<Page> {
        if cols < MIN_COLS {
            return None;
        }
        let v = &self.view;
        let cols = usize::from(cols);
        let mut head: Vec<String> = Vec::new();
        if self.is_mint() {
            // Who asks is the connection; a token request carries no
            // label of the program's own.
            let mut who = " A program".to_owned();
            if let Some(pid) = v.pid {
                who.push_str(&format!(", process {pid}"));
            }
            who.push_str(&format!(", {},", v.transport));
            let what = " asks for a token that lets a program type without asking:".to_owned();
            for l in [who, what] {
                head.extend(wrap(&l, cols));
            }
        } else {
            let mut who = if v.plugin {
                // The name from the plugin's manifest, put there by the
                // daemon: not a string the plugin sent.
                format!(" The plugin \"{}\"", status::clip(&v.label, 64))
            } else {
                format!(
                    " A program that says it is \"{}\"",
                    status::clip(&v.label, 64)
                )
            };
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
                ApprovalWhat::Raw | ApprovalWhat::Mint { .. } => {
                    format!(" wants to type into {pane}:")
                }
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
            // A held write says where its text came from; the sentence
            // is part of what has to fit.
            let replay = v.replay_of.map(|from| replayed(from, v.plugin));
            for l in [Some(who), Some(what), replay, Some(size)]
                .into_iter()
                .flatten()
            {
                head.extend(wrap(&l, cols));
            }
        }
        let body = wrap(&self.shown, cols.saturating_sub(2));
        let mut room = max_rows.checked_sub(head.len()).filter(|r| *r > 0)?;
        let cut = body.len() > room;
        if cut {
            // One row says where in the text the view is.
            room = room.checked_sub(1).filter(|r| *r > 0)?;
        }
        let first = self.scroll.min(body.len().saturating_sub(room));
        let shown_rows = body.len().saturating_sub(first).min(room);
        let mut lines = head;
        for l in body.iter().skip(first).take(shown_rows) {
            lines.push(format!("  {l}"));
        }
        if cut {
            lines.push(format!(
                " (lines {} to {} of {}; arrows scroll)",
                first + 1,
                first + shown_rows,
                body.len()
            ));
        }
        Some(Page {
            lines,
            first,
            to_end: first + shown_rows >= body.len(),
        })
    }
}

/// The sentence of a write the replay guard held: the text came from the
/// screen of pane `from` and goes back in as typing.
fn replayed(from: u64, plugin: bool) -> String {
    let who = if plugin { "plugin" } else { "program" };
    format!(
        " The terminal showed this text to the {who} a moment ago, in pane {from}, \
         and now it comes back as typing; text on a screen can steer a {who}."
    )
}

/// What the band says when it has no room for the text.
const TOO_SMALL: &str = " A program asks to type into a pane. This terminal is too small to show what it \
     would type, so it cannot be allowed here. Make the terminal larger, or press d to deny.";

/// What the band says for a plugin's write when it has no room for the
/// text.
const TOO_SMALL_PLUGIN: &str = " A plugin asks to type into a pane. This terminal is too small to show what it \
     would type, so it cannot be allowed here. Make the terminal larger, or press d to deny.";

/// What the band says for a token when it has no room for the text.
const TOO_SMALL_MINT: &str = " A program asks for a token that lets a program type without asking. This \
     terminal is too small to show what the token would allow, so it cannot be allowed here. Make \
     the terminal larger, or press d to deny.";

/// What a person is asked to allow for a token: the name the program gave
/// it (marked as the program's own, and with every character that is not
/// plain text escaped), where it could type, until when, and what it would
/// hold.
#[must_use]
pub fn mint_text(name: &str, rights: &str, session: Option<&str>, until: &str) -> String {
    let name = shown_bytes(name.as_bytes());
    let place = session.map_or_else(
        || "any session".to_owned(),
        |s| format!("session \"{}\"", shown_bytes(s.as_bytes())),
    );
    format!(
        "Allow \"{name}\" (the name the program gave) to type into {place} without asking, \
         until {until}. The token could: {rights}."
    )
}

/// One frame of the band.
struct Page {
    /// Its lines.
    lines: Vec<String>,
    /// The first line of the text it shows.
    first: usize,
    /// It shows the text to its end.
    to_end: bool,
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
