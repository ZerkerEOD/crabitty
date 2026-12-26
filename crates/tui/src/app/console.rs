//! The client's input on a Windows console: key records in, the bytes a
//! terminal sends out, size changes passed to the resize hook.
//!
//! With virtual-terminal input on (`crabitty_pty::console::ConsoleModes::
//! raw`), the console turns every key into the byte sequence a terminal
//! would send and delivers it one UTF-16 unit per key record, so the
//! client's own decoder ([`crate::input::InputDecoder`]) reads the same
//! bytes on every system. [`KeyBytes`] is that last step, written without
//! any system call so that it is tested everywhere; [`ConsoleInput`]
//! (Windows) reads the records and hands size changes to
//! [`super::term::on_resize`]'s hook.

/// `VK_SPACE`: Ctrl+Space produces no character of its own.
const VK_SPACE: u16 = 0x20;
/// `VK_MENU` (Alt): a character typed as Alt plus digits on the numeric
/// keypad arrives with the release of Alt.
const VK_MENU: u16 = 0x12;
/// `LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED`.
const CTRL_PRESSED: u32 = 0x0008 | 0x0004;

/// One key record of a console, as the console reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConsoleKey {
    /// Pressed (`true`) or released.
    pub down: bool,
    /// How many times the key repeated (0 or 1 for one press).
    pub repeat: u16,
    /// The virtual-key code.
    pub virtual_key: u16,
    /// The UTF-16 unit the key produced, 0 for none.
    pub unit: u16,
    /// The control-key state flags.
    pub control: u32,
}

/// Turns console key records into the bytes a terminal sends: the unit of
/// every pressed key, repeated as often as the record says, as UTF-8 (a
/// surrogate pair across two records becomes one character; a lone half
/// becomes U+FFFD); Ctrl+Space as NUL; the character of an Alt plus
/// keypad entry. Releases add nothing else.
#[derive(Debug, Default)]
pub struct KeyBytes {
    /// A high surrogate waiting for its low half.
    high: Option<u16>,
}

impl KeyBytes {
    /// Appends the bytes of `k` to `out`.
    pub fn push(&mut self, k: &ConsoleKey, out: &mut Vec<u8>) {
        let typed = k.down || (k.virtual_key == VK_MENU && k.unit != 0);
        if !typed {
            return;
        }
        let times = usize::from(k.repeat.max(1));
        if k.unit == 0 {
            if k.down && k.virtual_key == VK_SPACE && k.control & CTRL_PRESSED != 0 {
                out.extend(std::iter::repeat_n(0u8, times));
            }
            return;
        }
        let c = match k.unit {
            0xD800..=0xDBFF => {
                self.flush(out);
                self.high = Some(k.unit);
                return;
            }
            0xDC00..=0xDFFF => match self.high.take() {
                Some(h) => {
                    let v =
                        0x10000 + ((u32::from(h) - 0xD800) << 10) + (u32::from(k.unit) - 0xDC00);
                    char::from_u32(v).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
                None => char::REPLACEMENT_CHARACTER,
            },
            u => {
                self.flush(out);
                char::from_u32(u32::from(u)).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
        };
        let mut b = [0u8; 4];
        let s = c.encode_utf8(&mut b).as_bytes();
        for _ in 0..times {
            out.extend_from_slice(s);
        }
    }

    /// A high surrogate left without its low half becomes U+FFFD.
    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.high.take().is_some() {
            out.extend_from_slice("\u{fffd}".as_bytes());
        }
    }
}

/// The console's input as a byte stream (Windows): reads records, turns
/// keys into bytes with [`KeyBytes`] and calls the resize hook for every
/// size change. `read` blocks until at least one byte is there. It takes no
/// more records from the console than it was asked for bytes, so that a
/// reader that asks for one leaves the next key to whoever reads next.
#[cfg(windows)]
#[derive(Debug, Default)]
pub struct ConsoleInput {
    keys: KeyBytes,
    pending: std::collections::VecDeque<u8>,
    events: Vec<crabitty_pty::console::ConsoleEvent>,
}

#[cfg(windows)]
impl std::io::Read for ConsoleInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use crabitty_pty::console::{self, ConsoleEvent};
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() {
            self.events.clear();
            console::read_events(&mut self.events, buf.len())?;
            let mut out = Vec::new();
            for ev in &self.events {
                match ev {
                    ConsoleEvent::Key(k) => self.keys.push(
                        &ConsoleKey {
                            down: k.down,
                            repeat: k.repeat,
                            virtual_key: k.virtual_key,
                            unit: k.unit,
                            control: k.control,
                        },
                        &mut out,
                    ),
                    ConsoleEvent::Resize { .. } => super::term::resized(),
                    ConsoleEvent::Other => {}
                }
            }
            self.pending.extend(out);
        }
        let n = buf.len().min(self.pending.len());
        for (slot, b) in buf.iter_mut().zip(self.pending.drain(..n)) {
            *slot = b;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(unit: u16) -> ConsoleKey {
        ConsoleKey {
            down: true,
            repeat: 1,
            unit,
            ..ConsoleKey::default()
        }
    }

    fn bytes(keys: &[ConsoleKey]) -> Vec<u8> {
        let mut k = KeyBytes::default();
        let mut out = Vec::new();
        for r in keys {
            k.push(r, &mut out);
        }
        out
    }

    /// Broken, a key would arrive twice (press and release) or not at all,
    /// and arrows (which the console sends as an escape sequence, one unit
    /// per record) would not reach the decoder whole.
    #[test]
    fn presses_give_their_units_and_releases_nothing() {
        let up = ConsoleKey {
            down: false,
            ..key(u16::from(b'a'))
        };
        assert_eq!(bytes(&[key(u16::from(b'a')), up]), b"a");
        let arrow: Vec<ConsoleKey> = b"\x1b[A".iter().map(|&b| key(u16::from(b))).collect();
        assert_eq!(bytes(&arrow), b"\x1b[A");
        // Ctrl+C is a key while processed input is off.
        assert_eq!(bytes(&[key(3)]), b"\x03");
    }

    /// Broken, a held key would type once, or a character beyond the
    /// basic plane (an emoji) would arrive as two broken halves.
    #[test]
    fn repeats_and_surrogate_pairs() {
        let held = ConsoleKey {
            repeat: 3,
            ..key(u16::from(b'x'))
        };
        assert_eq!(bytes(&[held]), b"xxx");
        // U+1F980 is D83E DD80 in UTF-16.
        assert_eq!(bytes(&[key(0xD83E), key(0xDD80)]), "\u{1F980}".as_bytes());
        assert_eq!(bytes(&[key(0xE9)]), "\u{e9}".as_bytes());
    }

    /// Broken, a stray surrogate half would be dropped silently or end
    /// the stream.
    #[test]
    fn lone_surrogate_halves_become_replacement_characters() {
        assert_eq!(bytes(&[key(0xDD80)]), "\u{fffd}".as_bytes());
        assert_eq!(
            bytes(&[key(0xD83E), key(u16::from(b'a'))]),
            "\u{fffd}a".as_bytes()
        );
        assert_eq!(
            bytes(&[key(0xD83E), key(0xD83E), key(0xDD80)]),
            "\u{fffd}\u{1F980}".as_bytes()
        );
    }

    /// Broken, Ctrl+Space (a prefix key some people choose) would never
    /// reach the client, or a bare Ctrl or Shift press would type a NUL.
    #[test]
    fn ctrl_space_is_nul_and_bare_modifiers_type_nothing() {
        let ctrl_space = ConsoleKey {
            down: true,
            repeat: 1,
            virtual_key: VK_SPACE,
            unit: 0,
            control: 0x0008,
        };
        assert_eq!(bytes(&[ctrl_space]), b"\0");
        let ctrl = ConsoleKey {
            down: true,
            repeat: 1,
            virtual_key: 0x11,
            unit: 0,
            control: 0x0008,
        };
        assert!(bytes(&[ctrl]).is_empty());
    }

    /// Broken, a character typed as Alt plus keypad digits would be lost,
    /// because the console reports it with the release of Alt.
    #[test]
    fn an_alt_keypad_character_arrives_with_the_release_of_alt() {
        let alt_up = ConsoleKey {
            down: false,
            repeat: 1,
            virtual_key: VK_MENU,
            unit: 0xE9,
            control: 0,
        };
        assert_eq!(bytes(&[alt_up]), "\u{e9}".as_bytes());
    }
}
