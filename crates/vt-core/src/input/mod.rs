//! Encoding of user input into the bytes a program expects, given the modes
//! the program has set.
//!
//! The encoders are pure functions of an event and an [`InputModes`] value,
//! so they are tested without a terminal; [`Terminal`](crate::Terminal)
//! builds the `InputModes` from its state.
//!
//! Policy (spec "Input"):
//! - **Keys**, in priority order: Kitty keyboard protocol when the active
//!   screen's flag stack top is non-zero (sw.kovidgoyal.net/kitty/keyboard-protocol);
//!   otherwise xterm `modifyOtherKeys` when its level (XTMODKEYS,
//!   `CSI > 4 ; Pv m`) is 1 or 2, encoded as `CSI 27 ; mod ; code ~`
//!   (xterm `formatOtherKeys` 0); otherwise legacy xterm encoding (ctlseqs
//!   "PC-Style Function Keys", DECCKM, DECKPAM/DECKPNM, DECBKM, LNM).
//! - **Mouse**: tracking 9 (X10), 1000, 1002, 1003; encodings default, 1005
//!   (UTF-8), 1006 (SGR), 1015 (urxvt), 1016 (SGR pixels). With no tracking,
//!   mode 1007 (alternate scroll) on the alternate screen turns the wheel
//!   into cursor keys.
//! - **Focus**: `CSI I` / `CSI O` when mode 1004 is set.
//! - **Paste**: C0 controls other than HT, CR and LF, plus DEL and C1, are
//!   removed (this also defeats `ESC [ 201 ~` injection). With mode 2004 the
//!   text is wrapped in `CSI 200 ~` … `CSI 201 ~`; without it LF becomes CR.
//!
//! **Allocation and size.** Every encoder only appends to `out`. Each call
//! writes at most the bound documented on it ([`MAX_KEY_BYTES`],
//! [`MAX_MOUSE_BYTES`], [`MAX_FOCUS_BYTES`], [`PASTE_OVERHEAD_BYTES`]), so a
//! reused buffer with that much spare capacity is never reallocated. No
//! encoder panics on any input.
//!
//! **Choices where the sources are silent or disagree** (each is also noted
//! where it is made):
//! - Legacy modifier parameter: xterm's codes 2..16 (Shift 1, Alt 2, Ctrl 4,
//!   Meta 8); Super, Hyper and Meta share the Meta slot. Under any Kitty flag
//!   the Kitty bit values are used instead.
//! - Legacy Shift+F3 is `CSI 1 ; 2 R` as xterm documents (and terminfo
//!   expects), although it collides with CPR; under any Kitty flag it is
//!   `CSI 13 ; 2 ~`, as the Kitty specification requires.
//! - Legacy keys with no documented xterm sequence (F21..F35, media, lock and
//!   modifier keys, Pause, PrintScreen, ScrollLock) send nothing; under Kitty
//!   flags they use CSI u.
//! - `modifyOtherKeys` level 1 also reports Ctrl on keys Ctrl does not change
//!   (Ctrl+1, Ctrl+;, Ctrl+Enter); level 2 sends Shift+printable as text;
//!   levels above 2 act as 2.
//! - Kitty disambiguate: Enter, Tab and Backspace keep legacy bytes only when
//!   unmodified; keypad Enter is a non-text keypad key (CSI 57414 u).
//! - Mouse SGR-pixels coordinates are 1-based like cell coordinates.

mod kitty;
mod legacy;
mod mouse;
mod paste;
mod write;

/// The most bytes [`encode_key`] writes, plus `4 * event.text.len()` (the
/// Kitty associated-text field spends at most 4 bytes per byte of text, and
/// legacy text at most 1).
pub const MAX_KEY_BYTES: usize = 64;

/// The most bytes [`encode_mouse`] writes (an SGR-pixels report with two
/// 10-digit coordinates is 29).
pub const MAX_MOUSE_BYTES: usize = 32;

/// The most bytes [`encode_focus`] writes.
pub const MAX_FOCUS_BYTES: usize = 3;

/// [`encode_paste`] writes at most `text.len()` plus this many bytes (the two
/// bracket markers).
pub const PASTE_OVERHEAD_BYTES: usize = 12;

/// Keyboard modifiers. Bit values follow the Kitty keyboard protocol, whose
/// wire value is `1 + bits`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(pub u8);

impl Modifiers {
    /// None.
    pub const NONE: Self = Self(0);
    /// Shift.
    pub const SHIFT: Self = Self(1);
    /// Alt / Option.
    pub const ALT: Self = Self(2);
    /// Control.
    pub const CTRL: Self = Self(4);
    /// Super / Windows / Command.
    pub const SUPER: Self = Self(8);
    /// Hyper.
    pub const HYPER: Self = Self(16);
    /// Meta.
    pub const META: Self = Self(32);
    /// Caps Lock is on.
    pub const CAPS_LOCK: Self = Self(64);
    /// Num Lock is on.
    pub const NUM_LOCK: Self = Self(128);

    /// All of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Press, repeat or release (Kitty "event types"; legacy encodings send
/// nothing on release).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyEventKind {
    /// Key went down.
    #[default]
    Press,
    /// Auto-repeat.
    Repeat,
    /// Key went up.
    Release,
}

/// Keypad keys (distinct from the main block in DECKPAM and the Kitty
/// protocol).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum KeypadKey {
    /// Digit 0..=9.
    Digit(u8),
    Decimal,
    Divide,
    Multiply,
    Subtract,
    Add,
    Enter,
    Equal,
    Separator,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Insert,
    Delete,
    Begin,
}

/// Keys that do not produce a character, named as in the Kitty keyboard
/// protocol's functional-key table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum NamedKey {
    Escape,
    Enter,
    Tab,
    Backspace,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    /// F1..=F35; other values encode nothing.
    F(u8),
    Keypad(KeypadKey),
    MediaPlay,
    MediaPause,
    MediaPlayPause,
    MediaReverse,
    MediaStop,
    MediaFastForward,
    MediaRewind,
    MediaTrackNext,
    MediaTrackPrevious,
    MediaRecord,
    LowerVolume,
    RaiseVolume,
    MuteVolume,
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    LeftHyper,
    LeftMeta,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
    RightHyper,
    RightMeta,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

/// The key that was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A key that produces a character: its code point **without** Shift on
    /// the current layout (the Kitty "unicode-key-code"; lower case for
    /// letters).
    Char(char),
    /// A functional key.
    Named(NamedKey),
}

/// One key event from the platform shell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyEvent {
    /// The key.
    pub key: Key,
    /// Modifiers held, including lock states. For a modifier key itself this
    /// is the state after the event (Kitty "Modifiers": releasing one of two
    /// held Control keys still reports Ctrl); the encoder adds the key's own
    /// bit on press and repeat.
    pub mods: Modifiers,
    /// Press, repeat or release.
    pub kind: KeyEventKind,
    /// The key's code point with Shift, if different (Kitty "shifted key").
    pub shifted: Option<char>,
    /// The key's code point on the standard US layout (Kitty "base layout
    /// key"), if different.
    pub base_layout: Option<char>,
    /// Text the key produces (after IME and dead keys); empty if none. A
    /// character key with no text and no Ctrl/Alt sends nothing in legacy
    /// encoding. Control characters in it are never sent.
    pub text: String,
}

/// Mouse buttons, numbered as X11 and xterm do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// Button 1.
    Left,
    /// Button 2.
    Middle,
    /// Button 3.
    Right,
    /// Button 4.
    WheelUp,
    /// Button 5.
    WheelDown,
    /// Button 6.
    WheelLeft,
    /// Button 7.
    WheelRight,
    /// Button 8.
    Back,
    /// Button 9.
    Forward,
}

/// What happened to the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseEventKind {
    /// Button pressed (wheel steps are presses).
    Press,
    /// Button released.
    Release,
    /// Pointer moved, with `button` held or `None`.
    Motion,
}

/// One mouse event, already mapped to the cell grid by the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MouseEvent {
    /// Kind.
    pub kind: MouseEventKind,
    /// Button involved; `None` only for motion with no button held.
    pub button: Option<MouseButton>,
    /// 0-based column in the active area.
    pub col: u16,
    /// 0-based row in the active area.
    pub row: u16,
    /// Pixel position inside the terminal area (mode 1016).
    pub pixel: (u32, u32),
    /// Modifiers held (Shift, Alt/Meta and Ctrl are reported).
    pub mods: Modifiers,
}

/// Kitty keyboard protocol progressive-enhancement flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KittyKeyboardFlags(pub u8);

impl KittyKeyboardFlags {
    /// 0b1: disambiguate escape codes.
    pub const DISAMBIGUATE: Self = Self(1);
    /// 0b10: report event types.
    pub const REPORT_EVENT_TYPES: Self = Self(2);
    /// 0b100: report alternate keys.
    pub const REPORT_ALTERNATE_KEYS: Self = Self(4);
    /// 0b1000: report all keys as escape codes.
    pub const REPORT_ALL_KEYS: Self = Self(8);
    /// 0b10000: report associated text.
    pub const REPORT_TEXT: Self = Self(16);
    /// Every defined flag.
    pub const ALL: Self = Self(31);

    /// All of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Mouse tracking mode in force.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseTracking {
    /// No reporting.
    #[default]
    Off,
    /// Mode 9: press only, no modifiers.
    X10,
    /// Mode 1000: press and release.
    Normal,
    /// Mode 1002: plus motion while a button is held.
    ButtonEvent,
    /// Mode 1003: plus all motion.
    AnyEvent,
}

/// Mouse report encoding in force.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseEncoding {
    /// `CSI M Cb Cx Cy`, bytes offset by 32; coordinates above 223 are not
    /// reportable and the event is dropped.
    #[default]
    Default,
    /// Mode 1005: as default, coordinates UTF-8 encoded.
    Utf8,
    /// Mode 1006: `CSI < b ; x ; y M|m`.
    Sgr,
    /// Mode 1015: `CSI b ; x ; y M`.
    Urxvt,
    /// Mode 1016: SGR form with pixel coordinates.
    SgrPixels,
}

/// The terminal state the encoders depend on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct InputModes {
    /// DECCKM (mode 1): cursor keys send SS3 forms.
    pub cursor_keys_application: bool,
    /// DECKPAM / DECNKM (mode 66): keypad sends application forms.
    pub keypad_application: bool,
    /// LNM (ANSI mode 20): Enter sends CR LF.
    pub newline: bool,
    /// DECBKM (mode 67): Backspace sends BS rather than DEL.
    pub backarrow_sends_bs: bool,
    /// Top of the active screen's Kitty flag stack.
    pub kitty: KittyKeyboardFlags,
    /// XTMODKEYS modifyOtherKeys level: 0, 1 or 2.
    pub modify_other_keys: u8,
    /// Mouse tracking.
    pub mouse_tracking: MouseTracking,
    /// Mouse encoding.
    pub mouse_encoding: MouseEncoding,
    /// Mode 1004.
    pub focus_reporting: bool,
    /// Mode 2004.
    pub bracketed_paste: bool,
    /// Mode 1007.
    pub alternate_scroll: bool,
    /// The alternate screen is active (for mode 1007).
    pub alternate_screen: bool,
    /// From [`Config::alt_sends_escape`](crate::config::Config::alt_sends_escape).
    pub alt_sends_escape: bool,
    /// From [`Config::backspace_sends_del`](crate::config::Config::backspace_sends_del).
    pub backspace_sends_del: bool,
}

/// Appends the bytes for `event` to `out` (at most [`MAX_KEY_BYTES`] plus
/// four times the length of `event.text`). Returns false when the event
/// produces nothing (for example a release in legacy mode).
pub fn encode_key(event: &KeyEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    // Bits above the five defined flags are not defined by the protocol and
    // are ignored.
    let flags = modes.kitty.0 & KittyKeyboardFlags::ALL.0;
    if flags != 0 {
        kitty::encode(event, modes, flags, out)
    } else {
        legacy::encode(event, modes, out)
    }
}

/// Appends the bytes for `event` to `out` (at most [`MAX_MOUSE_BYTES`]).
/// Returns false when the current modes do not report it.
///
/// Motion is reported whenever the modes ask for it; suppressing motion
/// within the same cell (ctlseqs "Button-event tracking") needs the previous
/// position and is the caller's job.
pub fn encode_mouse(event: &MouseEvent, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    mouse::encode(event, modes, out)
}

/// Appends the focus report to `out` if mode 1004 is set (ctlseqs
/// "FocusIn/FocusOut": `CSI I` on gaining focus, `CSI O` on losing it).
pub fn encode_focus(focused: bool, modes: &InputModes, out: &mut Vec<u8>) -> bool {
    if !modes.focus_reporting {
        return false;
    }
    out.extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
    true
}

/// Appends filtered (and, with mode 2004, bracketed) paste bytes to `out`:
/// at most `text.len()` plus [`PASTE_OVERHEAD_BYTES`]. Empty text sends
/// nothing.
pub fn encode_paste(text: &str, modes: &InputModes, out: &mut Vec<u8>) {
    paste::encode(text, modes, out);
}
