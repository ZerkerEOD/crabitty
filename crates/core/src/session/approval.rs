//! The approval prompt of a window (session-control 6.3 step 3): a program
//! asks to type into a pane of the window's session, or asks for a token
//! that lets a program type without asking, and the person at the window
//! allows it or not. A token request has no pane and no "for this session"
//! choice; only "Once" gives the token.
//!
//! Every rule of the prompt lives here, in a pure state that the window
//! feeds with the person's keys and clicks, the window's focus, and what
//! the shell's view of the text shows; the shells only draw
//! [`ApprovalModel`] and report back. The rules:
//!
//! - Deny is the default. Enter, Escape, `d` and `n` deny; closing the
//!   prompt or the window denies (the window does that, not this type).
//! - Nothing counts for [`PAUSE`] after the prompt appears, and again for
//!   [`PAUSE`] after focus comes to the window: a key or a click aimed at
//!   something else must not answer it. While the window has no focus,
//!   nothing counts at all.
//! - Allowing takes two deliberate steps: choose "Allow once" or "Allow for
//!   this session" (only when the request offers it), then confirm. The
//!   confirm control does nothing for [`PAUSE`] after the choice; any other
//!   key or click before or after that takes the choice back, and so does
//!   focus going or coming. Enter never allows; no single key allows. By
//!   key the steps are `a` or `s`, then `y`, plain lower-case letters only.
//! - Nothing is allowed unless the whole text has been shown: the allow
//!   controls stay off until the view showed the end of the text, and in a
//!   view too small to show it at all only Deny works.
//! - An answer is given once; after it every input is ignored.
//!
//! The bytes are shown through [`shown_bytes`] only, built once.

use std::time::{Duration, Instant};

/// The request's and the answer's types, for the shells.
pub use crabitty_session_proto::control::{
    ApprovalChoice, ApprovalEnd, ApprovalKind, ControlTransport, MintAsk, Rights, SendMode,
};
use crabitty_session_proto::control::{rights_words, utc_text};

use super::{APPROVAL_KEY_DELAY_MS, ApprovalPrompt, shown_bytes};

/// How long nothing counts after the prompt appears, after focus comes to
/// the window, and after an allow was chosen.
pub const PAUSE: Duration = Duration::from_millis(APPROVAL_KEY_DELAY_MS);

/// Most characters of the caller's label and token name shown.
const NAME_SHOWN: usize = 64;

/// An allow the person can choose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allow {
    /// This one write.
    Once,
    /// This write and the later ones of the same program to the same pane.
    Session,
}

impl Allow {
    const fn choice(self) -> ApprovalChoice {
        match self {
            Self::Once => ApprovalChoice::Once,
            Self::Session => ApprovalChoice::Session,
        }
    }
}

/// What the person clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    /// The Deny button.
    Deny,
    /// One of the allow buttons.
    Choose(Allow),
    /// The button that confirms the allow chosen.
    Confirm,
    /// The button that takes the choice back.
    Back,
    /// Any other part of the prompt or of the window.
    Elsewhere,
}

/// A key press as the prompt reads it. The window passes presses only;
/// [`PromptKey::Char`] only for a key with no modifier held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKey {
    /// Enter.
    Enter,
    /// Escape.
    Escape,
    /// A character typed with no modifier.
    Char(char),
    /// Any other key, or a key with a modifier.
    Other,
}

/// How much of the text the shell's view shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// No room for the text at all.
    TooSmall,
    /// Part of it; `at_end`: the part that shows reaches the end.
    Part {
        /// The end of the text is in the view.
        at_end: bool,
    },
    /// All of it.
    Whole,
}

/// What an input did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing changed.
    Ignored,
    /// The prompt changed (draw it again).
    Changed,
    /// The person answered: send this, once, and close the prompt.
    Answer(ApprovalChoice),
}

/// One open approval prompt.
#[derive(Clone)]
pub struct ApprovalState {
    prompt: ApprovalPrompt,
    /// The bytes as they are shown, built once.
    shown: String,
    /// Nothing counts before this; `None` while the window has no focus.
    quiet_until: Option<Instant>,
    /// An allow chosen and waiting for its confirmation, and since when.
    armed: Option<(Allow, Instant)>,
    /// The end of the text has been in the view. It stays so: a person
    /// who read to the end may scroll back before they answer.
    seen_end: bool,
    /// What the view showed last; `None` before the shell said.
    fit: Option<Fit>,
    /// An answer was given.
    answered: bool,
}

impl std::fmt::Debug for ApprovalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalState")
            .field("prompt", &self.prompt)
            .field("quiet_until", &self.quiet_until)
            .field("armed", &self.armed)
            .field("seen_end", &self.seen_end)
            .field("fit", &self.fit)
            .field("answered", &self.answered)
            .finish_non_exhaustive()
    }
}

/// Whether a request is one a window can show: a write to a pane, or a
/// token request that says all it asks (the name the program gave and
/// bytes that decode as exactly one [`MintAsk`]). Any other is neither
/// shown nor answered, as in the in-terminal client.
#[must_use]
pub fn is_shown(prompt: &ApprovalPrompt) -> bool {
    match prompt.kind {
        ApprovalKind::MintToken => {
            prompt.token.is_some() && MintAsk::decode(&prompt.bytes).is_some()
        }
        ApprovalKind::Send { .. } | ApprovalKind::Run => true,
    }
}

/// The text of a token request, in the in-terminal client's words: the
/// name and the session through [`shown_bytes`].
#[must_use]
pub fn mint_text(name: &str, ask: &MintAsk) -> String {
    let name = shown_bytes(name.as_bytes());
    let place = ask.session.as_ref().map_or_else(
        || "any session".to_owned(),
        |s| format!("session \"{}\"", shown_bytes(s.as_bytes())),
    );
    format!(
        "Allow \"{name}\" (the name the program gave) to type into {place} without asking, \
         until {}. The token could: {}.",
        utc_text(ask.until_ms),
        rights_words(ask.rights)
    )
}

impl ApprovalState {
    /// A prompt for `prompt`, appearing at `now` in a window that has the
    /// focus or not.
    #[must_use]
    pub fn new(prompt: ApprovalPrompt, now: Instant, focused: bool) -> Self {
        let mint = match prompt.kind {
            ApprovalKind::MintToken => MintAsk::decode(&prompt.bytes),
            ApprovalKind::Send { .. } | ApprovalKind::Run => None,
        };
        let shown = match mint {
            Some(ask) => mint_text(prompt.token.as_deref().unwrap_or(""), &ask),
            None => shown_bytes(&prompt.bytes),
        };
        Self {
            prompt,
            shown,
            quiet_until: focused.then(|| now + PAUSE),
            armed: None,
            seen_end: false,
            fit: None,
            answered: false,
        }
    }

    /// The request's id.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.prompt.id
    }

    /// The request.
    #[must_use]
    pub const fn prompt(&self) -> &ApprovalPrompt {
        &self.prompt
    }

    /// The bytes as the prompt shows them.
    #[must_use]
    pub fn shown(&self) -> &str {
        &self.shown
    }

    /// Whether the person answered.
    #[must_use]
    pub const fn answered(&self) -> bool {
        self.answered
    }

    /// The allow chosen and not yet confirmed.
    #[must_use]
    pub fn chosen(&self) -> Option<Allow> {
        self.armed.map(|(a, _)| a)
    }

    /// "Allow for this session" is offered: the request allows it, is not
    /// a write the terminal itself showed the program a moment ago, and is
    /// not a token request.
    #[must_use]
    pub const fn offers_session(&self) -> bool {
        self.prompt.may_grant && self.prompt.replay_of.is_none() && !self.is_mint()
    }

    /// The request asks for a token rather than a write.
    #[must_use]
    pub const fn is_mint(&self) -> bool {
        matches!(self.prompt.kind, ApprovalKind::MintToken)
    }

    /// Whether the allow controls do anything (apart from their pauses):
    /// the view showed the end of the text and has room for it now.
    #[must_use]
    pub fn may_allow(&self) -> bool {
        self.seen_end && matches!(self.fit, Some(Fit::Part { .. } | Fit::Whole))
    }

    /// Whether the view is too small for the text.
    #[must_use]
    pub fn too_small(&self) -> bool {
        self.fit == Some(Fit::TooSmall)
    }

    /// Whether input counts at `now`: the window has focus and the pause
    /// after the prompt appeared or focus came is over.
    #[must_use]
    pub fn awake(&self, now: Instant) -> bool {
        self.quiet_until.is_some_and(|t| now >= t)
    }

    /// The window gained (`true`) or lost focus at `now`. Coming or going,
    /// a choice not confirmed is taken back; coming starts the pause again.
    pub fn focus(&mut self, focused: bool, now: Instant) -> Outcome {
        self.armed = None;
        let before = self.quiet_until;
        self.quiet_until = focused.then(|| now + PAUSE);
        if before == self.quiet_until {
            Outcome::Ignored
        } else {
            Outcome::Changed
        }
    }

    /// What the shell's view of the text shows now.
    pub fn view(&mut self, fit: Fit) -> Outcome {
        let before = (self.fit, self.seen_end, self.armed);
        self.fit = Some(fit);
        match fit {
            Fit::Whole | Fit::Part { at_end: true } => self.seen_end = true,
            // Nothing can be allowed, so a choice made before is gone.
            Fit::TooSmall => self.armed = None,
            Fit::Part { at_end: false } => {}
        }
        if before == (self.fit, self.seen_end, self.armed) {
            Outcome::Ignored
        } else {
            Outcome::Changed
        }
    }

    /// A key press at `now`.
    pub fn key(&mut self, key: PromptKey, now: Instant) -> Outcome {
        if self.answered || !self.awake(now) {
            return Outcome::Ignored;
        }
        if let Some((allow, at)) = self.armed {
            let yes = key == PromptKey::Char('y');
            if yes && now.saturating_duration_since(at) < PAUSE {
                // Only too early: the choice stays.
                return Outcome::Ignored;
            }
            if yes && self.may_allow() {
                return self.answer(allow.choice());
            }
            // A person still typing: the choice is taken back.
            self.armed = None;
            return Outcome::Changed;
        }
        match key {
            PromptKey::Enter | PromptKey::Escape | PromptKey::Char('d' | 'n') => {
                self.answer(ApprovalChoice::Deny)
            }
            PromptKey::Char('a') => self.choose(Allow::Once, now),
            PromptKey::Char('s') => self.choose(Allow::Session, now),
            _ => Outcome::Ignored,
        }
    }

    /// A click on `control` at `now`.
    pub fn click(&mut self, control: Control, now: Instant) -> Outcome {
        if self.answered || !self.awake(now) {
            return Outcome::Ignored;
        }
        match (control, self.armed) {
            (Control::Deny, _) => self.answer(ApprovalChoice::Deny),
            (Control::Confirm, Some((allow, at))) => {
                if now.saturating_duration_since(at) < PAUSE {
                    // The confirm control does nothing yet.
                    Outcome::Ignored
                } else if self.may_allow() {
                    self.answer(allow.choice())
                } else {
                    self.armed = None;
                    Outcome::Changed
                }
            }
            (Control::Confirm, None) => Outcome::Ignored,
            (Control::Choose(allow), None) => self.choose(allow, now),
            // Any other click between the choice and its confirmation.
            (Control::Choose(_) | Control::Back | Control::Elsewhere, Some(_)) => {
                self.armed = None;
                Outcome::Changed
            }
            (Control::Back | Control::Elsewhere, None) => Outcome::Ignored,
        }
    }

    /// The prompt is closed by the person (its window closes, or the
    /// window detaches): a denial, unless an answer was given already.
    pub fn close(&mut self) -> Option<ApprovalChoice> {
        if self.answered {
            return None;
        }
        self.answered = true;
        Some(ApprovalChoice::Deny)
    }

    /// When the prompt changes by itself next (a pause ends), after `now`.
    #[must_use]
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        if self.answered {
            return None;
        }
        [self.quiet_until, self.armed.map(|(_, at)| at + PAUSE)]
            .into_iter()
            .flatten()
            .filter(|t| *t > now)
            .min()
    }

    fn choose(&mut self, allow: Allow, now: Instant) -> Outcome {
        if !self.may_allow() || (allow == Allow::Session && !self.offers_session()) {
            return Outcome::Ignored;
        }
        self.armed = Some((allow, now));
        Outcome::Changed
    }

    fn answer(&mut self, choice: ApprovalChoice) -> Outcome {
        // Never "for this session" where it was not offered.
        let choice = if choice == ApprovalChoice::Session && !self.offers_session() {
            ApprovalChoice::Deny
        } else {
            choice
        };
        self.answered = true;
        self.armed = None;
        Outcome::Answer(choice)
    }

    /// What the shell draws at `now`. `pane_marked`: the pane is on the
    /// screen and marked in the window.
    #[must_use]
    pub fn model(&self, now: Instant, pane_marked: bool) -> ApprovalModel {
        let p = &self.prompt;
        let product = crabitty_brand::PRODUCT_NAME;
        let pane = p
            .wire_pane
            .map_or_else(|| "a pane".to_owned(), |n| format!("pane {n}"));
        let mint = self.is_mint();
        let plugin = p.transport == ControlTransport::Plugin && !mint;
        let mut who = if mint {
            // A token request carries no label of the program's own: who
            // asks is the connection.
            "A program".to_owned()
        } else if plugin {
            // A plugin of the session daemon: the daemon put the name from
            // the plugin's manifest here, not a string the plugin sent.
            format!(
                "The plugin \u{201c}{}\u{201d}",
                clip(&shown_bytes(p.label.as_bytes()), NAME_SHOWN)
            )
        } else {
            format!(
                "A program that says it is \u{201c}{}\u{201d}",
                clip(&shown_bytes(p.label.as_bytes()), NAME_SHOWN)
            )
        };
        if let Some(t) = p.token.as_ref().filter(|_| !mint) {
            who.push_str(&format!(
                " (token \u{201c}{}\u{201d})",
                clip(&shown_bytes(t.as_bytes()), NAME_SHOWN)
            ));
        }
        if let Some(pid) = p.pid {
            who.push_str(&format!(", process {pid}"));
        }
        who.push_str(&format!(", {},", transport_words(p.transport)));
        let what = match p.kind {
            ApprovalKind::Run => format!("wants to run a command in {pane}."),
            ApprovalKind::Send {
                mode: SendMode::Paste,
            } => format!("wants to paste into {pane}."),
            ApprovalKind::Send {
                mode: SendMode::Raw,
            } => format!("wants to type into {pane}."),
            ApprovalKind::MintToken => {
                "asks for a token that lets a program type without asking.".to_owned()
            }
        };
        let where_ = if mint {
            "A token is not for one pane, so no pane is marked.".to_owned()
        } else if pane_marked {
            "The pane is marked in the window.".to_owned()
        } else {
            "The pane is not on the screen in this window now.".to_owned()
        };
        let n = p.bytes.len();
        let size = if mint {
            "A program that holds the token types with no further prompt until that time, or until the token is revoked.".to_owned()
        } else {
            format!(
                "{n} {}; {}.",
                if n == 1 { "byte" } else { "bytes" },
                if ends_with_enter(&p.bytes) {
                    "it ends by pressing Enter"
                } else {
                    "it does not end by pressing Enter"
                }
            )
        };
        // The in-terminal prompt's words for the replay guard.
        let replay = p.replay_of.map(|n| replayed_words(n, plugin));
        let awake = self.awake(now);
        let pausing = self
            .armed
            .is_some_and(|(_, at)| now.saturating_duration_since(at) < PAUSE);
        let allow_live = awake && self.may_allow() && self.armed.is_none();
        let status = if mint && awake && !self.too_small() && self.may_allow() {
            match self.armed {
                Some(_) => format!(
                    "Give this token? Confirm with the Yes button or y{}; anything else goes back.",
                    if pausing { " in a moment" } else { "" }
                ),
                None => "Escape or Enter denies. To give the token, choose Give the token (a), then confirm (y).".to_owned(),
            }
        } else if self.quiet_until.is_none() {
            "Read the request first. The buttons work a moment after this window has the focus."
                .to_owned()
        } else if !awake {
            "Read the request first. The buttons work in a moment.".to_owned()
        } else if self.too_small() {
            "This window is too small to show the text, so it cannot be allowed here. Make the window larger, or deny.".to_owned()
        } else if !self.may_allow() {
            "To allow, scroll the text to its end first. Escape or Enter denies.".to_owned()
        } else {
            match self.armed {
                Some((Allow::Once, _)) => format!(
                    "Allow this one write to {pane}? Confirm with the Yes button or y{}; anything else goes back.",
                    if pausing { " in a moment" } else { "" }
                ),
                Some((Allow::Session, _)) => format!(
                    "Allow this write and the later writes of this program to {pane} until it disconnects? Confirm with the Yes button or y{}; anything else goes back.",
                    if pausing { " in a moment" } else { "" }
                ),
                None if self.offers_session() => "Escape or Enter denies. To allow, choose Allow once (a) or Allow for this session (s), then confirm (y).".to_owned(),
                None => "Escape or Enter denies. To allow, choose Allow once (a), then confirm (y).".to_owned(),
            }
        };
        ApprovalModel {
            id: p.id,
            title: if mint {
                format!("{product}: a program asks for a token that lets it type without asking")
            } else if plugin {
                format!("{product}: a plugin asks to type into this window")
            } else {
                format!("{product}: a program asks to type into this window")
            },
            origin: format!(
                "This question comes from {product} itself, not from a program in the window."
            ),
            who,
            what,
            pane: where_,
            size,
            replay,
            escapes:
                "Characters that do not print are shown escaped, as \\r, \\n, \\x1b or \\u{202e}."
                    .to_owned(),
            text: self.shown.clone(),
            font: None,
            status,
            deny: Button {
                label: "Deny".to_owned(),
                live: awake,
            },
            once: Button {
                label: if mint { "Give the token" } else { "Allow once" }.to_owned(),
                live: allow_live,
            },
            session: self.offers_session().then(|| Button {
                label: "Allow for this session".to_owned(),
                live: allow_live,
            }),
            confirm: self.armed.map(|(allow, _)| Button {
                label: match allow {
                    Allow::Once if mint => "Yes, give the token".to_owned(),
                    Allow::Once => "Yes, allow once".to_owned(),
                    Allow::Session => "Yes, allow for this session".to_owned(),
                },
                live: awake && !pausing && self.may_allow(),
            }),
            back: self.armed.map(|_| Button {
                label: "Back".to_owned(),
                live: awake,
            }),
        }
    }
}

/// One button of the prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    /// Its label (plain text).
    pub label: String,
    /// A click on it does something now; drawn insensitive otherwise.
    pub live: bool,
}

/// What a shell draws for an open prompt. Every string is plain text that
/// the shell shows as it is: never through markup, never through a
/// terminal engine. [`ApprovalModel::text`] is the program's bytes made
/// visible by [`shown_bytes`] (it holds no control character); the shell
/// draws it in a monospace font, in a view the person can scroll, and
/// reports what the view shows with `TerminalWindow::approval_view`.
#[derive(Clone, PartialEq, Eq)]
pub struct ApprovalModel {
    /// The request's id.
    pub id: u64,
    /// The heading: in the application's own words.
    pub title: String,
    /// That the question is the application's, not a program's.
    pub origin: String,
    /// Who asks (the label marked as its own claim).
    pub who: String,
    /// What it asks, and for which pane.
    pub what: String,
    /// Whether the pane is marked in the window.
    pub pane: String,
    /// The byte count and whether the text ends by pressing Enter.
    pub size: String,
    /// For a write the terminal showed the program a moment ago: one
    /// sentence that says so.
    pub replay: Option<String>,
    /// How characters that do not print are shown.
    pub escapes: String,
    /// The bytes, escaped; for a token request, what the token could do
    /// (the name and the session escaped).
    pub text: String,
    /// The terminal's font family for the text (`None`: the system's
    /// monospace font). The window sets it from its configuration.
    pub font: Option<String>,
    /// What the person can do now.
    pub status: String,
    /// Deny.
    pub deny: Button,
    /// Allow once (insensitive while a choice waits for its confirmation).
    pub once: Button,
    /// Allow for this session, when offered.
    pub session: Option<Button>,
    /// The confirmation, while an allow is chosen. The shell puts it
    /// where no allow button is, and never gives it the focus.
    pub confirm: Option<Button>,
    /// Back, while an allow is chosen.
    pub back: Option<Button>,
}

impl std::fmt::Debug for ApprovalModel {
    // The text can hold a password; it never goes into a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalModel")
            .field("id", &self.id)
            .field("text", &self.text.len())
            .field("status", &self.status)
            .field("deny", &self.deny)
            .field("once", &self.once)
            .field("session", &self.session)
            .field("confirm", &self.confirm)
            .field("back", &self.back)
            .finish_non_exhaustive()
    }
}

impl ApprovalModel {
    /// Every string of the prompt but the program's text, in the order a
    /// shell shows them.
    #[must_use]
    pub fn lines(&self) -> Vec<&str> {
        let mut out = vec![
            self.title.as_str(),
            self.origin.as_str(),
            self.who.as_str(),
            self.what.as_str(),
            self.pane.as_str(),
            self.size.as_str(),
        ];
        if let Some(r) = &self.replay {
            out.push(r);
        }
        out.push(&self.escapes);
        out
    }
}

/// How the program reached the daemon, in the words the in-terminal
/// client uses.
#[must_use]
pub const fn transport_words(t: ControlTransport) -> &'static str {
    match t {
        ControlTransport::Local => "on this computer",
        ControlTransport::Ssh => "over SSH",
        ControlTransport::Tls => "from a paired device",
        ControlTransport::Broker => "through the relay",
        ControlTransport::Plugin => "run by the session daemon",
    }
}

/// The sentence of a held write: the terminal showed its text a moment
/// ago in pane `pane` (`plugin`: to a plugin, else to a program).
#[must_use]
pub fn replayed_words(pane: u64, plugin: bool) -> String {
    let who = if plugin { "plugin" } else { "program" };
    format!(
        "The terminal showed this text to the {who} a moment ago, in pane {pane}, \
         and now it comes back as typing; text on a screen can steer a {who}."
    )
}

/// The one quiet line a window shows when the daemon closed its prompt
/// (`None`: the connection the prompt was shown on was lost).
#[must_use]
pub const fn closed_line(why: Option<ApprovalEnd>) -> &'static str {
    match why {
        Some(ApprovalEnd::TimedOut) => {
            "The program's request was not answered in time; nothing was allowed."
        }
        Some(ApprovalEnd::Cancelled) => "The program withdrew its request; nothing was allowed.",
        Some(ApprovalEnd::PaneGone) => {
            "The pane closed before the program's request was answered; nothing was allowed."
        }
        Some(ApprovalEnd::Ended) => {
            "The program's request ended with the session; nothing was allowed."
        }
        Some(ApprovalEnd::Answered) => "The program's request was answered.",
        None => {
            "The connection was lost, so the program's request was dropped; nothing was allowed."
        }
    }
}

/// Whether the bytes end by pressing Enter (a carriage return or a line
/// feed last).
#[must_use]
pub fn ends_with_enter(bytes: &[u8]) -> bool {
    matches!(bytes.last(), Some(b'\r' | b'\n'))
}

/// `s` cut to at most `max` characters, with an ellipsis when cut.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
#[path = "approval_tests.rs"]
mod tests;
