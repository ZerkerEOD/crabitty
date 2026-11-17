//! The tmux behaviour this integration relies on but that has NOT been
//! checked against a real tmux (spec 11.2 "Unverified"; ADR 0107).
//!
//! tmux is installed neither on the development machine nor on the CI
//! host, and the control-mode crate was written from the tmux manual
//! alone (CONTROL MODE and FORMATS sections). Each fact below is relied on
//! in exactly one named place in this integration (the `relied_on` field
//! names it), has a test against the scripted fake server
//! (`fake.rs`, written from the same manual text) whose name starts with
//! `fact_` and the fact's number, and is checked against a real tmux 3.2
//! or later by the live tests when one is on `PATH` (they skip with a
//! message otherwise). If a live run contradicts a fact, the named place
//! is the one to change.
//!
//! This file is shared by both placements (the daemon's adoption and the
//! GUI's link include it); it has no dependencies.

/// One unverified fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fact {
    /// Number (1 to 12), used in test names (`fact_01_…`).
    pub number: u8,
    /// What is assumed.
    pub claim: &'static str,
    /// The one place in the code that relies on it.
    pub relied_on: &'static str,
}

/// F1: on `tmux -C attach` (or `new-session`), tmux first writes exactly
/// one `%begin`/`%end` block for the attach command itself, before it
/// answers anything the client sends. The engine sends nothing until that
/// block has been read, so the block cannot take the expectation of the
/// first real command.
pub const STARTUP_BLOCK: Fact = Fact {
    number: 1,
    claim: "tmux -C answers the attach itself with one %begin/%end block before any client command",
    relied_on: "engine::Engine::reply (Phase::Startup)",
};

/// F2: after that block tmux sends `%session-changed $ID NAME` naming the
/// session the client is attached to.
pub const SESSION_CHANGED_ON_ATTACH: Fact = Fact {
    number: 2,
    claim: "tmux announces the attached session with %session-changed $ID NAME after attaching",
    relied_on: "engine::Engine::notification (Phase::AwaitSession)",
};

/// F3: `%output %PANE VALUE`: the pane id with its `%` sigil, one space,
/// then the value with bytes below 0x20 and the backslash written as a
/// backslash and three octal digits (tmux-cc's parser).
pub const OUTPUT_SHAPE: Fact = Fact {
    number: 3,
    claim: "%output carries %PANE then octal-escaped bytes (C0 controls and backslash)",
    relied_on: "tmux_cc::parser (%output arm), engine::Engine::output",
};

/// F4: `%layout-change @WINDOW LAYOUT VISIBLE-LAYOUT FLAGS`: the first
/// layout is the whole window's (zoom ignored), and a `Z` in the flags
/// means the window is zoomed.
pub const LAYOUT_CHANGE_SHAPE: Fact = Fact {
    number: 4,
    claim: "%layout-change gives @W, the full layout, the visible layout, then flags with Z for zoom",
    relied_on: "tmux_cc::parser (%layout-change arm), engine::Engine::pane_sizes (zoom)",
};

/// F5: the other notifications mapped (`%window-add @W`,
/// `%window-close @W`, `%window-renamed @W NAME`,
/// `%window-pane-changed @W %P`, `%session-window-changed $S @W`,
/// `%pause %P`, `%continue %P`, `%pane-mode-changed %P`, `%exit [REASON]`)
/// have exactly these argument shapes.
pub const NOTIFICATION_SHAPES: Fact = Fact {
    number: 5,
    claim: "window, pane, session, pause and exit notifications have the argument shapes of the manual",
    relied_on: "tmux_cc::parser::notification, engine::Engine::notification",
};

/// F6: `window_layout` and `%layout-change` layouts follow
/// `CSUM,WxH,X,Y` then `,PANE` or `{cells}` (left to right) or `[cells]`
/// (top to bottom), siblings separated by a one-cell border.
pub const LAYOUT_GRAMMAR: Fact = Fact {
    number: 6,
    claim: "layouts are CSUM,WxH,X,Y followed by ,ID or {..} / [..] with one-cell borders",
    relied_on: "tmux_cc::layout::Layout::parse, engine::Engine::build_doc",
};

/// F7: `refresh-client -C WxH` sets a control client's size on every
/// version from 3.2 (older releases used `W,H`; the manual of 3.2 is
/// believed to document `WxH`), and `@W:WxH` per window on 3.3 and later.
pub const REFRESH_CLIENT_SIZE: Fact = Fact {
    number: 7,
    claim: "refresh-client -C WxH sizes a control client on 3.2 and later (@W:WxH on 3.3+)",
    relied_on: "engine::Engine::resize (tmux_cc::Commands::client_size)",
};

/// F8: `capture-pane -p -e -S START -E END` prints exactly
/// `END - START + 1` lines (START negative counts history lines above the
/// visible screen, `-S -N -E ROWS-1` is N history lines then the screen),
/// with SGR attributes when `-e` is given.
pub const CAPTURE_LINE_COUNT: Fact = Fact {
    number: 8,
    claim: "capture-pane -p -S S -E E returns exactly E-S+1 lines, history first; on a \
            pane that is gone it fails with a short %error block; display-message -p with a \
            literal hex word prints that word as one line",
    relied_on: "engine::Engine::capture (Expect::Fenced from \
                tmux_cc::Commands::capture_pane_fenced)",
};

/// F9: arguments in single quotes reach tmux's command parser as one
/// literal word: `'%3'`, `'@1'`, `'$0'` and `'$0:2'` are ids and are not
/// expanded (no environment variable, no format), and a validated window
/// name in single quotes after `--` is taken as the name.
pub const QUOTING: Fact = Fact {
    number: 9,
    claim: "single-quoted ids and validated names are literal words to tmux's command parser",
    relied_on: "tmux_cc::Commands (every builder), engine::Engine::intent (rename-window)",
};

/// F10: `send-keys -t %P -H XX XX …` sends each hex pair as one byte to
/// the pane, unchanged.
pub const SEND_KEYS_HEX: Fact = Fact {
    number: 10,
    claim: "send-keys -H takes hexadecimal byte values and writes the bytes unchanged",
    relied_on: "engine::Engine::input (tmux_cc::Commands::send_keys)",
};

/// F11: flow control (3.2): `refresh-client -f pause-after=N` makes tmux
/// pause a pane whose output is N seconds behind (`%pause %P`);
/// `refresh-client -A '%P:continue'` resumes it, and tmux answers with
/// `%continue %P`, after which output dropped while paused must be
/// recaptured.
pub const FLOW_CONTROL: Fact = Fact {
    number: 11,
    claim: "pause-after, %pause, refresh-client -A %P:continue and %continue behave as the manual says",
    relied_on: "engine::Engine::changes (Change::Paused, Change::Continued)",
};

/// F12: replies and notifications share one ordered stream: a command's
/// reply block is written when tmux runs the command, so `%output` read
/// before a `capture-pane` reply is already part of the captured screen,
/// and `%output` read after it is not. Also: `display-message -p
/// '#{version}'` prints the version on one line, and the `list-*` formats
/// of tmux-cc use variables every release from 3.2 knows.
pub const STREAM_ORDER: Fact = Fact {
    number: 12,
    claim: "output before a capture reply is in the capture and output after it is not; version and list formats as written",
    relied_on: "engine::Engine::output (unseeded panes drop output), engine::Engine::reply (Version)",
};

/// Every fact, in number order.
pub const ALL: [Fact; 12] = [
    STARTUP_BLOCK,
    SESSION_CHANGED_ON_ATTACH,
    OUTPUT_SHAPE,
    LAYOUT_CHANGE_SHAPE,
    NOTIFICATION_SHAPES,
    LAYOUT_GRAMMAR,
    REFRESH_CLIENT_SIZE,
    CAPTURE_LINE_COUNT,
    QUOTING,
    SEND_KEYS_HEX,
    FLOW_CONTROL,
    STREAM_ORDER,
];

/// The message shown when a server breaks one of these facts in a way the
/// engine notices (attach never completes, a reply of the wrong shape).
#[must_use]
pub fn broken(f: Fact, what: &str) -> String {
    format!(
        "this tmux does not behave as expected (assumption {}: {}): {what}",
        f.number, f.claim
    )
}
