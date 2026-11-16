//! Platform-neutral input events (ADR 0111: "keys with text, IME pre-edit
//! and commit, mouse, scroll, focus, resize, scale").
//!
//! Each shell translates its native events into these types once; the core
//! then resolves key bindings, drives selection and scrolling, and encodes
//! for the PTY through vt-core's encoders. A shared corpus of key and IME
//! sequences (`crates/core/tests/input-corpus/`) checks both shells'
//! translations against the same expectations.

// Re-exported so shells need not depend on vt-core for these.
pub use hermitty_vt_core::input::{
    Key, KeyEvent, KeyEventKind, KeypadKey, Modifiers, MouseButton, NamedKey,
};

/// A physical key position, named by the W3C UI Events `KeyboardEvent.code`
/// values (<https://www.w3.org/TR/uievents-code/>), which name keys by
/// their position on a US layout. Shells map evdev keycodes (GTK) or scan
/// codes (Win32) to these; the core derives the Kitty "base layout key"
/// from them and matches position-based bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[allow(missing_docs)] // The variant names are the W3C code values.
pub enum PhysicalKey {
    // Writing system keys.
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    IntlBackslash,
    IntlRo,
    IntlYen,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,
    // Functional keys.
    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Enter,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Space,
    Tab,
    Convert,
    KanaMode,
    Lang1,
    Lang2,
    Lang3,
    Lang4,
    Lang5,
    NonConvert,
    // Control pad and arrows.
    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    // Numpad.
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMultiply,
    NumpadSubtract,
    // Function section.
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    Fn,
    PrintScreen,
    ScrollLock,
    Pause,
    // Media keys.
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    MediaPlayPause,
    MediaStop,
    MediaTrackNext,
    MediaTrackPrevious,
}

impl PhysicalKey {
    /// The character this key produces on the US layout without Shift
    /// (Kitty "base layout key"), for writing-system keys.
    pub fn us_base_char(self) -> Option<char> {
        use PhysicalKey as P;
        Some(match self {
            P::Backquote => '`',
            P::Backslash => '\\',
            P::BracketLeft => '[',
            P::BracketRight => ']',
            P::Comma => ',',
            P::Digit0 => '0',
            P::Digit1 => '1',
            P::Digit2 => '2',
            P::Digit3 => '3',
            P::Digit4 => '4',
            P::Digit5 => '5',
            P::Digit6 => '6',
            P::Digit7 => '7',
            P::Digit8 => '8',
            P::Digit9 => '9',
            P::Equal => '=',
            P::KeyA => 'a',
            P::KeyB => 'b',
            P::KeyC => 'c',
            P::KeyD => 'd',
            P::KeyE => 'e',
            P::KeyF => 'f',
            P::KeyG => 'g',
            P::KeyH => 'h',
            P::KeyI => 'i',
            P::KeyJ => 'j',
            P::KeyK => 'k',
            P::KeyL => 'l',
            P::KeyM => 'm',
            P::KeyN => 'n',
            P::KeyO => 'o',
            P::KeyP => 'p',
            P::KeyQ => 'q',
            P::KeyR => 'r',
            P::KeyS => 's',
            P::KeyT => 't',
            P::KeyU => 'u',
            P::KeyV => 'v',
            P::KeyW => 'w',
            P::KeyX => 'x',
            P::KeyY => 'y',
            P::KeyZ => 'z',
            P::Minus => '-',
            P::Period => '.',
            P::Quote => '\'',
            P::Semicolon => ';',
            P::Slash => '/',
            P::Space => ' ',
            _ => return None,
        })
    }
}

/// A key press, repeat or release, already translated by the shell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyInput {
    /// The vt-core key event (logical key, modifiers, kind, shifted key,
    /// text). The shell leaves `base_layout` empty; the core fills it from
    /// `physical`.
    pub event: hermitty_vt_core::input::KeyEvent,
    /// The physical key, when the platform reports one.
    pub physical: Option<PhysicalKey>,
}

/// IME composition (GTK `GtkIMContext` signals; Win32 IMM32 messages).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImeEvent {
    /// The pre-edit string changed; empty text ends the pre-edit.
    Preedit {
        /// Composition text.
        text: String,
        /// Caret byte offset into `text`, if given.
        caret: Option<usize>,
        /// Byte range of the segment being converted, if given.
        highlight: Option<(usize, usize)>,
    },
    /// Text committed; sent to the program as typed text.
    Commit(String),
}

/// Pointer input in physical pixels relative to the surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseInput {
    /// Kind.
    pub kind: MouseInputKind,
    /// Position x in physical pixels.
    pub x: f64,
    /// Position y in physical pixels.
    pub y: f64,
    /// Modifiers held.
    pub mods: Modifiers,
    /// Click count for presses: 1, 2 (word selection), 3 (line selection).
    pub clicks: u8,
}

/// What the pointer did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseInputKind {
    /// Button pressed.
    Press(MouseButton),
    /// Button released.
    Release(MouseButton),
    /// Moved (with or without buttons held).
    Motion,
    /// Left the surface.
    Leave,
}

/// Scroll input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollInput {
    /// Vertical amount in lines (wheel notches times the configured lines,
    /// or smooth-scroll pixels divided by the cell height); positive is
    /// towards older output (up).
    pub lines: f64,
    /// Horizontal amount in columns, in the same convention as `lines`
    /// (wheel notches times the configured lines, or smooth-scroll pixels
    /// divided by the cell width); positive is towards the left (X11 wheel
    /// button 6, as positive `lines` is button 4). Reported to programs
    /// with mouse tracking as wheel-left/right buttons; otherwise ignored.
    pub columns: f64,
    /// Pointer x in physical pixels (for mouse-reporting wheel events).
    pub x: f64,
    /// Pointer y in physical pixels.
    pub y: f64,
    /// Modifiers held.
    pub mods: Modifiers,
    /// The amount came from a precise device (touchpad) rather than notches.
    pub precise: bool,
}

/// Every input the shell forwards to a [`TerminalWindow`](crate::TerminalWindow).
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// Keyboard.
    Key(KeyInput),
    /// Input method.
    Ime(ImeEvent),
    /// Pointer.
    Mouse(MouseInput),
    /// Wheel or touchpad.
    Scroll(ScrollInput),
    /// Window focus gained (`true`) or lost.
    Focus(bool),
}
