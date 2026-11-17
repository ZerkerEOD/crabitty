//! Line prompts (rename, seconds, palette, search) and the askpass prompts
//! of the SSH transport (spec 7.2, ADR 0105).
//!
//! An askpass prompt arrives on another thread (the askpass endpoint's)
//! through a [`PromptBroker`]: before the alternate screen the client asks
//! on its own terminal, line by line, with echo off for secrets; inside the
//! alternate screen the prompt takes the status line, input hidden for
//! secrets. Host-key questions are shown as asked and never answered by the
//! client itself: only what the user types is sent back.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use hermitty_core::Waker;
use hermitty_vt_core::input::{Key, KeyEvent, KeyEventKind, Modifiers, NamedKey};

use crate::encode::sanitize_text;

/// Longest prompt text shown (bytes, after sanitising).
pub const MAX_PROMPT_TEXT: usize = 512;

/// Longest answer typed (characters).
pub const MAX_ANSWER_CHARS: usize = 1024;

/// What a key did to a [`LineEdit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOutcome {
    /// Still editing.
    Editing,
    /// Enter: the text.
    Submit(String),
    /// Escape, Ctrl+C or Ctrl+G.
    Cancel,
}

/// A one-line editor (the cursor is always at the end).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineEdit {
    text: String,
    /// Hide what is typed.
    pub secret: bool,
}

impl LineEdit {
    /// An editor starting with `text`.
    #[must_use]
    pub fn new(text: &str, secret: bool) -> Self {
        let mut e = Self {
            text: String::new(),
            secret,
        };
        e.insert(text);
        e
    }

    /// The text so far.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The text as shown: nothing for a secret.
    #[must_use]
    pub fn shown(&self) -> String {
        if self.secret {
            String::new()
        } else {
            self.text.clone()
        }
    }

    /// Inserts text (a paste or typed text); control characters and line
    /// ends are dropped.
    pub fn insert(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            if self.text.chars().count() >= MAX_ANSWER_CHARS {
                break;
            }
            self.text.push(c);
        }
    }

    /// Applies one key.
    pub fn key(&mut self, ev: &KeyEvent) -> EditOutcome {
        if ev.kind == KeyEventKind::Release {
            return EditOutcome::Editing;
        }
        let ctrl = ev.mods.contains(Modifiers::CTRL);
        match &ev.key {
            Key::Named(NamedKey::Enter | NamedKey::Keypad(_)) if is_enter(ev) => {
                return EditOutcome::Submit(std::mem::take(&mut self.text));
            }
            Key::Named(NamedKey::Escape) => return EditOutcome::Cancel,
            Key::Char('c' | 'g') if ctrl => return EditOutcome::Cancel,
            Key::Char('u') if ctrl => self.text.clear(),
            Key::Char('w') if ctrl => {
                let t = self.text.trim_end_matches(' ');
                let cut = t.rfind(' ').map_or(0, |i| i + 1);
                self.text.truncate(cut);
            }
            Key::Char('h') if ctrl => {
                self.text.pop();
            }
            Key::Named(NamedKey::Backspace) => {
                self.text.pop();
            }
            _ if !ctrl && !ev.mods.contains(Modifiers::ALT) => {
                let t = if ev.text.is_empty() {
                    match ev.key {
                        Key::Char(c) if ev.mods.contains(Modifiers::SHIFT) => ev
                            .shifted
                            .map_or_else(|| c.to_uppercase().collect(), String::from),
                        Key::Char(c) => c.to_string(),
                        Key::Named(_) => String::new(),
                    }
                } else {
                    ev.text.clone()
                };
                self.insert(&t);
            }
            _ => {}
        }
        EditOutcome::Editing
    }
}

fn is_enter(ev: &KeyEvent) -> bool {
    matches!(
        ev.key,
        Key::Named(NamedKey::Enter)
            | Key::Named(NamedKey::Keypad(hermitty_vt_core::input::KeypadKey::Enter))
    )
}

/// What an askpass prompt asks (ADR 0105's classes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskKind {
    /// A passphrase, password, PIN, a host-key answer or other text.
    Text,
    /// Yes or no (`SSH_ASKPASS_PROMPT=confirm`).
    Confirm,
    /// A notice to acknowledge (`SSH_ASKPASS_PROMPT=none`).
    Notice,
}

/// One askpass prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskRequest {
    /// What `ssh` asks (untrusted: a server can influence it).
    pub text: String,
    /// The kind.
    pub kind: AskKind,
}

impl AskRequest {
    /// The host-key question, which is answered visibly and never by the
    /// client itself.
    #[must_use]
    pub fn is_host_key(&self) -> bool {
        self.text.contains("(yes/no/[fingerprint])?") || self.text.contains("(yes/no)?")
    }

    /// Whether the answer is hidden while typed: every text prompt except
    /// the host-key question.
    #[must_use]
    pub fn secret(&self) -> bool {
        self.kind == AskKind::Text && !self.is_host_key()
    }

    /// The prompt as shown: sanitised (no control characters), clipped.
    #[must_use]
    pub fn shown(&self) -> String {
        let one_line = self.text.replace(['\r', '\n'], " ");
        sanitize_text(one_line.trim(), MAX_PROMPT_TEXT)
    }
}

/// A prompt waiting for the user, with the way back to the asking thread.
#[derive(Debug)]
pub struct AskTicket {
    /// The prompt.
    pub request: AskRequest,
    reply: Sender<Option<String>>,
}

impl AskTicket {
    /// Answers (`None` cancels). Consumes the ticket.
    pub fn answer(self, a: Option<String>) {
        let _ = self.reply.send(a);
    }
}

/// The asking side: an askpass endpoint calls [`PromptBroker::ask`] on
/// its own thread and blocks until the client answers.
#[derive(Clone)]
pub struct PromptBroker {
    tx: Sender<AskTicket>,
    waker: Arc<dyn Waker>,
}

impl std::fmt::Debug for PromptBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PromptBroker")
    }
}

/// The client's side of a [`PromptBroker`].
#[derive(Debug)]
pub struct PromptQueue {
    rx: Receiver<AskTicket>,
}

impl PromptQueue {
    /// The next waiting prompt, if any.
    #[must_use]
    pub fn take(&self) -> Option<AskTicket> {
        self.rx.try_recv().ok()
    }
}

/// A broker and its queue; `waker` wakes the client when a prompt arrives.
#[must_use]
pub fn prompt_channel(waker: Arc<dyn Waker>) -> (PromptBroker, PromptQueue) {
    let (tx, rx) = mpsc::channel();
    (PromptBroker { tx, waker }, PromptQueue { rx })
}

impl PromptBroker {
    /// Asks the user; blocks until answered. `None`: cancelled, or the
    /// client is gone.
    #[must_use]
    pub fn ask(&self, request: AskRequest) -> Option<String> {
        let (reply, rx) = mpsc::channel();
        self.tx.send(AskTicket { request, reply }).ok()?;
        self.waker.wake();
        rx.recv().ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn key(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Char(c),
            mods: Modifiers::NONE,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: c.to_string(),
        }
    }

    fn named(k: NamedKey, mods: Modifiers) -> KeyEvent {
        KeyEvent {
            key: Key::Named(k),
            mods,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Char(c),
            mods: Modifiers::CTRL,
            kind: KeyEventKind::Press,
            shifted: None,
            base_layout: None,
            text: String::new(),
        }
    }

    #[test]
    fn editing_keys() {
        let mut e = LineEdit::new("ab", false);
        assert_eq!(e.key(&key('c')), EditOutcome::Editing);
        assert_eq!(e.text(), "abc");
        e.key(&named(NamedKey::Backspace, Modifiers::NONE));
        assert_eq!(e.text(), "ab");
        e.insert("x y\x1b[31m\n");
        assert_eq!(e.text(), "abx y[31m");
        e.key(&ctrl('w'));
        assert_eq!(e.text(), "abx ");
        e.key(&ctrl('u'));
        assert_eq!(e.text(), "");
        e.insert("done");
        assert_eq!(
            e.key(&named(NamedKey::Enter, Modifiers::NONE)),
            EditOutcome::Submit("done".into())
        );
        assert_eq!(
            e.key(&named(NamedKey::Escape, Modifiers::NONE)),
            EditOutcome::Cancel
        );
        assert_eq!(e.key(&ctrl('c')), EditOutcome::Cancel);
    }

    #[test]
    fn secrets_are_not_shown() {
        let mut e = LineEdit::new("", true);
        e.insert("hunter2");
        assert_eq!(e.shown(), "");
        assert_eq!(e.text(), "hunter2");
    }

    #[test]
    fn answers_are_capped() {
        let mut e = LineEdit::new("", false);
        e.insert(&"x".repeat(MAX_ANSWER_CHARS + 10));
        assert_eq!(e.text().len(), MAX_ANSWER_CHARS);
    }

    #[test]
    fn host_key_questions_are_visible_and_passwords_secret() {
        let hk = AskRequest {
            text: "Are you sure you want to continue connecting (yes/no/[fingerprint])? ".into(),
            kind: AskKind::Text,
        };
        assert!(hk.is_host_key());
        assert!(!hk.secret());
        let pw = AskRequest {
            text: "user@host's password: ".into(),
            kind: AskKind::Text,
        };
        assert!(pw.secret());
        let evil = AskRequest {
            text: "pass\x1b]2;pwned\x07word:\r\nnext".into(),
            kind: AskKind::Text,
        };
        assert!(!evil.shown().contains('\x1b'));
        assert!(!evil.shown().contains('\x07'));
        assert!(!evil.shown().contains('\n'));
    }

    struct NoWake;
    impl Waker for NoWake {
        fn wake(&self) {}
    }

    #[test]
    fn broker_round_trip_and_cancel_when_client_gone() {
        let (b, q) = prompt_channel(Arc::new(NoWake));
        let b2 = b.clone();
        let t = std::thread::spawn(move || {
            b2.ask(AskRequest {
                text: "pw:".into(),
                kind: AskKind::Text,
            })
        });
        let ticket = loop {
            if let Some(t) = q.take() {
                break t;
            }
            std::thread::yield_now();
        };
        assert_eq!(ticket.request.text, "pw:");
        ticket.answer(Some("secret".into()));
        assert_eq!(t.join().unwrap(), Some("secret".into()));
        drop(q);
        assert_eq!(
            b.ask(AskRequest {
                text: "again".into(),
                kind: AskKind::Confirm
            }),
            None
        );
    }
}
